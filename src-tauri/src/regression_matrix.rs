use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message as WsMsg;

use crate::ai_stream::{
    build_request_spec, build_system_prompt, build_system_prompt_with_intent, classify_intent,
    default_model_for, resolve_provider_key, strip_unsupported_param,
    supports_openai_temperature,
};
use crate::{compute_next_session_id, compute_webcam_snap_bounds};
use crate::audio_stt::{
    build_gemini_live_setup_payload, build_gemini_live_setup_payload_ext, clean_question_for_ai,
    deepgram_ws_url, ensure_tls_crypto_provider, extract_gemini_transcript_events,
    gemini_live_model_candidates, is_valid_question, list_audio_devices, merge_overlapping_phrases,
    resolve_stt_api_key, select_capture_channels, AudioSttEngine,
};
use crate::docs_parser::{build_resume_context, parse_reference_bytes};
use crate::export::{build_session_export_filename, export_session_to_path};
use crate::mobile_mirror::{
    constant_time_eq, parse_mobile_action, render_qr_svg_data_uri, MobileAction, MobileMirror,
};
use crate::models::{AppSettings, InterviewSession, SessionQaItem, StagedScreenshot};
use crate::rag_engine::{
    retrieve_lexical_only, retrieve_with_optional_query_vector, tokenize_tech,
};
use crate::storage::{build_session_name, merge_keys_from_electron, StorageManager};
use crate::win32_stealth::prune_old_screenshots;

fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("src-tauri parent is repo root")
        .to_path_buf()
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("interview_assistant_verify_{tag}_{ts}"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn to_camel_case(snake: &str) -> String {
    let mut out = String::new();
    let mut upper_next = false;
    for ch in snake.chars() {
        if ch == '_' {
            upper_next = true;
        } else if upper_next {
            out.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn extract_generate_handler_commands(lib_rs: &str) -> HashSet<String> {
    let marker = "tauri::generate_handler![";
    let start = lib_rs
        .find(marker)
        .expect("tauri::generate_handler![] missing from lib.rs")
        + marker.len();
    let rest = &lib_rs[start..];
    let end = rest.find(']').expect("unclosed tauri::generate_handler![]");
    rest[..end]
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("//"))
        .map(str::to_string)
        .collect()
}

fn extract_command_signatures(lib_rs: &str) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    let mut search_from = 0usize;
    while let Some(rel) = lib_rs[search_from..].find("#[tauri::command]") {
        let attr_idx = search_from + rel;
        let after_attr = &lib_rs[attr_idx + "#[tauri::command]".len()..];
        let Some(fn_rel) = after_attr.find("fn ") else {
            break;
        };
        let fn_start = attr_idx + "#[tauri::command]".len() + fn_rel + 3;
        let Some(paren_rel) = lib_rs[fn_start..].find('(') else {
            break;
        };
        let fn_name = lib_rs[fn_start..fn_start + paren_rel].trim().to_string();
        let params_start = fn_start + paren_rel + 1;
        let bytes = lib_rs.as_bytes();
        let mut depth = 1i32;
        let mut idx = params_start;
        while idx < bytes.len() && depth > 0 {
            if bytes[idx] == b'(' {
                depth += 1;
            } else if bytes[idx] == b')' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            idx += 1;
        }
        let params_raw = &lib_rs[params_start..idx];
        let mut js_params = Vec::new();
        for param in split_top_level_commas(params_raw) {
            let trimmed = param.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((raw_ident, raw_ty)) = trimmed.split_once(':') else {
                continue;
            };
            let ident = raw_ident.trim().trim_start_matches("mut ").trim();
            let ty = raw_ty.trim();
            if ty.contains("AppHandle") || ty.contains("WebviewWindow") || ty.starts_with("State<") {
                continue;
            }
            js_params.push(to_camel_case(ident));
        }
        map.insert(fn_name, js_params);
        search_from = idx + 1;
    }
    map
}

fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut angle = 0i32;
    let mut paren = 0i32;
    for ch in s.chars() {
        match ch {
            '<' => {
                angle += 1;
                cur.push(ch);
            }
            '>' => {
                angle = (angle - 1).max(0);
                cur.push(ch);
            }
            '(' => {
                paren += 1;
                cur.push(ch);
            }
            ')' => {
                paren = (paren - 1).max(0);
                cur.push(ch);
            }
            ',' if angle == 0 && paren == 0 => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Debug)]
struct UiInvokeCall {
    file: String,
    cmd: String,
    keys: Vec<String>,
}

fn extract_js_string_literal(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let quote = *bytes.get(start)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if b == quote {
            return Some((out, i + 1));
        }
        out.push(b as char);
        i += 1;
    }
    None
}

fn extract_top_level_object_keys(src: &str, open_brace: usize) -> Vec<String> {
    let bytes = src.as_bytes();
    if bytes.get(open_brace) != Some(&b'{') {
        return Vec::new();
    }
    let mut keys = Vec::new();
    let mut i = open_brace + 1;
    let mut depth = 1i32;
    let mut expecting_key = true;
    while i < bytes.len() && depth > 0 {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'{' {
            depth += 1;
            expecting_key = false;
            i += 1;
            continue;
        }
        if b == b'}' {
            depth -= 1;
            if depth == 0 {
                break;
            }
            i += 1;
            continue;
        }
        if depth == 1 {
            if b == b',' {
                expecting_key = true;
                i += 1;
                continue;
            }
            if expecting_key && (b.is_ascii_alphabetic() || b == b'_' || b == b'$') {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
                {
                    i += 1;
                }
                let ident = src[start..i].to_string();
                let mut k = i;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && (bytes[k] == b':' || bytes[k] == b',' || bytes[k] == b'}') {
                    keys.push(ident);
                }
                expecting_key = false;
                continue;
            }
        }
        i += 1;
    }
    keys
}

fn scan_ui_invokes(file_label: &str, html: &str) -> Vec<UiInvokeCall> {
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let mut idx = 0usize;
    while let Some(rel) = html[idx..].find("invoke(") {
        let call_pos = idx + rel;
        // Skip definition `function invoke(` or `.invoke(` when preceded by ident except `core.invoke` / whitespace
        if call_pos > 0 {
            let prev = bytes[call_pos - 1] as char;
            if prev.is_ascii_alphanumeric() || prev == '_' {
                idx = call_pos + 7;
                continue;
            }
        }
        let mut p = call_pos + "invoke(".len();
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if let Some((cmd, after_cmd)) = extract_js_string_literal(bytes, p) {
            let mut arg_p = after_cmd;
            while arg_p < bytes.len() && bytes[arg_p].is_ascii_whitespace() {
                arg_p += 1;
            }
            let mut keys = Vec::new();
            if bytes.get(arg_p) == Some(&b',') {
                arg_p += 1;
                while arg_p < bytes.len() && bytes[arg_p].is_ascii_whitespace() {
                    arg_p += 1;
                }
                if bytes.get(arg_p) == Some(&b'{') {
                    keys = extract_top_level_object_keys(html, arg_p);
                }
            }
            out.push(UiInvokeCall {
                file: file_label.to_string(),
                cmd,
                keys,
            });
        }
        idx = call_pos + 7;
    }
    out
}

fn scan_ui_listeners(html: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes = html.as_bytes();
    let mut idx = 0usize;
    while let Some(rel) = html[idx..].find("listen(") {
        let pos = idx + rel;
        let mut p = pos + "listen(".len();
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if let Some((evt, _)) = extract_js_string_literal(bytes, p) {
            out.insert(evt);
        }
        idx = pos + 7;
    }
    out
}

fn collect_rust_emitted_events(src_dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(src_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        for needle in [".emit(", ".emit_to("] {
            let mut idx = 0usize;
            while let Some(rel) = content[idx..].find(needle) {
                let pos = idx + rel + needle.len();
                let mut slice = &content[pos..];
                if needle == ".emit_to(" {
                    if let Some(comma) = slice.find(',') {
                        slice = &slice[comma + 1..];
                    }
                }
                let trimmed = slice.trim_start();
                if let Some(rest) = trimmed.strip_prefix('"') {
                    if let Some(end_q) = rest.find('"') {
                        out.insert(rest[..end_q].to_string());
                    }
                }
                idx = pos;
            }
        }
    }
    out
}

#[test]
fn contract_ui_commands_args_events_and_mobile_actions_match_rust() {
    let root = project_root();
    let src_dir = root.join("src-tauri").join("src");
    let lib_rs = std::fs::read_to_string(src_dir.join("lib.rs")).expect("read lib.rs");
    let control_html =
        std::fs::read_to_string(root.join("ui").join("control.html")).expect("read control.html");
    let overlay_html =
        std::fs::read_to_string(root.join("ui").join("overlay.html")).expect("read overlay.html");
    let mobile_html =
        std::fs::read_to_string(root.join("ui").join("mobile.html")).expect("read mobile.html");
    let md_js = std::fs::read_to_string(root.join("ui").join("markdownRenderer.js"))
        .expect("read markdownRenderer.js");

    let registered = extract_generate_handler_commands(&lib_rs);
    let mut signatures = extract_command_signatures(&lib_rs);
    if let Ok(model_cat_rs) = std::fs::read_to_string(src_dir.join("model_catalog.rs")) {
        signatures.extend(extract_command_signatures(&model_cat_rs));
    }
    if let Ok(cloud_vault_rs) = std::fs::read_to_string(src_dir.join("cloud_vault.rs")) {
        signatures.extend(extract_command_signatures(&cloud_vault_rs));
    }
    assert!(
        registered.len() >= 40,
        "Expected >=40 registered Tauri commands, found {}",
        registered.len()
    );
    for cmd in &registered {
        assert!(
            signatures.contains_key(cmd),
            "Registered command `{cmd}` has no parsed #[tauri::command] fn signature in lib.rs"
        );
    }

    // Check every UI invoke() call matches a registered command and valid Rust camelCase params
    let mut invokes = Vec::new();
    invokes.extend(scan_ui_invokes("control.html", &control_html));
    invokes.extend(scan_ui_invokes("overlay.html", &overlay_html));
    assert!(invokes.len() >= 35, "Expected >=35 UI invoke calls");

    let mut invoked_cmds = HashSet::new();
    for call in &invokes {
        invoked_cmds.insert(call.cmd.clone());
        assert!(
            registered.contains(&call.cmd),
            "UI `{}` invokes unregistered Tauri command `{}`",
            call.file,
            call.cmd
        );
        let expected_params = signatures.get(&call.cmd).expect("signature checked above");
        for key in &call.keys {
            assert!(
                expected_params.contains(key),
                "UI `{}` passes unknown key `{}` to command `{}` (expected {:?})",
                call.file,
                key,
                call.cmd,
                expected_params
            );
        }
    }

    // Check every UI listen('event') has a matching .emit("event") in Rust
    let emitted = collect_rust_emitted_events(&src_dir);
    let mut listened = scan_ui_listeners(&control_html);
    listened.extend(scan_ui_listeners(&overlay_html));
    assert!(!listened.is_empty(), "No UI listen() calls discovered");
    for evt in &listened {
        assert!(
            emitted.contains(evt),
            "UI listens for `{evt}` but no Rust `.emit(\"{evt}\", ...)` exists in src-tauri/src/"
        );
    }

    // Check every mobile.html sendAction('...') maps to parse_mobile_action
    let mut mobile_actions = BTreeSet::new();
    let mut idx = 0usize;
    let m_bytes = mobile_html.as_bytes();
    while let Some(rel) = mobile_html[idx..].find("sendAction(") {
        let pos = idx + rel;
        let p = pos + "sendAction(".len();
        if let Some((act, _)) = extract_js_string_literal(m_bytes, p) {
            mobile_actions.insert(act);
        }
        idx = pos + 11;
    }
    assert!(mobile_actions.len() >= 8);
    for act in &mobile_actions {
        let probe = match act.as_str() {
            "ask" => json!({ "action": act, "question": "Test question?" }),
            "ask-staged" => json!({ "action": act, "question": "Solve screen", "includeSpeech": true }),
            "scroll" => json!({ "action": act, "ratio": 0.5, "pairIndex": 0, "pairRatio": 0.5 }),
            _ => json!({ "action": act }),
        };
        assert!(
            parse_mobile_action(&probe).is_some(),
            "mobile.html sendAction('{act}') is NOT handled by parse_mobile_action in mobile_mirror.rs"
        );
    }

    // Check UI hygiene: balanced script tags & zero leftover Electron shims
    for (name, body) in [
        ("control.html", &control_html),
        ("overlay.html", &overlay_html),
        ("mobile.html", &mobile_html),
    ] {
        let opens = body.matches("<script").count();
        let closes = body.matches("</script>").count() + body.matches(r"<\/script>").count();
        assert_eq!(
            opens, closes,
            "Unbalanced <script> tags in {name} (opens={opens}, closes={closes})"
        );
        for forbidden in ["require('electron')", "require(\"electron\")", "ipcRenderer", "window.electronAPI"] {
            assert!(
                !body.contains(forbidden),
                "Found leftover Electron reference `{forbidden}` in {name}"
            );
        }
    }
    assert!(md_js.contains("function renderMarkdown(") && md_js.contains("function escapeHtml("));

    // Keep overlay header minimal: no settings gear / control-panel opener button in overlay panel
    assert!(
        !overlay_html.contains("openControlPanel") && !overlay_html.contains("⚙"),
        "overlay.html must not contain settings gear or openControlPanel control"
    );
    // Top-start answer reading & click-to-jump behavior (never auto-scrolls to bottom on stream)
    assert!(overlay_html.contains("function scrollPairToTop("));
    assert!(overlay_html.contains("userScrolledActive"));
    assert!(
        !overlay_html.contains("cc.scrollHeight - cc.scrollTop - cc.clientHeight < 140"),
        "overlay.html must not force-scroll streaming answers to the bottom"
    );

    // Auto 1-card framing without restricting history scrolling, no overlay Webcam/Follow-up/1-Card clutter, 1-Tap Answer Depth & Key Scrolling
    for removed_overlay in [
        "snapWebcamStrip",
        "Webcam",
        "singleCardBtn",
        "overlayFollowUpBtn",
        "followUpInput",
        "followup-bar",
        "body.single-card .qa-pair",
    ] {
        assert!(
            !overlay_html.contains(removed_overlay),
            "overlay.html must not contain removed clutter or scroll restriction `{removed_overlay}`"
        );
    }
    assert!(overlay_html.contains("syncActiveCardHeight"));
    assert!(overlay_html.contains("syncFocusedFromScroll"));
    assert!(overlay_html.contains("depthGroup"));
    assert!(overlay_html.contains("cardPager"));
    assert!(overlay_html.contains("overlay-scroll"));
    assert!(overlay_html.contains("overlay-switch-card"));
    assert!(
        !control_html.contains("singleCardToggleApp") && !control_html.contains("Webcam Snap"),
        "control.html must not keep removed singleCardToggleApp or confusing Webcam label"
    );
    for removed_look_ctrl in [
        "shieldToggleApp",
        "clickThroughToggleApp",
        "hideTaskbarToggleApp",
        "launchToLogoToggleApp",
        "displaySelect",
        "snapWebcamPreset",
        "toggleWebcamDotMode",
        "Alt+T",
        "Screen Monitor",
    ] {
        assert!(
            !control_html.contains(removed_look_ctrl),
            "control.html must not expose fixed/removed stealth or monitor control `{removed_look_ctrl}`"
        );
    }
    assert!(!overlay_html.contains("shieldToggleBtn"));
    assert!(!overlay_html.contains("click-through-changed"));

    // Clicking Finish or End Interview must rotate session_id, clear live buffers, and notify Control Console
    assert!(lib_rs.contains("fn finish_interview_session("));
    assert!(lib_rs.contains("state.rotate_session("));
    assert!(lib_rs.contains("\"session-ended\""));
    assert!(control_html.contains("listen('session-ended'"));

    let (nx, ny, w, h) = compute_webcam_snap_bounds(0, 0, 1920, 1080, 1.0);
    assert!(nx > 0 && ny >= 0 && ny <= 24, "unexpected webcam snap pos ({nx}, {ny})");
    assert!(w >= 800 && w <= 1200, "unexpected webcam snap width {w}");
    assert!(h >= 220 && h <= 360, "unexpected webcam snap height {h}");
    assert!(
        ((nx + (w as i32) / 2) - 960).abs() <= 2,
        "webcam snap not horizontally centered: nx={nx} w={w}"
    );

    // Keep Interview tab focused: never regress removed clutter buttons/drawers back into control.html
    for unwanted in [
        "pauseBtn",
        "captureScreen",
        "captureAndSolve",
        "transcriptBox",
        "manualQInput",
        "testModeBtn",
        "longQToggle",
        "manualFollowUpChk",
        "Extra Live",
        "Live Captions",
        "roleSelect",
        "customRoleInput",
        "activeAudioSourceLbl",
        "activeAudioLevelLbl",
        "activeAudioVuFill",
    ] {
        assert!(
            !control_html.contains(unwanted),
            "control.html must not contain removed UI clutter `{unwanted}`"
        );
    }

    // Start & Practice places Company Name, free-text Target Job Role, and Job Description before Resume/Study files
    assert!(control_html.contains("id=\"roleInput\""));
    let company_pos = control_html.find("id=\"companyInput\"").expect("companyInput");
    let role_pos = control_html.find("id=\"roleInput\"").expect("roleInput");
    let jd_pos = control_html.find("id=\"jdInput\"").expect("jdInput");
    let files_pos = control_html.find("id=\"resumeDropZone\"").expect("resumeDropZone");
    assert!(
        company_pos < files_pos && role_pos < files_pos && jd_pos < files_pos,
        "Company, Target Job Role, and Job Description must sit in Start & Practice above Resume & Study Files"
    );

    // Ensure DeepSeek provider labels V4.1 Flash 1214 and routes via official `deepseek-flash` API model ID
    assert!(control_html.contains("{ id: 'deepseek-flash', label: 'DeepSeek V4.1 Flash 1214' }"));
    assert!(overlay_html.contains("{ value: 'deepseek:deepseek-flash', label: '🔷 DeepSeek V4.1 Flash 1214' }"));
    for old_ds in ["id: 'deepseek-chat'", "id: 'deepseek-v4.1-flash-1017'", "id: 'deepseek-v4.1-flash-1214'"] {
        assert!(!control_html.contains(old_ds), "Invalid/legacy DeepSeek model `{old_ds}` still in control.html");
    }
    assert!(!overlay_html.contains("deepseek:deepseek-v4.1-flash-1214"));
}

#[test]
fn feature_audio_devices_and_resampler_contract() {
    let list = list_audio_devices();
    // On CI or dev machines with no mic, list_audio_devices still succeeds cleanly without panicking;
    // when devices exist, IDs and labels must be non-empty.
    for d in list.mics.iter().chain(list.outputs.iter()) {
        assert!(!d.id.trim().is_empty());
        assert!(!d.label.trim().is_empty());
    }

    assert_eq!(clean_question_for_ai("um what is is uh Tokio work stealing?"), "what is Tokio work stealing?");
    assert!(!is_valid_question(&clean_question_for_ai("um okay thanks")));
    assert!(!is_valid_question("thank you"));
    assert!(is_valid_question("Can you explain eventual consistency in DynamoDB?"));
    assert_eq!(
        merge_overlapping_phrases("How does Raft elect", "Raft elect a new leader"),
        "How does Raft elect a new leader"
    );
    // Strict mode-based audio routing:
    // Real Interview (false) -> System Loopback ONLY (headset/speaker); Practice Mode (true) -> Mic ONLY
    assert_eq!(select_capture_channels(false), (false, true));
    assert_eq!(select_capture_channels(true), (true, false));
}

#[test]
fn feature_stt_instant_dispatch_no_lag_and_clean_header() {
    let engine = AudioSttEngine::new();
    let mut settings = AppSettings::default();
    settings.auto_send = false;

    // 1. Auto: OFF -> instant 0ms pending question streaming alongside header strip
    let res1 = engine
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "Tell me about", false, 1000)
        .expect("chunk 1");
    assert_eq!(res1.2, "Tell me about");
    assert_eq!(res1.3, "Tell me about");
    assert_eq!(res1.4.as_deref(), Some("Tell me about"));
    assert!(res1.5.is_none());

    let res2 = engine
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "Tell me about yourself.", true, 1200)
        .expect("chunk 2");
    assert_eq!(res2.4.as_deref(), Some("Tell me about yourself."));
    assert!(res2.5.is_none());

    // 2. Auto: ON -> interim keeps streaming under header, final utterance dispatches at 0ms and clears header turn
    let engine_auto = AudioSttEngine::new();
    settings.auto_send = true;
    let interim = engine_auto
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "How do you", false, 2000)
        .expect("interim");
    assert_eq!(interim.3, "How do you");
    assert!(interim.5.is_none());

    let finalized = engine_auto
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "How do you prevent race conditions in Rust?", true, 2100)
        .expect("finalized");
    assert_eq!(
        finalized.5.as_deref(),
        Some("How do you prevent race conditions in Rust?")
    );
    // Display turn clears cleanly once auto-dispatched so old question does not linger in header!
    assert_eq!(finalized.3, "");

    // Same question repeated within 5s window is deduplicated
    let dup = engine_auto
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "How do you prevent race conditions in Rust?", true, 3000)
        .expect("dup");
    assert!(dup.5.is_none());

    // After 5s window it can fire again
    let repeat_ok = engine_auto
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "How do you prevent race conditions in Rust?", true, 8000)
        .expect("repeat");
    assert!(repeat_ok.5.is_some());

    // 3. Staged screenshot holds question in pending instead of auto-sending prematurely
    let engine_staged = AudioSttEngine::new();
    let held = engine_staged
        .apply_transcript_chunk_pure(&settings, 1, "interviewer", "Solve this tree problem", true, 9000)
        .expect("held");
    assert!(held.5.is_none());
    assert_eq!(held.4.as_deref(), Some("Solve this tree problem"));

    // 4. Long Question Mode holds utterance without auto-dispatch
    let engine_long = AudioSttEngine::new();
    engine_long.set_long_q_mode(true);
    let long_turn = engine_long
        .apply_transcript_chunk_pure(&settings, 0, "interviewer", "First part of a long multi-part question.", true, 10000)
        .expect("long");
    assert!(long_turn.5.is_none());
    assert_eq!(engine_long.get_current_turn_question(), "First part of a long multi-part question.");

    // 5. Candidate speech never triggers interviewer auto-dispatch
    let cand = engine_auto
        .apply_transcript_chunk_pure(&settings, 0, "candidate", "I use Mutex and Arc.", true, 11000)
        .expect("candidate");
    assert!(cand.5.is_none());
}

