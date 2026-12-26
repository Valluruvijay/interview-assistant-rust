mod ai_stream;
mod analytics;
mod audio_stt;
mod cloud_vault;
mod docs_parser;
mod export;
mod kb_db;
mod mobile_mirror;
mod model_catalog;
mod models;
mod rag_engine;
#[cfg(test)]
mod regression_matrix;
mod storage;
mod win32_stealth;

use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Position, Size, State, WindowEvent,
};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_updater::{Update, UpdaterExt};

pub struct PendingUpdateArtifact {
    pub update: Update,
    pub file_path: std::path::PathBuf,
    pub expected_sha256: [u8; 32],
    pub byte_len: u64,
}

pub struct PendingUpdateState {
    pub pending: tokio::sync::Mutex<Option<PendingUpdateArtifact>>,
    pub checking: AtomicBool,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn updates_dir(data_dir: &std::path::Path) -> std::path::PathBuf {
    let dir = data_dir.join("updates");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn cleanup_stale_update_files(data_dir: &std::path::Path) {
    let dir = data_dir.join("updates");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("bin") {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

use ai_stream::{default_model_for, AiOrchestrator, AskQuestionRequest};
use analytics::{
    compute_session_analytics, evaluate_qa_with_ai, generate_mock_question_with_ai,
    generate_practice_deck_with_ai, generate_session_report_with_ai, vision_cache_dir,
    vision_models_status, AnalyticsEngine, MockQuestionPayload, PracticeDeckPayload,
    VideoFrameFeedback, VisionModelsStatus,
};
use audio_stt::{list_audio_devices, AudioSttEngine, SttStatusPayload};
use cloud_vault::{
    delete_cloud_file, list_cloud_files, sync_cloud_files_to_kb, upload_cloud_file_base64,
};
use docs_parser::{decode_base64_payload, parse_reference_bytes, parse_reference_file_path};
use export::{build_session_export_filename, export_session_to_path};
use mobile_mirror::{MobileAction, MobileMirror};
use model_catalog::{
    admin_save_llm_catalog, admin_sync_live_models, get_llm_catalog, refresh_llm_catalog,
};
use models::{
    AppSettings, AudioDeviceList, DeliveryMetrics, DisplayInfo, InterviewSession, MobileMirrorInfo,
    QaAiEvaluation, RagRetrievalOutcome, ReferenceDocSummary, SessionAnalyticsReport,
    SessionQaItem, SessionSummary, StagedScreenshot, VideoBehaviorSummary,
};
use storage::{build_session_name, StorageManager};
use win32_stealth::{
    apply_content_protection, capture_screen_to_jpeg, force_webview_repaint, set_keep_awake,
    set_overlay_no_activate, set_overlay_opacity_and_clickthrough, set_window_content_protection,
    set_window_taskbar_hidden,
};

const CONTROL_IDEAL_WIDTH: f64 = 860.0;
const CONTROL_IDEAL_HEIGHT: f64 = 760.0;

fn apply_control_stealth_state(control: &tauri::WebviewWindow, stealth_enabled: bool) {
    let aff_changed = set_window_content_protection(control, stealth_enabled);
    let style_changed = set_window_taskbar_hidden(control, stealth_enabled);
    if aff_changed || style_changed {
        let _ = control.set_skip_taskbar(stealth_enabled);
        if control.is_visible().unwrap_or(false) {
            force_webview_repaint(control);
            let ctrl_c = control.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                let ctrl_inner = ctrl_c.clone();
                let _ = ctrl_c.run_on_main_thread(move || {
                    if ctrl_inner.is_visible().unwrap_or(false) {
                        force_webview_repaint(&ctrl_inner);
                    }
                });
            });
        }
    }
}

pub struct AppState {
    pub storage: Arc<StorageManager>,
    pub ai: Arc<AiOrchestrator>,
    pub mobile: Arc<MobileMirror>,
    pub audio: Arc<AudioSttEngine>,
    pub analytics: Arc<AnalyticsEngine>,
    pub screenshot_seq: AtomicU64,
    pub session_id: Mutex<u64>,
    pub session_date: Mutex<String>,
    pub overlay_visible: AtomicBool,
    pub overlay_has_cards: AtomicBool,
    pub overlay_collapsed: AtomicBool,
    pub overlay_pre_collapse_bounds: Mutex<(i32, i32, u32, u32)>,
    pub overlay_ghost_hidden: AtomicBool,
    pub overlay_follow_up: AtomicBool,
    pub preferred_ip: Mutex<Option<String>>,
    pub active_practice_question: Mutex<(String, Vec<String>)>,
    pub quota_remaining_secs: Mutex<Option<u64>>,
    pub quota_unlimited: AtomicBool,
    pub quota_exhausted: AtomicBool,
    pub quota_ticker_active: AtomicBool,
    pub quota_last_sync_at: Mutex<Option<std::time::Instant>>,
    pub quota_snapshot: Mutex<Value>,
}

fn quota_exhausted_message(quota: &Value) -> String {
    let is_paid = quota.get("isPaid").and_then(|v| v.as_bool()).unwrap_or(false);
    let plan_name = quota.get("planName").and_then(|v| v.as_str()).unwrap_or("Free");
    if is_paid {
        format!("Your {} plan balance is used up (0:00 remaining). Purchase more hours or contact support.", plan_name)
    } else {
        "Daily 10-minute free limit reached for today. Resets at 00:00 UTC.".to_string()
    }
}

fn apply_quota_state(app: &AppHandle, state: &AppState, quota: &Value) {
    if !quota.is_object() {
        return;
    }
    let unlimited = quota.get("unlimited").and_then(|v| v.as_bool()).unwrap_or(false);
    let exhausted = if unlimited {
        false
    } else {
        quota.get("exhausted").and_then(|v| v.as_bool()).unwrap_or(false)
    };
    let remaining = if unlimited {
        None
    } else {
        quota.get("remainingSeconds").and_then(|v| v.as_u64())
    };
    state.quota_unlimited.store(unlimited, Ordering::Relaxed);
    state.quota_exhausted.store(exhausted, Ordering::Relaxed);
    if let Ok(mut g) = state.quota_remaining_secs.lock() {
        *g = remaining;
    }
    if let Ok(mut snap) = state.quota_snapshot.lock() {
        *snap = quota.clone();
    }
    let _ = app.emit("quota-updated", quota);
}

fn build_quota_tick_payload(state: &AppState, remaining: Option<u64>, running: bool, elapsed: u64) -> Value {
    let mut snap = state
        .quota_snapshot
        .lock()
        .ok()
        .map(|g| g.clone())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({
            "planId": "free",
            "planName": "Free",
            "isPaid": false,
            "neverExpires": false,
            "limitSeconds": 600,
            "purchasedSeconds": 0,
            "usedSeconds": 0,
            "remainingSeconds": remaining.unwrap_or(600),
            "unlimited": state.quota_unlimited.load(Ordering::Relaxed),
            "exhausted": state.quota_exhausted.load(Ordering::Relaxed)
        }));
    if let Some(obj) = snap.as_object_mut() {
        if let Some(rem) = remaining {
            obj.insert("remainingSeconds".to_string(), json!(rem));
            obj.insert("exhausted".to_string(), json!(rem == 0));
        }
        if running && elapsed > 0 {
            let base_used = obj.get("usedSeconds").and_then(|v| v.as_u64()).unwrap_or(0);
            let lim = obj.get("limitSeconds").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
            obj.insert("usedSeconds".to_string(), json!(base_used.saturating_add(elapsed).min(lim)));
        }
        obj.insert("running".to_string(), json!(running));
    }
    snap
}

async fn flush_quota_usage(app: &AppHandle, state: &AppState, stopping: bool) -> bool {
    let elapsed_secs = state
        .quota_last_sync_at
        .lock()
        .ok()
        .and_then(|mut g| {
            let started = *g;
            if stopping {
                *g = None;
            } else if started.is_some() {
                *g = Some(std::time::Instant::now());
            }
            started.map(|t| t.elapsed().as_secs())
        })
        .unwrap_or(0);

    let s = state.storage.get_settings();
    if s.is_admin || s.auth_session_token.trim().is_empty() || elapsed_secs == 0 {
        if stopping {
            let rem = state.quota_remaining_secs.lock().ok().and_then(|g| *g);
            let _ = app.emit("quota-tick", build_quota_tick_payload(state, rem, false, 0));
        }
        return false;
    }

    let portal = s.auth_portal_url.trim().trim_end_matches('/').to_string();
    let url = format!("{portal}/api/desktop/usage");
    let send_secs = elapsed_secs.min(300);
    let mut exhausted = false;
    if let Ok(r) = state
        .ai
        .http
        .post(&url)
        .bearer_auth(s.auth_session_token.trim())
        .json(&json!({ "seconds": send_secs }))
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await
    {
        if r.status().is_success() {
            if let Ok(body) = r.json::<Value>().await {
                if let Some(q) = body.get("quota") {
                    apply_quota_state(app, state, q);
                    exhausted = q.get("exhausted").and_then(|v| v.as_bool()).unwrap_or(false)
                        && !q.get("unlimited").and_then(|v| v.as_bool()).unwrap_or(false);
                }
            }
        }
    } else {
        // Optimistically update local remaining time if momentarily offline
        if let Ok(mut g) = state.quota_remaining_secs.lock() {
            if let Some(rem) = *g {
                let next = rem.saturating_sub(send_secs);
                *g = Some(next);
                if next == 0 {
                    exhausted = true;
                    state.quota_exhausted.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    if stopping {
        let rem = state.quota_remaining_secs.lock().ok().and_then(|g| *g);
        let _ = app.emit("quota-tick", build_quota_tick_payload(state, rem, false, 0));
    }
    exhausted
}

fn spawn_daily_quota_ticker(app: AppHandle) {
    let st = app.state::<AppState>();
    if let Ok(mut g) = st.quota_last_sync_at.lock() {
        *g = Some(std::time::Instant::now());
    }
    if st
        .quota_ticker_active
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    tauri::async_runtime::spawn(async move {
        // Emit immediate running tick so countdown starts visibly right away
        {
            let state = app.state::<AppState>();
            let rem = state.quota_remaining_secs.lock().ok().and_then(|g| *g);
            let _ = app.emit("quota-tick", build_quota_tick_payload(&state, rem, true, 0));
        }
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let state = app.state::<AppState>();
            if !state.audio.is_listening() {
                let _ = flush_quota_usage(&app, &state, true).await;
                state.quota_ticker_active.store(false, Ordering::SeqCst);
                break;
            }
            let s = state.storage.get_settings();
            if s.is_admin || s.auth_session_token.trim().is_empty() {
                if let Ok(mut g) = state.quota_last_sync_at.lock() {
                    *g = None;
                }
                state.quota_ticker_active.store(false, Ordering::SeqCst);
                break;
            }
            let elapsed = state
                .quota_last_sync_at
                .lock()
                .ok()
                .and_then(|g| g.map(|t| t.elapsed().as_secs()))
                .unwrap_or(0);
            let base_rem = state.quota_remaining_secs.lock().ok().and_then(|g| *g);
            let local_rem = base_rem.map(|r| r.saturating_sub(elapsed));
            let _ = app.emit("quota-tick", build_quota_tick_payload(&state, local_rem, true, elapsed));

            let should_sync = elapsed >= 15 || local_rem == Some(0);
            if should_sync {
                let exhausted = flush_quota_usage(&app, &state, false).await;
                if exhausted {
                    let msg = state
                        .quota_snapshot
                        .lock()
                        .ok()
                        .map(|snap| quota_exhausted_message(&snap))
                        .unwrap_or_else(|| "Daily 10-minute free limit reached for today. Resets at 00:00 UTC.".to_string());
                    let _ = app.emit("quota-exhausted", json!({ "message": msg }));
                    finish_interview_session(&app, &state).await;
                    state.quota_ticker_active.store(false, Ordering::SeqCst);
                    break;
                }
            }
        }
    });
}

pub(crate) fn compute_next_session_id(prev_id: u64, now_ms: i64) -> u64 {
    let floor = now_ms.max(1) as u64;
    prev_id.saturating_add(1).max(floor)
}

impl AppState {
    fn current_session_meta(&self) -> (u64, String) {
        let id = self.session_id.lock().map(|g| *g).unwrap_or(1);
        let dt = self
            .session_date
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Utc::now().to_rfc3339());
        (id, dt)
    }

    fn rotate_session(&self, company: &str) -> (u64, u64, String, String) {
        let now_ms = Utc::now().timestamp_millis();
        let (prev_id, next_id) = if let Ok(mut id_g) = self.session_id.lock() {
            let prev = *id_g;
            let next = compute_next_session_id(prev, now_ms);
            *id_g = next;
            (prev, next)
        } else {
            let next = compute_next_session_id(0, now_ms);
            (0, next)
        };
        let next_date = Utc::now().to_rfc3339();
        if let Ok(mut dt_g) = self.session_date.lock() {
            *dt_g = next_date.clone();
        }
        let next_name = build_session_name(company, &next_date);
        (prev_id, next_id, next_date, next_name)
    }

    fn refresh_session_start_if_empty(&self) {
        let sid = self.session_id.lock().map(|g| *g).unwrap_or(1);
        if self.storage.get_session_qa_by_id(sid).is_empty() {
            if let Ok(mut dt_g) = self.session_date.lock() {
                *dt_g = Utc::now().to_rfc3339();
            }
        }
    }

    fn preferred_ip_opt(&self) -> Option<String> {
        self.preferred_ip.lock().ok().and_then(|g| g.clone())
    }
}

fn sync_mobile_settings(state: &AppState, s: &AppSettings) {
    let prov = if s.provider == "zai" {
        "cerebras"
    } else if s.provider.is_empty() {
        "chatgpt"
    } else {
        s.provider.as_str()
    };
    let model = default_model_for(s, prov);
    state.mobile.update_state_patch(json!({
        "autoSend": s.auto_send,
        "micListening": state.audio.is_listening(),
        "overlayVisible": state.overlay_visible.load(Ordering::Relaxed),
        "followUp": state.overlay_follow_up.load(Ordering::Relaxed),
        "model": {
            "provider": prov,
            "model": model
        }
    }));
}

fn apply_overlay_win32_state(app: &AppHandle, state: &AppState, s: &AppSettings) {
    if let Some(overlay) = app.get_webview_window("overlay") {
        apply_content_protection(&overlay);
        // Fixed backend stealth defaults: never steal focus; click-through disabled (ghost hide still uses Ctrl+Shift+H).
        set_overlay_no_activate(&overlay, true);
        let ghost = state.overlay_ghost_hidden.load(Ordering::Relaxed);
        let effective_opacity = if ghost { 0.0 } else { s.opacity };
        set_overlay_opacity_and_clickthrough(&overlay, effective_opacity, ghost);
    }
    if let Some(control) = app.get_webview_window("control") {
        apply_control_stealth_state(&control, s.app_stealth_enabled);
    }
}

fn trigger_ai_ask(
    app: AppHandle,
    state_storage: Arc<StorageManager>,
    state_ai: Arc<AiOrchestrator>,
    state_mobile: Arc<MobileMirror>,
    state_audio: Arc<AudioSttEngine>,
    session_id: u64,
    session_date: String,
    mut req: AskQuestionRequest,
) {
    // Automatically attach staged screenshots if caller didn't pass explicit images
    if req.screenshots.is_empty() && state_mobile.get_staged_count() > 0 {
        let shots = state_mobile.consume_staged_screenshots();
        if let Some(first) = shots.first() {
            req.screenshot_path = Some(first.file_path.clone());
        }
        req.screenshots = shots.into_iter().map(|s| s.data_uri).collect();
        let _ = app.emit("staged-screenshots-cleared", json!({}));
    }

    state_audio.clear_turn_and_pending(&app, &state_mobile);

    if let Some(st) = app.try_state::<AppState>() {
        st.overlay_has_cards.store(true, Ordering::Relaxed);
        if !st.overlay_ghost_hidden.load(Ordering::Relaxed) {
            if st.overlay_collapsed.load(Ordering::Relaxed) {
                let _ = set_overlay_dot_mode(&app, &st, false);
            } else if !st.overlay_visible.load(Ordering::Relaxed) {
                toggle_overlay_visibility_impl(&app, &st, Some(true));
            }
        }
    }

    tauri::async_runtime::spawn(async move {
        state_ai
            .ask_question(app, state_storage, state_mobile, req, session_id, session_date)
            .await;
    });
}

fn do_capture_and_stage(
    app: AppHandle,
    storage: Arc<StorageManager>,
    mobile: Arc<MobileMirror>,
    audio: Arc<AudioSttEngine>,
    seq: u64,
    open_pending: bool,
) -> tauri::async_runtime::JoinHandle<Result<StagedScreenshot, String>> {
    tauri::async_runtime::spawn(async move {
        let dir = storage.screenshots_dir.clone();
        let shot = tokio::task::spawn_blocking(move || capture_screen_to_jpeg(&dir, seq))
            .await
            .map_err(|e| e.to_string())??;

        let list = mobile.on_staged_screenshot(shot.clone());
        let _ = app.emit(
            "screenshot-staged",
            json!({ "count": list.len(), "latest": shot, "shots": list }),
        );
        if open_pending {
            audio.ensure_pending_for_staged(&app, &mobile);
            if let Some(st) = app.try_state::<AppState>() {
                if !st.overlay_visible.load(Ordering::Relaxed)
                    && !st.overlay_ghost_hidden.load(Ordering::Relaxed)
                {
                    toggle_overlay_visibility_impl(&app, &st, Some(true));
                }
            }
        }
        Ok(shot)
    })
}

fn nudge_overlay_position(app: &AppHandle, storage: &StorageManager, dx: i32, dy: i32) {
    let Some(overlay) = app.get_webview_window("overlay") else {
        return;
    };
    if let Ok(pos) = overlay.outer_position() {
        let nx = pos.x + dx;
        let ny = pos.y + dy;
        let _ = overlay.set_position(Position::Physical(PhysicalPosition::new(nx, ny)));
        let _ = storage.update_settings_patch(json!({ "overlayX": nx, "overlayY": ny }));
    }
}

fn hide_control_window(app: &AppHandle) {
    if let Some(ctrl) = app.get_webview_window("control") {
        set_window_taskbar_hidden(&ctrl, true);
        let _ = ctrl.set_skip_taskbar(true);
        let _ = ctrl.hide();
        let _ = app.emit("control-visibility-changed", json!({ "visible": false }));
    }
}

pub(crate) fn compute_work_area_fit(
    work_x: i32,
    work_y: i32,
    work_w: u32,
    work_h: u32,
    scale: f64,
    ideal_logical_w: f64,
    ideal_logical_h: f64,
) -> (i32, i32, u32, u32) {
    let sc = scale.max(1.0);
    let avail_w = (work_w as f64).max(360.0);
    let avail_h = (work_h as f64).max(360.0);
    let max_w = (avail_w - 16.0 * sc).max(320.0);
    let max_h = (avail_h - 14.0 * sc).max(320.0);
    let w = (ideal_logical_w * sc).min(max_w).round() as u32;
    let target_h = (ideal_logical_h * sc).min((avail_h * 0.92).floor()).min(max_h);
    let h = target_h.max(360.0_f64.min(max_h)).round() as u32;
    let x = work_x + ((work_w as i32 - w as i32) / 2).max(0);
    let y = work_y + ((work_h as i32 - h as i32) / 2).max(0);
    (x, y, w, h)
}

fn fit_window_to_work_area(win: &tauri::WebviewWindow, ideal_logical_w: f64, ideal_logical_h: f64) {
    let Some(mon) = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten())
        .or_else(|| win.available_monitors().ok().and_then(|v| v.into_iter().next()))
    else {
        return;
    };
    let wa = mon.work_area();
    let sc = mon.scale_factor();
    let (x, y, w, h) = compute_work_area_fit(
        wa.position.x,
        wa.position.y,
        wa.size.width,
        wa.size.height,
        sc,
        ideal_logical_w,
        ideal_logical_h,
    );
    let _ = win.set_size(Size::Physical(PhysicalSize::new(w, h)));
    let _ = win.set_position(Position::Physical(PhysicalPosition::new(x, y)));
}

fn ensure_window_inside_work_area(win: &tauri::WebviewWindow) {
    let Some(mon) = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten())
    else {
        return;
    };
    let wa = mon.work_area();
    let Ok(pos) = win.outer_position() else { return };
    let Ok(sz) = win.outer_size() else { return };
    let wa_right = wa.position.x + wa.size.width as i32;
    let wa_bottom = wa.position.y + wa.size.height as i32;
    let overflows = pos.x < wa.position.x
        || pos.y < wa.position.y
        || (pos.x + sz.width as i32) > wa_right
        || (pos.y + sz.height as i32) > wa_bottom;
    if overflows {
        let clamped_w = sz.width.min(wa.size.width.saturating_sub(16).max(320));
        let clamped_h = sz.height.min(wa.size.height.saturating_sub(14).max(320));
        let nx = pos
            .x
            .clamp(wa.position.x, (wa_right - clamped_w as i32).max(wa.position.x));
        let ny = pos
            .y
            .clamp(wa.position.y, (wa_bottom - clamped_h as i32).max(wa.position.y));
        if clamped_w != sz.width || clamped_h != sz.height {
            let _ = win.set_size(Size::Physical(PhysicalSize::new(clamped_w, clamped_h)));
        }
        let _ = win.set_position(Position::Physical(PhysicalPosition::new(nx, ny)));
    }
}

fn anchor_control_top_center(win: &tauri::WebviewWindow) {
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten())
        .or_else(|| win.available_monitors().ok().and_then(|v| v.into_iter().next()));
    if let Some(m) = monitor {
        let wa = m.work_area();
        let sz = win.outer_size().unwrap_or(PhysicalSize::new(500, 640));
        let sc = m.scale_factor().max(1.0);
        let nx = wa.position.x + ((wa.size.width as i32 - sz.width as i32) / 2);
        let ny = wa.position.y + (8.0 * sc).round() as i32;
        let _ = win.set_position(Position::Physical(PhysicalPosition::new(nx, ny)));
    }
}

