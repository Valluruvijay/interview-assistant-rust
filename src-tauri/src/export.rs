use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};

use crate::models::{InterviewSession, SessionQaItem};
use crate::storage::build_session_name;

const MAX_INLINE_IMAGE_BYTES: u64 = 15 * 1024 * 1024;
const MAX_EMBEDDED_IMAGES: usize = 30;

fn esc_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn compute_duration(item: &SessionQaItem, last_ts_ms: Option<i64>) -> (Option<String>, Option<i64>) {
    let explicit = item.duration_sec.map(|d| {
        if (d.fract()).abs() < 0.01 {
            format!("{:.0}", d)
        } else {
            format!("{:.1}", d)
        }
    });
    let item_ts = item
        .time
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|d| d.timestamp_millis());
    let dur = if explicit.is_some() {
        explicit
    } else if let (Some(ts), Some(prev)) = (item_ts, last_ts_ms) {
        let delta = (ts - prev) as f64 / 1000.0;
        if delta > 0.0 && delta < 180.0 {
            Some(format!("{delta:.1}"))
        } else {
            None
        }
    } else {
        None
    };
    (dur, item_ts.or(last_ts_ms))
}

pub fn build_session_export_filename(session: &InterviewSession) -> String {
    let raw = if session.name.trim().is_empty() {
        build_session_name(&session.company, &session.date)
    } else {
        session.name.clone()
    };
    let clean: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    clean.trim_matches('-').to_string()
}

pub fn build_session_report_text(session: &InterviewSession) -> String {
    let title = if session.name.trim().is_empty() {
        build_session_name(&session.company, &session.date)
    } else {
        session.name.clone()
    };
    let dt_label = DateTime::parse_from_rfc3339(&session.date)
        .map(|d| d.with_timezone(&Local).format("%a %d %b %Y, %I:%M %p").to_string())
        .unwrap_or_else(|_| session.date.clone());
    let mut out = format!(
        "Talently AI — {title}\nDate: {dt_label}\nRole: {}\nCompany: {}\n\n{}\n\n",
        if session.role.is_empty() { "General" } else { &session.role },
        if session.company.trim().is_empty() { "N/A" } else { session.company.trim() },
        "=".repeat(60)
    );

    if let Some(rep) = &session.session_report {
        out.push_str(&format!(
            "PERFORMANCE ANALYTICS\nOverall: {}/100 | Answer Quality: {}/100 | Delivery: {}/100 | RAG Grounded: {}%\nWPM: {} | Fillers: {} | Long Pauses: {}\n",
            rep.overall_score, rep.answer_quality_score, rep.speaking_delivery_score, rep.rag_grounding_pct,
            rep.avg_wpm, rep.total_fillers, rep.total_long_pauses
        ));
        if let (Some(eye), Some(pos)) = (rep.eye_contact_pct, rep.posture_stability_pct) {
            out.push_str(&format!("Camera Eye Contact: {eye}% | Posture Stability: {pos}%\n"));
        }
        if !rep.executive_summary.trim().is_empty() {
            out.push_str(&format!("Coach Summary: {}\n", rep.executive_summary.trim()));
        }
        out.push_str(&format!("{}\n\n", "=".repeat(60)));
    }

    let mut last_ts = None;
    let mut q_num = 0usize;
    for (idx, item) in session.qa.iter().enumerate() {
        if item.role.as_deref() == Some("candidate") {
            out.push_str(&format!(
                "Candidate note {}: {}\n\n{}\n\n",
                idx + 1,
                item.text.as_deref().unwrap_or(""),
                "-".repeat(40)
            ));
            continue;
        }
        q_num += 1;
        let (dur, next_ts) = compute_duration(item, last_ts);
        last_ts = next_ts;
        let badge = dur
            .map(|d| format!(" [⏱ {d}s response time]"))
            .unwrap_or_default();
        out.push_str(&format!(
            "Q{q_num}{badge}: {}\n\nA: {}\n",
            item.question.as_deref().unwrap_or(""),
            item.answer.as_deref().unwrap_or(""),
        ));
        if let Some(ca) = item.candidate_answer.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push_str(&format!("\nSpoken Practice Answer: {ca}\n"));
        }
        if let Some(d) = &item.delivery {
            out.push_str(&format!(
                "[Speaking: {} WPM · {} fillers · {} long pauses · Clarity {}%]\n",
                d.wpm, d.filler_count, d.long_pause_count, d.clarity_score
            ));
        }
        if let Some(v) = &item.video {
            if v.enabled {
                out.push_str(&format!(
                    "[Body Language: Eye Contact {}% · Posture {}% · Face Visible {}%]\n",
                    v.eye_contact_pct, v.posture_stability_pct, v.face_visibility_pct
                ));
            }
        }
        if let Some(docs) = &item.rag_matched_docs {
            if !docs.is_empty() {
                out.push_str(&format!("[RAG Grounding Docs: {}]\n", docs.join(", ")));
            }
        }
        out.push_str(&format!("\n{}\n\n", "-".repeat(40)));
    }
    out
}

