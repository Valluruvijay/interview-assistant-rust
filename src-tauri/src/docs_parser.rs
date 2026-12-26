use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use quick_xml::events::Event;
use quick_xml::Reader;
use rayon::prelude::*;
use std::io::{Cursor, Read};
use std::path::Path;
use zip::ZipArchive;

use crate::models::{ParsedReferenceDoc, ReferenceDocSummary};

const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_XML_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHUNKS_PER_DOC: usize = 2400;
const CHUNK_TARGET_CHARS: usize = 950;
const CHUNK_OVERLAP_CHARS: usize = 180;
const LARGE_DOC_CHAR_THRESHOLD: usize = 250_000;
const LARGE_CHUNK_TARGET_CHARS: usize = 1450;
const LARGE_CHUNK_OVERLAP_CHARS: usize = 220;
const RESUME_CONTEXT_MAX_CHARS: usize = 5500;
const RESUME_CORE_BUDGET_CHARS: usize = 2600;

pub fn fnv1a_text_hash(heading: &str, text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in heading.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= 0xfe;
    hash = hash.wrapping_mul(0x100000001b3);
    for b in text.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub fn fnv1a_doc_id(name: &str, bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in name.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(0x100000001b3);
    for b in bytes.iter().take(64 * 1024) {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= bytes.len() as u64;
    hash = hash.wrapping_mul(0x100000001b3);
    format!("{hash:016x}")
}

pub fn parse_reference_bytes(name: &str, bytes: &[u8]) -> ParsedReferenceDoc {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let size = bytes.len() as u64;
    let doc_id = fnv1a_doc_id(name, bytes);
    let now_iso = Utc::now().to_rfc3339();

    if size > MAX_FILE_BYTES {
        return ParsedReferenceDoc {
            summary: ReferenceDocSummary {
                name: name.to_string(),
                size,
                doc_type: ext,
                chunk_count: 0,
                preview_text: String::new(),
                warning: "File exceeds 25 MB limit and was skipped.".to_string(),
                doc_id,
                enabled: true,
                embedded_chunks: 0,
                embedding_provider: String::new(),
                indexed_at: now_iso,
            },
            chunks: Vec::new(),
            chunks_lower: Vec::new(),
            chunk_headings: Vec::new(),
            chunk_hashes: Vec::new(),
            chunk_embeddings: Vec::new(),
        };
    }

    let mut warning = String::new();
    let raw_text = match ext.as_str() {
        "pdf" => match extract_pdf_text(bytes) {
            Ok(t) => t,
            Err(e) => {
                warning = e;
                String::new()
            }
        },
        "docx" => match extract_docx_text(bytes) {
            Ok(t) => t,
            Err(e) => {
                warning = e;
                String::new()
            }
        },
        "pptx" => match extract_pptx_text(bytes) {
            Ok(t) => t,
            Err(e) => {
                warning = e;
                String::new()
            }
        },
        "xlsx" => match extract_xlsx_text(bytes) {
            Ok(t) => t,
            Err(e) => {
                warning = e;
                String::new()
            }
        },
        "html" | "htm" => extract_html_text(&String::from_utf8_lossy(bytes)),
        "xml" => extract_generic_xml_text(&String::from_utf8_lossy(bytes)),
        "csv" => format_delimited_text(&String::from_utf8_lossy(bytes), ','),
        "tsv" => format_delimited_text(&String::from_utf8_lossy(bytes), '\t'),
        _ => String::from_utf8_lossy(bytes).to_string(),
    };

    let clean_text = normalize_extracted_text(&raw_text);
    let sections = chunk_structured_sections(&clean_text);
    let chunks: Vec<String> = sections.iter().map(|(_, c)| c.clone()).collect();
    let chunk_headings: Vec<String> = sections.iter().map(|(h, _)| h.clone()).collect();
    let chunks_lower: Vec<String> = chunks.iter().map(|c| c.to_lowercase()).collect();
    let chunk_hashes: Vec<String> = chunks
        .iter()
        .zip(chunk_headings.iter())
        .map(|(c, h)| fnv1a_text_hash(h, c))
        .collect();
    let preview_text: String = clean_text.chars().take(5500).collect();

    if clean_text.trim().is_empty() && warning.is_empty() {
        warning = if ext == "pdf" {
            "No text extracted (PDF may be image-only / scanned). Use Screen Capture for visual slides.".to_string()
        } else {
            "No readable text extracted.".to_string()
        };
    }

    ParsedReferenceDoc {
        summary: ReferenceDocSummary {
            name: name.to_string(),
            size,
            doc_type: ext,
            chunk_count: chunks.len(),
            preview_text,
            warning,
            doc_id,
            enabled: true,
            embedded_chunks: 0,
            embedding_provider: String::new(),
            indexed_at: now_iso,
        },
        chunks,
        chunks_lower,
        chunk_headings,
        chunk_hashes,
        chunk_embeddings: Vec::new(),
    }
}

pub fn parse_reference_file_path(path: &Path) -> Result<ParsedReferenceDoc, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document")
        .to_string();
    if meta.len() > MAX_FILE_BYTES {
        return Ok(ParsedReferenceDoc {
            summary: ReferenceDocSummary {
                name,
                size: meta.len(),
                doc_type: path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase(),
                chunk_count: 0,
                preview_text: String::new(),
                warning: "File exceeds 25 MB limit.".to_string(),
                doc_id: format!("oversize_{}", meta.len()),
                enabled: true,
                embedded_chunks: 0,
                embedding_provider: String::new(),
                indexed_at: Utc::now().to_rfc3339(),
            },
            chunks: Vec::new(),
            chunks_lower: Vec::new(),
            chunk_headings: Vec::new(),
            chunk_hashes: Vec::new(),
            chunk_embeddings: Vec::new(),
        });
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(parse_reference_bytes(&name, &bytes))
}

pub fn decode_base64_payload(b64: &str) -> Result<Vec<u8>, String> {
    let raw = b64.split(',').next_back().unwrap_or(b64);
    B64.decode(raw.trim()).map_err(|e| e.to_string())
}

fn is_readable_spaced_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.len() < 40 {
        return false;
    }
    let words = trimmed.split_whitespace().count();
    words >= 5 && (words * 24 >= trimmed.len() || trimmed.len() < 120)
}

fn extract_pdf_text_parallel(bytes: &[u8]) -> Option<String> {
    let doc = lopdf::Document::load_mem(bytes).ok()?;
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    if pages.is_empty() {
        return None;
    }
    let per_page: Vec<String> = pages
        .par_iter()
        .map(|&page_num| doc.extract_text(&[page_num]).unwrap_or_default())
        .collect();
    let joined = per_page
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if is_readable_spaced_text(&joined) {
        Some(joined)
    } else {
        None
    }
}

fn extract_pdf_text(bytes: &[u8]) -> Result<String, String> {
    if let Some(parallel_text) = extract_pdf_text_parallel(bytes) {
        return Ok(parallel_text);
    }
    let primary = pdf_extract::extract_text_from_mem(bytes)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if primary.len() >= 12 {
        return Ok(primary);
    }
    // Lightweight fallback: scan literal PDF text operators `( ... ) Tj` if pdf-extract returned empty
    let fallback = extract_pdf_literal_strings(bytes);
    if !fallback.trim().is_empty() {
        return Ok(fallback);
    }
    Ok(primary)
}

fn extract_pdf_literal_strings(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    let mut in_paren = false;
    let mut depth = 0i32;
    let mut cur = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if !in_paren {
            if b == b'(' {
                in_paren = true;
                depth = 1;
                cur.clear();
            }
        } else if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'n' => cur.push('\n'),
                b'r' | b't' => cur.push(' '),
                b'(' | b')' | b'\\' => cur.push(next as char),
                _ => {}
            }
            i += 2;
            continue;
        } else if b == b'(' {
            depth += 1;
            cur.push('(');
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                in_paren = false;
                let trimmed = cur.trim();
                if trimmed.len() >= 3
                    && trimmed.chars().filter(|c| c.is_ascii_alphanumeric() || *c == ' ').count() * 2
                        >= trimmed.len()
                {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(trimmed);
                }
            } else {
                cur.push(')');
            }
        } else if (32..=126).contains(&b) {
            cur.push(b as char);
        }
        i += 1;
    }
    out
}