fn show_control_window(app: &AppHandle) {
    if let Some(ctrl) = app.get_webview_window("control") {
        let st = app.state::<AppState>();
        if st.overlay_collapsed.load(Ordering::Relaxed) {
            if let Some(ov) = app.get_webview_window("overlay") {
                let _ = ov.hide();
            }
            st.overlay_visible.store(false, Ordering::Relaxed);
            let _ = app.emit("overlay-visibility-changed", json!({ "visible": false }));
        }
        let app_stealth = st.storage.get_settings().app_stealth_enabled;
        let _ = ctrl.hide();
        let _ = ctrl.unminimize();
        fit_window_to_work_area(&ctrl, CONTROL_IDEAL_WIDTH, CONTROL_IDEAL_HEIGHT);
        anchor_control_top_center(&ctrl);
        let _ = ctrl.show();
        apply_control_stealth_state(&ctrl, app_stealth);
        let _ = ctrl.set_focus();
        let _ = app.emit("control-visibility-changed", json!({ "visible": true }));
    }
}

fn open_card_from_logo(app: &AppHandle, state: &AppState) {
    let active_session = state.audio.is_listening()
        || state.audio.is_mock_mode()
        || state.overlay_has_cards.load(Ordering::Relaxed);
    if active_session {
        let _ = set_overlay_dot_mode(app, state, false);
        toggle_overlay_visibility_impl(app, state, Some(true));
    } else {
        show_control_window(app);
    }
}

fn toggle_overlay_visibility_impl(app: &AppHandle, state: &AppState, show_opt: Option<bool>) -> bool {
    let Some(overlay) = app.get_webview_window("overlay") else {
        return false;
    };
    let next = show_opt.unwrap_or_else(|| !state.overlay_visible.load(Ordering::Relaxed));
    state.overlay_visible.store(next, Ordering::Relaxed);
    let s = state.storage.get_settings();
    if next {
        let _ = overlay.set_skip_taskbar(true);
        set_window_taskbar_hidden(&overlay, true);
        let _ = overlay.show();
        state.overlay_ghost_hidden.store(false, Ordering::Relaxed);
        apply_overlay_win32_state(app, state, &s);
    } else {
        let _ = overlay.hide();
    }
    sync_mobile_settings(state, &s);
    let _ = app.emit("overlay-visibility-changed", json!({ "visible": next }));
    next
}

// ── Tauri Commands ─────────────────────────────────────────────────────────────

#[tauri::command]
fn get_settings(state: State<AppState>) -> AppSettings {
    state.storage.get_settings()
}

#[tauri::command]
fn import_electron_api_keys(app: AppHandle, state: State<AppState>) -> Result<Value, String> {
    let (updated, imported) = state.storage.import_api_keys_from_electron()?;
    state.ai.warm_provider(&updated.provider);
    sync_mobile_settings(&state, &updated);
    let _ = app.emit("settings-updated", &updated);
    Ok(json!({ "settings": updated, "imported": imported }))
}

#[tauri::command]
fn update_settings(
    app: AppHandle,
    state: State<AppState>,
    patch: Value,
) -> Result<AppSettings, String> {
    let prev = state.storage.get_settings();
    let updated = state.storage.update_settings_patch(patch)?;
    if prev.provider != updated.provider {
        state.ai.warm_provider(&updated.provider);
    }
    apply_overlay_win32_state(&app, &state, &updated);
    sync_mobile_settings(&state, &updated);
    let _ = app.emit("settings-updated", &updated);

    let audio_route_changed = prev.practice_mode != updated.practice_mode
        || prev.selected_mic_device_id != updated.selected_mic_device_id
        || prev.selected_sys_device_id != updated.selected_sys_device_id
        || prev.stt_engine != updated.stt_engine;
    if audio_route_changed && state.audio.is_listening() {
        let app_c = app.clone();
        let storage_c = Arc::clone(&state.storage);
        let mobile_c = Arc::clone(&state.mobile);
        let audio_c = Arc::clone(&state.audio);
        tauri::async_runtime::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = audio_c.start_listening(app_c, storage_c, mobile_c);
            })
            .await;
        });
    }
    Ok(updated)
}

#[tauri::command]
fn get_system_prompt_preview(state: State<AppState>) -> String {
    let settings = state.storage.get_settings();
    let resume_ctx = state
        .storage
        .resume_docs
        .lock()
        .map(|d| docs_parser::build_resume_context(&d, ""))
        .unwrap_or_default();
    ai_stream::build_system_prompt(&settings, &resume_ctx)
}

#[tauri::command]
fn list_displays(app: AppHandle) -> Result<Vec<DisplayInfo>, String> {
    let win = app
        .get_webview_window("control")
        .or_else(|| app.get_webview_window("overlay"))
        .ok_or_else(|| "No window handle available".to_string())?;
    let monitors = win.available_monitors().map_err(|e| e.to_string())?;
    let out = monitors
        .into_iter()
        .enumerate()
        .map(|(index, m)| {
            let pos = m.position();
            let sz = m.size();
            let label = m
                .name()
                .map(|n| format!("Display {} ({})", index + 1, n))
                .unwrap_or_else(|| format!("Display {} ({}x{})", index + 1, sz.width, sz.height));
            DisplayInfo {
                index,
                label,
                x: pos.x,
                y: pos.y,
                width: sz.width,
                height: sz.height,
            }
        })
        .collect();
    Ok(out)
}

#[tauri::command]
fn move_overlay_to_display(
    app: AppHandle,
    state: State<AppState>,
    display_index: usize,
) -> Result<AppSettings, String> {
    let overlay = app
        .get_webview_window("overlay")
        .ok_or_else(|| "Overlay window not found".to_string())?;
    let monitors = overlay.available_monitors().map_err(|e| e.to_string())?;
    let target = monitors
        .get(display_index)
        .ok_or_else(|| "Selected display not found".to_string())?;
    let mpos = target.position();
    let msz = target.size();
    let cur_sz = overlay
        .outer_size()
        .unwrap_or(PhysicalSize::new(480, 580));
    let nx = mpos.x + (msz.width as i32 - cur_sz.width as i32).max(20) / 2;
    let ny = mpos.y + 42;
    overlay
        .set_position(Position::Physical(PhysicalPosition::new(nx, ny)))
        .map_err(|e| e.to_string())?;
    apply_content_protection(&overlay);
    let updated = state
        .storage
        .update_settings_patch(json!({ "overlayX": nx, "overlayY": ny }))?;
    let _ = app.emit("settings-updated", &updated);
    Ok(updated)
}

pub(crate) fn compute_webcam_dot_bounds(
    mx: i32,
    my: i32,
    mw: u32,
    scale: f64,
) -> (i32, i32, u32, u32) {
    let sc = scale.max(1.0);
    let size = (52.0 * sc).round().clamp(44.0, 96.0) as u32;
    let nx = mx + ((mw as i32 - size as i32) / 2);
    let ny = my + (6.0 * sc).round() as i32;
    (nx, ny, size, size)
}

pub(crate) fn compute_webcam_snap_bounds(
    mx: i32,
    my: i32,
    mw: u32,
    mh: u32,
    scale: f64,
) -> (i32, i32, u32, u32) {
    let sc = scale.max(1.0);
    let strip_w = ((mw as f64) * 0.56)
        .round()
        .clamp(520.0 * sc, (860.0 * sc).min(mw as f64 - 24.0 * sc))
        .max(360.0) as u32;
    let strip_h = ((mh as f64) * 0.27)
        .round()
        .clamp(210.0 * sc, (320.0 * sc).min(mh as f64 * 0.45))
        .max(180.0) as u32;
    let nx = mx + ((mw as i32 - strip_w as i32) / 2);
    let ny = my + (10.0 * sc).round() as i32;
    (nx, ny, strip_w, strip_h)
}

#[tauri::command]
fn snap_overlay_webcam(app: AppHandle, state: State<AppState>) -> Result<AppSettings, String> {
    let overlay = app
        .get_webview_window("overlay")
        .ok_or_else(|| "Overlay window not found".to_string())?;
    let monitor = overlay
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| overlay.primary_monitor().ok().flatten())
        .or_else(|| overlay.available_monitors().ok().and_then(|v| v.into_iter().next()))
        .ok_or_else(|| "No active monitor found".to_string())?;
    let mpos = monitor.position();
    let msz = monitor.size();
    let scale = monitor.scale_factor();
    let (nx, ny, strip_w, strip_h) =
        compute_webcam_snap_bounds(mpos.x, mpos.y, msz.width, msz.height, scale);

    state.overlay_collapsed.store(false, Ordering::Relaxed);
    let _ = overlay.set_resizable(true);
    overlay
        .set_size(Size::Physical(PhysicalSize::new(strip_w, strip_h)))
        .map_err(|e| e.to_string())?;
    overlay
        .set_position(Position::Physical(PhysicalPosition::new(nx, ny)))
        .map_err(|e| e.to_string())?;
    apply_content_protection(&overlay);
    let _ = app.emit("overlay-collapsed", json!({ "collapsed": false }));
    let updated = state.storage.update_settings_patch(json!({
        "overlayX": nx,
        "overlayY": ny,
        "overlayWidth": strip_w,
        "overlayHeight": strip_h
    }))?;
    let _ = app.emit("settings-updated", &updated);
    Ok(updated)
}