fn load_shot_data_uri(path_str: &str) -> Option<String> {
    let p = Path::new(path_str.trim());
    let ext = p.extension()?.to_str()?.to_lowercase();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => return None,
    };
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() > MAX_INLINE_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    Some(format!("data:{mime};base64,{}", B64.encode(bytes)))
}

pub fn build_session_report_html(session: &InterviewSession) -> String {
    let title = if session.name.trim().is_empty() {
        build_session_name(&session.company, &session.date)
    } else {
        session.name.clone()
    };
    let mut last_ts = None;
    let mut q_num = 0usize;
    let mut embedded_count = 0usize;
    let mut cards = String::new();

    for (idx, item) in session.qa.iter().enumerate() {
        if item.role.as_deref() == Some("candidate") {
            cards.push_str(&format!(
                r#"<div class="card candidate"><div class="label">👤 Candidate Note {}</div><div class="q-text">{}</div></div>"#,
                idx + 1,
                esc_html(item.text.as_deref().unwrap_or(""))
            ));
            continue;
        }
        q_num += 1;
        let (dur, next_ts) = compute_duration(item, last_ts);
        last_ts = next_ts;
        let dur_badge = dur
            .map(|d| format!(r#"<span class="badge">⏱ {d}s</span>"#))
            .unwrap_or_default();

        let mut shots_html = String::new();
        if let Some(shot_str) = item.screenshot.as_deref() {
            let paths: Vec<&str> = shot_str.split(';').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            if !paths.is_empty() {
                shots_html.push_str(r#"<div class="shot-gallery">"#);
                for (s_idx, sp) in paths.iter().enumerate() {
                    if embedded_count < MAX_EMBEDDED_IMAGES {
                        if let Some(uri) = load_shot_data_uri(sp) {
                            embedded_count += 1;
                            shots_html.push_str(&format!(
                                r#"<div class="shot-card"><div class="shot-caption">📸 Screenshot · Part {}</div><img class="shot-img" src="{uri}" /></div>"#,
                                s_idx + 1
                            ));
                            continue;
                        }
                    }
                    let name = Path::new(sp).file_name().and_then(|n| n.to_str()).unwrap_or(sp);
                    shots_html.push_str(&format!(
                        r#"<div class="shot-meta">📸 Screenshot Part {} ({})</div>"#,
                        s_idx + 1,
                        esc_html(name)
                    ));
                }
                shots_html.push_str("</div>");
            }
        }

        let mut extras_html = String::new();
        if let Some(ca) = item.candidate_answer.as_deref().filter(|s| !s.trim().is_empty()) {
            extras_html.push_str(&format!(
                r#"<div class="meta-line"><b>🗣 Spoken Answer:</b> {}</div>"#,
                esc_html(ca)
            ));
        }
        if let Some(d) = &item.delivery {
            extras_html.push_str(&format!(
                r#"<div class="meta-line"><b>🎙 Delivery:</b> {} WPM · {} fillers · {} long pauses · Clarity {}%</div>"#,
                d.wpm, d.filler_count, d.long_pause_count, d.clarity_score
            ));
        }
        if let Some(v) = &item.video {
            if v.enabled {
                extras_html.push_str(&format!(
                    r#"<div class="meta-line"><b>📷 Camera:</b> Eye Contact {}% · Posture {}% · Face Visible {}%</div>"#,
                    v.eye_contact_pct, v.posture_stability_pct, v.face_visibility_pct
                ));
            }
        }
        if let Some(docs) = &item.rag_matched_docs {
            if !docs.is_empty() {
                extras_html.push_str(&format!(
                    r#"<div class="meta-line"><b>📚 RAG Docs:</b> {}</div>"#,
                    esc_html(&docs.join(", "))
                ));
            }
        }

        cards.push_str(&format!(
            r#"<div class="card"><div class="q-box"><div class="q-head"><span class="label">🎤 Question {q_num}</span>{dur_badge}</div><div class="q-text">{}</div>{shots_html}</div><div class="a-box"><div class="a-label">🤖 AI Answer / Reference</div><div class="a-text">{}</div>{extras_html}</div></div>"#,
            esc_html(item.question.as_deref().unwrap_or("")),
            esc_html(item.answer.as_deref().unwrap_or("")),
        ));
    }

    format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>{}</title><style>
        body{{font-family:'Segoe UI',sans-serif;color:#0f172a;margin:28px;line-height:1.55;font-size:12.5px;}}
        .header{{border-bottom:2px solid #059669;padding-bottom:10px;margin-bottom:18px;}}
        .header h1{{margin:0 0 6px;font-size:19px;}}
        .meta{{font-size:11px;color:#475569;display:flex;gap:14px;flex-wrap:wrap;}}
        .card{{border:1px solid #cbd5e1;border-radius:8px;margin-bottom:14px;overflow:visible;}}
        .q-head,.a-label,.shot-card{{break-inside:avoid;page-break-inside:avoid;}}
        .card.candidate{{padding:10px 12px;background:#f0fdf4;border-left:4px solid #10b981;}}
        .q-box{{background:#fffbeb;border-bottom:1px solid #fde68a;border-left:4px solid #f59e0b;padding:9px 12px;}}
        .q-head{{display:flex;justify-content:space-between;align-items:center;margin-bottom:4px;}}
        .label{{font-weight:700;font-size:11px;color:#b45309;}}
        .badge{{font-size:10px;font-weight:700;color:#0284c7;background:#e0f2fe;padding:1px 6px;border-radius:4px;}}
        .a-box{{padding:10px 12px;background:#fff;}}
        .a-label{{font-weight:700;font-size:11px;color:#059669;margin-bottom:4px;}}
        .q-text,.a-text{{white-space:pre-wrap;word-break:break-word;}}
        .shot-img{{max-width:100%;max-height:320px;border-radius:6px;margin-top:6px;border:1px solid #cbd5e1;}}
        .shot-meta{{font-size:10.5px;color:#64748b;margin-top:4px;}}
        .meta-line{{font-size:11px;color:#334155;margin-top:6px;padding-top:5px;border-top:1px dashed #e2e8f0;}}
        .analytics-banner{{border:1px solid #99f6e4;background:#f0fdfa;border-radius:8px;padding:10px 12px;margin-bottom:14px;font-size:11.5px;}}
        </style></head><body>
        <div class="header"><h1>{}</h1><div class="meta"><span>Role: {}</span><span>Company: {}</span><span>Interactions: {}</span></div></div>
        {}
        {cards}
        </body></html>"#,
        esc_html(&title),
        esc_html(&title),
        esc_html(if session.role.is_empty() { "General" } else { &session.role }),
        esc_html(if session.company.trim().is_empty() { "N/A" } else { session.company.trim() }),
        session.qa.len(),
        session.session_report.as_ref().map(|r| format!(
            r#"<div class="analytics-banner"><b>📊 Performance Analytics:</b> Overall <b>{}/100</b> · Quality <b>{}/100</b> · Delivery <b>{}/100</b> ({} WPM, {} fillers) · RAG Grounding <b>{}%</b>{}</div>"#,
            r.overall_score,
            r.answer_quality_score,
            r.speaking_delivery_score,
            r.avg_wpm,
            r.total_fillers,
            r.rag_grounding_pct,
            r.eye_contact_pct.map(|e| format!(" · Eye Contact <b>{e}%</b>")).unwrap_or_default(),
        )).unwrap_or_default(),
    )
}

fn find_headless_pdf_browser() -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates: &[&str] = &[
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    #[cfg(target_os = "macos")]
    let candidates: &[&str] = &[
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let candidates: &[&str] = &[
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.exists())
}

pub async fn export_session_to_path(session: InterviewSession, dest_path: &Path) -> Result<String, String> {
    let ext = dest_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if ext == "txt" {
        let txt = build_session_report_text(&session);
        tokio::fs::write(dest_path, txt.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        open_file_in_os(dest_path);
        return Ok("txt".to_string());
    }

    let html = build_session_report_html(&session);
    if ext == "html" {
        tokio::fs::write(dest_path, html.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        open_file_in_os(dest_path);
        return Ok("html".to_string());
    }

    // PDF via headless Edge/Chrome (Windows 7-11 & macOS when Chrome/Edge is installed)
    if let Some(browser) = find_headless_pdf_browser() {
        let tmp_html = std::env::temp_dir().join(format!(
            "interview_export_{}_{}.html",
            std::process::id(),
            chrono::Utc::now().timestamp_millis()
        ));
        tokio::fs::write(&tmp_html, html.as_bytes())
            .await
            .map_err(|e| e.to_string())?;

        let html_url = format!("file:///{}", tmp_html.to_string_lossy().trim_start_matches('/').replace('\\', "/"));
        let out_arg = format!("--print-to-pdf={}", dest_path.to_string_lossy());
        let mut cmd = tokio::process::Command::new(browser);
        cmd.args([
            "--headless=new",
            "--disable-gpu",
            "--no-pdf-header-footer",
            &out_arg,
            &html_url,
        ]);
        #[cfg(windows)]
        {
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let status = tokio::time::timeout(std::time::Duration::from_secs(20), cmd.status())
            .await
            .map_err(|_| "PDF generation timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let _ = tokio::fs::remove_file(&tmp_html).await;
        if status.success() && dest_path.exists() {
            open_file_in_os(dest_path);
            return Ok("pdf".to_string());
        }
    }

    // Graceful fallback: save clean HTML alongside if headless PDF binary unavailable
    let html_fallback = dest_path.with_extension("html");
    tokio::fs::write(&html_fallback, html.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    open_file_in_os(&html_fallback);
    Ok("html".to_string())
}

pub fn open_file_in_os(path: &Path) {
    #[cfg(test)]
    {
        let _ = path;
        return;
    }
    #[cfg(not(test))]
    {
        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("cmd");
            cmd.args(["/C", "start", "", &path.to_string_lossy()]);
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
            let _ = cmd.spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(path).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(path).spawn();
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exports_txt_and_html_cleanly() {
        let sess = InterviewSession {
            id: 77,
            name: "Stripe — Sat 12 Dec".into(),
            date: "2026-12-12T10:00:00Z".into(),
            role: "Backend Engineer".into(),
            company: "Stripe".into(),
            qa: vec![SessionQaItem {
                role: Some("interviewer".into()),
                text: None,
                question: Some("Explain <idempotency> & retries?".into()),
                answer: Some("Use idempotency keys & exponential backoff.".into()),
                time: Some("2026-12-12T10:00:05Z".into()),
                duration_sec: Some(1.4),
                screenshot: None,
                ..Default::default()
            }],
            ..Default::default()
        };

        assert_eq!(build_session_export_filename(&sess), "Stripe---Sat-12-Dec");
        let txt = build_session_report_text(&sess);
        assert!(txt.contains("Q1 [⏱ 1.4s response time]"));
        let html = build_session_report_html(&sess);
        assert!(html.contains("&lt;idempotency&gt; &amp; retries?"));

        let tmp = std::env::temp_dir().join(format!("ia_export_test_{}.txt", std::process::id()));
        let fmt = export_session_to_path(sess, &tmp)
            .await
            .expect("txt export failed");
        assert_eq!(fmt, "txt");
        let written = std::fs::read_to_string(&tmp).expect("read back");
        assert!(written.contains("Stripe"));
        let _ = std::fs::remove_file(&tmp);
    }
}