fn read_zip_entry_string<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Option<String> {
    let entry = archive.by_name(name).ok()?;
    if entry.size() > MAX_XML_ENTRY_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity((entry.size() as usize).min(2 * 1024 * 1024));
    entry.take(MAX_XML_ENTRY_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_docx_text(bytes: &[u8]) -> Result<String, String> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| format!("Invalid DOCX zip: {e}"))?;

    let mut sections = Vec::new();
    let mut entry_names: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|n| {
            n == "word/document.xml"
                || (n.starts_with("word/header") && n.ends_with(".xml"))
                || (n.starts_with("word/footer") && n.ends_with(".xml"))
        })
        .collect();
    entry_names.sort();

    // Put document.xml first
    if let Some(pos) = entry_names.iter().position(|n| n == "word/document.xml") {
        let doc = entry_names.remove(pos);
        entry_names.insert(0, doc);
    } else {
        return Err("DOCX missing word/document.xml".to_string());
    }

    for entry_name in entry_names {
        if let Some(xml_str) = read_zip_entry_string(&mut archive, &entry_name) {
            let parsed = extract_wordprocessing_xml(&xml_str);
            if !parsed.is_empty() {
                sections.push(parsed);
            }
        }
    }
    Ok(sections.join("\n\n"))
}

fn extract_wordprocessing_xml(xml_str: &str) -> String {
    let mut reader = Reader::from_str(xml_str);
    reader.config_mut().trim_text(true);
    let mut out = String::new();
    let mut buf = Vec::new();
    let mut is_heading = false;
    let mut para_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.name().as_ref() == b"w:pStyle" {
                    for a in e.attributes().flatten() {
                        if let Ok(v) = a.unescape_value() {
                            if v.to_lowercase().contains("heading") || v.to_lowercase().contains("title") {
                                is_heading = true;
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if let Ok(txt) = e.unescape() {
                    let s = txt.trim();
                    if !s.is_empty() {
                        if !para_buf.is_empty() {
                            para_buf.push(' ');
                        }
                        para_buf.push_str(s);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = e.name();
                if tag.as_ref() == b"w:tc" {
                    if !para_buf.is_empty() && !para_buf.ends_with('|') {
                        para_buf.push_str(" | ");
                    }
                } else if tag.as_ref() == b"w:p" || tag.as_ref() == b"w:tr" {
                    let trimmed = para_buf.trim().trim_end_matches('|').trim();
                    if !trimmed.is_empty() {
                        if is_heading && !trimmed.starts_with('#') {
                            out.push_str("## ");
                        }
                        out.push_str(trimmed);
                        out.push('\n');
                    }
                    para_buf.clear();
                    is_heading = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let tail = para_buf.trim();
    if !tail.is_empty() {
        out.push_str(tail);
    }
    out.trim().to_string()
}

fn numeric_suffix_key(name: &str) -> (usize, String) {
    let digits: String = name.chars().filter(|c| c.is_ascii_digit()).collect();
    let n = digits.parse::<usize>().unwrap_or(usize::MAX);
    (n, name.to_string())
}

fn extract_pptx_text(bytes: &[u8]) -> Result<String, String> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| format!("Invalid PPTX zip: {e}"))?;
    let mut slide_names: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml"))
        .collect();
    slide_names.sort_by_key(|n| numeric_suffix_key(n));
    if slide_names.is_empty() {
        return Err("PPTX contains no slides".to_string());
    }

    let mut slides_out = Vec::new();
    for (idx, sname) in slide_names.into_iter().enumerate() {
        if let Some(xml) = read_zip_entry_string(&mut archive, &sname) {
            let txt = extract_drawing_xml(&xml);
            if !txt.trim().is_empty() {
                slides_out.push(format!("## Slide {}\n{}", idx + 1, txt.trim()));
            }
        }
    }
    Ok(slides_out.join("\n\n"))
}

fn extract_drawing_xml(xml_str: &str) -> String {
    let mut reader = Reader::from_str(xml_str);
    reader.config_mut().trim_text(true);
    let mut out = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if !out.ends_with('\n') && !out.is_empty() {
                            out.push(' ');
                        }
                        out.push_str(s);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == b"a:p" {
                    out.push('\n');
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<String, String> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| format!("Invalid XLSX zip: {e}"))?;

    let shared_strings = read_zip_entry_string(&mut archive, "xl/sharedStrings.xml")
        .map(|xml| parse_xlsx_shared_strings(&xml))
        .unwrap_or_default();

    let mut sheet_names: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|n| n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"))
        .collect();
    sheet_names.sort_by_key(|n| numeric_suffix_key(n));
    if sheet_names.is_empty() {
        return Err("XLSX contains no worksheets".to_string());
    }

    let mut sheets_out = Vec::new();
    for (idx, sh_name) in sheet_names.into_iter().enumerate() {
        if let Some(xml) = read_zip_entry_string(&mut archive, &sh_name) {
            let rows = parse_xlsx_sheet(&xml, &shared_strings);
            if !rows.is_empty() {
                sheets_out.push(format!("## Sheet {}\n{}", idx + 1, rows));
            }
        }
    }
    Ok(sheets_out.join("\n\n"))
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut list = Vec::new();
    let mut cur = String::new();
    let mut in_si = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref() == b"si" => {
                in_si = true;
                cur.clear();
            }
            Ok(Event::Text(e)) if in_si => {
                if let Ok(t) = e.unescape() {
                    cur.push_str(&t);
                }
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"si" => {
                in_si = false;
                list.push(cur.trim().to_string());
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    list
}

fn parse_xlsx_sheet(xml: &str, shared: &[String]) -> String {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut lines = Vec::new();
    let mut row_cells: Vec<String> = Vec::new();
    let mut cell_is_shared = false;
    let mut in_val = false;
    let mut cur_val = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"row" => row_cells.clear(),
                b"c" => {
                    cell_is_shared = e
                        .attributes()
                        .flatten()
                        .any(|a| a.key.as_ref() == b"t" && a.value.as_ref() == b"s");
                    cur_val.clear();
                }
                b"v" | b"t" => {
                    in_val = true;
                    cur_val.clear();
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_val => {
                if let Ok(t) = e.unescape() {
                    cur_val.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"v" | b"t" => {
                    in_val = false;
                    let resolved = if cell_is_shared {
                        cur_val
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared.get(i))
                            .cloned()
                            .unwrap_or_else(|| cur_val.clone())
                    } else {
                        cur_val.trim().to_string()
                    };
                    if !resolved.is_empty() {
                        row_cells.push(resolved);
                    }
                }
                b"row" => {
                    if !row_cells.is_empty() {
                        lines.push(row_cells.join(" | "));
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    lines.join("\n")
}

fn extract_html_text(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let mut cleaned = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if lower_bytes[i..].starts_with(b"<script") {
            if let Some(end) = lower[i..].find("</script>") {
                i += end + 9;
                continue;
            }
        }
        if lower_bytes[i..].starts_with(b"<style") {
            if let Some(end) = lower[i..].find("</style>") {
                i += end + 8;
                continue;
            }
        }
        if bytes[i] == b'<' {
            let tag_start = i + 1;
            if let Some(gt) = raw[tag_start..].find('>') {
                let tag = lower[tag_start..tag_start + gt].trim();
                let is_block = tag.starts_with("p")
                    || tag.starts_with("/p")
                    || tag.starts_with("div")
                    || tag.starts_with("/div")
                    || tag.starts_with("br")
                    || tag.starts_with("li")
                    || tag.starts_with("/li")
                    || tag.starts_with("h1")
                    || tag.starts_with("h2")
                    || tag.starts_with("h3")
                    || tag.starts_with("tr");
                if is_block {
                    cleaned.push('\n');
                }
                i = tag_start + gt + 1;
                continue;
            }
        }
        cleaned.push(bytes[i] as char);
        i += 1;
    }
    cleaned
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
}

fn extract_generic_xml_text(xml_str: &str) -> String {
    let mut reader = Reader::from_str(xml_str);
    reader.config_mut().trim_text(true);
    let mut out = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        out.push_str(s);
                        out.push('\n');
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn format_delimited_text(raw: &str, sep: char) -> String {
    let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return String::new();
    };
    let headers: Vec<String> = header_line
        .split(sep)
        .map(|s| s.trim().trim_matches('"').to_string())
        .collect();
    let mut out = vec![format!("Columns: {}", headers.join(" | "))];
    for row in lines.take(2500) {
        let cols: Vec<&str> = row.split(sep).map(|s| s.trim().trim_matches('"')).collect();
        let pairs: Vec<String> = cols
            .iter()
            .enumerate()
            .filter(|(_, v)| !v.is_empty())
            .map(|(i, v)| {
                if let Some(h) = headers.get(i).filter(|s| !s.is_empty()) {
                    format!("{h}: {v}")
                } else {
                    (*v).to_string()
                }
            })
            .collect();
        if !pairs.is_empty() {
            out.push(pairs.join(" | "));
        }
    }
    out.join("\n")
}

fn has_dot_leader(trimmed: &str) -> bool {
    trimmed.contains(".....")
        || trimmed.contains(". . . .")
        || trimmed.contains(".  .  .  .")
        || (trimmed.matches('.').count() >= 8
            && trimmed
                .chars()
                .filter(|c| *c == '.' || *c == ' ' || c.is_ascii_digit())
                .count()
                * 4
                >= trimmed.len() * 3)
}

fn is_page_marker_line(trimmed: &str) -> bool {
    let lower = trimmed.to_lowercase();
    if let Some(rest) = lower.strip_prefix("page ") {
        let rest = rest.trim();
        return !rest.is_empty()
            && rest
                .split_whitespace()
                .all(|w| w == "of" || w.chars().all(|c| c.is_ascii_digit()));
    }
    if trimmed.len() <= 12 && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if let Some((a, b)) = trimmed.split_once('/') {
        let a = a.trim();
        let b = b.trim();
        if !a.is_empty()
            && !b.is_empty()
            && a.len() <= 4
            && b.len() <= 4
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn is_likely_toc_heading_candidate(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.chars().count() <= 110
        && !trimmed.ends_with('.')
        && !trimmed.ends_with('?')
        && !trimmed.ends_with('!')
        && !trimmed.contains('{')
        && !trimmed.contains(';')
}

fn normalize_extracted_text(raw: &str) -> String {
    let normalized_newlines = raw.replace("\r\n", "\n").replace('\r', "\n");
    let raw_lines: Vec<&str> = normalized_newlines.lines().collect();

    // Identify repetitive running page headers/footers across large documents (>= 120 lines)
    let mut repeated_headers: std::collections::HashSet<String> = std::collections::HashSet::new();
    if raw_lines.len() >= 120 {
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for l in &raw_lines {
            let t = l.trim();
            if !t.is_empty()
                && t.chars().count() <= 80
                && !t.starts_with('-')
                && !t.starts_with('*')
                && !t.starts_with('#')
                && !t.contains('{')
                && !t.contains(';')
            {
                *counts.entry(t.to_string()).or_insert(0) += 1;
            }
        }
        for (line, cnt) in counts {
            if cnt >= 6 {
                repeated_headers.insert(line);
            }
        }
    }

    // Pass 1: strip running headers, page markers, dotted TOC leader lines, and paired TOC titles
    let mut kept_lines: Vec<Option<String>> = Vec::with_capacity(raw_lines.len());
    for raw_line in raw_lines {
        let trimmed_end = raw_line.trim_end();
        let trimmed = trimmed_end.trim();
        if trimmed.is_empty() {
            kept_lines.push(Some(String::new()));
            continue;
        }
        if is_page_marker_line(trimmed) || repeated_headers.contains(trimmed) {
            continue;
        }
        if has_dot_leader(trimmed) {
            if let Some(Some(prev)) = kept_lines.last() {
                if is_likely_toc_heading_candidate(prev.trim()) {
                    kept_lines.pop();
                }
            }
            continue;
        }
        let collapsed_spaces: String = trimmed_end
            .split('\t')
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("  ");
        kept_lines.push(Some(collapsed_spaces));
    }

    let mut out = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    for item in kept_lines.into_iter().flatten() {
        if item.trim().is_empty() {
            blank_run += 1;
            if blank_run == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(&item);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn is_numbered_section_heading(t: &str) -> bool {
    let char_count = t.chars().count();
    if !(6..=95).contains(&char_count)
        || t.ends_with('.')
        || t.ends_with(',')
        || t.ends_with(';')
        || t.contains("http")
    {
        return false;
    }
    let Some((num_part, title_part)) = t.split_once(char::is_whitespace) else {
        return false;
    };
    let num_clean = num_part.trim_end_matches('.');
    if !num_clean.contains('.')
        || !num_clean
            .split('.')
            .all(|seg| !seg.is_empty() && seg.len() <= 3 && seg.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    title_part
        .trim_start()
        .chars()
        .next()
        .map(|c| c.is_ascii_uppercase())
        .unwrap_or(false)
}

fn detect_heading_line(line: &str) -> Option<String> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix('#') {
        let clean = rest.trim_start_matches('#').trim();
        if !clean.is_empty() && clean.len() <= 100 {
            return Some(clean.to_string());
        }
    }
    if (t.starts_with("Chapter ") || t.starts_with("CHAPTER ") || t.starts_with("PART "))
        && t.chars().count() <= 100
        && !has_dot_leader(t)
    {
        return Some(t.to_string());
    }
    if is_numbered_section_heading(t) {
        return Some(t.to_string());
    }
    if t.len() >= 4
        && t.len() <= 72
        && t.ends_with(':')
        && !t.contains("http")
        && t.split_whitespace().count() <= 8
    {
        return Some(t.trim_end_matches(':').to_string());
    }
    None
}

pub fn chunk_structured_sections(text: &str) -> Vec<(String, String)> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let (target_chars, overlap_chars) = if text.chars().count() > LARGE_DOC_CHAR_THRESHOLD {
        (LARGE_CHUNK_TARGET_CHARS, LARGE_CHUNK_OVERLAP_CHARS)
    } else {
        (CHUNK_TARGET_CHARS, CHUNK_OVERLAP_CHARS)
    };

    // Split text into logical blocks keyed by nearest active section heading
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut current_heading = "Overview".to_string();
    let mut current_block = String::new();

    for line in text.lines() {
        if let Some(h) = detect_heading_line(line) {
            if !current_block.trim().is_empty() {
                blocks.push((current_heading.clone(), current_block.trim().to_string()));
                current_block.clear();
            }
            current_heading = h;
            current_block.push_str(line.trim());
            current_block.push('\n');
            continue;
        }
        if line.trim().is_empty() {
            if !current_block.trim().is_empty() {
                blocks.push((current_heading.clone(), current_block.trim().to_string()));
                current_block.clear();
            }
        } else {
            if !current_block.is_empty() {
                current_block.push('\n');
            }
            current_block.push_str(line.trim_end());
        }
    }
    if !current_block.trim().is_empty() {
        blocks.push((current_heading, current_block.trim().to_string()));
    }

    // Pack blocks cleanly into adaptive chunk windows with overlap tail continuity
    let mut out: Vec<(String, String)> = Vec::new();
    let mut acc = String::new();
    let mut acc_heading = String::new();

    for (heading, block) in blocks {
        if block.chars().count() > target_chars + 250 {
            if !acc.trim().is_empty() {
                out.push((acc_heading.clone(), acc.trim().to_string()));
                acc.clear();
                if out.len() >= MAX_CHUNKS_PER_DOC {
                    break;
                }
            }
            let b_chars: Vec<char> = block.chars().collect();
            let step = target_chars - overlap_chars;
            let mut i = 0usize;
            while i < b_chars.len() && out.len() < MAX_CHUNKS_PER_DOC {
                let mut end = (i + target_chars).min(b_chars.len());
                // Snap cleanly to whitespace/newline boundary when near end
                if end < b_chars.len() {
                    let look_back = end.saturating_sub(80);
                    if let Some(pos) = (look_back..end).rev().find(|&p| b_chars[p] == '\n' || b_chars[p] == ' ') {
                        if pos > i + 200 {
                            end = pos;
                        }
                    }
                }
                let slice: String = b_chars[i..end].iter().collect();
                if !slice.trim().is_empty() {
                    out.push((heading.clone(), slice.trim().to_string()));
                }
                if end >= b_chars.len() {
                    break;
                }
                i += step.min(end.saturating_sub(i)).max(120);
            }
            continue;
        }

        let projected = acc.chars().count() + block.chars().count() + 2;
        if !acc.is_empty() && projected > target_chars {
            out.push((acc_heading.clone(), acc.trim().to_string()));
            if out.len() >= MAX_CHUNKS_PER_DOC {
                acc.clear();
                break;
            }
            // Carry short sentence/line tail overlap for context continuity
            let tail: String = acc
                .chars()
                .rev()
                .take(overlap_chars)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            acc = if tail.trim().is_empty() {
                String::new()
            } else {
                format!("{}\n", tail.trim())
            };
        }

        if acc.is_empty() {
            acc_heading = heading.clone();
        } else {
            acc_heading = heading.clone();
            acc.push_str("\n\n");
        }
        acc.push_str(&block);
    }

    if !acc.trim().is_empty() && out.len() < MAX_CHUNKS_PER_DOC {
        out.push((acc_heading, acc.trim().to_string()));
    }
    out
}

pub fn build_resume_context(docs: &[ParsedReferenceDoc], query: &str) -> String {
    let active: Vec<&ParsedReferenceDoc> = docs
        .iter()
        .filter(|d| d.summary.enabled && !d.chunks.is_empty())
        .collect();
    let Some(doc) = active.first().copied() else {
        return String::new();
    };
    if active.len() > 1 {
        // Multi-resume mode (up to 5 resumes): preserve an opening core snippet from each enabled resume
        // while RAG vector + FTS5 retrieval pulls deeper matching sections from any of them.
        let per_budget = (RESUME_CONTEXT_MAX_CHARS / active.len()).max(600);
        let mut combined = Vec::new();
        for r in &active {
            let text: String = r.chunks.join("\n\n").chars().take(per_budget).collect();
            combined.push(format!("[RESUME: {}]\n{}", r.summary.name, text));
        }
        return combined
            .join("\n\n")
            .chars()
            .take(RESUME_CONTEXT_MAX_CHARS)
            .collect();
    }

    let total_chars: usize = doc.chunks.iter().map(|c| c.chars().count()).sum();
    if total_chars <= RESUME_CONTEXT_MAX_CHARS && doc.chunks.len() <= 8 {
        return doc
            .chunks
            .join("\n\n")
            .chars()
            .take(RESUME_CONTEXT_MAX_CHARS)
            .collect();
    }

    // Complete Resume Core: ALWAYS preserve candidate summary/skills/headline experience from the opening sections
    let core_raw: String = doc
        .chunks
        .iter()
        .take(2)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    let core_section: String = core_raw.chars().take(RESUME_CORE_BUDGET_CHARS).collect();
    let core_chars = core_section.chars().count();

    let mut sections = vec![format!("[RESUME CORE PROFILE]\n{core_section}")];
    let mut used_chars = core_chars + 24;
    let mut seen_chunks: std::collections::HashSet<usize> = [0usize, 1usize].into_iter().collect();

    if !query.trim().is_empty() {
        let outcome = crate::rag_engine::retrieve_lexical_only(docs, query, &[], 6);
        for hit in outcome.hits {
            if seen_chunks.contains(&hit.chunk_index) {
                continue;
            }
            let addition_len = hit.full_text.chars().count() + 4;
            if used_chars + addition_len > RESUME_CONTEXT_MAX_CHARS {
                let avail = RESUME_CONTEXT_MAX_CHARS.saturating_sub(used_chars + 4);
                if avail >= 180 {
                    let partial: String = hit.full_text.chars().take(avail).collect();
                    sections.push(partial);
                    seen_chunks.insert(hit.chunk_index);
                }
                break;
            }
            used_chars += addition_len;
            sections.push(hit.full_text);
            seen_chunks.insert(hit.chunk_index);
        }
    }

    // Fill any spare budget with subsequent sequential resume experience chunks
    for (idx, chunk) in doc.chunks.iter().enumerate().skip(2) {
        if seen_chunks.contains(&idx) {
            continue;
        }
        let avail = RESUME_CONTEXT_MAX_CHARS.saturating_sub(used_chars + 4);
        if avail < 180 {
            break;
        }
        let slice: String = chunk.chars().take(avail).collect();
        used_chars += slice.chars().count() + 4;
        sections.push(slice);
        seen_chunks.insert(idx);
    }

    sections
        .join("\n\n")
        .chars()
        .take(RESUME_CONTEXT_MAX_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_and_scores_reference_context() {
        let resume_txt = b"Senior Rust Backend Engineer\nBuilt low-latency Tokio WebSocket gateways serving 50k RPS.\nPostgreSQL and Redis caching.";
        let parsed = parse_reference_bytes("resume.txt", resume_txt);
        assert_eq!(parsed.summary.doc_type, "txt");
        assert!(parsed.summary.warning.is_empty());
        assert_eq!(parsed.summary.chunk_count, 1);

        let ctx = build_resume_context(&[parsed.clone()], "How did you build Tokio gateways?");
        assert!(ctx.contains("Tokio WebSocket"));

        let ref_ctx = crate::rag_engine::retrieve_lexical_only(
            &[parsed],
            "PostgreSQL caching",
            &["Rust".to_string()],
            5,
        )
        .context_block;
        assert!(ref_ctx.contains("PostgreSQL"));
    }

    #[test]
    fn decodes_data_uri_base64_payload() {
        let raw = decode_base64_payload("data:text/plain;base64,SGVsbG8=").expect("b64 ok");
        assert_eq!(raw, b"Hello");
    }

    #[test]
    fn strips_toc_leaders_and_headers_and_indexes_huge_books_past_600_chunks() {
        let mut raw = String::new();
        raw.push_str("Salesforce Interview Preparation Guide\nZ.ai · 2026 Edition\nPage 2\nTable of Contents\n");
        for i in 1..=25 {
            raw.push_str(&format!("1.{i} Fundamental Topic {i}\n .  .  .  .  .  .  .  .  .  .  .  .  {i}\n"));
        }
        for ch in 1..=280 {
            raw.push_str(&format!(
                "Salesforce Interview Preparation Guide\nZ.ai · 2026 Edition\nPage {}\nChapter {ch} — Enterprise Pattern {ch}\n{ch}.1 Deep Implementation {ch}\n",
                20 + ch
            ));
            for p in 0..16 {
                raw.push_str(&format!(
                    "Paragraph {p} in chapter {ch}: Use bulkified Queueable Apex, Composite Graph APIs, Change Data Capture, and idempotent External ID upserts to scale cleanly across millions of records.\n\n"
                ));
            }
        }
        raw.push_str("Chapter 281 — Master Batch Troubleshooting\n281.1 Nightly batch job fails\nRoot cause: Mixed DML or non-selective SOQL query without indexed filter.\n");

        let parsed = parse_reference_bytes("salesforce_611p_sim.txt", raw.as_bytes());
        assert!(
            parsed.chunks.len() > 600 && parsed.chunks.len() < MAX_CHUNKS_PER_DOC,
            "Expected > 600 chunks (proving old 600 cap no longer truncates) and < {}, got {}",
            MAX_CHUNKS_PER_DOC,
            parsed.chunks.len()
        );
        let joined = parsed.chunks.join("\n");
        assert!(!joined.contains(".  .  .  ."), "TOC dotted leaders leaked into chunks");
        assert!(!joined.contains("Z.ai · 2026 Edition"), "Repeating footer leaked into chunks");
        assert!(joined.contains("Chapter 281 — Master Batch Troubleshooting"), "Book tail was truncated!");
        assert!(joined.contains("Mixed DML or non-selective SOQL query"));
        assert!(
            parsed.chunk_headings.iter().any(|h| h.contains("281.1 Nightly batch job fails") || h.contains("Chapter 281")),
            "Expected structured chapter/numbered heading detection, got sample: {:?}",
            parsed.chunk_headings.iter().rev().take(3).collect::<Vec<_>>()
        );
    }

    #[test]
    fn complete_resume_core_stays_present_even_on_long_resume_and_unrelated_questions() {
        let mut long_resume = String::from(
            "# Candidate Core Profile\nJane Doe — Principal Salesforce Architect, 10x Salesforce Certified, Acme Cloud Inc.\nCore Stack: Apex, LWC, Flows, MuleSoft, Data Cloud.\n\n",
        );
        for i in 1..=8 {
            long_resume.push_str(&format!(
                "Project {i}: Architected global enterprise CRM billing automation handling 250k daily transactions with zero downtime.\n\n"
            ));
            for _ in 0..8 {
                long_resume.push_str("Delivered strict governor-limit optimization, automated CI/CD DevOps pipelines, and clean test coverage above 94%.\n");
            }
        }
        long_resume.push_str(
            "\n# Recent Integration Project\nBuilt Platform Event Idempotency Gateway processing 120k webhook events per hour using Redis dedup keys.\n",
        );

        let doc = parse_reference_bytes("principal_resume.txt", long_resume.as_bytes());
        assert!(doc.chunks.len() > 4, "Expected > 4 chunks to exercise multi-chunk resume path");

        let targeted = build_resume_context(&[doc.clone()], "How did you build Platform Event idempotency?");
        assert!(targeted.contains("[RESUME CORE PROFILE]"));
        assert!(targeted.contains("Principal Salesforce Architect"));
        assert!(targeted.contains("Platform Event Idempotency Gateway"));

        let general = build_resume_context(&[doc], "Explain OWD versus Sharing Rules");
        assert!(general.contains("[RESUME CORE PROFILE]"));
        assert!(general.contains("Principal Salesforce Architect"));
        assert!(general.contains("10x Salesforce Certified"));
    }
}