#[tauri::command]
fn save_overlay_bounds(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    let Some(overlay) = app.get_webview_window("overlay") else {
        return Ok(());
    };
    let pos = overlay.outer_position().map_err(|e| e.to_string())?;
    let sz = overlay.outer_size().map_err(|e| e.to_string())?;
    if state.overlay_collapsed.load(Ordering::Relaxed) {
        return Ok(());
    }
    let _ = state.storage.update_settings_patch(json!({
        "overlayX": pos.x,
        "overlayY": pos.y,
        "overlayWidth": sz.width,
        "overlayHeight": sz.height
    }))?;
    Ok(())
}

#[tauri::command]
fn show_overlay(app: AppHandle, state: State<AppState>) -> bool {
    let s = state.storage.get_settings();
    if let Some(msg) = crate::model_catalog::selected_model_lock_error(&s) {
        let _ = app.emit("ai-status", &msg);
        return false;
    }
    if state.overlay_collapsed.load(Ordering::Relaxed) {
        let _ = set_overlay_dot_mode(&app, &state, false);
    }
    toggle_overlay_visibility_impl(&app, &state, Some(true))
}

#[tauri::command]
fn hide_overlay(app: AppHandle, state: State<AppState>) -> bool {
    toggle_overlay_visibility_impl(&app, &state, Some(false))
}

#[tauri::command]
fn toggle_overlay(app: AppHandle, state: State<AppState>) -> bool {
    let is_vis = state.overlay_visible.load(Ordering::Relaxed);
    if !is_vis {
        let s = state.storage.get_settings();
        if let Some(msg) = crate::model_catalog::selected_model_lock_error(&s) {
            let _ = app.emit("ai-status", &msg);
            return false;
        }
    }
    if !is_vis && state.overlay_collapsed.load(Ordering::Relaxed) {
        let _ = set_overlay_dot_mode(&app, &state, false);
        return toggle_overlay_visibility_impl(&app, &state, Some(true));
    }
    toggle_overlay_visibility_impl(&app, &state, None)
}

#[tauri::command]
fn set_overlay_interactive(app: AppHandle, _state: State<AppState>, interactive: bool) {
    let Some(overlay) = app.get_webview_window("overlay") else {
        return;
    };
    if interactive {
        set_overlay_no_activate(&overlay, false);
        let _ = overlay.set_focus();
    } else {
        set_overlay_no_activate(&overlay, true);
    }
}

fn set_overlay_dot_mode(
    app: &AppHandle,
    state: &AppState,
    enter_dot: bool,
) -> Result<bool, String> {
    let overlay = app
        .get_webview_window("overlay")
        .ok_or_else(|| "Overlay window missing".to_string())?;
    let cur = state.overlay_collapsed.load(Ordering::Relaxed);
    if enter_dot {
        // Always hide Control before early-return so clicking ↑ from Control ALWAYS folds into the round Logo
        hide_control_window(app);
    }
    if enter_dot == cur {
        if enter_dot && !state.overlay_visible.load(Ordering::Relaxed) {
            let monitor = overlay
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| overlay.primary_monitor().ok().flatten())
                .or_else(|| overlay.available_monitors().ok().and_then(|v| v.into_iter().next()));
            if let Some(m) = monitor {
                let mp = m.position();
                let ms = m.size();
                let (nx, ny, dot_w, dot_h) =
                    compute_webcam_dot_bounds(mp.x, mp.y, ms.width, m.scale_factor());
                let _ = overlay.set_resizable(false);
                let _ = overlay.set_size(Size::Physical(PhysicalSize::new(dot_w, dot_h)));
                let _ = overlay.set_position(Position::Physical(PhysicalPosition::new(nx, ny)));
            }
            let _ = overlay.set_skip_taskbar(true);
            set_window_taskbar_hidden(&overlay, true);
            let _ = overlay.show();
            state.overlay_visible.store(true, Ordering::Relaxed);
            state.overlay_ghost_hidden.store(false, Ordering::Relaxed);
            let s = state.storage.get_settings();
            apply_overlay_win32_state(app, state, &s);
            let _ = app.emit("overlay-visibility-changed", json!({ "visible": true }));
            let _ = app.emit("overlay-collapsed", json!({ "collapsed": true }));
        }
        return Ok(cur);
    }

    if enter_dot {
        let pos = overlay.outer_position().unwrap_or(PhysicalPosition::new(100, 60));
        let sz = overlay.outer_size().unwrap_or(PhysicalSize::new(480, 580));
        if sz.width >= 200 && sz.height >= 160 {
            if let Ok(mut b) = state.overlay_pre_collapse_bounds.lock() {
                *b = (pos.x, pos.y, sz.width, sz.height);
            }
        }
        let monitor = overlay
            .current_monitor()
            .ok()
            .flatten()
            .or_else(|| overlay.primary_monitor().ok().flatten())
            .or_else(|| overlay.available_monitors().ok().and_then(|v| v.into_iter().next()));
        let (nx, ny, dot_w, dot_h) = if let Some(m) = monitor {
            let mp = m.position();
            let ms = m.size();
            compute_webcam_dot_bounds(mp.x, mp.y, ms.width, m.scale_factor())
        } else {
            (pos.x, 6, 44, 44)
        };
        state.overlay_collapsed.store(true, Ordering::Relaxed);
        state.overlay_visible.store(true, Ordering::Relaxed);
        hide_control_window(app);
        let _ = overlay.set_skip_taskbar(true);
        set_window_taskbar_hidden(&overlay, true);
        let _ = overlay.set_resizable(false);
        let _ = overlay.set_size(Size::Physical(PhysicalSize::new(dot_w, dot_h)));
        let _ = overlay.set_position(Position::Physical(PhysicalPosition::new(nx, ny)));
        let _ = overlay.show();
        state.overlay_ghost_hidden.store(false, Ordering::Relaxed);
        let s = state.storage.get_settings();
        apply_overlay_win32_state(app, state, &s);
        let _ = app.emit("overlay-visibility-changed", json!({ "visible": true }));
    } else {
        let (ox, oy, ow, oh) = state
            .overlay_pre_collapse_bounds
            .lock()
            .map(|b| *b)
            .unwrap_or((100, 60, 480, 580));
        state.overlay_collapsed.store(false, Ordering::Relaxed);
        let _ = overlay.set_resizable(true);
        let _ = overlay.set_size(Size::Physical(PhysicalSize::new(ow.max(360), oh.max(240))));
        let _ = overlay.set_position(Position::Physical(PhysicalPosition::new(ox, oy)));
        ensure_window_inside_work_area(&overlay);
        let s = state.storage.get_settings();
        apply_overlay_win32_state(app, state, &s);
    }
    let _ = app.emit("overlay-collapsed", json!({ "collapsed": enter_dot }));
    Ok(enter_dot)
}

#[tauri::command]
fn toggle_overlay_collapse(app: AppHandle, state: State<AppState>) -> Result<bool, String> {
    let next = !state.overlay_collapsed.load(Ordering::Relaxed);
    set_overlay_dot_mode(&app, &state, next)
}

#[tauri::command]
fn expand_overlay_from_dot(app: AppHandle, state: State<AppState>) -> bool {
    if state.overlay_ghost_hidden.load(Ordering::Relaxed) {
        return false;
    }
    if state.overlay_collapsed.load(Ordering::Relaxed) {
        let _ = set_overlay_dot_mode(&app, &state, false);
        return true;
    }
    false
}

#[tauri::command]
fn minimize_to_logo(app: AppHandle, state: State<AppState>) -> Result<bool, String> {
    set_overlay_dot_mode(&app, &state, true)
}

#[tauri::command]
fn on_logo_clicked(app: AppHandle, state: State<AppState>) {
    open_card_from_logo(&app, &state);
}

#[tauri::command]
fn get_overlay_collapsed_state(state: State<AppState>) -> bool {
    state.overlay_collapsed.load(Ordering::Relaxed)
}

fn open_url_in_system_browser(url: &str) {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return;
    }
    #[cfg(test)]
    {
        let _ = trimmed;
        return;
    }
    #[cfg(not(test))]
    {
        #[cfg(windows)]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

            // Use ShellExecuteW directly so cmd.exe never splits OAuth query strings at '&'.
            let verb: Vec<u16> = OsStr::new("open").encode_wide().chain(std::iter::once(0)).collect();
            let target: Vec<u16> = OsStr::new(trimmed).encode_wide().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = ShellExecuteW(
                    None,
                    PCWSTR(verb.as_ptr()),
                    PCWSTR(target.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(trimmed).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
        }
    }
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut it = pair.splitn(2, '=');
        let k = it.next().unwrap_or("");
        let v = it.next().unwrap_or("").replace('+', " ");
        let dk = urlencoding::decode(k).map(|s| s.into_owned()).unwrap_or_else(|_| k.to_string());
        let dv = urlencoding::decode(&v).map(|s| s.into_owned()).unwrap_or(v);
        map.insert(dk, dv);
    }
    map
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err("Only http/https URLs are allowed.".to_string());
    }
    open_url_in_system_browser(trimmed);
    Ok(())
}

async fn mint_dashboard_handoff_url(client: &reqwest::Client, portal: &str, token: &str) -> Option<String> {
    let base = portal.trim().trim_end_matches('/');
    let tok = token.trim();
    if tok.is_empty() || !(base.starts_with("http://") || base.starts_with("https://")) {
        return None;
    }
    let endpoint = format!("{base}/api/desktop/dashboard-link");
    let res = client
        .post(&endpoint)
        .bearer_auth(tok)
        .timeout(std::time::Duration::from_secs(4))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let body = res.json::<Value>().await.ok()?;
    let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url.to_string())
    } else {
        None
    }
}

#[tauri::command]
async fn open_web_dashboard(state: State<'_, AppState>) -> Result<String, String> {
    let s = state.storage.get_settings();
    let portal = s.auth_portal_url.trim().trim_end_matches('/').to_string();
    let fallback = format!("{portal}/dashboard");
    let target = mint_dashboard_handoff_url(&state.ai.http, &portal, &s.auth_session_token)
        .await
        .unwrap_or(fallback);
    if target.starts_with("http://") || target.starts_with("https://") {
        open_url_in_system_browser(&target);
    }
    Ok(target)
}

#[tauri::command]
async fn start_desktop_oauth_login(
    app: AppHandle,
    state: State<'_, AppState>,
    provider: String,
    reconsent: Option<bool>,
) -> Result<Value, String> {
    use rand::RngCore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let prov = provider.trim().to_lowercase();
    if prov != "google" && prov != "github" && prov != "email-login" && prov != "email-signup" {
        return Err("Provider must be 'google', 'github', 'email-login', or 'email-signup'.".to_string());
    }
    let portal = state
        .storage
        .get_settings()
        .auth_portal_url
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !(portal.starts_with("http://") || portal.starts_with("https://")) {
        return Err("Set your Auth Portal URL (http:// or https://) first in Look & History.".to_string());
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Failed opening localhost callback port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();

    let mut nonce_bytes = [0u8; 18];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce: String = nonce_bytes.iter().map(|b| format!("{b:02x}")).collect();

    let extra_prompt = if reconsent.unwrap_or(false) { "&reconsent=1" } else { "" };
    let auth_url = match prov.as_str() {
        "email-login" => format!("{portal}/login?flow=desktop&desktop_port={port}&desktop_state={nonce}"),
        "email-signup" => format!("{portal}/signup?flow=desktop&desktop_port={port}&desktop_state={nonce}"),
        _ => format!("{portal}/auth/{prov}?flow=desktop&desktop_port={port}&desktop_state={nonce}{extra_prompt}"),
    };
    open_url_in_system_browser(&auth_url);

    let accept_res = tokio::time::timeout(std::time::Duration::from_secs(180), listener.accept())
        .await
        .map_err(|_| "Timed out waiting for browser sign-in (3 minutes).".to_string())?
        .map_err(|e| format!("Callback accept failed: {e}"))?;
    let (mut sock, _) = accept_res;

    let mut buf = vec![0u8; 8192];
    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
    let req_line = String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let target = req_line.split_whitespace().nth(1).unwrap_or("/");
    let query = target.splitn(2, '?').nth(1).unwrap_or("");
    let params = parse_query_params(query);

    let send_resp = |msg: &str, ok: bool| -> Vec<u8> {
        let color = if ok { "#10b981" } else { "#ef4444" };
        let html = format!(
            "<!DOCTYPE html><html><head><meta charset='utf-8'><title>Talently AI</title></head>\
             <body style='background:#070a10;color:#f1f5f9;font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0'>\
             <div style='background:#111927;border:1px solid {color};border-radius:14px;padding:28px;max-width:420px;text-align:center'>\
             <h2 style='margin:0 0 10px'>Talently AI</h2><p style='color:#cbd5e1;margin:0'>{msg}</p></div></body></html>"
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        )
        .into_bytes()
    };

    if params.get("state").map(|s| s.as_str()) != Some(nonce.as_str()) {
        let _ = sock.write_all(&send_resp("Sign-in verification failed (state mismatch). Please try again.", false)).await;
        return Err("OAuth state verification failed.".to_string());
    }
    let token = params.get("token").cloned().unwrap_or_default();
    if token.is_empty() {
        let _ = sock.write_all(&send_resp("No login token received. Please try again.", false)).await;
        return Err("OAuth callback did not include a token.".to_string());
    }
    let email = params.get("email").cloned().unwrap_or_default();
    let name = params.get("name").cloned().unwrap_or_default();
    let user_prov = params.get("provider").cloned().unwrap_or(prov);
    let avatar = params.get("avatar").cloned().unwrap_or_default();
    let is_admin = params.get("is_admin").map(|v| v == "true").unwrap_or(false);

    let updated = state.storage.update_settings_patch(json!({
        "authSessionToken": token,
        "authUserEmail": email,
        "authUserName": name,
        "authUserProvider": user_prov,
        "authUserAvatar": avatar,
        "is_admin": is_admin
    }))?;
    let portal_base = updated.auth_portal_url.trim().trim_end_matches('/').to_string();
    let dash_url = mint_dashboard_handoff_url(&state.ai.http, &portal_base, &token)
        .await
        .unwrap_or_else(|| format!("{portal_base}/dashboard"));
    let redirect_html = format!(
        "<!DOCTYPE html><html><head><meta charset='utf-8'><meta http-equiv='refresh' content='0;url={dash_url}'><title>Talently AI</title></head>\
         <body style='background:#070a10;color:#f1f5f9;font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0'>\
         <div style='background:#111927;border:1px solid #10b981;border-radius:14px;padding:28px;max-width:420px;text-align:center'>\
         <h2 style='margin:0 0 10px'>Signed in!</h2><p style='color:#cbd5e1;margin:0 0 14px'>Opening your Talently AI Dashboard…</p>\
         <a href='{dash_url}' style='color:#6ee7b7;font-weight:700'>Open Dashboard →</a></div></body></html>"
    );
    let redirect_resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: {dash_url}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{redirect_html}",
        redirect_html.len()
    );
    let _ = sock.write_all(redirect_resp.as_bytes()).await;
    let _ = app.emit("settings-updated", &updated);
    let _ = app.emit("auth-state-changed", json!({ "authenticated": true, "email": email, "provider": user_prov, "isAdmin": is_admin }));

    Ok(json!({
        "authenticated": true,
        "email": email,
        "name": name,
        "provider": user_prov,
        "avatar": avatar,
        "isAdmin": is_admin
    }))
}

