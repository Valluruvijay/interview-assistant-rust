use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::io::{Cursor, Read};
use std::path::Path;
use zip::ZipArchive;

use crate::models::{ParsedReferenceDoc, ReferenceDocSummary};

const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_XML_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHUNKS_PER_DOC: usize = 600;
const CHUNK_TARGET_CHARS: usize = 950;
const CHUNK_OVERLAP_CHARS: usize = 180;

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

fn extract_pdf_text(bytes: &[u8]) -> Result<String, String> {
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

fn normalize_extracted_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    for line in raw.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() {
            blank_run += 1;
            if blank_run == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            let collapsed_spaces: String = trimmed_end
                .split('\t')
                .map(str::trim_end)
                .collect::<Vec<_>>()
                .join("  ");
            out.push_str(&collapsed_spaces);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn detect_heading_line(line: &str) -> Option<String> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix('#') {
        let clean = rest.trim_start_matches('#').trim();
        if !clean.is_empty() && clean.len() <= 100 {
            return Some(clean.to_string());
        }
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

    // Pack blocks cleanly into CHUNK_TARGET_CHARS windows with CHUNK_OVERLAP_CHARS tail continuity
    let mut out: Vec<(String, String)> = Vec::new();
    let mut acc = String::new();
    let mut acc_heading = String::new();

    for (heading, block) in blocks {
        if block.chars().count() > CHUNK_TARGET_CHARS + 250 {
            if !acc.trim().is_empty() {
                out.push((acc_heading.clone(), acc.trim().to_string()));
                acc.clear();
                if out.len() >= MAX_CHUNKS_PER_DOC {
                    break;
                }
            }
            let b_chars: Vec<char> = block.chars().collect();
            let step = CHUNK_TARGET_CHARS - CHUNK_OVERLAP_CHARS;
            let mut i = 0usize;
            while i < b_chars.len() && out.len() < MAX_CHUNKS_PER_DOC {
                let mut end = (i + CHUNK_TARGET_CHARS).min(b_chars.len());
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
        if !acc.is_empty() && projected > CHUNK_TARGET_CHARS {
            out.push((acc_heading.clone(), acc.trim().to_string()));
            if out.len() >= MAX_CHUNKS_PER_DOC {
                acc.clear();
                break;
            }
            // Carry short sentence/line tail overlap for context continuity
            let tail: String = acc
                .chars()
                .rev()
                .take(CHUNK_OVERLAP_CHARS)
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
    let Some(doc) = docs.first() else {
        return String::new();
    };
    if doc.chunks.is_empty() {
        return String::new();
    }
    if doc.summary.preview_text.len() <= 5500 && doc.chunks.len() <= 4 {
        return doc.summary.preview_text.clone();
    }
    let outcome = crate::rag_engine::retrieve_lexical_only(docs, query, &[], 4);
    if !outcome.context_block.is_empty() {
        return outcome.context_block.chars().take(5500).collect();
    }
    doc.chunks
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n")
        .chars()
        .take(5500)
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
}