#[test]
fn feature_stt_english_lock_and_fast_vad_configs() {
    let dg = deepgram_ws_url();
    for needle in [
        "language=en",
        "endpointing=250",
        "utterance_end_ms=1000",
        "interim_results=true",
        "encoding=linear16",
        "sample_rate=16000",
    ] {
        assert!(dg.contains(needle), "Deepgram URL missing {needle}");
    }

    // Resolving STT key falls back to gemini2 key as well as gemini / geminiSttApiKey
    let mut s = AppSettings::default();
    s.api_keys.insert("gemini2".into(), "AIzaGemini2OnlyKey".into());
    assert_eq!(resolve_stt_api_key(&s, true), "AIzaGemini2OnlyKey");

    let cands = gemini_live_model_candidates("gemini-transcribe-live-1");
    assert_eq!(cands[0], "models/gemini-transcribe-live-1");

    let setup = build_gemini_live_setup_payload("models/gemini-transcribe-live-1");
    assert_eq!(
        setup.pointer("/setup/inputAudioTranscription/mode").and_then(|v| v.as_str()),
        Some("VERBATIM")
    );
    assert_eq!(
        setup.pointer("/setup/inputAudioTranscription/languageCodes/0").and_then(|v| v.as_str()),
        Some("en-US")
    );
    assert_eq!(
        setup.pointer("/setup/generationConfig/responseModalities/0").and_then(|v| v.as_str()),
        Some("TEXT")
    );
    assert_eq!(
        setup.pointer("/setup/realtimeInputConfig/automaticActivityDetection/silenceDurationMs").and_then(|v| v.as_u64()),
        Some(250)
    );
    assert!(setup.pointer("/setup/sessionResumption").is_some());

    // Resumption handle and minimal fallback payload when a server rejects extended fields
    let resumed = build_gemini_live_setup_payload_ext(
        "models/gemini-transcribe-live-1",
        false,
        Some("resume-tok-123"),
    );
    assert_eq!(
        resumed.pointer("/setup/sessionResumption/handle").and_then(|v| v.as_str()),
        Some("resume-tok-123")
    );
    let minimal = build_gemini_live_setup_payload_ext("models/gemini-transcribe-live-1", true, None);
    assert!(minimal.pointer("/setup/realtimeInputConfig").is_none());
    assert_eq!(minimal.pointer("/setup/inputAudioTranscription"), Some(&json!({})));

    let fallback = build_gemini_live_setup_payload("models/gemini-2.5-flash-native-audio-preview-12-2025");
    let sys_txt = fallback
        .pointer("/setup/systemInstruction/parts/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(sys_txt.contains("English"));

    let msg = json!({ "serverContent": { "interimInputTranscription": { "text": "Hello" } } });
    assert_eq!(extract_gemini_transcript_events(&msg, true), vec![("Hello".to_string(), false)]);

    // TLS CryptoProvider must be installed cleanly when both ring and aws-lc-rs exist in dependency graph
    ensure_tls_crypto_provider();
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_some(),
        "Process-level rustls CryptoProvider must be installed for WSS STT connections"
    );
    #[allow(deprecated)]
    let _cfg = rustls::ClientConfig::builder();
    let lib_rs = std::fs::read_to_string(project_root().join("src-tauri").join("src").join("lib.rs"))
        .expect("read lib.rs");
    assert!(
        lib_rs.contains("ensure_tls_crypto_provider()"),
        "lib.rs::run() must install rustls CryptoProvider before WSS STT tasks spawn"
    );
}

#[test]
fn feature_ai_all_7_providers_payload_contracts_and_400_healing() {
    let mut s = AppSettings::default();
    s.setup_company = "Acme Corp".to_string();
    s.setup_role = "Principal Rust Engineer".to_string();
    s.setup_techs = vec!["Rust".into(), "Tokio".into(), "PostgreSQL".into()];
    s.setup_jd = "Low latency distributed runtime".to_string();
    s.chatgpt_prompt_override = String::new();
    s.chatgpt_fast_tier = true;
    s.api_keys.insert("chatgpt".into(), "sk-test-openai".into());
    s.api_keys.insert("gemini".into(), "AIzaTestGemini".into());
    s.api_keys.insert("gemini2".into(), "AIzaTestGemini2".into());
    s.api_keys.insert("deepseek".into(), "sk-deepseek".into());
    s.api_keys.insert("sarvam".into(), "sarvam-key".into());
    s.api_keys.insert("cerebras".into(), "csk-cerebras".into());
    s.api_keys.insert("groq".into(), "gsk-groq".into());

    assert!(!supports_openai_temperature("gpt-6-luna"));
    assert!(!supports_openai_temperature("gpt-5-mini"));
    assert!(supports_openai_temperature("gpt-4o-mini"));

    let default_prompt = build_system_prompt(&s, "5 years Rust systems programming");
    assert!(default_prompt.contains("Acme Corp"));
    assert!(default_prompt.contains("Principal Rust Engineer"));
    assert!(default_prompt.contains("5 years Rust systems programming"));

    s.chatgpt_prompt_override = "Prioritize concise production examples.".to_string();
    let prompt = build_system_prompt(&s, "5 years Rust systems programming");
    assert!(prompt.contains("Acme Corp"));
    assert!(prompt.contains("Prioritize concise production examples."));
    assert!(prompt.contains("5 years Rust systems programming"));

    let dummy_img = vec!["data:image/jpeg;base64,/9j/4AAQSkZJRg==".to_string()];
    let history = vec![("user".to_string(), "Prev?".to_string()), ("assistant".to_string(), "Prev ans".to_string())];

    // 1. chatgpt gpt-6-luna (Responses API, no temperature, fast tier, image support)
    let (ep, body, is_gemini) = build_request_spec(&s, "chatgpt", "gpt-6-luna", &prompt, &history, "Solve screenshot", &dummy_img);
    assert!(!is_gemini && ep.ends_with("/v1/responses"));
    assert!(body.get("temperature").is_none());
    assert_eq!(body.get("service_tier").and_then(|v| v.as_str()), Some("fast"));

    // 2. gemini & gemini2
    for gp in ["gemini", "gemini2"] {
        let model = default_model_for(&s, gp);
        assert!(!resolve_provider_key(&s, gp).is_empty());
        let (ep, body, is_gemini) = build_request_spec(&s, gp, &model, &prompt, &history, "Explain Raft", &dummy_img);
        assert!(is_gemini && ep.contains(":streamGenerateContent"));
        assert!(body.pointer("/system_instruction/parts/0/text").is_some());
        let tc = body.pointer("/generationConfig/thinkingConfig").expect("thinkingConfig present");
        let is_budget_zero = tc.get("thinkingBudget").and_then(|v| v.as_u64()) == Some(0);
        let is_level_minimal = tc.get("thinkingLevel").and_then(|v| v.as_str()) == Some("minimal");
        assert!(is_budget_zero || is_level_minimal, "unexpected thinkingConfig for {gp} ({model}): {tc}");
    }

    // 3. deepseek reasoner (no temperature) vs official `deepseek-flash` (serving V4.1 Flash 1214)
    assert_eq!(default_model_for(&s, "deepseek"), "deepseek-flash");
    for legacy in ["deepseek-chat", "deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-1214"] {
        let mut s_old = s.clone();
        s_old.extra.insert("deepseekModel".into(), json!(legacy));
        assert_eq!(default_model_for(&s_old, "deepseek"), "deepseek-flash");
        let (_, normalized_body, _) = build_request_spec(&s, "deepseek", legacy, &prompt, &[], "Hi", &[]);
        assert_eq!(normalized_body.get("model").and_then(|v| v.as_str()), Some("deepseek-flash"));
    }
    let (_, ds_reason, _) = build_request_spec(&s, "deepseek", "deepseek-reasoner", &prompt, &[], "Why deadlock?", &[]);
    assert!(ds_reason.get("temperature").is_none());
    assert_eq!(ds_reason.pointer("/thinking/type").and_then(|v| v.as_str()), Some("enabled"));
    let (ep_ds, ds_flash, _) = build_request_spec(&s, "deepseek", "deepseek-flash", &prompt, &[], "Hi", &[]);
    assert!(ep_ds.contains("deepseek.com"));
    assert_eq!(ds_flash.get("model").and_then(|v| v.as_str()), Some("deepseek-flash"));
    assert!(ds_flash.get("temperature").is_some());
    assert_eq!(ds_flash.pointer("/thinking/type").and_then(|v| v.as_str()), Some("disabled"));
    let mut ds_think_probe = ds_flash.clone();
    assert!(strip_unsupported_param(&mut ds_think_probe, "Unsupported parameter: 'thinking'"));
    assert!(ds_think_probe.get("thinking").is_none());

    // 4. sarvam
    let (ep_sv, body_sv, _) = build_request_spec(&s, "sarvam", &default_model_for(&s, "sarvam"), &prompt, &[], "SQL joins?", &[]);
    assert!(ep_sv.contains("sarvam.ai"));
    assert_eq!(body_sv.get("stream").and_then(|v| v.as_bool()), Some(true));

    // 5. cerebras & groq qwen reasoning_effort=none
    let (ep_cb, body_cb, _) = build_request_spec(&s, "cerebras", "qwen-3-235b-a22b-instruct-2507", &prompt, &[], "Hi", &[]);
    assert!(ep_cb.contains("cerebras.ai"));
    assert_eq!(body_cb.get("reasoning_effort").and_then(|v| v.as_str()), Some("none"));

    let (ep_gq, body_gq, _) = build_request_spec(&s, "groq", "qwen/qwen3-32b", &prompt, &[], "Hi", &[]);
    assert!(ep_gq.contains("groq.com"));
    assert_eq!(body_gq.get("reasoning_effort").and_then(|v| v.as_str()), Some("none"));

    // Intent classification categories
    assert_eq!(classify_intent("Write Python BFS for shortest path in grid"), "Coding / Query");
    assert_eq!(classify_intent("Design a geospatial matching architecture"), "Project / Experience");
    assert_eq!(classify_intent("Why am I getting HTTP 502 Bad Gateway timeout?"), "Debugging");
    assert_eq!(classify_intent("Explain ACID vs BASE consistency models"), "Concept / Difference");
    assert_eq!(
        classify_intent("Tell me about a time you resolved a team conflict"),
        "Project / Experience"
    );

    // 1-Tap Answer Depth & Smart Adaptive STAR contract
    let mut depth_settings = crate::models::AppSettings::default();
    depth_settings.answer_depth = "cues".to_string();
    let cues_prompt = build_system_prompt_with_intent(&depth_settings, "", "Concept / Difference");
    assert!(cues_prompt.contains("ANSWER DEPTH: SHORT CUES"));

    depth_settings.answer_depth = "star".to_string();
    let star_beh_prompt =
        build_system_prompt_with_intent(&depth_settings, "", "Project / Experience");
    assert!(star_beh_prompt.contains("ANSWER DEPTH: SMART STAR"));
    assert!(star_beh_prompt.contains("Situation"));

    let star_dbg_prompt = build_system_prompt_with_intent(&depth_settings, "", "Debugging");
    assert!(star_dbg_prompt.contains("ANSWER DEPTH: SMART STAR"));

    let star_direct_prompt =
        build_system_prompt_with_intent(&depth_settings, "", "Concept / Difference");
    assert!(star_direct_prompt.contains("DIRECT MODE"));

    depth_settings.answer_depth = "deep".to_string();
    let deep_prompt = build_system_prompt_with_intent(&depth_settings, "", "Coding / Query");
    assert!(deep_prompt.contains("ANSWER DEPTH: FULL / CODE"));

    // 400 parameter self-healing
    let mut repair = json!({
        "model": "x",
        "temperature": 0.4,
        "service_tier": "fast",
        "reasoning_effort": "none",
        "max_tokens": 4096,
        "generationConfig": { "thinkingConfig": { "thinkingBudget": 0 } }
    });
    assert!(strip_unsupported_param(&mut repair, "Unsupported parameter: 'temperature'"));
    assert!(strip_unsupported_param(&mut repair, "Unknown parameter: 'service_tier'"));
    assert!(strip_unsupported_param(&mut repair, "Unsupported parameter: 'reasoning_effort'"));
    assert!(strip_unsupported_param(&mut repair, "thinkingConfig is not enabled"));
    assert!(strip_unsupported_param(&mut repair, "Unsupported parameter: 'max_tokens' use max_completion_tokens"));
    assert!(repair.get("max_completion_tokens").is_some());
}