#[tauri::command]
async fn check_desktop_auth_heartbeat(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let s = state.storage.get_settings();
    let portal = s.auth_portal_url.trim().trim_end_matches('/');
    if portal.is_empty() {
        return Ok(json!({ "required": false, "authenticated": true }));
    }
    if s.auth_session_token.trim().is_empty() {
        return Ok(json!({ "required": true, "authenticated": false }));
    }

    let url = format!("{portal}/api/desktop/heartbeat");
    let resp = state
        .ai
        .http
        .post(&url)
        .bearer_auth(s.auth_session_token.trim())
        .json(&json!({
            "appVersion": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS
        }))
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
            let user_val = body.get("user").cloned().unwrap_or(Value::Null);
            let is_admin = user_val.get("isAdmin").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(q) = body.get("quota") {
                apply_quota_state(&app, &state, q);
            }
            let mut patch = json!({ "is_admin": is_admin });
            if let Some(ck) = body.get("cloudKeys") {
                if let Some(provs) = ck.get("providers").and_then(|v| v.as_array()) {
                    patch["cloudRelayProviders"] = Value::Array(provs.clone());
                }
                if let Some(stts) = ck.get("stt").and_then(|v| v.as_array()) {
                    patch["cloudRelayStt"] = Value::Array(stts.clone());
                }
            }
            // Piggybacked admin-curated LLM catalog: cache it locally so the
            // model dropdowns and answer-time enforcement stay fresh whenever
            // the app is online (users receive enabled models only).
            if let Some(catalog) = model_catalog::parse_catalog_value(body.get("llmModels")) {
                model_catalog::merge_catalog_into_patch(&mut patch, &catalog);
            }
            match state.storage.update_settings_patch(patch) {
                Ok(updated) => {
                    let _ = app.emit("settings-updated", &updated);
                }
                Err(_) => {
                    let _ = state.storage.update_settings_patch(json!({ "is_admin": is_admin }));
                }
            }
            Ok(json!({
                "required": true,
                "authenticated": true,
                "user": user_val,
                "updateInfo": body.get("updateInfo").cloned().unwrap_or(Value::Null),
                "quota": body.get("quota").cloned().unwrap_or(Value::Null),
                "cloudKeys": body.get("cloudKeys").cloned().unwrap_or(Value::Null),
                "llmModels": body.get("llmModels").cloned().unwrap_or(Value::Null)
            }))
        }
        Ok(r) if r.status().as_u16() == 401 || r.status().as_u16() == 403 => {
            let err_msg = if r.status().as_u16() == 403 {
                "Your Talently AI account is blocked by the administrator."
            } else {
                "Your session expired. Please sign in again."
            };
            let cleared = state.storage.update_settings_patch(json!({
                "authSessionToken": "",
                "authUserEmail": "",
                "authUserName": "",
                "authUserProvider": "",
                "authUserAvatar": "",
                "cloudRelayProviders": [],
                "cloudRelayStt": []
            }))?;
            let _ = app.emit("settings-updated", &cleared);
            let _ = app.emit("auth-state-changed", json!({ "authenticated": false, "error": err_msg }));
            Ok(json!({ "required": true, "authenticated": false, "error": err_msg }))
        }
        _ => {
            // Transient offline tolerance when user already holds a saved token
            Ok(json!({ "required": true, "authenticated": true, "offline": true }))
        }
    }
}

#[tauri::command]
async fn check_and_download_update(
    app: AppHandle,
    state: State<'_, AppState>,
    upd_state: State<'_, PendingUpdateState>,
) -> Result<Value, String> {
    if upd_state
        .checking
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok(json!({ "available": false, "busy": true }));
    }
    struct ResetFlag<'a>(&'a AtomicBool);
    impl Drop for ResetFlag<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _reset = ResetFlag(&upd_state.checking);

    if let Some(ref existing) = *upd_state.pending.lock().await {
        return Ok(json!({
            "available": true,
            "ready": true,
            "version": existing.update.version.clone(),
            "notes": existing.update.body.clone().unwrap_or_default()
        }));
    }

    let updater = match app.updater() {
        Ok(u) => u,
        Err(e) => return Ok(json!({ "available": false, "error": e.to_string() })),
    };

    let update = match updater.check().await {
        Ok(Some(u)) => u,
        Ok(None) => return Ok(json!({ "available": false, "ready": false })),
        Err(_) => return Ok(json!({ "available": false, "offline": true })),
    };

    let version = update.version.clone();
    let notes = update.body.clone().unwrap_or_default();
    let _ = app.emit(
        "updater-status",
        json!({
            "phase": "downloading",
            "version": version,
            "notes": notes,
            "pct": 0
        }),
    );

    let app_prog = app.clone();
    let ver_prog = version.clone();
    let notes_prog = notes.clone();
    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let last_pct = Arc::new(AtomicU64::new(0));

    let bytes = match update
        .download(
            move |chunk_len, content_len| {
                let done = downloaded_bytes
                    .fetch_add(chunk_len as u64, Ordering::Relaxed)
                    .saturating_add(chunk_len as u64);
                if let Some(total) = content_len {
                    if total > 0 {
                        let pct = ((done.saturating_mul(100)) / total).min(99);
                        let prev = last_pct.load(Ordering::Relaxed);
                        if pct >= prev.saturating_add(5) || pct == 99 {
                            last_pct.store(pct, Ordering::Relaxed);
                            let _ = app_prog.emit(
                                "updater-status",
                                json!({
                                    "phase": "downloading",
                                    "version": ver_prog,
                                    "notes": notes_prog,
                                    "pct": pct
                                }),
                            );
                        }
                    }
                }
            },
            || {},
        )
        .await
    {
        Ok(b) => b,
        Err(e) => {
            let _ = app.emit(
                "updater-status",
                json!({
                    "phase": "error",
                    "version": version,
                    "notes": notes,
                    "error": e.to_string()
                }),
            );
            return Ok(json!({
                "available": true,
                "ready": false,
                "version": version,
                "notes": notes,
                "error": e.to_string()
            }));
        }
    };

    // Spill the downloaded installer to disk with a SHA-256 checksum so the app
    // does not pin ~15 MB in RAM until the user clicks Restart to Update.
    let safe_ver = version.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '_', "_");
    let file_path = updates_dir(&state.storage.data_dir).join(format!("pending-{safe_ver}.bin"));
    let expected_sha256 = sha256_bytes(&bytes);
    let byte_len = bytes.len() as u64;
    if let Err(e) = std::fs::write(&file_path, &bytes) {
        let msg = format!("Failed to save update installer to disk: {e}");
        let _ = app.emit(
            "updater-status",
            json!({ "phase": "error", "version": version, "notes": notes, "error": msg }),
        );
        return Ok(json!({ "available": true, "ready": false, "version": version, "notes": notes, "error": msg }));
    }
    drop(bytes);

    *upd_state.pending.lock().await = Some(PendingUpdateArtifact {
        update,
        file_path,
        expected_sha256,
        byte_len,
    });
    let _ = app.emit(
        "updater-status",
        json!({
            "phase": "ready",
            "version": version,
            "notes": notes,
            "pct": 100
        }),
    );

    Ok(json!({
        "available": true,
        "ready": true,
        "version": version,
        "notes": notes
    }))
}

#[tauri::command]
async fn install_downloaded_update(
    app: AppHandle,
    upd_state: State<'_, PendingUpdateState>,
) -> Result<(), String> {
    let artifact = upd_state.pending.lock().await.take();
    let Some(art) = artifact else {
        return Err("No downloaded update is ready to install.".to_string());
    };
    let version = art.update.version.clone();
    let bytes = match std::fs::read(&art.file_path) {
        Ok(b) => b,
        Err(e) => {
            let _ = app.emit(
                "updater-status",
                json!({ "phase": "error", "version": version, "error": e.to_string() }),
            );
            return Err(format!("Failed to read downloaded update from disk: {e}"));
        }
    };
    if (bytes.len() as u64) != art.byte_len || sha256_bytes(&bytes) != art.expected_sha256 {
        let _ = std::fs::remove_file(&art.file_path);
        let msg = "Downloaded update failed integrity verification. Please retry.".to_string();
        let _ = app.emit("updater-status", json!({ "phase": "error", "version": version, "error": msg }));
        return Err(msg);
    }
    let _ = app.emit(
        "updater-status",
        json!({ "phase": "installing", "version": version }),
    );
    if let Err(e) = art.update.install(&bytes) {
        *upd_state.pending.lock().await = Some(art);
        let _ = app.emit(
            "updater-status",
            json!({ "phase": "ready", "version": version, "pct": 100, "error": e.to_string() }),
        );
        return Err(format!("Failed to install update: {e}"));
    }
    let _ = std::fs::remove_file(&art.file_path);
    #[cfg(not(target_os = "windows"))]
    app.restart();
    Ok(())
}

#[tauri::command]
fn logout_desktop_account(app: AppHandle, state: State<AppState>) -> Result<AppSettings, String> {
    let cleared = state.storage.update_settings_patch(json!({
        "authSessionToken": "",
        "authUserEmail": "",
        "authUserName": "",
        "authUserProvider": "",
        "authUserAvatar": "",
        "cloudRelayProviders": [],
        "cloudRelayStt": []
    }))?;
    let _ = app.emit("settings-updated", &cleared);
    let _ = app.emit("auth-state-changed", json!({ "authenticated": false }));
    Ok(cleared)
}

#[tauri::command]
fn minimize_control(app: AppHandle) {
    if let Some(w) = app.get_webview_window("control") {
        let _ = w.minimize();
    }
}

#[tauri::command]
fn auto_minimize_control(app: AppHandle, state: State<AppState>) {
    if state.audio.is_listening() || state.audio.is_mock_mode() {
        return;
    }
    let app_stealth = state.storage.get_settings().app_stealth_enabled;
    if app_stealth {
        let _ = set_overlay_dot_mode(&app, &state, true);
    } else if let Some(ctrl) = app.get_webview_window("control") {
        let _ = ctrl.minimize();
    }
}

#[tauri::command]
async fn close_app(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.ai.abort_active();
    if let Ok(mut g) = state.analytics.vision.lock() {
        g.unload();
    }
    state
        .audio
        .stop_listening(&app, &state.storage, &state.mobile);
    state.mobile.stop().await;
    state.storage.checkpoint_kb();
    set_keep_awake(false);
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn capture_screen(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<StagedScreenshot, String> {
    let seq = state.screenshot_seq.fetch_add(1, Ordering::Relaxed) + 1;
    do_capture_and_stage(
        app,
        Arc::clone(&state.storage),
        Arc::clone(&state.mobile),
        Arc::clone(&state.audio),
        seq,
        true,
    )
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_staged_screenshots(state: State<AppState>) -> Vec<StagedScreenshot> {
    state.mobile.get_staged_screenshots()
}

#[tauri::command]
fn clear_staged_screenshots(app: AppHandle, state: State<AppState>) {
    state.mobile.clear_staged_screenshots();
    let _ = app.emit("staged-screenshots-cleared", json!({}));
}

#[tauri::command]
async fn capture_and_solve(
    app: AppHandle,
    state: State<'_, AppState>,
    prompt: Option<String>,
) -> Result<(), String> {
    let seq = state.screenshot_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let shot = do_capture_and_stage(
        app.clone(),
        Arc::clone(&state.storage),
        Arc::clone(&state.mobile),
        Arc::clone(&state.audio),
        seq,
        false,
    )
    .await
    .map_err(|e| e.to_string())??;

    let (sid, sdate) = state.current_session_meta();
    let q = prompt
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Examine what is on my screen and solve or answer it completely.".to_string());

    // Consume the staged shot directly so Ask request carries it cleanly
    let _ = state.mobile.consume_staged_screenshots();
    let _ = app.emit("staged-screenshots-cleared", json!({}));

    trigger_ai_ask(
        app,
        Arc::clone(&state.storage),
        Arc::clone(&state.ai),
        Arc::clone(&state.mobile),
        Arc::clone(&state.audio),
        sid,
        sdate,
        AskQuestionRequest {
            question: q,
            screenshots: vec![shot.data_uri],
            screenshot_path: Some(shot.file_path),
            test_mode: false,
            follow_up: false,
            history_qa: Vec::new(),
            models_to_try: Vec::new(),
        },
    );
    Ok(())
}

#[tauri::command]
fn get_audio_devices() -> AudioDeviceList {
    list_audio_devices()
}

fn clear_live_session_buffers(app: &AppHandle, state: &AppState) {
    state.ai.abort_active();
    state.overlay_has_cards.store(false, Ordering::Relaxed);
    state.audio.clear_transcripts(app, &state.mobile);
    state.mobile.clear_staged_screenshots();
    state.mobile.on_answer_clear();
    let _ = app.emit("staged-screenshots-cleared", json!({}));
    let _ = app.emit("overlay-cleared", json!({}));
}

fn harvest_and_unload_vision(analytics: &AnalyticsEngine) -> Option<VideoBehaviorSummary> {
    let mut g = analytics.vision.lock().ok()?;
    let sum = g.tracker.summary();
    g.tracker.reset();
    g.unload();
    if sum.enabled && sum.frames_analyzed > 0 {
        Some(sum)
    } else {
        None
    }
}

fn build_mock_qa_item(
    question: &str,
    docs: Vec<String>,
    candidate_answer: String,
    delivery: DeliveryMetrics,
    video: Option<VideoBehaviorSummary>,
    ai_review: Option<QaAiEvaluation>,
) -> SessionQaItem {
    let clean_q = question.trim();
    let sample_or_note = ai_review
        .as_ref()
        .map(|ev| ev.improved_sample_answer.trim())
        .filter(|t| !t.is_empty())
        .unwrap_or("Practice & Delivery Turn (see Analytics Dashboard).")
        .to_string();

    SessionQaItem {
        role: Some("interviewer".to_string()),
        text: None,
        question: Some(if clean_q.is_empty() {
            "Mock Practice Response".to_string()
        } else {
            clean_q.to_string()
        }),
        answer: Some(sample_or_note),
        time: Some(Utc::now().to_rfc3339()),
        duration_sec: Some(delivery.duration_sec),
        screenshot: None,
        rag_hit_count: if docs.is_empty() { None } else { Some(docs.len()) },
        rag_matched_docs: if docs.is_empty() { None } else { Some(docs) },
        rag_confidence: None,
        rag_strategy: Some("mock-coach".to_string()),
        candidate_answer: Some(candidate_answer),
        delivery: Some(delivery),
        video,
        ai_review,
    }
}

async fn finish_interview_session(app: &AppHandle, state: &AppState) {
    // Stop frontend webcam capture immediately so LED turns off before any network/AI cleanup.
    let _ = app.emit("force-stop-practice-camera", json!({}));
    set_keep_awake(false);

    // Flush exact elapsed interview seconds immediately so paid/free balance pauses accurately.
    let _ = flush_quota_usage(app, state, true).await;

    let was_mock = state.audio.is_mock_mode();
    let video_summary = harvest_and_unload_vision(&state.analytics);
    let (sid, sdate) = state.current_session_meta();
    let s = state.storage.get_settings();

    if was_mock {
        let (cand_text, delivery) = state
            .audio
            .stop_mock_listening(app, &state.storage, &state.mobile);
        let (active_q, docs) = state
            .active_practice_question
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();

        if !cand_text.trim().is_empty() || delivery.word_count > 0 || video_summary.is_some() {
            let ai_review = if !cand_text.trim().is_empty() {
                tokio::time::timeout(
                    std::time::Duration::from_secs(12),
                    evaluate_qa_with_ai(
                        &state.storage,
                        &state.ai,
                        &active_q,
                        &cand_text,
                        Some(&delivery),
                        video_summary.as_ref(),
                        &docs,
                    ),
                )
                .await
                .ok()
                .and_then(|r| r.ok())
            } else {
                None
            };
            let mut qa = state.storage.get_session_qa_by_id(sid);
            qa.push(build_mock_qa_item(
                &active_q,
                docs,
                cand_text,
                delivery,
                video_summary,
                ai_review,
            ));
            let _ = state.storage.save_session(InterviewSession {
                id: sid,
                name: String::new(),
                date: sdate.clone(),
                role: s.setup_role.clone(),
                company: s.setup_company.clone(),
                qa,
                ..Default::default()
            });
        }
    } else {
        let flushed_delivery = state.audio.flush_real_delivery_snapshot();
        state
            .audio
            .stop_listening(app, &state.storage, &state.mobile);
        if let Ok(mut g) = state.active_practice_question.lock() {
            g.0.clear();
            g.1.clear();
        }
        if flushed_delivery.is_some() || video_summary.is_some() {
            let mut qa = state.storage.get_session_qa_by_id(sid);
            let (cand_text, delivery_opt) = match flushed_delivery {
                Some((txt, del)) => (txt, Some(del)),
                None => (String::new(), None),
            };
            if let Some(last_qa) = qa
                .iter_mut()
                .rev()
                .find(|item| item.role.as_deref() != Some("candidate"))
            {
                if !cand_text.trim().is_empty() {
                    last_qa.candidate_answer = Some(cand_text);
                }
                if let Some(del) = delivery_opt {
                    last_qa.delivery = Some(del);
                }
                if let Some(vid) = video_summary {
                    last_qa.video = Some(vid);
                }
            } else {
                qa.push(SessionQaItem {
                    role: Some("candidate".to_string()),
                    text: Some(cand_text.clone()),
                    candidate_answer: Some(cand_text),
                    delivery: delivery_opt,
                    video: video_summary,
                    time: Some(Utc::now().to_rfc3339()),
                    ..Default::default()
                });
            }
            let _ = state.storage.save_session(InterviewSession {
                id: sid,
                name: String::new(),
                date: sdate.clone(),
                role: s.setup_role.clone(),
                company: s.setup_company.clone(),
                qa,
                ..Default::default()
            });
        }
    }

    // Finalize and persist analytics report on the active session BEFORE rotating session ID
    let ended_session_index = state
        .storage
        .get_session_summaries()
        .iter()
        .position(|x| x.id == sid);
    if let Some(idx) = ended_session_index {
        if let Some(mut sess) = state.storage.get_session_by_index(idx) {
            if !sess.qa.is_empty() {
                let rep = compute_session_analytics(&sess);
                sess.session_report = Some(rep);
                let _ = state.storage.save_session(sess.clone());
                let has_candidate_speech = sess.qa.iter().any(|item| {
                    item.candidate_answer
                        .as_deref()
                        .map(|t| !t.trim().is_empty())
                        .unwrap_or(false)
                });
                if has_candidate_speech {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        generate_session_report_with_ai(&state.storage, &state.ai, idx),
                    )
                    .await;
                }
            }
        }
    }

    clear_live_session_buffers(app, state);
    let (ended_id, next_id, next_date, next_name) = state.rotate_session(&s.setup_company);
    let _ = app.emit(
        "session-ended",
        json!({
            "endedSessionId": ended_id,
            "endedSessionIndex": ended_session_index,
            "isPractice": was_mock,
            "analyticsReady": ended_session_index.is_some(),
            "nextSessionId": next_id,
            "nextSessionDate": next_date,
            "nextSessionName": next_name,
        }),
    );
    toggle_overlay_visibility_impl(app, state, Some(false));
    show_control_window(app);
}

#[tauri::command]
async fn get_daily_quota(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let s = state.storage.get_settings();
    if s.is_admin {
        let q = json!({
            "planId": "admin",
            "planName": "Admin",
            "isPaid": false,
            "neverExpires": true,
            "limitSeconds": 600,
            "purchasedSeconds": 0,
            "usedSeconds": 0,
            "remainingSeconds": Value::Null,
            "purchasedAt": Value::Null,
            "unlimited": true,
            "exhausted": false
        });
        apply_quota_state(&app, &state, &q);
        return Ok(q);
    }
    if s.auth_session_token.trim().is_empty() {
        return Ok(json!({
            "planId": "free",
            "planName": "Free",
            "isPaid": false,
            "neverExpires": false,
            "limitSeconds": 600,
            "purchasedSeconds": 0,
            "usedSeconds": 0,
            "remainingSeconds": 600,
            "purchasedAt": Value::Null,
            "unlimited": false,
            "exhausted": false
        }));
    }
    let portal = s.auth_portal_url.trim().trim_end_matches('/');
    let url = format!("{portal}/api/desktop/quota");
    match state
        .ai
        .http
        .get(&url)
        .bearer_auth(s.auth_session_token.trim())
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
            if let Some(q) = body.get("quota").cloned() {
                apply_quota_state(&app, &state, &q);
                return Ok(q);
            }
            Ok(json!({
                "planId": "free",
                "planName": "Free",
                "isPaid": false,
                "limitSeconds": 600,
                "purchasedSeconds": 0,
                "usedSeconds": 0,
                "remainingSeconds": 600,
                "unlimited": false,
                "exhausted": false
            }))
        }
        _ => {
            let rem = state.quota_remaining_secs.lock().ok().and_then(|g| *g);
            let mut snap = build_quota_tick_payload(&state, rem, state.audio.is_listening(), 0);
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("offline".to_string(), json!(true));
            }
            Ok(snap)
        }
    }
}

#[tauri::command]
async fn start_listening(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let s = state.storage.get_settings();
    if let Some(msg) = crate::model_catalog::selected_model_lock_error(&s) {
        let _ = app.emit("ai-status", &msg);
        return Err(msg);
    }
    if !s.is_admin && !s.auth_session_token.trim().is_empty() {
        let portal = s.auth_portal_url.trim().trim_end_matches('/');
        let url = format!("{portal}/api/desktop/quota");
        if let Ok(r) = state
            .ai
            .http
            .get(&url)
            .bearer_auth(s.auth_session_token.trim())
            .timeout(std::time::Duration::from_secs(4))
            .send()
            .await
        {
            if r.status().is_success() {
                if let Ok(body) = r.json::<Value>().await {
                    if let Some(q) = body.get("quota") {
                        apply_quota_state(&app, &state, q);
                    }
                }
            }
        }
        if !state.quota_unlimited.load(Ordering::Relaxed)
            && state.quota_exhausted.load(Ordering::Relaxed)
        {
            let msg = state
                .quota_snapshot
                .lock()
                .ok()
                .map(|snap| quota_exhausted_message(&snap))
                .unwrap_or_else(|| "Daily 10-minute free limit reached for today. Resets at 00:00 UTC.".to_string());
            let _ = app.emit("quota-exhausted", json!({ "message": msg }));
            return Err(msg);
        }
    }

    state.ai.warm_provider(&s.provider);
    if s.rag_enabled {
        let refs = state.storage.get_reference_docs_arc();
        crate::rag_engine::prewarm_corpus_cache_async(refs);
        if s.rag_use_ai_embeddings {
            crate::rag_engine::prewarm_local_embedder_async(state.storage.data_dir.clone());
        }
    }
    state
        .audio
        .start_listening(app.clone(), Arc::clone(&state.storage), Arc::clone(&state.mobile))?;
    set_keep_awake(true);
    state.refresh_session_start_if_empty();
    if !s.is_admin && !s.auth_session_token.trim().is_empty() {
        spawn_daily_quota_ticker(app.clone());
    }
    hide_control_window(&app);
    let _ = set_overlay_dot_mode(&app, &state, false);
    toggle_overlay_visibility_impl(&app, &state, Some(true));
    Ok(())
}

#[tauri::command]
async fn stop_listening(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    finish_interview_session(&app, &state).await;
    Ok(())
}

#[tauri::command]
async fn end_interview(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    finish_interview_session(&app, &state).await;
    Ok(())
}

#[tauri::command]
fn show_control(app: AppHandle) {
    show_control_window(&app);
}

#[tauri::command]
fn toggle_mic_pause(app: AppHandle, state: State<AppState>) -> bool {
    state.audio.toggle_mic_pause(&app, &state.storage)
}

#[tauri::command]
fn set_long_q_mode(state: State<AppState>, enabled: bool) {
    state.audio.set_long_q_mode(enabled);
}

#[tauri::command]
fn get_stt_status(state: State<AppState>) -> SttStatusPayload {
    let s = state.storage.get_settings();
    SttStatusPayload {
        listening: state.audio.is_listening(),
        paused: state.audio.is_paused(),
        mic_label: String::new(),
        sys_label: String::new(),
        engine: s.stt_engine,
        error: String::new(),
    }
}

#[tauri::command]
fn answer_pending_or_current(
    app: AppHandle,
    state: State<AppState>,
    edited_question: Option<String>,
    follow_up: Option<bool>,
    test_mode: Option<bool>,
) -> bool {
    let picked = edited_question
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| state.audio.consume_pending_or_turn(&app, &state.mobile));

    let has_shots = state.mobile.get_staged_count() > 0;
    let q = match picked {
        Some(q) => q,
        None if has_shots => "Analyze and solve what is shown in the captured screenshot.".to_string(),
        None => return false,
    };

    let (sid, sdate) = state.current_session_meta();
    trigger_ai_ask(
        app,
        Arc::clone(&state.storage),
        Arc::clone(&state.ai),
        Arc::clone(&state.mobile),
        Arc::clone(&state.audio),
        sid,
        sdate,
        AskQuestionRequest {
            question: q,
            screenshots: Vec::new(),
            screenshot_path: None,
            test_mode: test_mode.unwrap_or(false),
            follow_up: follow_up.unwrap_or(false),
            history_qa: Vec::new(),
            models_to_try: Vec::new(),
        },
    );
    true
}

#[tauri::command]
fn reject_pending(app: AppHandle, state: State<AppState>) {
    state.audio.reject_pending(&app, &state.mobile);
    state.mobile.clear_staged_screenshots();
    let _ = app.emit("staged-screenshots-cleared", json!({}));
}

#[tauri::command]
fn clear_transcripts(app: AppHandle, state: State<AppState>) {
    state.audio.clear_transcripts(&app, &state.mobile);
}

#[tauri::command]
fn ask_ai(app: AppHandle, state: State<AppState>, req: AskQuestionRequest) {
    let (sid, sdate) = state.current_session_meta();
    trigger_ai_ask(
        app,
        Arc::clone(&state.storage),
        Arc::clone(&state.ai),
        Arc::clone(&state.mobile),
        Arc::clone(&state.audio),
        sid,
        sdate,
        req,
    );
}

#[tauri::command]
fn abort_ai(state: State<AppState>) {
    state.ai.abort_active();
}

#[tauri::command]
fn clear_overlay(app: AppHandle, state: State<AppState>) {
    state.ai.abort_active();
    state.overlay_has_cards.store(false, Ordering::Relaxed);
    state.mobile.on_answer_clear();
    state.audio.clear_transcripts(&app, &state.mobile);
    let _ = app.emit("overlay-cleared", json!({}));
}

#[tauri::command]
async fn run_deepseek_tool(
    state: State<'_, AppState>,
    mode: String,
    input: String,
) -> Result<Value, String> {
    let s = state.storage.get_settings();
    let key = ai_stream::resolve_provider_key(&s, "deepseek");
    if key.trim().is_empty() {
        return Err("Missing DeepSeek API key. Enter your DeepSeek key in the AI Models tab.".to_string());
    }
    state.ai.run_deepseek_tool(&mode, &input, &key).await
}

#[tauri::command]
fn get_doc_summaries(state: State<AppState>) -> Value {
    let (resumes, refs) = state.storage.get_doc_summaries();
    json!({ "resumes": resumes, "refs": refs })
}