fn build_minimal_docx_bytes(paragraph_text: &str) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("word/document.xml", opts).expect("zip start");
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>{paragraph_text}</w:t></w:r></w:p>
  </w:body>
</w:document>"#
        );
        zip.write_all(xml.as_bytes()).expect("zip write");
        zip.finish().expect("zip finish");
    }
    buf.into_inner()
}

#[tokio::test]
async fn feature_docs_storage_migration_and_export_roundtrip() {
    // 1. DOCX ZIP XML extraction + RAG resume context
    let docx_bytes = build_minimal_docx_bytes("Architected distributed Rust trading engine at 1M msgs/sec.");
    let parsed_docx = parse_reference_bytes("Resume.docx", &docx_bytes);
    assert!(parsed_docx.summary.warning.is_empty(), "unexpected warning: {}", parsed_docx.summary.warning);
    assert!(parsed_docx.chunks.join("\n").contains("distributed Rust trading engine"));
    let rag = build_resume_context(&[parsed_docx], "distributed Rust engine");
    assert!(rag.contains("1M msgs/sec"));

    // 2. Storage persistence, company+day+time session name, cap, Electron key migration
    let dir = temp_test_dir("storage_export");
    let store = StorageManager::new(&dir);
    store
        .update_settings_patch(json!({ "setupCompany": "Stripe", "theme": "dark" }))
        .expect("patch ok");
    let name_with_co = build_session_name("Stripe", "2026-12-13T10:30:00Z");
    assert!(name_with_co.starts_with("Stripe \u{2014} "), "got {name_with_co}");

    let mut dst = store.get_settings();
    dst.api_keys.insert("chatgpt".into(), "sk-existing-rust".into());
    let mut src = AppSettings::default();
    src.api_keys.insert("chatgpt".into(), "sk-electron-older".into());
    src.api_keys.insert("gemini".into(), "AIza-electron-imported".into());
    src.deepgram_api_key = "dg-electron-imported".into();
    let count = merge_keys_from_electron(&mut dst, &src);
    // chatgpt kept existing; imported: gemini provider key, deepgram key, gemini STT key fallback, active chatgpt single-key slot = 4
    assert_eq!(count, 4);
    assert_eq!(dst.api_keys.get("chatgpt").map(String::as_str), Some("sk-existing-rust"));
    assert_eq!(dst.api_keys.get("gemini").map(String::as_str), Some("AIza-electron-imported"));
    assert_eq!(dst.gemini_stt_api_key, "AIza-electron-imported");
    assert_eq!(dst.deepgram_api_key, "dg-electron-imported");

    // 3. Session save & HTML/TXT export escaping
    let session = InterviewSession {
        id: 777,
        name: name_with_co.clone(),
        company: "Stripe".to_string(),
        role: "Backend Engineer".to_string(),
        date: "2026-12-13T10:30:00Z".to_string(),
        qa: vec![SessionQaItem {
            question: Some("Design idempotent payments API <script>alert(1)</script>".to_string()),
            answer: Some("**Key**: use atomic DB constraints & <script>safe</script> headers.".to_string()),
            time: Some("10:32".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    store.save_session(session.clone()).expect("save session");
    let summaries = store.get_session_summaries();
    assert_eq!(summaries.len(), 1);

    let fname = build_session_export_filename(&session);
    let html_path = dir.join(format!("{fname}.html"));
    let txt_path = dir.join(format!("{fname}.txt"));
    export_session_to_path(session.clone(), &html_path).await.expect("html export");
    export_session_to_path(session, &txt_path).await.expect("txt export");

    let html = std::fs::read_to_string(&html_path).expect("read html");
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(1)</script>"));
    let txt = std::fs::read_to_string(&txt_path).expect("read txt");
    assert!(txt.contains("Design idempotent payments API"));

    // 4. Screenshot cap pruning (max 120 newest screenshot_*.jpg files kept)
    let shots_dir = dir.join("shots");
    std::fs::create_dir_all(&shots_dir).expect("mkdir shots");
    for i in 0..130u32 {
        std::fs::write(shots_dir.join(format!("screenshot_{i:04}.jpg")), b"jpg").expect("write shot");
    }
    prune_old_screenshots(&shots_dir, 120);
    let remaining = std::fs::read_dir(&shots_dir).expect("readdir").count();
    assert_eq!(remaining, 120);
    assert!(!shots_dir.join("screenshot_0000.jpg").exists());
    assert!(shots_dir.join("screenshot_0129.jpg").exists());

    // 5. Ending an interview strictly advances session ID so consecutive interviews never merge
    assert_eq!(
        compute_next_session_id(1_700_000_000_000, 1_700_000_000_000),
        1_700_000_000_001
    );
    let next_sid = compute_next_session_id(777, 777);
    assert!(next_sid > 777);
    store
        .save_session(InterviewSession {
            id: next_sid,
            name: String::new(),
            company: "Figma".to_string(),
            role: "Staff Engineer".to_string(),
            date: "2026-12-15T12:00:00Z".to_string(),
            qa: vec![SessionQaItem {
                question: Some("Explain CRDT conflict resolution".to_string()),
                answer: Some("State-based and op-based CRDTs converge deterministically.".to_string()),
                time: Some("12:01".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        })
        .expect("save rotated session");
    let all_summaries = store.get_session_summaries();
    assert_eq!(all_summaries.len(), 2);
    assert_eq!(store.get_session_qa_by_id(777).len(), 1);
    assert_eq!(store.get_session_qa_by_id(next_sid).len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn feature_mobile_mirror_live_ws_action_and_broadcast_roundtrip() {
    let (mirror, mut action_rx) = MobileMirror::new(|_| {});
    let info = mirror.start(Some(0)).await.expect("start mirror");
    assert!(info.running && info.port > 0);
    let token = info
        .url
        .split("token=")
        .nth(1)
        .expect("url contains token query param");
    assert!(constant_time_eq(b"abc123", b"abc123"));
    assert!(!constant_time_eq(b"abc123", b"abc124"));
    assert!(render_qr_svg_data_uri(&info.url).starts_with("data:image/svg+xml;base64,"));

    let http = reqwest::Client::new();
    // Unauthorized/invalid token rejected with 403
    let unauth = http
        .get(format!("http://127.0.0.1:{}/?token=wrong", info.port))
        .send()
        .await
        .expect("req");
    assert_eq!(unauth.status().as_u16(), 403);

    // Authorized page served cleanly
    let ok = http
        .get(format!("http://127.0.0.1:{}/?token={}", info.port, token))
        .send()
        .await
        .expect("req ok");
    assert_eq!(ok.status().as_u16(), 200);
    let html_body = ok.text().await.expect("body");
    assert!(html_body.contains("sendAction("));

    // Real WebSocket handshake & full roundtrip
    let ws_url = format!("ws://127.0.0.1:{}/?token={}", info.port, token);
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("ws connect");

    // Initial snapshot frame
    let first = ws.next().await.expect("snap frame").expect("ws ok");
    let snap_val: Value = serde_json::from_str(first.to_text().expect("text")).expect("json");
    assert_eq!(snap_val.get("type").and_then(|v| v.as_str()), Some("snapshot"));

    // Broadcast live streaming + staged screenshot + pending events from server -> phone WS
    let staged_shot = StagedScreenshot {
        id: 1,
        filename: "shot.jpg".into(),
        file_path: "shot.jpg".into(),
        data_uri: "data:image/jpeg;base64,/9j/".into(),
    };
    let _ = mirror.on_staged_screenshot(staged_shot);
    mirror.on_question_asked("Explain MVCC", "concept", 123, Vec::new());
    mirror.on_answer_chunk("MVCC keeps multiple row versions.");
    mirror.on_answer_done();
    mirror.on_pending_question("Next pending Q?");

    let mut seen_types = BTreeSet::new();
    for _ in 0..5 {
        if let Ok(Some(Ok(msg))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await
        {
            if let Ok(txt) = msg.into_text() {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if let Some(t) = v.get("type").and_then(|x| x.as_str()) {
                        seen_types.insert(t.to_string());
                    }
                }
            }
        }
    }
    for expected_evt in [
        "staged-screenshots",
        "question-asked",
        "answer-chunk",
        "answer-done",
        "pending-question",
    ] {
        assert!(
            seen_types.contains(expected_evt),
            "WebSocket client did not receive broadcast `{expected_evt}` (saw {:?})",
            seen_types
        );
    }

    // Send actions from Phone -> Desktop channel
    let outbound = [
        json!({ "action": "ask", "question": "Hello from mobile" }),
        json!({ "action": "ask-staged", "question": "Debug screen", "includeSpeech": true }),
        json!({ "action": "capture-screen-stage" }),
        json!({ "action": "clear-staged-shots" }),
        json!({ "action": "send-pending" }),
        json!({ "action": "discard-pending" }),
        json!({ "action": "toggle-followup" }),
        json!({ "action": "toggle-autosend" }),
        json!({ "action": "toggle-overlay" }),
        json!({ "action": "scroll", "ratio": 0.4, "pairIndex": 0, "pairRatio": 0.5 }),
    ];
    for msg in &outbound {
        ws.send(WsMsg::Text(msg.to_string().into()))
            .await
            .expect("send ws action");
    }

    let mut received = BTreeMap::new();
    for _ in 0..outbound.len() {
        let act = tokio::time::timeout(std::time::Duration::from_secs(2), action_rx.recv())
            .await
            .expect("timeout receiving MobileAction")
            .expect("action channel closed");
        let label = match act {
            MobileAction::Ask(_) => "ask",
            MobileAction::AskStaged { .. } => "ask-staged",
            MobileAction::CaptureScreen => "capture",
            MobileAction::ClearStagedShots => "clear-shots",
            MobileAction::SendPending => "send-pending",
            MobileAction::DiscardPending => "discard-pending",
            MobileAction::ToggleFollowup => "toggle-followup",
            MobileAction::ToggleAutosend => "toggle-autosend",
            MobileAction::ToggleOverlay => "toggle-overlay",
            MobileAction::Scroll { .. } => "scroll",
            _ => "other",
        };
        *received.entry(label).or_insert(0usize) += 1;
    }
    assert_eq!(received.len(), 10, "Missing MobileAction variants: {:?}", received);

    let _ = ws.close(None).await;
    mirror.stop().await;
}

fn build_minimal_pptx_bytes(slide1: &str, slide2: &str) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (idx, txt) in [(1, slide1), (2, slide2)] {
            zip.start_file(format!("ppt/slides/slide{idx}.xml"), opts).expect("zip slide");
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>{txt}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#
            );
            zip.write_all(xml.as_bytes()).expect("write slide");
        }
        zip.finish().expect("finish pptx");
    }
    buf.into_inner()
}

fn build_minimal_xlsx_bytes() -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("xl/sharedStrings.xml", opts).expect("ss");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>ServiceName</t></si>
  <si><t>LatencyBudgetMs</t></si>
  <si><t>PaymentOutboxWorker</t></si>
</sst>"#,
        )
        .expect("write ss");
        zip.start_file("xl/worksheets/sheet1.xml", opts).expect("s1");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
    <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>45</v></c></row>
  </sheetData>
</worksheet>"#,
        )
        .expect("write s1");
        zip.finish().expect("finish xlsx");
    }
    buf.into_inner()
}

#[test]
fn feature_enterprise_rag_multiformat_hybrid_bm25_vector_and_fallback() {
    // 1. Multi-format parsing: PPTX, XLSX, HTML, CSV, Markdown
    let pptx = parse_reference_bytes(
        "architecture_deck.pptx",
        &build_minimal_pptx_bytes(
            "Edge Gateway Overview",
            "Use Go services on Kubernetes k8s with S3 parquet audit logs.",
        ),
    );
    assert!(pptx.summary.warning.is_empty());
    assert!(pptx.chunks.join("\n").contains("Slide 2"));
    assert!(pptx.chunks.join("\n").contains("Kubernetes"));

    let xlsx = parse_reference_bytes("sla_matrix.xlsx", &build_minimal_xlsx_bytes());
    assert!(xlsx.summary.warning.is_empty());
    assert!(xlsx.chunks.join("\n").contains("PaymentOutboxWorker | 45"));

    let html = parse_reference_bytes(
        "runbook.html",
        b"<html><script>alert('bad')</script><body><h2>Circuit Breaker</h2><p>Trip threshold is 5 consecutive 503 failures.</p></body></html>",
    );
    let html_all = html.chunks.join("\n");
    assert!(!html_all.contains("alert('bad')"));
    assert!(html_all.contains("5 consecutive 503 failures"));

    // 2. Tech tokenization preserves short terms (go, s3, db, ci), CamelCase, and stemming
    let toks = tokenize_tech("Deploying PaymentOutboxWorker in Go on S3 with retries and caching");
    for expected in ["go", "s3", "payment", "outbox", "worker", "retry", "cach"] {
        assert!(
            toks.iter().any(|t| t.contains(expected)),
            "Expected tech token matching `{expected}` in {toks:?}"
        );
    }

    // 3. Enterprise BM25+ multi-doc retrieval + noise rejection ("if not found, use full AI")
    let sf_doc = parse_reference_bytes(
        "salesforce_patterns.md",
        b"# Governor Limits & Bulkification\nNever put SOQL queries inside loops. Batch records in collections and leverage Queueable Apex for async callouts.\n\n# Platform Events\nUse idempotency keys on downstream webhook consumers.",
    );
    let pg_doc = parse_reference_bytes(
        "postgres_notes.md",
        b"# MVCC Vacuuming\nPostgreSQL keeps dead tuple versions until autovacuum reclaims space. Partial indexes cut bloat by 70%.",
    );

    let kb = vec![sf_doc.clone(), pg_doc, pptx, xlsx, html];

    let sf_hit = retrieve_lexical_only(
        &kb,
        "How do you handle SOQL queries and governor limits in Apex loops?",
        &["Rust".to_string()],
        5,
    );
    assert!(sf_hit.confidence == "high" || sf_hit.confidence == "medium");
    assert!(sf_hit.matched_docs.contains(&"salesforce_patterns.md".to_string()));
    assert!(sf_hit.context_block.contains("SOQL queries"));
    assert!(sf_hit.context_block.contains("Governor Limits"));

    // Unrelated query returns ZERO noise (`confidence == "none"`, `context_block == ""`) so LLM uses pure AI knowledge
    let miss = retrieve_lexical_only(
        &kb,
        "Who won the 1998 FIFA World Cup in Paris?",
        &["Salesforce".to_string(), "Kubernetes".to_string()],
        5,
    );
    assert_eq!(miss.confidence, "none");
    assert_eq!(miss.strategy, "ai_knowledge_fallback");
    assert!(miss.context_block.is_empty(), "Noisy context leaked: {}", miss.context_block);
    assert!(miss.hits.is_empty());

    // 4. Hybrid Vector + Persistence roundtrip across StorageManager restart
    let dir = temp_test_dir("enterprise_rag_kb");
    {
        let store = StorageManager::new(&dir);
        let uploaded = store.add_reference_docs(vec![sf_doc.clone(), parse_reference_bytes(
            "secret_architecture.md",
            b"# Low-Latency Ingestion\nTuple compaction keeps p99 tail read latency under 4ms.",
        )]);
        assert_eq!(uploaded.len(), 2);

        // Attach synthetic L2-normalized embedding vector matching query semantically with zero lexical overlap!
        let docs_now = store.get_reference_docs_cloned();
        let arch_id = docs_now[1].summary.doc_id.clone();
        store.apply_doc_embeddings(&arch_id, "gemini", &[(0, vec![0.0, 1.0, 0.0])]);

        // Disable doc 0 -> only enabled docs searched
        store.toggle_reference_doc(0, false);
        let toggled = store.get_doc_summaries().1;
        assert!(!toggled[0].enabled && toggled[1].enabled);
    }

    // Re-open fresh StorageManager from disk -> verify KB + vector embeddings + toggle state persisted!
    let store_reloaded = StorageManager::new(&dir);
    let reloaded_docs = store_reloaded.get_reference_docs_cloned();
    assert_eq!(reloaded_docs.len(), 2);
    assert!(!reloaded_docs[0].summary.enabled);
    assert_eq!(reloaded_docs[1].summary.embedding_provider, "gemini");
    assert_eq!(reloaded_docs[1].summary.embedded_chunks, 1);

    // Query with zero lexical keyword overlap ("slow storage reads") retrieves enabled vector-matched doc via cosine > 0.36
    let vec_hit = retrieve_with_optional_query_vector(
        &reloaded_docs,
        "Why are slow storage reads happening?",
        &[],
        5,
        Some(("gemini", &[0.0, 0.99, 0.14])),
        "hybrid_ai_vector_bm25",
    );
    assert_eq!(vec_hit.strategy, "hybrid_ai_vector_bm25");
    assert!(!vec_hit.hits.is_empty());
    assert_eq!(vec_hit.hits[0].doc_name, "secret_architecture.md");
    assert!(vec_hit.hits[0].vector_score > 0.9);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn contract_cross_platform_installers_and_stealth_ready() {
    let root = project_root();
    let tauri_dir = root.join("src-tauri");

    let conf: Value = serde_json::from_str(
        &std::fs::read_to_string(tauri_dir.join("tauri.conf.json")).expect("read tauri.conf.json"),
    )
    .expect("valid tauri.conf.json");

    assert_eq!(conf.pointer("/bundle/targets").and_then(|v| v.as_str()), Some("all"));
    assert_eq!(
        conf.pointer("/bundle/macOS/minimumSystemVersion").and_then(|v| v.as_str()),
        Some("10.15")
    );
    assert_eq!(
        conf.pointer("/bundle/windows/webviewInstallMode/type").and_then(|v| v.as_str()),
        Some("embedBootstrapper")
    );
    assert_eq!(
        conf.pointer("/bundle/windows/nsis/installMode").and_then(|v| v.as_str()),
        Some("both")
    );

    for rel_icon in ["icons/32x32.png", "icons/128x128.png", "icons/128x128@2x.png", "icons/icon.icns", "icons/icon.ico"] {
        assert!(
            tauri_dir.join(rel_icon).is_file(),
            "Missing bundle icon: {rel_icon}"
        );
    }

    let info_plist = std::fs::read_to_string(tauri_dir.join("Info.plist")).expect("read Info.plist");
    for key in [
        "LSMinimumSystemVersion",
        "NSMicrophoneUsageDescription",
        "NSAudioCaptureUsageDescription",
        "NSScreenCaptureUsageDescription",
    ] {
        assert!(info_plist.contains(key), "Info.plist missing {key}");
    }
    assert!(tauri_dir.join("Entitlements.plist").is_file());

    let workflow = std::fs::read_to_string(root.join(".github").join("workflows").join("release.yml"))
        .expect("read release.yml");
    for needle in [
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "tauri-apps/tauri-action",
        "publish-public-updater",
    ] {
        assert!(workflow.contains(needle), "release.yml missing {needle}");
    }
}

#[test]
fn contract_rag_per_file_loading_ui_and_events_present() {
    let root = project_root();
    let control_html = std::fs::read_to_string(root.join("ui").join("control.html")).expect("read control.html");
    let rag_rs = std::fs::read_to_string(root.join("src-tauri").join("src").join("rag_engine.rs")).expect("read rag_engine.rs");
    let lib_rs = std::fs::read_to_string(root.join("src-tauri").join("src").join("lib.rs")).expect("read lib.rs");

    for ui_needle in [
        "mini-spin",
        "ragProgressState",
        "parsingNames",
        "parsingResume",
        "activeDocId",
    ] {
        assert!(control_html.contains(ui_needle), "control.html missing per-file loading UI token `{ui_needle}`");
    }

    for rust_needle in [
        "activeDocId",
        "docEmbedded",
        "docTotal",
        "doc_has_reliable_vectors",
        "LOCAL_EMBED_PROVIDER_ID",
        "TextEmbedding",
    ] {
        assert!(rag_rs.contains(rust_needle), "rag_engine.rs missing `{rust_needle}`");
    }

    // Cloud embedding endpoints must be completely removed
    assert!(!rag_rs.contains("batchEmbedContents"), "Cloud Gemini embedding URL still present!");
    assert!(!rag_rs.contains("api.openai.com/v1/embeddings"), "Cloud OpenAI embedding URL still present!");

    // App startup must NOT regenerate embeddings automatically
    let setup_idx = lib_rs.find(".setup(").expect("setup hook exists");
    let invoke_idx = lib_rs.find(".invoke_handler(").expect("invoke_handler exists");
    let setup_block = &lib_rs[setup_idx..invoke_idx];
    assert!(
        !setup_block.contains("spawn_rag_indexing"),
        "App setup() must NOT auto-regenerate embeddings on launch"
    );
}

#[test]
fn feature_sqlite_fts5_incremental_chunk_diff_and_migration_persist() {
    let dir = temp_test_dir("sqlite_fts5_incremental");
    {
        let store = StorageManager::new(&dir);
        assert!(dir.join("interview-assistant-rust").join("knowledge_base.db").is_file());

        // 1. Upload initial doc (> CHUNK_TARGET_CHARS so it spans 2 chunks) and attach local vectors
        let sec1 = format!(
            "# Governor Limits\nSOQL queries are capped at 100 per synchronous transaction. {}\n\n",
            "Always bulkify loops and move callouts into Queueable Apex jobs safely. ".repeat(14)
        );
        let sec2 = format!(
            "# Triggers\nUse one trigger per object with handler pattern and C++ style guards. {}",
            "Maintain idempotent trigger helper state across recursion boundaries cleanly. ".repeat(14)
        );
        let doc_v1_txt = format!("{sec1}{sec2}");
        let v1 = parse_reference_bytes("apex_notes.md", doc_v1_txt.as_bytes());
        assert_eq!(v1.chunks.len(), 2);
        assert_eq!(v1.chunk_hashes.len(), 2);
        let id1 = v1.summary.doc_id.clone();
        store.add_reference_docs(vec![v1]);
        store.apply_doc_embeddings(
            &id1,
            crate::rag_engine::LOCAL_EMBED_PROVIDER_ID,
            &[(0, vec![0.1, 0.9, 0.0]), (1, vec![0.8, 0.2, 0.0])],
        );

        // 2. Modify ONLY chunk 1 and add chunk 2 -> unchanged chunk 0 keeps persisted vector!
        let sec2_mod = format!(
            "# Async Apex\nUse Queueable Apex with Transaction Finalizers for reliable retries. {}\n\n",
            "Monitor async Apex flex queue depth cleanly inside Enterprise orgs. ".repeat(14)
        );
        let sec3 = format!(
            "# Bulk API\nUse Bulk API 2.0 for 50k+ records with automated batching. {}",
            "Verify ingest job completion states cleanly. ".repeat(12)
        );
        let doc_v2_txt = format!("{sec1}{sec2_mod}{sec3}");
        let v2 = parse_reference_bytes("apex_notes.md", doc_v2_txt.as_bytes());
        assert!(v2.chunks.len() >= 3);
        let summary_after = store.add_reference_docs(vec![v2]);
        assert_eq!(summary_after[0].embedded_chunks, 1, "Unchanged chunk 0 must keep its persisted vector without re-embedding!");
        let updated_docs = store.get_reference_docs_cloned();
        assert_eq!(updated_docs[0].chunk_embeddings[0], vec![0.1, 0.9, 0.0]);
        assert!(updated_docs[0].chunk_embeddings[1].is_empty(), "Modified chunk 1 must be marked pending embed");
        assert!(updated_docs[0].chunk_embeddings[2].is_empty(), "New chunk 2 must be marked pending embed");

        // 3. FTS5 search handles punctuation-heavy queries cleanly without SQLite syntax errors
        let fts_hits = store.search_fts5_scores("What are SOQL governor limits & C++?", 10);
        assert!(!fts_hits.is_empty(), "Expected SQLite FTS5 keyword hits across punctuation");
    }

    // 4. Reload StorageManager from disk -> SQLite retains chunks, hashes, FTS5 index, and partial vectors
    let reloaded = StorageManager::new(&dir);
    let r_docs = reloaded.get_reference_docs_cloned();
    assert_eq!(r_docs.len(), 1);
    assert_eq!(r_docs[0].summary.embedded_chunks, 1);
    assert_eq!(r_docs[0].chunk_embeddings[0], vec![0.1, 0.9, 0.0]);
    let fts_after_restart = reloaded.search_fts5_scores("Transaction Finalizers", 10);
    assert!(!fts_after_restart.is_empty(), "FTS5 index must persist across app restarts");

    // 5. Removing / clearing files physically reclaims SQLite DB + WAL space (no stale file payload left on disk)
    let db_path = dir.join("interview-assistant-rust").join("knowledge_base.db");
    let wal_path = dir.join("interview-assistant-rust").join("knowledge_base.db-wal");
    reloaded.checkpoint_kb();
    let size_before = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0)
        + std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    let after_clear = reloaded.clear_reference_docs();
    assert!(after_clear.is_empty());
    let size_after = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0)
        + std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert!(size_after < size_before, "Clearing files must shrink SQLite DB+WAL on disk ({size_before} -> {size_after})");
    assert!(reloaded.search_fts5_scores("Governor Limits", 10).is_empty());
    drop(reloaded);
    let reopened = StorageManager::new(&dir);
    assert!(reopened.get_reference_docs_cloned().is_empty());
    drop(reopened);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn feature_analytics_rag_persistence_privacy_and_export() {
    use crate::analytics::{compute_session_analytics, VisionRuntime};
    use crate::export::{build_session_report_html, build_session_report_text};
    use crate::models::{DeliveryMetrics, QaAiEvaluation, VideoBehaviorSummary};

    // 1. Control UI & Overlay Stealth separation contracts
    let ctrl_html = include_str!("../../ui/control.html");
    let ov_html = include_str!("../../ui/overlay.html");
    assert!(ctrl_html.contains("id=\"tabBtnAnalytics\""));
    assert!(ctrl_html.contains("id=\"tab-analytics\""));
    assert!(ctrl_html.contains("id=\"mockCoachDrawer\""));
    assert!(ctrl_html.contains("Local RAM Only"));
    assert!(ctrl_html.contains("stopMockCameraLoop"));
    assert!(ctrl_html.contains("getTracks().forEach"));
    // Overlay window must remain stealthy and lightweight with ZERO webcam or analytics bloat
    assert!(!ov_html.contains("getUserMedia"));
    assert!(!ov_html.contains("analyze_mock_frame"));

    // 2. RAG telemetry + Mock Delivery + Vision metrics persist across restart cleanly
    let dir = temp_test_dir("analytics_persist");
    let store = StorageManager::new(&dir);
    let sess = InterviewSession {
        id: 888,
        name: String::new(),
        date: "2026-12-20T12:00:00Z".into(),
        role: "Salesforce Architect".into(),
        company: "Salesforce".into(),
        qa: vec![SessionQaItem {
            role: Some("interviewer".into()),
            question: Some("How do you avoid SOQL limits?".into()),
            answer: Some("Bulkify queries and cache static metadata.".into()),
            rag_hit_count: Some(3),
            rag_matched_docs: Some(vec!["Salesforce_Guide.pdf".into()]),
            rag_confidence: Some("high".into()),
            rag_strategy: Some("hybrid-bm25+vector".into()),
            candidate_answer: Some("I bulkify triggers <script>alert(1)</script> and keep queries outside loops.".into()),
            delivery: Some(DeliveryMetrics {
                duration_sec: 12.0,
                active_speaking_sec: 10.5,
                word_count: 28,
                wpm: 140.0,
                filler_count: 1,
                long_pause_count: 0,
                avg_db: -21.0,
                volume_stability_score: 92.0,
                sentence_completion_pct: 94.0,
                clarity_score: 91.5,
                ..Default::default()
            }),
            video: Some(VideoBehaviorSummary {
                enabled: true,
                frames_analyzed: 40,
                face_visibility_pct: 98.0,
                eye_contact_pct: 85.0,
                head_stability_pct: 90.0,
                posture_stability_pct: 93.0,
                look_away_events: 1,
                excessive_movement_events: 0,
                engagement_score: 90.2,
                note: "Processed locally in RAM".into(),
            }),
            ai_review: Some(QaAiEvaluation {
                overall_score: 88.0,
                relevance_score: 90.0,
                technical_accuracy_score: 89.0,
                clarity_score: 91.0,
                star_structure_score: 82.0,
                rag_grounding_pct: 85.0,
                answered_question: true,
                coach_tip: "Add a specific governor limit number (100 SOQL).".into(),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    store.save_session(sess.clone()).expect("save analytics session");
    drop(store);

    let reloaded = StorageManager::new(&dir);
    let back = reloaded.get_session_by_index(0).expect("reload analytics session");
    assert_eq!(back.qa[0].rag_hit_count, Some(3));
    assert_eq!(back.qa[0].rag_matched_docs.as_deref(), Some(&["Salesforce_Guide.pdf".to_string()][..]));
    assert_eq!(back.qa[0].delivery.as_ref().map(|d| d.wpm), Some(140.0));
    assert_eq!(back.qa[0].video.as_ref().map(|v| v.eye_contact_pct), Some(85.0));

    let rep = compute_session_analytics(&back);
    assert_eq!(rep.rag_grounding_pct, 100.0);
    assert_eq!(rep.avg_wpm, 140.0);
    assert_eq!(rep.eye_contact_pct, Some(85.0));
    assert!(rep.overall_score > 80.0);

    // 3. Reports include analytics safely escaped
    let mut with_rep = back.clone();
    with_rep.session_report = Some(rep);
    let txt = build_session_report_text(&with_rep);
    assert!(txt.contains("PERFORMANCE ANALYTICS"));
    assert!(txt.contains("Salesforce_Guide.pdf"));
    let html = build_session_report_html(&with_rep);
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("Eye Contact"));

    // 4. VisionRuntime starts unloaded and stays clean after unload
    let mut vis = VisionRuntime::default();
    assert!(!vis.is_loaded());
    vis.unload();
    assert!(!vis.is_loaded());

    drop(reloaded);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn feature_window_auto_fit_and_practice_studio() {
    use crate::compute_work_area_fit;

    // 1. Work-area window fit keeps Control strictly above Windows Taskbar across DPI & laptop sizes
    // Case A: 1920x1080 @ 150% DPI -> 60px taskbar -> work_h = 1020 physical (680 logical)
    let (x1, y1, w1, h1) = compute_work_area_fit(0, 0, 1920, 1020, 1.5, 510.0, 760.0);
    assert!(x1 >= 0 && y1 >= 0);
    assert!(y1 + h1 as i32 <= 1020, "Window overflowed below taskbar ({} > 1020)", y1 + h1 as i32);
    assert!(w1 <= 1920);

    // Case B: 1366x768 @ 100% DPI -> 48px taskbar -> work_h = 720
    let (x2, y2, _w2, h2) = compute_work_area_fit(0, 0, 1366, 720, 1.0, 510.0, 760.0);
    assert!(x2 >= 0 && y2 >= 0);
    assert!(y2 + h2 as i32 <= 720, "768p laptop overflowed taskbar ({} > 720)", y2 + h2 as i32);

    // Case C: Secondary monitor offset with top taskbar
    let (x3, y3, _w3, h3) = compute_work_area_fit(1920, 48, 2560, 1392, 1.25, 510.0, 760.0);
    assert!(x3 >= 1920 && y3 >= 48);
    assert!(y3 + h3 as i32 <= 48 + 1392);
    // Wider 860px default control window fits cleanly above taskbar on 1366x720 and 1920x1020@1.5x
    let (xw1, yw1, ww1, hw1) = compute_work_area_fit(0, 0, 1920, 1020, 1.5, 860.0, 760.0);
    assert!(xw1 >= 0 && yw1 >= 0 && ww1 <= 1920 && yw1 + hw1 as i32 <= 1020);
    let (xw2, yw2, ww2, hw2) = compute_work_area_fit(0, 0, 1366, 720, 1.0, 860.0, 760.0);
    assert!(xw2 >= 0 && yw2 >= 0 && ww2 == 860 && yw2 + hw2 as i32 <= 720);

    // 2. tauri.conf.json minHeight allows shrinking smoothly on compact laptops and opens wider
    let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json")).expect("valid tauri.conf.json");
    let ctrl_win = &conf["app"]["windows"][0];
    assert!(ctrl_win["minHeight"].as_u64().unwrap_or(999) <= 480);
    assert!(ctrl_win["width"].as_u64().unwrap_or(0) >= 800);

    // 3. Practice Studio UI & responsive auto-scaling media queries present in control.html
    let ctrl_html = include_str!("../../ui/control.html");
    assert!(ctrl_html.contains("@media (max-height: 760px)"));
    assert!(ctrl_html.contains("@media (max-height: 670px)"));
    assert!(ctrl_html.contains("id=\"tabBtnPractice\""));
    assert!(ctrl_html.contains("id=\"tab-practice\""));
    assert!(ctrl_html.contains("Test AI Models"));
    assert!(ctrl_html.contains("Mic Only · Live Overlay"));
    assert!(ctrl_html.contains("id=\"practiceCompanyInput\""));
    assert!(ctrl_html.contains("id=\"practiceRoleInput\""));
    assert!(ctrl_html.contains("id=\"practiceJdInput\""));
    assert!(ctrl_html.contains("id=\"practiceProviderSelect\""));
    assert!(ctrl_html.contains("id=\"practiceModelSelect\""));
    assert!(ctrl_html.contains("startPracticeSession()"));
    assert!(ctrl_html.contains("id=\"practiceStudioCard\""));
    assert!(ctrl_html.contains("generate_practice_deck"));
    assert!(ctrl_html.contains("practice_test_in_overlay"));
    assert!(ctrl_html.contains("show_practice_qa_in_overlay"));
    assert!(ctrl_html.contains("focus_overlay_card"));
    assert!(ctrl_html.contains("focus: i === 0"));
    assert!(ctrl_html.contains("clearPracticeDeck"));
    assert!(ctrl_html.contains("stopPracticeOnTabLeave"));
    assert!(ctrl_html.contains("practiceMicVuBar"));
    assert!(ctrl_html.contains("mockStabilityBadge"));
    assert!(!ctrl_html.contains("fit_control_to_screen"));
    assert!(!ctrl_html.contains("interviewCameraTrackToggle"));
    assert!(!ctrl_html.contains("liveCamStatusPill"));
    assert!(!ctrl_html.contains("toggleInterviewCameraTracking"));
    assert!(ctrl_html.contains("id=\"mockCameraToggle\""));
    assert!(ctrl_html.contains("startCameraVisionLoop"));
    assert!(ctrl_html.contains("stopMockCameraLoop"));
    assert!(ctrl_html.contains("listen('force-stop-practice-camera'"));
    assert!(ctrl_html.contains("openAnalyticsTab(endedIdx)"));

    let ov_html = include_str!("../../ui/overlay.html");
    assert!(ov_html.contains("autoAlignActive"));
    assert!(ov_html.contains("d.focus !== false"));
    assert!(ov_html.contains("overlay-focus-card"));
    assert!(ov_html.contains("notify_overlay_card_focused"));

    let lib_rs = include_str!("lib.rs");
    assert!(lib_rs.contains("harvest_and_unload_vision"));
    assert!(lib_rs.contains("\"force-stop-practice-camera\""));
    assert!(lib_rs.contains("\"endedSessionIndex\""));
    assert!(lib_rs.contains("fn set_overlay_dot_mode("));
    assert!(lib_rs.contains("expand_overlay_from_dot"));
    // Ensure hide_control_window runs BEFORE `if enter_dot == cur` so clicking ↑ from Control always folds into Logo
    let fn_pos = lib_rs.find("fn set_overlay_dot_mode(").expect("set_overlay_dot_mode");
    let fn_slice = &lib_rs[fn_pos..fn_pos + 1200];
    let hide_pos = fn_slice.find("hide_control_window(app);").expect("hide_control_window before early return");
    let early_pos = fn_slice.find("if enter_dot == cur").expect("early return check");
    assert!(hide_pos < early_pos, "hide_control_window(app) must run before `if enter_dot == cur`");
    assert!(lib_rs.contains("\"Alt+D\""));
    assert!(lib_rs.contains("set_resizable(false)"));
    assert!(lib_rs.contains("set_resizable(true)"));
    assert!(!lib_rs.contains("Alt+T"));
    assert!(!lib_rs.contains("set_overlay_click_through"));
    assert!(lib_rs.contains("set_overlay_opacity_and_clickthrough(&overlay, effective_opacity, ghost)"));
    let defaults = crate::models::AppSettings::default();
    assert!(defaults.anti_tab_switch_shield && defaults.hide_taskbar_in_setup && defaults.launch_to_logo);
    assert!(ctrl_html.contains("minimize_to_logo"));
    assert!(ctrl_html.contains("close-red"));
    assert!(ov_html.contains("id=\"webcamDotBtn\""));
    assert!(ov_html.contains("on_logo_clicked"));
    assert!(ov_html.contains("get_overlay_collapsed_state"));
    assert!(ov_html.contains("expand_overlay_from_dot"));
    assert!(!ov_html.contains("closeAppFromOverlay"));
    assert!(!ctrl_html.contains("Hidden on Screen Share"));
    assert!(!ctrl_html.contains("overlayToggleTopBtn"));
    assert!(!ctrl_html.contains("Answer Window Appearance &amp; Stealth"));
    assert_eq!(ctrl_html.matches("id=\"accountStatusBadge\"").count(), 1);
    assert!(ctrl_html.contains("id=\"answerWindowPreview\""));
    assert!(ctrl_html.contains("body.theme-light"));
    assert!(ctrl_html.contains("body.theme-midnight"));
    assert!(!ctrl_html.contains("📱 Phone QR"));
    assert!(!ctrl_html.contains("+ New Session"));
    assert!(ctrl_html.contains(">Hide</button>"));
    assert!(ov_html.contains(">Hide</button>"));
    assert!(lib_rs.contains("cloudRelayProviders"));
    let ai_rs = include_str!("ai_stream.rs");
    let stt_rs = include_str!("audio_stt.rs");
    assert!(ai_rs.contains("/api/ai/stream"));
    assert!(ai_rs.contains("send_spec_request_routed"));
    assert!(stt_rs.contains("/api/stt/ws?engine="));
    assert!(stt_rs.contains("portal_stt_ws_url"));

    // Verify Customer OAuth Login Gate, Heartbeat & Portal Files
    assert!(ctrl_html.contains("id=\"authLockOverlay\""));
    assert!(ctrl_html.contains("start_desktop_oauth_login"));
    assert!(ctrl_html.contains("check_desktop_auth_heartbeat"));
    assert!(ctrl_html.contains("logout_desktop_account"));
    assert!(!ctrl_html.contains("authPortalUrlInput"));
    assert!(!ctrl_html.contains("saveAuthPortalUrl"));
    assert!(!ctrl_html.contains("Unlocked (Local)"));
    assert!(lib_rs.contains("fn start_desktop_oauth_login("));
    assert!(lib_rs.contains("fn check_desktop_auth_heartbeat("));
    assert_eq!(
        crate::models::AppSettings::default().auth_portal_url,
        "https://talently-ai-portal.talently-ai.workers.dev"
    );
    let mut spoofed = crate::models::AppSettings::default();
    assert!(spoofed.app_stealth_enabled, "app_stealth_enabled must default to true");
    spoofed.app_stealth_enabled = false;
    spoofed.auth_portal_url = String::new();
    crate::storage::enforce_fixed_stealth_defaults(&mut spoofed);
    assert_eq!(
        spoofed.auth_portal_url,
        "https://talently-ai-portal.talently-ai.workers.dev"
    );
    assert!(
        !spoofed.app_stealth_enabled,
        "app_stealth_enabled must remain user-toggleable"
    );
    let stealth_pos = ctrl_html
        .find("id=\"appStealthToggleBtn\"")
        .expect("appStealthToggleBtn missing");
    let acct_pos = ctrl_html
        .find("onclick=\"openAccountModal()\"")
        .expect("Account button missing");
    assert!(stealth_pos < acct_pos, "Stealth toggle must appear before Account button");
    assert!(ctrl_html.contains("const IDLE_MINIMIZE_MS = 5 * 60 * 1000;"));
    assert!(ctrl_html.contains("auto_minimize_control"));
    assert!(lib_rs.contains("fn auto_minimize_control("));
    assert!(lib_rs.contains("show_control_window(app.handle());"));
    assert!(!lib_rs.contains("set_overlay_dot_mode(app.handle(), &st, true);"));
    assert!(lib_rs.contains("apply_content_protection(&overlay);"));
    assert!(lib_rs.contains("apply_control_stealth_state(&control, s.app_stealth_enabled);"));
    // Ensure Windows browser launch uses ShellExecuteW (cmd /C start truncates OAuth URLs at '&')
    assert!(lib_rs.contains("ShellExecuteW("));
    assert!(!lib_rs.contains("cmd.args([\"/C\", \"start\", \"\", url])"));
    let root = project_root();
    assert!(root.join("portal").join("server.js").exists());
    assert!(root.join("portal").join("public").join("index.html").exists());
    assert!(root.join("portal").join("public").join("admin.html").exists());
    let admin_html = std::fs::read_to_string(root.join("portal").join("public").join("admin.html")).unwrap();
    assert!(admin_html.contains("id=\"kpiActiveNow\""));
    assert!(admin_html.contains("id=\"showAdminsToggle\""));
    assert!(ctrl_html.contains("desktopHeartbeatTimer"));
    let tauri_conf = std::fs::read_to_string(root.join("src-tauri").join("tauri.conf.json")).unwrap();
    assert!(tauri_conf.contains("\"publisher\": \"AI Evaluations\""));
    assert!(tauri_conf.contains("\"updater\""));
    assert!(tauri_conf.contains("/api/desktop/updater/{{target}}/{{arch}}/{{current_version}}"));
    let cargo_toml = std::fs::read_to_string(root.join("src-tauri").join("Cargo.toml")).unwrap();
    assert!(cargo_toml.contains("tauri-plugin-updater"));
    assert!(root.join("src-tauri").join("tauri.updater.conf.json").exists());
    assert!(lib_rs.contains("fn check_and_download_update("));
    assert!(lib_rs.contains("fn install_downloaded_update("));
    assert!(ctrl_html.contains("check_and_download_update"));
    assert!(ctrl_html.contains("install_downloaded_update"));
    assert!(ctrl_html.contains("Restart to Update"));
    assert!(ctrl_html.contains("id=\"adminModelUpdateBtn\""));
    assert!(ctrl_html.contains("adminPushModelCatalog"));
    assert!(ctrl_html.contains("Update All Users"));
    assert!(ctrl_html.contains("admin-model-label-input"));
    assert!(ctrl_html.contains("admin-model-tier-select"));
    assert!(ctrl_html.contains("tierAccess"));
    assert!(ctrl_html.contains("Paid / Plan users"));
    assert!(!ctrl_html.contains("id=\"simpleModelLocksHint\""));
    assert!(!ctrl_html.contains("id=\"practiceModelLocksHint\""));
    assert!(ctrl_html.contains("id=\"simpleModelLockAlert\""));
    assert!(ctrl_html.contains("selectedModelLockError"));
    assert!(!ctrl_html.contains("id=\"vaultSyncBtn\""));
    assert!(!ctrl_html.contains("Hidden App Folder"));
    assert!(ctrl_html.contains("id=\"vaultStatusStrip\""));
    assert!(ctrl_html.contains("id=\"practiceProviderCol\""));
    assert!(ctrl_html.contains("id=\"resumeCountBadge\""));
    assert!(ctrl_html.contains("remove_resume_doc"));
    assert!(ctrl_html.contains("toggle_resume_doc"));
    assert_eq!(crate::storage::MAX_RESUME_DOCS, 5);
    assert!(include_str!("storage.rs").contains("pub resumes_dir: PathBuf"));
    assert!(include_str!("rag_engine.rs").contains("get_all_rag_docs_arc()"));
    assert!(include_str!("kb_db.rs").contains("WHERE f.kind IN ('ref', 'resume')"));
    assert!(include_str!("kb_db.rs").contains("WHERE kind IN ('ref', 'resume')"));
    assert!(lib_rs.contains("fn remove_resume_doc("));
    assert!(lib_rs.contains("fn toggle_resume_doc("));
    assert!(!ctrl_html.contains("id=\"tab-dash\""));
    assert!(ctrl_html.contains("syncCloudVault"));
    assert!(lib_rs.contains("selected_model_lock_error"));
    assert!(lib_rs.contains("sync_cloud_files_to_kb"));
    assert!(lib_rs.contains("HTTP/1.1 302 Found\\r\\nLocation: {dash_url}"));
    assert!(ov_html.contains("visibleOverlayModels"));
    assert!(ov_html.contains("e.label || labelMap.get(val) || e.id"));
    assert!(ov_html.contains("Paid / Plan users"));
    assert!(ov_html.contains("id=\"overlayQuotaPill\""));
    assert!(ctrl_html.contains("id=\"pillDailyQuota\""));
    assert!(ctrl_html.contains("quota-tick"));
    assert!(ctrl_html.contains("email-login"));
    assert!(ctrl_html.contains("email-signup"));
    assert!(lib_rs.contains("fn get_daily_quota("));
    assert!(lib_rs.contains("spawn_daily_quota_ticker"));
    assert!(lib_rs.contains("flush_quota_usage"));
    assert!(admin_html.contains("id=\"cfgWinX64Sig\""));

    let (dx1, dy1, dw1, dh1) = crate::compute_webcam_dot_bounds(0, 0, 1920, 1.0);
    assert_eq!(dw1, dh1);
    assert!((44..=96).contains(&dw1));
    assert_eq!(dx1 + (dw1 as i32) / 2, 960);
    assert!(dy1 >= 4 && dy1 <= 16);

    let (dx2, dy2, dw2, dh2) = crate::compute_webcam_dot_bounds(1920, 0, 2560, 1.5);
    assert_eq!(dw2, dh2);
    assert_eq!(dw2, 78);
    assert_eq!(dx2 + (dw2 as i32) / 2, 1920 + 1280);
    assert!(dy2 >= 6 && dy2 <= 16);

    // Verify Speaking Delivery toggle is removed (default ON in background),
    // Test AI moved out of Tab 1 into its own tab right above Practice Studio,
    // and Assistants tab provides reusable 1-click launch profiles.
    assert!(!ctrl_html.contains("id=\"realDeliveryTrackRow\""));
    assert!(!ctrl_html.contains("id=\"modePracticeBtn\""));
    assert!(ctrl_html.contains("id=\"tabBtnAssistants\""));
    assert!(ctrl_html.contains("id=\"tab-assistants\""));
    assert!(ctrl_html.contains("id=\"tabBtnDocs\""));
    assert!(ctrl_html.contains("id=\"tab-docs\""));
    assert!(ctrl_html.contains("id=\"docUploadAssistantSelect\""));
    assert!(!ctrl_html.contains("id=\"activeAssistantBanner\""));
    assert!(ctrl_html.contains("id=\"tabBtnTestAi\""));
    assert!(ctrl_html.contains("id=\"tab-testai\""));
    let idx_docs_pane = ctrl_html.find("id=\"tab-docs\"").expect("tab-docs");
    let idx_drop_resume = ctrl_html.find("id=\"resumeDropZone\"").expect("resumeDropZone");
    assert!(idx_docs_pane < idx_drop_resume, "Documents uploader must live inside dedicated Documents tab");
    let idx_test_btn = ctrl_html.find("id=\"tabBtnTestAi\"").expect("tabBtnTestAi");
    let idx_practice_btn = ctrl_html.find("id=\"tabBtnPractice\"").expect("tabBtnPractice");
    assert!(idx_test_btn < idx_practice_btn, "Test AI tab must sit above Practice Studio");
    let idx_company = ctrl_html.find("id=\"companyInput\"").expect("companyInput");
    let idx_jd = ctrl_html.find("id=\"jdInput\"").expect("jdInput");
    let idx_mode = ctrl_html.find("id=\"modeAutoBtn\"").expect("modeAutoBtn");
    assert!(idx_company < idx_mode && idx_jd < idx_mode, "Company/Role/JD must precede answer mode switches");
    assert!(include_str!("models.rs").contains("pub struct AssistantProfile"));
    assert!(include_str!("audio_stt.rs").contains("track_delivery_live: Arc::new(AtomicBool::new(true))"));
}