#[tauri::command]
async fn pick_resume_file(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let app_dlg = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_dlg
            .dialog()
            .file()
            .set_title("Upload Candidate Resume (Max 5 Resumes)")
            .add_filter("Documents", &["pdf", "docx", "txt", "md"])
            .blocking_pick_files()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(files) = picked else {
        let (resumes, refs) = state.storage.get_doc_summaries();
        return Ok(json!({ "cancelled": true, "resumes": resumes, "refs": refs }));
    };
    let mut paths = Vec::new();
    let mut parsing_names = Vec::new();
    for fp in files {
        if let FilePath::Path(p) = fp {
            let fname = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Resume")
                .to_string();
            parsing_names.push(fname.clone());
            paths.push((fname, p));
        }
    }
    if paths.is_empty() {
        return Err("Unsupported file path URI".to_string());
    }
    let first_name = parsing_names.first().cloned().unwrap_or_default();
    let _ = app.emit(
        "rag-index-status",
        json!({
            "parsing": true,
            "parsingResume": first_name,
            "parsingNames": parsing_names,
            "message": format!("⏳ Reading {} resume file(s)…", paths.len())
        }),
    );
    let storage = Arc::clone(&state.storage);
    let (resumes, uploaded_raw, skipped_msg) = tokio::task::spawn_blocking(move || {
        let mut uploaded: Vec<(String, Vec<u8>)> = Vec::new();
        let mut last_err: Option<String> = None;
        for (fname, path) in paths {
            let raw_bytes = std::fs::read(&path).ok();
            let parsed = parse_reference_file_path(&path)?;
            match storage.add_resume_doc(parsed) {
                Ok(_) => {
                    if let Some(bytes) = raw_bytes {
                        storage.save_resume_file_bytes(&fname, &bytes);
                        uploaded.push((fname, bytes));
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        Ok::<(Vec<ReferenceDocSummary>, Vec<(String, Vec<u8>)>, Option<String>), String>((
            storage.get_doc_summaries().0,
            uploaded,
            last_err,
        ))
    })
    .await
    .map_err(|e| e.to_string())??;
    for (fname_up, bytes) in uploaded_raw {
        crate::cloud_vault::spawn_vault_upload(
            app.clone(),
            Arc::clone(&state.storage),
            state.ai.http.clone(),
            fname_up,
            bytes,
            "resume",
        );
    }
    let _ = app.emit(
        "rag-index-status",
        json!({ "parsing": false, "parsingResume": "", "parsingNames": Vec::<String>::new() }),
    );
    spawn_rag_indexing(app.clone(), Arc::clone(&state.storage));
    if let Some(err) = skipped_msg {
        return Ok(json!({ "cancelled": false, "resumes": resumes, "warning": err }));
    }
    Ok(json!({ "cancelled": false, "resumes": resumes }))
}

#[tauri::command]
async fn upload_resume_base64(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    base64_data: String,
) -> Result<Value, String> {
    let _ = app.emit(
        "rag-index-status",
        json!({
            "parsing": true,
            "parsingResume": name.clone(),
            "message": format!("⏳ Reading resume {name}…")
        }),
    );
    let storage = Arc::clone(&state.storage);
    let name_up = name.clone();
    let (resumes, decoded_bytes) = tokio::task::spawn_blocking(move || {
        let bytes = decode_base64_payload(&base64_data)?;
        let parsed = parse_reference_bytes(&name, &bytes);
        let resumes = storage.add_resume_doc(parsed)?;
        storage.save_resume_file_bytes(&name, &bytes);
        Ok::<(Vec<ReferenceDocSummary>, Vec<u8>), String>((resumes, bytes))
    })
    .await
    .map_err(|e| e.to_string())??;
    crate::cloud_vault::spawn_vault_upload(
        app.clone(),
        Arc::clone(&state.storage),
        state.ai.http.clone(),
        name_up,
        decoded_bytes,
        "resume",
    );
    let _ = app.emit("rag-index-status", json!({ "parsing": false, "parsingResume": "" }));
    spawn_rag_indexing(app.clone(), Arc::clone(&state.storage));
    Ok(json!({ "resumes": resumes }))
}

#[tauri::command]
fn remove_resume_doc(app: AppHandle, state: State<AppState>, index: usize) -> Value {
    let (resumes, removed_name) = state.storage.remove_resume_doc(index);
    if let Some(name) = removed_name {
        crate::cloud_vault::spawn_vault_delete_by_names(
            app.clone(),
            Arc::clone(&state.storage),
            state.ai.http.clone(),
            vec![name],
        );
    }
    if state.storage.has_unindexed_rag_docs() {
        spawn_rag_indexing(app, Arc::clone(&state.storage));
    }
    json!({ "resumes": resumes })
}

#[tauri::command]
fn toggle_resume_doc(state: State<AppState>, index: usize, enabled: bool) -> Vec<ReferenceDocSummary> {
    state.storage.toggle_resume_doc(index, enabled)
}

#[tauri::command]
fn clear_resume(app: AppHandle, state: State<AppState>) -> Value {
    let prev_names: Vec<String> = state.storage.get_doc_summaries().0.into_iter().map(|r| r.name).collect();
    let resumes = state.storage.set_resume_doc(None);
    crate::cloud_vault::spawn_vault_delete_by_names(app, Arc::clone(&state.storage), state.ai.http.clone(), prev_names);
    json!({ "resumes": resumes })
}

pub(crate) fn spawn_rag_indexing(app: AppHandle, storage: Arc<StorageManager>) {
    tauri::async_runtime::spawn(async move {
        crate::rag_engine::index_storage_embeddings(Some(app), storage).await;
    });
}

#[tauri::command]
async fn pick_reference_files(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let app_dialog = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_dialog
            .dialog()
            .file()
            .set_title("Upload Technical Reference Documents (Enterprise RAG)")
            .add_filter(
                "Docs, Slides, Sheets & Code",
                &[
                    "pdf", "docx", "pptx", "xlsx", "txt", "md", "json", "csv", "tsv", "html",
                    "htm", "xml", "yaml", "yml", "toml", "sql", "py", "js", "ts", "rs", "java",
                    "go", "cs", "cpp", "c", "cls", "trigger", "apex", "tf", "sh",
                ],
            )
            .blocking_pick_files()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(files) = picked else {
        let (_, refs) = state.storage.get_doc_summaries();
        return Ok(json!({ "cancelled": true, "refs": refs }));
    };

    let parsing_names: Vec<String> = files
        .iter()
        .filter_map(|fp| match fp {
            FilePath::Path(p) => p.file_name().and_then(|n| n.to_str()).map(str::to_string),
            _ => None,
        })
        .collect();
    if !parsing_names.is_empty() {
        let _ = app.emit(
            "rag-index-status",
            json!({
                "parsing": true,
                "parsingNames": parsing_names,
                "message": format!("⏳ Extracting & indexing {} file(s)…", parsing_names.len())
            }),
        );
    }

    let storage = Arc::clone(&state.storage);
    let (refs, uploads) = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut up = Vec::new();
        for fp in files {
            if let FilePath::Path(p) = fp {
                let raw_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                let raw_bytes = std::fs::read(&p).ok();
                if let Ok(doc) = parse_reference_file_path(&p) {
                    if let Some(b) = raw_bytes {
                        if !raw_name.is_empty() { up.push((raw_name, b)); }
                    }
                    out.push(doc);
                }
            }
        }
        (storage.add_reference_docs(out), up)
    })
    .await
    .map_err(|e| e.to_string())?;
    for (uname, ubytes) in uploads {
        crate::cloud_vault::spawn_vault_upload(app.clone(), Arc::clone(&state.storage), state.ai.http.clone(), uname, ubytes, "doc");
    }
    let _ = app.emit("rag-index-status", json!({ "parsing": false, "parsingNames": Vec::<String>::new() }));

    spawn_rag_indexing(app, Arc::clone(&state.storage));
    Ok(json!({ "cancelled": false, "refs": refs }))
}

#[tauri::command]
async fn upload_reference_base64(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    base64_data: String,
) -> Result<Value, String> {
    let _ = app.emit(
        "rag-index-status",
        json!({
            "parsing": true,
            "parsingNames": [name.clone()],
            "message": format!("⏳ Extracting & indexing {}…", name)
        }),
    );
    let storage = Arc::clone(&state.storage);
    let name_up = name.clone();
    let (refs, decoded_bytes) = tokio::task::spawn_blocking(move || {
        let bytes = decode_base64_payload(&base64_data)?;
        let parsed = parse_reference_bytes(&name, &bytes);
        Ok::<(Vec<ReferenceDocSummary>, Vec<u8>), String>((storage.add_reference_docs(vec![parsed]), bytes))
    })
    .await
    .map_err(|e| e.to_string())??;
    crate::cloud_vault::spawn_vault_upload(app.clone(), Arc::clone(&state.storage), state.ai.http.clone(), name_up, decoded_bytes, "doc");
    let _ = app.emit("rag-index-status", json!({ "parsing": false, "parsingNames": Vec::<String>::new() }));
    spawn_rag_indexing(app, Arc::clone(&state.storage));
    Ok(json!({ "refs": refs }))
}

#[tauri::command]
fn remove_reference_doc(app: AppHandle, state: State<AppState>, index: usize) -> Vec<ReferenceDocSummary> {
    let removed_name = state.storage.get_doc_summaries().1.get(index).map(|r| r.name.clone());
    let refs = state.storage.remove_reference_doc(index);
    if let Some(name) = removed_name {
        crate::cloud_vault::spawn_vault_delete_by_names(app.clone(), Arc::clone(&state.storage), state.ai.http.clone(), vec![name]);
    }
    let _ = app.emit(
        "rag-index-status",
        json!({
            "indexing": false,
            "activeDocId": "",
            "docEmbedded": 0,
            "docTotal": 0
        }),
    );
    refs
}

#[tauri::command]
fn toggle_reference_doc(state: State<AppState>, index: usize, enabled: bool) -> Vec<ReferenceDocSummary> {
    state.storage.toggle_reference_doc(index, enabled)
}

#[tauri::command]
fn clear_reference_docs(app: AppHandle, state: State<AppState>) -> Vec<ReferenceDocSummary> {
    let prev_names: Vec<String> = state.storage.get_doc_summaries().1.into_iter().map(|r| r.name).collect();
    let refs = state.storage.clear_reference_docs();
    crate::cloud_vault::spawn_vault_delete_by_names(app.clone(), Arc::clone(&state.storage), state.ai.http.clone(), prev_names);
    let _ = app.emit(
        "rag-index-status",
        json!({
            "indexing": false,
            "activeDocId": "",
            "docEmbedded": 0,
            "docTotal": 0,
            "message": "All study files cleared and local database space reclaimed."
        }),
    );
    refs
}

#[tauri::command]
fn reindex_rag_embeddings(app: AppHandle, state: State<AppState>) -> bool {
    spawn_rag_indexing(app, Arc::clone(&state.storage));
    true
}

#[tauri::command]
fn get_reference_doc_chunks(state: State<AppState>, index: usize) -> Value {
    json!({ "chunks": state.storage.get_reference_doc_chunks(index) })
}

#[tauri::command]
async fn search_rag_knowledge_base(
    state: State<'_, AppState>,
    query: String,
    top_k: Option<usize>,
) -> Result<RagRetrievalOutcome, String> {
    let mut settings = state.storage.get_settings();
    if let Some(k) = top_k {
        settings.rag_top_k = k.clamp(2, 10);
    }
    let docs_arc = state.storage.get_all_rag_docs_arc();
    let docs: Vec<&crate::models::ParsedReferenceDoc> =
        docs_arc.iter().map(|d| d.as_ref()).collect();
    let fts5 = state.storage.search_fts5_scores(&query, 40);
    Ok(
        crate::rag_engine::retrieve_enterprise_rag_refs(
            &state.storage.data_dir,
            &settings,
            &docs,
            Some(&fts5),
            &query,
            &settings.setup_techs,
        )
        .await,
    )
}

#[tauri::command]
fn get_session_summaries(state: State<AppState>) -> Vec<SessionSummary> {
    state.storage.get_session_summaries()
}

#[tauri::command]
fn get_session_detail(state: State<AppState>, index: usize) -> Option<InterviewSession> {
    state.storage.get_session_by_index(index)
}

#[tauri::command]
fn start_new_session(app: AppHandle, state: State<AppState>) -> Value {
    clear_live_session_buffers(&app, &state);
    let s = state.storage.get_settings();
    let (_prev_id, new_id, new_date, name) = state.rotate_session(&s.setup_company);
    json!({ "id": new_id, "date": new_date, "name": name })
}

#[tauri::command]
fn save_candidate_note(state: State<AppState>, text: String) -> Result<(), String> {
    let clean = text.trim().to_string();
    if clean.is_empty() {
        return Ok(());
    }
    let (sid, sdate) = state.current_session_meta();
    let s = state.storage.get_settings();
    let mut qa = state.storage.get_session_qa_by_id(sid);
    qa.push(SessionQaItem {
        role: Some("candidate".to_string()),
        text: Some(clean),
        question: None,
        answer: None,
        time: Some(Utc::now().to_rfc3339()),
        duration_sec: None,
        screenshot: None,
        ..Default::default()
    });
    state.storage.save_session(InterviewSession {
        id: sid,
        name: String::new(),
        date: sdate,
        role: s.setup_role,
        company: s.setup_company,
        qa,
        ..Default::default()
    })
}

#[tauri::command]
async fn export_session(
    app: AppHandle,
    state: State<'_, AppState>,
    index: usize,
    format: String,
) -> Result<String, String> {
    let sess = state
        .storage
        .get_session_by_index(index)
        .ok_or_else(|| "Session not found".to_string())?;
    let ext = match format.to_lowercase().as_str() {
        "txt" => "txt",
        "html" => "html",
        _ => "pdf",
    };
    let suggested = format!("{}.{}", build_session_export_filename(&sess), ext);
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Export Interview Session")
            .set_file_name(&suggested)
            .add_filter(ext.to_uppercase(), &[ext])
            .blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(fp) = picked else {
        return Ok("cancelled".to_string());
    };
    let path = match fp {
        FilePath::Path(p) => p,
        _ => return Err("Unsupported save path".to_string()),
    };
    let path_str = path.to_string_lossy().to_string();
    let _exported = export_session_to_path(sess, &path).await?;
    Ok(path_str)
}

#[tauri::command]
async fn start_mobile_mirror(
    state: State<'_, AppState>,
    preferred_ip: Option<String>,
) -> Result<MobileMirrorInfo, String> {
    if let Some(ref ip) = preferred_ip {
        if let Ok(mut g) = state.preferred_ip.lock() {
            *g = Some(ip.clone());
        }
    }
    let _ = state.mobile.start(None).await?;
    let s = state.storage.get_settings();
    sync_mobile_settings(&state, &s);
    Ok(state.mobile.get_info(state.preferred_ip_opt().as_deref()))
}

#[tauri::command]
async fn stop_mobile_mirror(state: State<'_, AppState>) -> Result<MobileMirrorInfo, String> {
    state.mobile.stop().await;
    Ok(state.mobile.get_info(state.preferred_ip_opt().as_deref()))
}

#[tauri::command]
fn get_mobile_mirror_info(
    state: State<AppState>,
    preferred_ip: Option<String>,
) -> MobileMirrorInfo {
    if let Some(ref ip) = preferred_ip {
        if let Ok(mut g) = state.preferred_ip.lock() {
            *g = Some(ip.clone());
        }
    }
    state.mobile.get_info(state.preferred_ip_opt().as_deref())
}

#[tauri::command]
fn regenerate_mobile_token(
    state: State<AppState>,
    preferred_ip: Option<String>,
) -> MobileMirrorInfo {
    if let Some(ref ip) = preferred_ip {
        if let Ok(mut g) = state.preferred_ip.lock() {
            *g = Some(ip.clone());
        }
    }
    state
        .mobile
        .regenerate_token(state.preferred_ip_opt().as_deref())
}

#[tauri::command]
fn sync_follow_up_mode(state: State<AppState>, follow_up: bool) {
    state.overlay_follow_up.store(follow_up, Ordering::Relaxed);
    state
        .mobile
        .update_state_patch(json!({ "followUp": follow_up }));
}

#[tauri::command]
fn set_real_delivery_tracking(state: State<AppState>, enabled: bool) {
    state.audio.set_real_delivery_tracking(enabled);
}

#[tauri::command]
fn get_vision_models_status(state: State<AppState>) -> VisionModelsStatus {
    vision_models_status(&state.storage.data_dir)
}

#[tauri::command]
async fn prepare_vision_models(state: State<'_, AppState>) -> Result<VisionModelsStatus, String> {
    state
        .analytics
        .ensure_vision_ready(&state.storage.data_dir, &state.ai.http)
        .await
}

#[tauri::command]
fn clear_vision_model_cache(state: State<AppState>) -> Result<VisionModelsStatus, String> {
    if let Ok(mut g) = state.analytics.vision.lock() {
        g.unload();
        g.tracker.reset();
    }
    let dir = vision_cache_dir(&state.storage.data_dir);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("Failed clearing vision cache: {e}"))?;
    }
    Ok(vision_models_status(&state.storage.data_dir))
}

#[tauri::command]
async fn generate_mock_question(
    state: State<'_, AppState>,
    topic: Option<String>,
    difficulty: Option<String>,
) -> Result<MockQuestionPayload, String> {
    generate_mock_question_with_ai(&state.storage, &state.ai, topic, difficulty).await
}

#[tauri::command]
async fn generate_practice_deck(
    state: State<'_, AppState>,
    topic: Option<String>,
    difficulty: Option<String>,
    count: Option<usize>,
) -> Result<PracticeDeckPayload, String> {
    if let Some(msg) = crate::model_catalog::selected_model_lock_error(&state.storage.get_settings()) {
        return Err(msg);
    }
    generate_practice_deck_with_ai(&state.storage, &state.ai, topic, difficulty, count).await
}

#[tauri::command]
fn practice_test_in_overlay(app: AppHandle, state: State<AppState>, question: String) -> Result<(), String> {
    if let Some(msg) = crate::model_catalog::selected_model_lock_error(&state.storage.get_settings()) {
        let _ = app.emit("ai-status", &msg);
        return Err(msg);
    }
    let q = question.trim().to_string();
    if q.is_empty() {
        return Err("Enter or generate a question to test on the Overlay.".to_string());
    }
    if let Ok(mut g) = state.active_practice_question.lock() {
        g.0 = q.clone();
    }
    state.refresh_session_start_if_empty();
    state.overlay_has_cards.store(true, Ordering::Relaxed);
    let _ = set_overlay_dot_mode(&app, &state, false);
    toggle_overlay_visibility_impl(&app, &state, Some(true));
    let (sid, sdate) = state.current_session_meta();
    trigger_ai_ask(
        app,
        Arc::clone(&state.storage),
        Arc::clone(&state.ai),
        Arc::clone(&state.mobile),
        Arc::clone(&state.audio),
        sid,
        sdate,
        AskQuestionRequest {
            question: q,
            screenshots: Vec::new(),
            screenshot_path: None,
            test_mode: false,
            follow_up: false,
            history_qa: Vec::new(),
            models_to_try: Vec::new(),
        },
    );
    Ok(())
}

#[tauri::command]
fn show_practice_qa_in_overlay(
    app: AppHandle,
    state: State<AppState>,
    question: String,
    answer: String,
    category: Option<String>,
    rag_docs: Option<Vec<String>>,
    focus: Option<bool>,
) -> Result<(), String> {
    let q = question.trim().to_string();
    let a = answer.trim().to_string();
    if let Some(msg) = crate::model_catalog::selected_model_lock_error(&state.storage.get_settings()) {
        let _ = app.emit("ai-status", &msg);
        return Err(msg);
    }
    if q.is_empty() {
        return Err("Practice question is empty.".to_string());
    }
    let should_focus = focus.unwrap_or(true);
    if let Ok(mut g) = state.active_practice_question.lock() {
        if should_focus || g.0.is_empty() {
            *g = (q.clone(), rag_docs.unwrap_or_default());
        }
    }
    state.refresh_session_start_if_empty();
    state.overlay_has_cards.store(true, Ordering::Relaxed);
    let _ = set_overlay_dot_mode(&app, &state, false);
    toggle_overlay_visibility_impl(&app, &state, Some(true));
    let intent = category
        .filter(|s| !s.trim().is_empty())
        .map(|c| format!("Practice Q&A · {c}"))
        .unwrap_or_else(|| "Practice Q&A".to_string());
    let start_ms = Utc::now().timestamp_millis();
    let _ = app.emit(
        "show-question",
        json!({
            "question": q,
            "intent": intent,
            "startTime": start_ms,
            "screenshots": Vec::<String>::new(),
            "focus": should_focus,
        }),
    );
    state.mobile.on_question_asked(&q, &intent, start_ms, Vec::new());
    if !a.is_empty() {
        let _ = app.emit("answer-chunk", &a);
        state.mobile.on_answer_chunk(&a);
    }
    let _ = app.emit(
        "answer-done",
        json!({
            "totalSec": 0.0,
            "answer": a,
            "question": q,
        }),
    );
    state.mobile.on_answer_done();
    Ok(())
}

#[tauri::command]
fn focus_overlay_card(
    app: AppHandle,
    state: State<AppState>,
    index: usize,
    question: Option<String>,
    rag_docs: Option<Vec<String>>,
) {
    if let Some(q) = question {
        let trimmed = q.trim().to_string();
        if !trimmed.is_empty() {
            if let Ok(mut g) = state.active_practice_question.lock() {
                *g = (trimmed, rag_docs.unwrap_or_default());
            }
        }
    }
    let _ = app.emit("overlay-focus-card", json!({ "index": index }));
}

#[tauri::command]
fn notify_overlay_card_focused(
    app: AppHandle,
    state: State<AppState>,
    index: usize,
    question: Option<String>,
) {
    if let Some(q) = question {
        let trimmed = q.trim().to_string();
        if !trimmed.is_empty() {
            if let Ok(mut g) = state.active_practice_question.lock() {
                g.0 = trimmed;
            }
        }
    }
    let _ = app.emit("overlay-card-focused", json!({ "index": index }));
}

#[tauri::command]
fn fit_control_to_screen(app: AppHandle) {
    if let Some(ctrl) = app.get_webview_window("control") {
        fit_window_to_work_area(&ctrl, CONTROL_IDEAL_WIDTH, CONTROL_IDEAL_HEIGHT);
    }
}

#[tauri::command]
async fn start_mock_answer(
    app: AppHandle,
    state: State<'_, AppState>,
    with_camera: bool,
) -> Result<(), String> {
    if with_camera {
        state
            .analytics
            .ensure_vision_ready(&state.storage.data_dir, &state.ai.http)
            .await?;
        if let Ok(mut g) = state.analytics.vision.lock() {
            g.tracker.reset();
        }
    } else if let Ok(mut g) = state.analytics.vision.lock() {
        g.unload();
        g.tracker.reset();
    }
    state.refresh_session_start_if_empty();
    state.audio.start_mock_listening(
        app,
        Arc::clone(&state.storage),
        Arc::clone(&state.mobile),
    )
}

#[tauri::command]
async fn analyze_mock_frame(
    state: State<'_, AppState>,
    frame_data_uri: String,
) -> Result<VideoFrameFeedback, String> {
    let vis = Arc::clone(&state.analytics.vision);
    let data_dir = state.storage.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let mut g = vis.lock().map_err(|_| "Vision analyzer lock poisoned".to_string())?;
        g.analyze_jpeg_data_uri(&data_dir, &frame_data_uri)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn unload_mock_vision(state: State<AppState>) {
    if let Ok(mut g) = state.analytics.vision.lock() {
        g.unload();
    }
}

#[tauri::command]
async fn stop_mock_answer(
    app: AppHandle,
    state: State<'_, AppState>,
    question: String,
    rag_docs: Option<Vec<String>>,
    evaluate_now: Option<bool>,
) -> Result<Value, String> {
    let (candidate_answer, delivery) =
        state
            .audio
            .stop_mock_listening(&app, &state.storage, &state.mobile);

    let video_summary = harvest_and_unload_vision(&state.analytics);

    let clean_q = question.trim().to_string();
    let docs = rag_docs.unwrap_or_default();

    let (ai_review, eval_err) = if evaluate_now.unwrap_or(true) && !candidate_answer.trim().is_empty() {
        match evaluate_qa_with_ai(
            &state.storage,
            &state.ai,
            &clean_q,
            &candidate_answer,
            Some(&delivery),
            video_summary.as_ref(),
            &docs,
        )
        .await
        {
            Ok(ev) => (Some(ev), None),
            Err(e) => (None, Some(e)),
        }
    } else {
        (None, None)
    };

    let (sid, sdate) = state.current_session_meta();
    let s = state.storage.get_settings();
    let mut qa = state.storage.get_session_qa_by_id(sid);

    let item = build_mock_qa_item(
        &clean_q,
        docs,
        candidate_answer,
        delivery,
        video_summary,
        ai_review,
    );
    qa.push(item.clone());
    let qa_index = qa.len().saturating_sub(1);

    let updated = InterviewSession {
        id: sid,
        name: String::new(),
        date: sdate,
        role: s.setup_role,
        company: s.setup_company,
        qa,
        ..Default::default()
    };
    state.storage.save_session(updated.clone())?;
    let session_index = state
        .storage
        .get_session_summaries()
        .iter()
        .position(|x| x.id == sid)
        .unwrap_or(0);
    let persisted = state
        .storage
        .get_session_by_index(session_index)
        .unwrap_or(updated);

    Ok(json!({
        "session": persisted,
        "sessionIndex": session_index,
        "qaIndex": qa_index,
        "item": item,
        "evalError": eval_err,
    }))
}

#[tauri::command]
async fn evaluate_mock_qa(
    state: State<'_, AppState>,
    session_index: usize,
    qa_index: usize,
) -> Result<InterviewSession, String> {
    let mut sess = state
        .storage
        .get_session_by_index(session_index)
        .ok_or_else(|| "Session not found".to_string())?;
    let item = sess
        .qa
        .get(qa_index)
        .cloned()
        .ok_or_else(|| "Question index out of range".to_string())?;
    let q_txt = item
        .question
        .clone()
        .or(item.text.clone())
        .unwrap_or_else(|| "Interview question".to_string());
    let cand_txt = item
        .candidate_answer
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();
    if cand_txt.trim().is_empty() {
        return Err("No candidate spoken transcript recorded for this question yet. Use Record My Answer in Practice Mode first.".to_string());
    }
    let docs = item.rag_matched_docs.clone().unwrap_or_default();
    let ev = evaluate_qa_with_ai(
        &state.storage,
        &state.ai,
        &q_txt,
        &cand_txt,
        item.delivery.as_ref(),
        item.video.as_ref(),
        &docs,
    )
    .await?;
    if let Some(slot) = sess.qa.get_mut(qa_index) {
        slot.ai_review = Some(ev);
    }
    sess.session_report = Some(compute_session_analytics(&sess));
    state.storage.save_session(sess.clone())?;
    Ok(sess)
}

#[tauri::command]
fn get_computed_session_analytics(
    state: State<AppState>,
    session_index: usize,
) -> Result<SessionAnalyticsReport, String> {
    let sess = state
        .storage
        .get_session_by_index(session_index)
        .ok_or_else(|| "Session not found".to_string())?;
    Ok(compute_session_analytics(&sess))
}

#[tauri::command]
async fn generate_session_analytics_report(
    state: State<'_, AppState>,
    session_index: usize,
) -> Result<InterviewSession, String> {
    generate_session_report_with_ai(&state.storage, &state.ai, session_index).await
}

#[tauri::command]
fn clear_session_analytics(
    state: State<AppState>,
    session_index: usize,
) -> Result<InterviewSession, String> {
    let mut sess = state
        .storage
        .get_session_by_index(session_index)
        .ok_or_else(|| "Session not found".to_string())?;
    for item in &mut sess.qa {
        item.delivery = None;
        item.video = None;
        item.ai_review = None;
    }
    sess.session_report = None;
    state.storage.save_session(sess.clone())?;
    Ok(sess)
}

// ── Global Shortcuts + Background Pumps ───────────────────────────────────────

fn register_global_shortcuts(app: &AppHandle) {
    let specs: &[(&str, &str)] = &[
        ("Ctrl+Shift+H", "toggle-hide"),
        ("Ctrl+Shift+C", "capture-stage"),
        ("Alt+A", "answer-pending"),
        ("Alt+X", "reject-or-abort"),
        ("Alt+P", "mic-pause"),
        ("Alt+S", "capture-solve"),
        ("Ctrl+Shift+M", "toggle-control"),
        ("Alt+D", "toggle-dot"),
        ("Ctrl+Shift+Up", "move-up"),
        ("Ctrl+Shift+Down", "move-down"),
        ("Ctrl+Shift+Left", "move-left"),
        ("Ctrl+Shift+Right", "move-right"),
        ("Alt+Up", "scroll-up"),
        ("Alt+Down", "scroll-down"),
        ("Ctrl+Alt+Left", "prev-card"),
        ("Ctrl+Alt+Right", "next-card"),
    ];

    let mut id_map: HashMap<u32, &'static str> = HashMap::new();
    let mut parsed_list: Vec<Shortcut> = Vec::new();
    for &(combo, action) in specs {
        if let Ok(sc) = Shortcut::from_str(combo) {
            id_map.insert(sc.id(), action);
            parsed_list.push(sc);
        }
    }

    let action_map = Arc::new(id_map);
    let _ = app.plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(move |app_handle, shortcut, event| {
                if event.state != ShortcutState::Pressed {
                    return;
                }
                let Some(&action) = action_map.get(&shortcut.id()) else {
                    return;
                };
                let state = app_handle.state::<AppState>();
                match action {
                    "toggle-hide" => {
                        let ghost = !state.overlay_ghost_hidden.load(Ordering::Relaxed);
                        state.overlay_ghost_hidden.store(ghost, Ordering::Relaxed);
                        if !state.overlay_visible.load(Ordering::Relaxed) {
                            toggle_overlay_visibility_impl(app_handle, &state, Some(true));
                        }
                        let s = state.storage.get_settings();
                        apply_overlay_win32_state(app_handle, &state, &s);
                        let _ = app_handle.emit("ghost-mode-changed", json!({ "hidden": ghost }));
                    }
                    "capture-stage" => {
                        let seq = state.screenshot_seq.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = do_capture_and_stage(
                            app_handle.clone(),
                            Arc::clone(&state.storage),
                            Arc::clone(&state.mobile),
                            Arc::clone(&state.audio),
                            seq,
                            true,
                        );
                    }
                    "answer-pending" => {
                        let picked = state.audio.consume_pending_or_turn(app_handle, &state.mobile);
                        let has_shots = state.mobile.get_staged_count() > 0;
                        let q = match picked {
                            Some(q) => q,
                            None if has_shots => "Analyze and solve what is shown in the captured screenshot.".to_string(),
                            None => return,
                        };
                        let (sid, sdate) = state.current_session_meta();
                        trigger_ai_ask(
                            app_handle.clone(),
                            Arc::clone(&state.storage),
                            Arc::clone(&state.ai),
                            Arc::clone(&state.mobile),
                            Arc::clone(&state.audio),
                            sid,
                            sdate,
                            AskQuestionRequest {
                                question: q,
                                screenshots: Vec::new(),
                                screenshot_path: None,
                                test_mode: false,
                                follow_up: state.overlay_follow_up.load(Ordering::Relaxed),
                                history_qa: Vec::new(),
                                models_to_try: Vec::new(),
                            },
                        );
                    }
                    "reject-or-abort" => {
                        state.ai.abort_active();
                        state.audio.reject_pending(app_handle, &state.mobile);
                        state.mobile.clear_staged_screenshots();
                        let _ = app_handle.emit("staged-screenshots-cleared", json!({}));
                    }
                    "mic-pause" => {
                        state.audio.toggle_mic_pause(app_handle, &state.storage);
                    }
                    "capture-solve" => {
                        let app_clone = app_handle.clone();
                        let storage = Arc::clone(&state.storage);
                        let ai = Arc::clone(&state.ai);
                        let mobile = Arc::clone(&state.mobile);
                        let audio = Arc::clone(&state.audio);
                        let seq = state.screenshot_seq.fetch_add(1, Ordering::Relaxed) + 1;
                        let (sid, sdate) = state.current_session_meta();
                        tauri::async_runtime::spawn(async move {
                            let dir = storage.screenshots_dir.clone();
                            if let Ok(Ok(shot)) = tokio::task::spawn_blocking(move || capture_screen_to_jpeg(&dir, seq)).await {
                                trigger_ai_ask(
                                    app_clone,
                                    storage,
                                    ai,
                                    mobile,
                                    audio,
                                    sid,
                                    sdate,
                                    AskQuestionRequest {
                                        question: "Examine what is on my screen and solve or answer it completely.".to_string(),
                                        screenshots: vec![shot.data_uri],
                                        screenshot_path: Some(shot.file_path),
                                        test_mode: false,
                                        follow_up: false,
                                        history_qa: Vec::new(),
                                        models_to_try: Vec::new(),
                                    },
                                );
                            }
                        });
                    }
                    "move-up" => nudge_overlay_position(app_handle, &state.storage, 0, -28),
                    "move-down" => nudge_overlay_position(app_handle, &state.storage, 0, 28),
                    "move-left" => nudge_overlay_position(app_handle, &state.storage, -28, 0),
                    "move-right" => nudge_overlay_position(app_handle, &state.storage, 28, 0),
                    "scroll-up" => {
                        let _ = app_handle.emit("overlay-scroll", json!({ "delta": -150 }));
                    }
                    "scroll-down" => {
                        let _ = app_handle.emit("overlay-scroll", json!({ "delta": 150 }));
                    }
                    "prev-card" => {
                        let _ = app_handle.emit("overlay-switch-card", json!({ "dir": -1 }));
                    }
                    "next-card" => {
                        let _ = app_handle.emit("overlay-switch-card", json!({ "dir": 1 }));
                    }
                    "toggle-control" => {
                        let visible = app_handle
                            .get_webview_window("control")
                            .and_then(|w| w.is_visible().ok())
                            .unwrap_or(false);
                        if visible {
                            hide_control_window(app_handle);
                        } else {
                            show_control_window(app_handle);
                        }
                    }
                    "toggle-dot" => {
                        let ctrl_vis = app_handle
                            .get_webview_window("control")
                            .and_then(|w| w.is_visible().ok())
                            .unwrap_or(false);
                        if ctrl_vis {
                            let _ = set_overlay_dot_mode(app_handle, &state, true);
                        } else if state.overlay_collapsed.load(Ordering::Relaxed)
                            && state.overlay_visible.load(Ordering::Relaxed)
                        {
                            open_card_from_logo(app_handle, &state);
                        } else {
                            let _ = set_overlay_dot_mode(app_handle, &state, true);
                        }
                    }
                    _ => {}
                }
            })
            .build(),
    );

    for sc in parsed_list {
        let _ = app.global_shortcut().register(sc);
    }
}

fn spawn_mobile_action_pump(
    app: AppHandle,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<MobileAction>,
) {
    tauri::async_runtime::spawn(async move {
        while let Some(action) = rx.recv().await {
            let state = app.state::<AppState>();
            match action {
                MobileAction::Ask(q) => {
                    let (sid, sdate) = state.current_session_meta();
                    trigger_ai_ask(
                        app.clone(),
                        Arc::clone(&state.storage),
                        Arc::clone(&state.ai),
                        Arc::clone(&state.mobile),
                        Arc::clone(&state.audio),
                        sid,
                        sdate,
                        AskQuestionRequest {
                            question: q,
                            screenshots: Vec::new(),
                            screenshot_path: None,
                            test_mode: false,
                            follow_up: state.overlay_follow_up.load(Ordering::Relaxed),
                            history_qa: Vec::new(),
                            models_to_try: Vec::new(),
                        },
                    );
                }
                MobileAction::AskStaged {
                    question,
                    include_speech,
                } => {
                    let speech = if include_speech {
                        state.audio.consume_pending_or_turn(&app, &state.mobile)
                    } else {
                        state.audio.clear_turn_and_pending(&app, &state.mobile);
                        None
                    };
                    let mut final_q = match (question.trim(), speech.as_deref()) {
                        ("", Some(sp)) if !sp.trim().is_empty() => sp.to_string(),
                        (q, Some(sp)) if !q.is_empty() && !sp.trim().is_empty() => {
                            format!("{q}\n\n[Interviewer Speech]: {sp}")
                        }
                        (q, _) if !q.is_empty() => q.to_string(),
                        _ => "Analyze and solve what is shown in the captured screenshot.".to_string(),
                    };
                    if final_q.trim().is_empty() {
                        final_q = "Analyze what is shown in the screenshot.".to_string();
                    }
                    let (sid, sdate) = state.current_session_meta();
                    trigger_ai_ask(
                        app.clone(),
                        Arc::clone(&state.storage),
                        Arc::clone(&state.ai),
                        Arc::clone(&state.mobile),
                        Arc::clone(&state.audio),
                        sid,
                        sdate,
                        AskQuestionRequest {
                            question: final_q,
                            screenshots: Vec::new(),
                            screenshot_path: None,
                            test_mode: false,
                            follow_up: state.overlay_follow_up.load(Ordering::Relaxed),
                            history_qa: Vec::new(),
                            models_to_try: Vec::new(),
                        },
                    );
                }
                MobileAction::TriggerAnswer | MobileAction::SendPending => {
                    let picked = state.audio.consume_pending_or_turn(&app, &state.mobile);
                    let has_shots = state.mobile.get_staged_count() > 0;
                    if let Some(q) = picked.or_else(|| {
                        if has_shots {
                            Some("Analyze and solve what is shown in the captured screenshot.".to_string())
                        } else {
                            None
                        }
                    }) {
                        let (sid, sdate) = state.current_session_meta();
                        trigger_ai_ask(
                            app.clone(),
                            Arc::clone(&state.storage),
                            Arc::clone(&state.ai),
                            Arc::clone(&state.mobile),
                            Arc::clone(&state.audio),
                            sid,
                            sdate,
                            AskQuestionRequest {
                                question: q,
                                screenshots: Vec::new(),
                                screenshot_path: None,
                                test_mode: false,
                                follow_up: state.overlay_follow_up.load(Ordering::Relaxed),
                                history_qa: Vec::new(),
                                models_to_try: Vec::new(),
                            },
                        );
                    }
                }
                MobileAction::DiscardPending => {
                    state.audio.reject_pending(&app, &state.mobile);
                    state.mobile.clear_staged_screenshots();
                    let _ = app.emit("staged-screenshots-cleared", json!({}));
                }
                MobileAction::CaptureScreen => {
                    let seq = state.screenshot_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = do_capture_and_stage(
                        app.clone(),
                        Arc::clone(&state.storage),
                        Arc::clone(&state.mobile),
                        Arc::clone(&state.audio),
                        seq,
                        true,
                    );
                }
                MobileAction::ClearStagedShots => {
                    state.mobile.clear_staged_screenshots();
                    let _ = app.emit("staged-screenshots-cleared", json!({}));
                }
                MobileAction::ToggleFollowup => {
                    let prev = state.overlay_follow_up.load(Ordering::Relaxed);
                    let next = !prev;
                    state.overlay_follow_up.store(next, Ordering::Relaxed);
                    state.mobile.update_state_patch(json!({ "followUp": next }));
                    let _ = app.emit("follow-up-toggled", json!({ "followUp": next }));
                }
                MobileAction::ToggleAutosend => {
                    let cur = state.storage.get_settings().auto_send;
                    if let Ok(updated) = state.storage.update_settings_patch(json!({ "autoSend": !cur })) {
                        sync_mobile_settings(&state, &updated);
                        let _ = app.emit("settings-updated", &updated);
                    }
                }
                MobileAction::ToggleOverlay => {
                    toggle_overlay_visibility_impl(&app, &state, None);
                }
                MobileAction::Clear => {
                    state.ai.abort_active();
                    state.mobile.on_answer_clear();
                    state.audio.clear_transcripts(&app, &state.mobile);
                    let _ = app.emit("overlay-cleared", json!({}));
                }
                MobileAction::Scroll {
                    ratio,
                    pair_index,
                    pair_ratio,
                } => {
                    let _ = app.emit(
                        "mobile-scroll",
                        json!({ "ratio": ratio, "pairIndex": pair_index, "pairRatio": pair_ratio }),
                    );
                }
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    audio_stt::ensure_tls_crypto_provider();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            let st = app.state::<AppState>();
            open_card_from_logo(app, &st);
        }))
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            #[cfg(desktop)]
            {
                let _ = app
                    .handle()
                    .plugin(tauri_plugin_updater::Builder::new().build());
            }
            app.manage(PendingUpdateState {
                pending: tokio::sync::Mutex::new(None),
                checking: AtomicBool::new(false),
            });
            let app_data = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir());
            let storage = Arc::new(StorageManager::new(&app_data));
            win32_stealth::prune_old_screenshots(&storage.screenshots_dir, 120);

            let ai = Arc::new(AiOrchestrator::new());
            let handle_for_clients = app.handle().clone();
            let (mobile, action_rx) = MobileMirror::new(move |count| {
                let _ = handle_for_clients.emit("mobile-clients-changed", json!({ "count": count }));
            });
            let mobile = Arc::new(mobile);
            let audio = Arc::new(AudioSttEngine::new());
            let analytics = Arc::new(AnalyticsEngine::new());
            audio.attach_speech_tracker(Arc::clone(&analytics.speech));

            // Wire Auto-Send callback from WASAPI STT silence trigger directly into AI streaming
            let handle_auto = app.handle().clone();
            let storage_auto = Arc::clone(&storage);
            let ai_auto = Arc::clone(&ai);
            let mobile_auto = Arc::clone(&mobile);
            let audio_auto = Arc::clone(&audio);
            audio.set_auto_ask_handler(move |q, follow_up| {
                let state = handle_auto.state::<AppState>();
                let (sid, sdate) = state.current_session_meta();
                trigger_ai_ask(
                    handle_auto.clone(),
                    Arc::clone(&storage_auto),
                    Arc::clone(&ai_auto),
                    Arc::clone(&mobile_auto),
                    Arc::clone(&audio_auto),
                    sid,
                    sdate,
                    AskQuestionRequest {
                        question: q,
                        screenshots: Vec::new(),
                        screenshot_path: None,
                        test_mode: false,
                        follow_up,
                        history_qa: Vec::new(),
                        models_to_try: Vec::new(),
                    },
                );
            });

            let settings = storage.get_settings();
            ai.warm_provider(&settings.provider);
            if settings.rag_enabled {
                let refs = storage.get_reference_docs_arc();
                crate::rag_engine::prewarm_corpus_cache_async(refs);
                if settings.rag_use_ai_embeddings {
                    crate::rag_engine::prewarm_local_embedder_async(storage.data_dir.clone());
                }
            }

            let state = AppState {
                storage: Arc::clone(&storage),
                ai,
                mobile: Arc::clone(&mobile),
                audio,
                analytics,
                screenshot_seq: AtomicU64::new(1),
                session_id: Mutex::new(Utc::now().timestamp_millis().max(1) as u64),
                session_date: Mutex::new(Utc::now().to_rfc3339()),
                overlay_visible: AtomicBool::new(false),
                overlay_has_cards: AtomicBool::new(false),
                overlay_collapsed: AtomicBool::new(false),
                overlay_pre_collapse_bounds: Mutex::new((
                    settings.overlay_x.unwrap_or(100),
                    settings.overlay_y.unwrap_or(60),
                    settings.overlay_width.unwrap_or(480),
                    settings.overlay_height.unwrap_or(580),
                )),
                overlay_ghost_hidden: AtomicBool::new(false),
                overlay_follow_up: AtomicBool::new(false),
                preferred_ip: Mutex::new(None),
                active_practice_question: Mutex::new((String::new(), Vec::new())),
                quota_remaining_secs: Mutex::new(None),
                quota_unlimited: AtomicBool::new(false),
                quota_exhausted: AtomicBool::new(false),
                quota_ticker_active: AtomicBool::new(false),
                quota_last_sync_at: Mutex::new(None),
                quota_snapshot: Mutex::new(Value::Null),
            };
            sync_mobile_settings(&state, &settings);

            // Configure Control window (auto-fit inside screen work area above Taskbar / Dock)
            if let Some(ctrl) = app.get_webview_window("control") {
                fit_window_to_work_area(&ctrl, CONTROL_IDEAL_WIDTH, CONTROL_IDEAL_HEIGHT);
                apply_control_stealth_state(&ctrl, settings.app_stealth_enabled);
                #[cfg(windows)]
                {
                    let _ = ctrl.with_webview(|wv| {
                        use webview2_com::Microsoft::Web::WebView2::Win32::{
                            COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_CAMERA,
                            COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
                        };
                        use webview2_com::PermissionRequestedEventHandler;
                        unsafe {
                            if let Ok(core) = wv.controller().CoreWebView2() {
                                let mut token = 0i64;
                                let _ = core.add_PermissionRequested(
                                    &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                                        if let Some(args) = args {
                                            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                                            if args.PermissionKind(&mut kind).is_ok()
                                                && (kind == COREWEBVIEW2_PERMISSION_KIND_CAMERA
                                                    || kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE)
                                            {
                                                let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW);
                                            }
                                        }
                                        Ok(())
                                    })),
                                    &mut token,
                                );
                            }
                        }
                    });
                }
                anchor_control_top_center(&ctrl);
                let app_ctrl = app.handle().clone();
                ctrl.on_window_event(move |ev| {
                    if let WindowEvent::CloseRequested { api, .. } = ev {
                        api.prevent_close();
                        let st = app_ctrl.state::<AppState>();
                        st.ai.abort_active();
                        if let Ok(mut g) = st.analytics.vision.lock() {
                            g.unload();
                        }
                        st.audio
                            .stop_listening(&app_ctrl, &st.storage, &st.mobile);
                        let mobile_stop = Arc::clone(&st.mobile);
                        let storage_chk = Arc::clone(&st.storage);
                        let app_exit = app_ctrl.clone();
                        set_keep_awake(false);
                        tauri::async_runtime::spawn(async move {
                            mobile_stop.stop().await;
                            storage_chk.checkpoint_kb();
                            app_exit.exit(0);
                        });
                    }
                });
            }

            // Configure Stealth Overlay window (restored position/size, WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE)
            if let Some(overlay) = app.get_webview_window("overlay") {
                if let (Some(w), Some(h)) = (settings.overlay_width, settings.overlay_height) {
                    let _ = overlay.set_size(Size::Physical(PhysicalSize::new(
                        w.clamp(340, 1400),
                        h.clamp(220, 1200),
                    )));
                }
                if let (Some(x), Some(y)) = (settings.overlay_x, settings.overlay_y) {
                    if let Ok(monitors) = overlay.available_monitors() {
                        let on_screen = monitors.iter().any(|m| {
                            let mp = m.position();
                            let ms = m.size();
                            x >= mp.x - 100
                                && y >= mp.y - 40
                                && x < mp.x + ms.width as i32
                                && y < mp.y + ms.height as i32
                        });
                        if on_screen {
                            let _ = overlay.set_position(Position::Physical(PhysicalPosition::new(x, y)));
                        }
                    }
                }
                apply_content_protection(&overlay);
                ensure_window_inside_work_area(&overlay);
                set_overlay_no_activate(&overlay, true);
                set_overlay_opacity_and_clickthrough(&overlay, settings.opacity, false);

                let app_ov = app.handle().clone();
                overlay.on_window_event(move |ev| {
                    if let WindowEvent::CloseRequested { api, .. } = ev {
                        api.prevent_close();
                        let st = app_ov.state::<AppState>();
                        toggle_overlay_visibility_impl(&app_ov, &st, Some(false));
                    }
                });
            }

            // Keep-awake only runs during active listening sessions so idle laptops can sleep.
            cleanup_stale_update_files(&state.storage.data_dir);
            app.manage(state);

            // Always open the main application window normally (not minimized or hidden in dot mode).
            show_control_window(app.handle());

            register_global_shortcuts(app.handle());
            spawn_mobile_action_pump(app.handle().clone(), action_rx);
            // Persist-once policy: NEVER auto-run embedding generation on app launch; SQLite already holds saved vectors.

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            import_electron_api_keys,
            update_settings,
            get_system_prompt_preview,
            get_llm_catalog,
            refresh_llm_catalog,
            admin_save_llm_catalog,
            admin_sync_live_models,
            list_displays,
            move_overlay_to_display,
            snap_overlay_webcam,
            save_overlay_bounds,
            show_overlay,
            hide_overlay,
            toggle_overlay,
            set_overlay_interactive,
            toggle_overlay_collapse,
            expand_overlay_from_dot,
            minimize_to_logo,
            on_logo_clicked,
            get_overlay_collapsed_state,
            open_external_url,
            open_web_dashboard,
            start_desktop_oauth_login,
            check_desktop_auth_heartbeat,
            get_daily_quota,
            check_and_download_update,
            install_downloaded_update,
            logout_desktop_account,
            minimize_control,
            auto_minimize_control,
            close_app,
            capture_screen,
            get_staged_screenshots,
            clear_staged_screenshots,
            capture_and_solve,
            get_audio_devices,
            start_listening,
            stop_listening,
            end_interview,
            show_control,
            toggle_mic_pause,
            set_long_q_mode,
            get_stt_status,
            answer_pending_or_current,
            reject_pending,
            clear_transcripts,
            ask_ai,
            abort_ai,
            clear_overlay,
            run_deepseek_tool,
            get_doc_summaries,
            pick_resume_file,
            upload_resume_base64,
            remove_resume_doc,
            toggle_resume_doc,
            clear_resume,
            pick_reference_files,
            upload_reference_base64,
            remove_reference_doc,
            toggle_reference_doc,
            clear_reference_docs,
            list_cloud_files,
            upload_cloud_file_base64,
            delete_cloud_file,
            sync_cloud_files_to_kb,
            reindex_rag_embeddings,
            get_reference_doc_chunks,
            search_rag_knowledge_base,
            get_session_summaries,
            get_session_detail,
            start_new_session,
            save_candidate_note,
            export_session,
            start_mobile_mirror,
            stop_mobile_mirror,
            get_mobile_mirror_info,
            regenerate_mobile_token,
            sync_follow_up_mode,
            set_real_delivery_tracking,
            get_vision_models_status,
            prepare_vision_models,
            clear_vision_model_cache,
            generate_mock_question,
            generate_practice_deck,
            practice_test_in_overlay,
            show_practice_qa_in_overlay,
            focus_overlay_card,
            notify_overlay_card_focused,
            fit_control_to_screen,
            start_mock_answer,
            analyze_mock_frame,
            unload_mock_vision,
            stop_mock_answer,
            evaluate_mock_qa,
            get_computed_session_analytics,
            generate_session_analytics_report,
            clear_session_analytics
        ])
        .run(tauri::generate_context!())
        .expect("error while running Talently AI application");
}
