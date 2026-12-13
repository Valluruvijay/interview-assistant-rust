use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Query, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use qrcode::{render::svg, QrCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex, oneshot};

use crate::models::{LanInterface, MobileMirrorInfo, StagedScreenshot};

const DEFAULT_PORT: u16 = 47832;
const MAX_PAIRS: usize = 40;
const MAX_SHOT_PAIRS: usize = 8;
const MAX_CLIENTS: usize = 10;
const MAX_STAGED_SHOTS: usize = 6;
const MAX_PAIR_ANSWER_CHARS: usize = 48_000;

const MOBILE_HTML: &str = include_str!("../../ui/mobile.html");
const MARKDOWN_JS: &str = include_str!("../../ui/markdownRenderer.js");
const MOBILE_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' ws: wss:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobilePair {
    pub id: u64,
    pub question: String,
    pub intent: String,
    pub start_time: i64,
    #[serde(default)]
    pub screenshots: Vec<String>,
    pub answer: String,
    pub done: bool,
    pub rejected: bool,
    pub ttft_sec: Option<f64>,
    pub duration_sec: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileModelBadge {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileStateSnapshot {
    pub pairs: Vec<MobilePair>,
    pub staged_screenshots: Vec<StagedScreenshot>,
    pub interviewer_interim: String,
    pub pending_question: Option<String>,
    pub is_reasoning: bool,
    pub auto_send: bool,
    pub follow_up: bool,
    pub mic_listening: bool,
    pub overlay_visible: bool,
    pub model: MobileModelBadge,
}

#[derive(Debug, Clone)]
pub enum MobileAction {
    Ask(String),
    AskStaged { question: String, include_speech: bool },
    TriggerAnswer,
    SendPending,
    DiscardPending,
    CaptureScreen,
    ClearStagedShots,
    ToggleFollowup,
    ToggleAutosend,
    ToggleOverlay,
    Clear,
    Scroll { ratio: f64, pair_index: i64, pair_ratio: f64 },
}

struct AuthFailure {
    count: u32,
    reset_at: i64,
}

pub struct MobileMirror {
    inner: Arc<MobileMirrorInner>,
}

struct MobileMirrorInner {
    running: AtomicBool,
    port: Mutex<u16>,
    token: Mutex<String>,
    next_id: AtomicU64,
    connected_clients: AtomicUsize,
    state: Mutex<MobileStateSnapshot>,
    auth_failures: Mutex<HashMap<String, AuthFailure>>,
    tx_broadcast: broadcast::Sender<String>,
    action_tx: mpsc::UnboundedSender<MobileAction>,
    clients_changed_cb: Mutex<Option<Box<dyn Fn(usize) + Send + Sync>>>,
    lifecycle_lock: AsyncMutex<()>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

impl MobileMirror {
    pub fn new<F>(on_clients_changed: F) -> (Self, mpsc::UnboundedReceiver<MobileAction>)
    where
        F: Fn(usize) + Send + Sync + 'static,
    {
        let (tx_broadcast, _) = broadcast::channel(512);
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(MobileMirrorInner {
            running: AtomicBool::new(false),
            port: Mutex::new(DEFAULT_PORT),
            token: Mutex::new(generate_token()),
            next_id: AtomicU64::new(1),
            connected_clients: AtomicUsize::new(0),
            state: Mutex::new(MobileStateSnapshot {
                pairs: Vec::new(),
                staged_screenshots: Vec::new(),
                interviewer_interim: String::new(),
                pending_question: None,
                is_reasoning: false,
                auto_send: true,
                follow_up: false,
                mic_listening: false,
                overlay_visible: false,
                model: MobileModelBadge {
                    provider: String::new(),
                    model: String::new(),
                },
            }),
            auth_failures: Mutex::new(HashMap::new()),
            tx_broadcast,
            action_tx,
            clients_changed_cb: Mutex::new(Some(Box::new(on_clients_changed))),
            lifecycle_lock: AsyncMutex::new(()),
            shutdown_tx: Mutex::new(None),
        });
        (Self { inner }, action_rx)
    }

    pub async fn start(&self, preferred_port: Option<u16>) -> Result<MobileMirrorInfo, String> {
        let _guard = self.inner.lifecycle_lock.lock().await;
        if self.inner.running.load(Ordering::SeqCst) {
            return Ok(self.get_info(None));
        }

        let target = preferred_port.unwrap_or(DEFAULT_PORT);
        let listener = match tokio::net::TcpListener::bind(("0.0.0.0", target)).await {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind(("0.0.0.0", 0))
                .await
                .map_err(|e| format!("Failed to bind MobileMirror: {e}"))?,
        };
        let bound_port = listener.local_addr().map_err(|e| e.to_string())?.port();
        if let Ok(mut p) = self.inner.port.lock() {
            *p = bound_port;
        }
        self.inner.running.store(true, Ordering::SeqCst);

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        if let Ok(mut s) = self.inner.shutdown_tx.lock() {
            *s = Some(shutdown_tx);
        }

        let root_router = Router::new()
            .route("/", get(handle_root_or_ws))
            .route("/index.html", get(serve_mobile_html))
            .route("/markdown.js", get(serve_markdown_js))
            .route("/health", get(serve_health))
            .with_state(Arc::clone(&self.inner));

        let inner_ref = Arc::clone(&self.inner);
        tauri::async_runtime::spawn(async move {
            let svc = root_router.into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, svc)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await;
            inner_ref.running.store(false, Ordering::SeqCst);
        });

        Ok(self.get_info(None))
    }

    pub async fn stop(&self) {
        let _guard = self.inner.lifecycle_lock.lock().await;
        self.inner.running.store(false, Ordering::SeqCst);
        if let Ok(mut tx) = self.inner.shutdown_tx.lock() {
            if let Some(sender) = tx.take() {
                let _ = sender.send(());
            }
        }
        if let Ok(mut af) = self.inner.auth_failures.lock() {
            af.clear();
        }
        self.inner.connected_clients.store(0, Ordering::SeqCst);
        self.inner.notify_clients();
    }

    pub fn get_info(&self, preferred_ip: Option<&str>) -> MobileMirrorInfo {
        let interfaces = get_lan_addresses();
        let active_ip = preferred_ip
            .and_then(|ip| interfaces.iter().find(|i| i.address == ip))
            .or_else(|| interfaces.first())
            .map(|i| i.address.clone())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = self.inner.port.lock().map(|p| *p).unwrap_or(DEFAULT_PORT);
        let token = self.inner.token.lock().map(|t| t.clone()).unwrap_or_default();
        let url = format!("http://{active_ip}:{port}/?token={token}");
        let qr_data_url = render_qr_svg_data_uri(&url);
        MobileMirrorInfo {
            running: self.inner.running.load(Ordering::SeqCst),
            port,
            active_ip,
            url,
            qr_data_url,
            interfaces,
            connected_clients: self.inner.connected_clients.load(Ordering::SeqCst),
        }
    }

    pub fn regenerate_token(&self, preferred_ip: Option<&str>) -> MobileMirrorInfo {
        if let Ok(mut t) = self.inner.token.lock() {
            *t = generate_token();
        }
        if let Ok(mut af) = self.inner.auth_failures.lock() {
            af.clear();
        }
        self.inner.broadcast_json(&json!({ "type": "token-expired" }));
        self.get_info(preferred_ip)
    }

    pub fn update_state_patch(&self, patch: Value) {
        if let Ok(mut s) = self.inner.state.lock() {
            if let Some(v) = patch.get("autoSend").and_then(|x| x.as_bool()) {
                s.auto_send = v;
            }
            if let Some(v) = patch.get("followUp").and_then(|x| x.as_bool()) {
                s.follow_up = v;
            }
            if let Some(v) = patch.get("micListening").and_then(|x| x.as_bool()) {
                s.mic_listening = v;
            }
            if let Some(v) = patch.get("overlayVisible").and_then(|x| x.as_bool()) {
                s.overlay_visible = v;
            }
            if let Some(m) = patch.get("model") {
                if let (Some(p), Some(md)) = (
                    m.get("provider").and_then(|x| x.as_str()),
                    m.get("model").and_then(|x| x.as_str()),
                ) {
                    s.model = MobileModelBadge {
                        provider: p.to_string(),
                        model: md.to_string(),
                    };
                }
            }
        }
        self.inner.broadcast_json(&json!({ "type": "state", "patch": patch }));
    }

    pub fn on_question_asked(&self, question: &str, intent: &str, start_time: i64, screenshots: Vec<String>) {
        let pair_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let pair = MobilePair {
            id: pair_id,
            question: question.to_string(),
            intent: intent.to_string(),
            start_time,
            screenshots,
            answer: String::new(),
            done: false,
            rejected: false,
            ttft_sec: None,
            duration_sec: None,
        };
        let prune_msg = if let Ok(mut s) = self.inner.state.lock() {
            s.pending_question = None;
            s.interviewer_interim.clear();
            s.is_reasoning = false;
            s.pairs.push(pair.clone());
            trim_pairs(&mut s.pairs)
        } else {
            None
        };
        if let Some(p_msg) = prune_msg {
            self.inner.broadcast_json(&p_msg);
        }
        self.inner.broadcast_json(&json!({ "type": "question-asked", "pair": pair }));
    }

    pub fn on_interviewer_interim(&self, text: &str) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.interviewer_interim = text.to_string();
        }
        self.inner.broadcast_json(&json!({ "type": "interviewer-interim", "text": text }));
    }

    pub fn on_reasoning_status(&self, is_reasoning: bool) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.is_reasoning = is_reasoning;
        }
        self.inner.broadcast_json(&json!({ "type": "reasoning-status", "isReasoning": is_reasoning }));
    }

    pub fn on_answer_chunk(&self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let payload = if let Ok(mut s) = self.inner.state.lock() {
            s.is_reasoning = false;
            let need_new = s
                .pairs
                .last()
                .map(|p| p.done || p.rejected)
                .unwrap_or(true);
            if need_new {
                let pair_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
                let p = MobilePair {
                    id: pair_id,
                    question: "⚡ AI Answer".to_string(),
                    intent: String::new(),
                    start_time: Utc::now().timestamp_millis(),
                    screenshots: Vec::new(),
                    answer: String::new(),
                    done: false,
                    rejected: false,
                    ttft_sec: None,
                    duration_sec: None,
                };
                s.pairs.push(p.clone());
                self.inner.broadcast_json(&json!({ "type": "question-asked", "pair": p }));
            }
            let pair = s.pairs.last_mut().unwrap();
            if pair.ttft_sec.is_none() {
                let sec = (Utc::now().timestamp_millis() - pair.start_time) as f64 / 1000.0;
                pair.ttft_sec = Some((sec * 10.0).round() / 10.0);
            }
            if pair.answer.len() < MAX_PAIR_ANSWER_CHARS {
                let rem = MAX_PAIR_ANSWER_CHARS - pair.answer.len();
                let mut add = chunk.to_string();
                if add.len() > rem {
                    add = add.chars().take(rem.saturating_sub(42)).collect::<String>()
                        + "\n\n_[Response clipped at 48KB mobile limit]_";
                }
                pair.answer.push_str(&add);
                Some(json!({
                    "type": "answer-chunk",
                    "pairId": pair.id,
                    "chunk": add,
                    "ttftSec": pair.ttft_sec
                }))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(p) = payload {
            self.inner.broadcast_json(&p);
        }
    }

    pub fn on_answer_done(&self) {
        let msg = if let Ok(mut s) = self.inner.state.lock() {
            s.is_reasoning = false;
            if let Some(pair) = s.pairs.last_mut().filter(|p| !p.done && !p.rejected) {
                pair.done = true;
                let sec = (Utc::now().timestamp_millis() - pair.start_time) as f64 / 1000.0;
                pair.duration_sec = Some((sec * 10.0).round() / 10.0);
                json!({
                    "type": "answer-done",
                    "pairId": pair.id,
                    "durationSec": pair.duration_sec,
                    "ttftSec": pair.ttft_sec
                })
            } else {
                json!({ "type": "answer-done", "pairId": Value::Null })
            }
        } else {
            json!({ "type": "answer-done", "pairId": Value::Null })
        };
        self.inner.broadcast_json(&msg);
    }

    pub fn on_answer_clear(&self) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.pairs.clear();
            s.staged_screenshots.clear();
            s.interviewer_interim.clear();
            s.pending_question = None;
            s.is_reasoning = false;
        }
        self.inner.broadcast_json(&json!({ "type": "answer-clear" }));
    }

    pub fn on_staged_screenshot(&self, shot: StagedScreenshot) -> Vec<StagedScreenshot> {
        let list = if let Ok(mut s) = self.inner.state.lock() {
            s.staged_screenshots.push(shot);
            if s.staged_screenshots.len() > MAX_STAGED_SHOTS {
                let drop_n = s.staged_screenshots.len() - MAX_STAGED_SHOTS;
                s.staged_screenshots.drain(0..drop_n);
            }
            s.staged_screenshots.clone()
        } else {
            Vec::new()
        };
        self.inner.broadcast_json(&json!({ "type": "staged-screenshots", "shots": list }));
        list
    }

    pub fn consume_staged_screenshots(&self) -> Vec<StagedScreenshot> {
        let out = if let Ok(mut s) = self.inner.state.lock() {
            std::mem::take(&mut s.staged_screenshots)
        } else {
            Vec::new()
        };
        self.inner.broadcast_json(&json!({ "type": "staged-screenshots", "shots": [] }));
        out
    }

    pub fn clear_staged_screenshots(&self) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.staged_screenshots.clear();
        }
        self.inner.broadcast_json(&json!({ "type": "staged-screenshots", "shots": [] }));
    }

    pub fn get_staged_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|s| s.staged_screenshots.len())
            .unwrap_or(0)
    }

    pub fn get_staged_screenshots(&self) -> Vec<StagedScreenshot> {
        self.inner
            .state
            .lock()
            .map(|s| s.staged_screenshots.clone())
            .unwrap_or_default()
    }

    pub fn on_pending_question(&self, text: &str) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.pending_question = Some(text.to_string());
        }
        self.inner.broadcast_json(&json!({ "type": "pending-question", "text": text }));
    }

    pub fn on_pending_rejected(&self, text: &str) {
        let msg = if let Ok(mut s) = self.inner.state.lock() {
            s.pending_question = None;
            s.interviewer_interim.clear();
            if !text.trim().is_empty() {
                let pair = MobilePair {
                    id: self.inner.next_id.fetch_add(1, Ordering::Relaxed),
                    question: text.to_string(),
                    intent: String::new(),
                    start_time: Utc::now().timestamp_millis(),
                    screenshots: Vec::new(),
                    answer: String::new(),
                    done: true,
                    rejected: true,
                    ttft_sec: None,
                    duration_sec: None,
                };
                s.pairs.push(pair.clone());
                json!({ "type": "pending-question-rejected", "pair": pair })
            } else {
                json!({ "type": "pending-question-cleared" })
            }
        } else {
            json!({ "type": "pending-question-cleared" })
        };
        self.inner.broadcast_json(&msg);
    }

    pub fn on_pending_cleared(&self) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.pending_question = None;
        }
        self.inner.broadcast_json(&json!({ "type": "pending-question-cleared" }));
    }
}

impl MobileMirrorInner {
    fn broadcast_json(&self, val: &Value) {
        if let Ok(txt) = serde_json::to_string(val) {
            let _ = self.tx_broadcast.send(txt);
        }
    }

    fn notify_clients(&self) {
        let count = self.connected_clients.load(Ordering::SeqCst);
        if let Ok(cb) = self.clients_changed_cb.lock() {
            if let Some(f) = cb.as_ref() {
                f(count);
            }
        }
    }

    fn check_token(&self, provided: Option<&str>, ip: &str) -> Result<(), StatusCode> {
        if let Ok(af) = self.auth_failures.lock() {
            let now = Utc::now().timestamp_millis();
            if let Some(entry) = af.get(ip) {
                if now <= entry.reset_at && entry.count >= 25 {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
            }
        }
        let expected = self.token.lock().map(|t| t.clone()).unwrap_or_default();
        let valid = provided
            .map(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
            .unwrap_or(false);
        if !valid {
            if let Ok(mut af) = self.auth_failures.lock() {
                if af.len() > 200 {
                    af.clear();
                }
                let now = Utc::now().timestamp_millis();
                let entry = af.entry(ip.to_string()).or_insert(AuthFailure {
                    count: 0,
                    reset_at: now + 60_000,
                });
                if now > entry.reset_at {
                    entry.count = 1;
                    entry.reset_at = now + 60_000;
                } else {
                    entry.count += 1;
                }
            }
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
}

async fn handle_root_or_ws(
    State(inner): State<Arc<MobileMirrorInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
    ws_res: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let ip = addr.ip().to_string();
    if let Err(code) = inner.check_token(q.token.as_deref(), &ip) {
        return (code, "Unauthorized or rate limited — scan a fresh QR code.").into_response();
    }
    let is_ws = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if is_ws {
        if let Ok(ws) = ws_res {
            if inner.connected_clients.load(Ordering::SeqCst) >= MAX_CLIENTS {
                return (StatusCode::SERVICE_UNAVAILABLE, "Max mobile clients connected").into_response();
            }
            return ws.on_upgrade(move |socket| handle_ws_client(socket, inner));
        }
    }
    serve_mobile_html_response()
}

async fn serve_mobile_html(
    State(inner): State<Arc<MobileMirrorInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(code) = inner.check_token(q.token.as_deref(), &addr.ip().to_string()) {
        return (code, "Unauthorized").into_response();
    }
    serve_mobile_html_response()
}

fn serve_mobile_html_response() -> Response {
    let mut res = Html(MOBILE_HTML).into_response();
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(MOBILE_CSP));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn serve_markdown_js(
    State(inner): State<Arc<MobileMirrorInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(code) = inner.check_token(q.token.as_deref(), &addr.ip().to_string()) {
        return (code, "Unauthorized").into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MARKDOWN_JS,
    )
        .into_response()
}

async fn serve_health(
    State(inner): State<Arc<MobileMirrorInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(code) = inner.check_token(q.token.as_deref(), &addr.ip().to_string()) {
        return (code, "Unauthorized").into_response();
    }
    Json(json!({
        "ok": true,
        "clients": inner.connected_clients.load(Ordering::SeqCst)
    }))
    .into_response()
}

async fn handle_ws_client(socket: WebSocket, inner: Arc<MobileMirrorInner>) {
    inner.connected_clients.fetch_add(1, Ordering::SeqCst);
    inner.notify_clients();

    let (mut sender, mut receiver) = socket.split();
    let mut rx = inner.tx_broadcast.subscribe();

    // Send compact snapshot (keeping screenshots on latest 3 pairs only)
    let snap_txt = if let Ok(s) = inner.state.lock() {
        let keep_from = s.pairs.len().saturating_sub(3);
        let compact_pairs: Vec<MobilePair> = s
            .pairs
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if i < keep_from && !p.screenshots.is_empty() {
                    let mut cp = p.clone();
                    cp.screenshots.clear();
                    cp
                } else {
                    p.clone()
                }
            })
            .collect();
        let mut snap = s.clone();
        snap.pairs = compact_pairs;
        serde_json::to_string(&json!({ "type": "snapshot", "state": snap })).ok()
    } else {
        None
    };

    if let Some(txt) = snap_txt {
        if sender.send(Message::Text(txt.into())).await.is_err() {
            inner.connected_clients.fetch_sub(1, Ordering::SeqCst);
            inner.notify_clients();
            return;
        }
    }

    let (pong_tx, mut pong_rx) = mpsc::channel::<Message>(16);
    let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(12));
    ping_interval.tick().await;

    let write_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = ping_interval.tick() => {
                    if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                Some(direct) = pong_rx.recv() => {
                    if sender.send(direct).await.is_err() {
                        break;
                    }
                }
                res = rx.recv() => {
                    match res {
                        Ok(txt) => {
                            if sender.send(Message::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(raw) = msg {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw.as_str()) {
                if parsed.get("type").and_then(|v| v.as_str()) == Some("ping") {
                    let _ = pong_tx.try_send(Message::Text(r#"{"type":"pong"}"#.into()));
                    continue;
                }
                if let Some(act) = parse_mobile_action(&parsed) {
                    let _ = inner.action_tx.send(act);
                }
            }
        } else if matches!(msg, Message::Close(_)) {
            break;
        }
    }

    write_task.abort();
    inner.connected_clients.fetch_sub(1, Ordering::SeqCst);
    inner.notify_clients();
}

pub(crate) fn parse_mobile_action(val: &Value) -> Option<MobileAction> {
    let action = val.get("action")?.as_str()?;
    match action {
        "ask" => {
            let q = val.get("question")?.as_str()?.trim();
            if q.is_empty() { None } else { Some(MobileAction::Ask(q.chars().take(4000).collect())) }
        }
        "ask-staged" => {
            let question = val
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .chars()
                .take(4000)
                .collect();
            let include_speech = val.get("includeSpeech").and_then(|v| v.as_bool()).unwrap_or(true);
            Some(MobileAction::AskStaged { question, include_speech })
        }
        "trigger-answer" => Some(MobileAction::TriggerAnswer),
        "send-pending" => Some(MobileAction::SendPending),
        "discard-pending" => Some(MobileAction::DiscardPending),
        "capture-screen" | "capture-screen-stage" => Some(MobileAction::CaptureScreen),
        "clear-staged-shots" => Some(MobileAction::ClearStagedShots),
        "toggle-followup" => Some(MobileAction::ToggleFollowup),
        "toggle-autosend" => Some(MobileAction::ToggleAutosend),
        "toggle-overlay" => Some(MobileAction::ToggleOverlay),
        "clear" => Some(MobileAction::Clear),
        "scroll" => {
            let ratio = val.get("ratio").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0);
            let pair_index = val.get("pairIndex").and_then(|v| v.as_i64()).unwrap_or(-1).max(-1);
            let pair_ratio = val.get("pairRatio").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0);
            Some(MobileAction::Scroll { ratio, pair_index, pair_ratio })
        }
        _ => None,
    }
}

fn trim_pairs(pairs: &mut Vec<MobilePair>) -> Option<Value> {
    let mut pruned = false;
    if pairs.len() > MAX_PAIRS {
        let drop_n = pairs.len() - MAX_PAIRS;
        pairs.drain(0..drop_n);
        pruned = true;
    }
    let cutoff = pairs.len().saturating_sub(MAX_SHOT_PAIRS);
    let mut stripped = false;
    for p in pairs.iter_mut().take(cutoff) {
        if !p.screenshots.is_empty() {
            p.screenshots.clear();
            stripped = true;
        }
    }
    if (pruned || stripped) && !pairs.is_empty() {
        let min_id = pairs[0].id;
        let strip_before_id = pairs.get(cutoff).map(|p| p.id).unwrap_or(0);
        Some(json!({ "type": "prune", "minPairId": min_id, "stripBeforeId": strip_before_id }))
    } else {
        None
    }
}

fn get_lan_addresses() -> Vec<LanInterface> {
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut scored: Vec<(i32, LanInterface)> = Vec::new();
    for iface in addrs {
        let IpAddr::V4(v4) = iface.ip() else { continue };
        if v4.is_loopback() || v4.is_link_local() {
            continue;
        }
        let addr_str = v4.to_string();
        if !seen.insert(addr_str.clone()) {
            continue;
        }
        let lower = iface.name.to_lowercase();
        let mut score = 0i32;
        if lower.contains("wi-fi") || lower.contains("wifi") || lower.contains("wlan") || lower.contains("wireless") {
            score += 40;
        } else if lower.contains("ethernet") || lower.contains("lan") {
            score += 30;
        }
        if lower.contains("vethernet") || lower.contains("wsl") || lower.contains("virtual") || lower.contains("vmware") || lower.contains("hyper-v") || lower.contains("docker") {
            score -= 50;
        }
        if addr_str.starts_with("192.168.") {
            score += 20;
        } else if addr_str.starts_with("10.") {
            score += 15;
        }
        scored.push((score, LanInterface { name: iface.name, address: addr_str }));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().map(|(_, i)| i).collect()
}

pub(crate) fn render_qr_svg_data_uri(url: &str) -> String {
    let Ok(code) = QrCode::new(url.as_bytes()) else {
        return String::new();
    };
    let svg_str = code
        .render()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#0d1117"))
        .light_color(svg::Color("#ffffff"))
        .build();
    format!("data:image/svg+xml;base64,{}", B64.encode(svg_str.as_bytes()))
}

fn generate_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mobile_mirror_serves_auth_gated_routes_and_qr() {
        let (mirror, _rx) = MobileMirror::new(|_| {});
        let info = mirror.start(Some(0)).await.expect("start failed");
        assert!(info.running);
        assert!(info.qr_data_url.starts_with("data:image/svg+xml;base64,"));
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"wrong!"));

        // Verify local HTTP health + token gating
        let port = info.port;
        let token = mirror.inner.token.lock().unwrap().clone();
        let client = reqwest::Client::new();

        let unauth_health = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            .expect("unauth health req");
        assert_eq!(unauth_health.status(), 403);

        let health = client
            .get(format!("http://127.0.0.1:{port}/health?token={token}"))
            .send()
            .await
            .expect("health req");
        assert_eq!(health.status(), 200);

        let unauth = client
            .get(format!("http://127.0.0.1:{port}/?token=bad"))
            .send()
            .await
            .expect("unauth req");
        assert_eq!(unauth.status(), 403);

        let auth = client
            .get(format!("http://127.0.0.1:{port}/?token={token}"))
            .send()
            .await
            .expect("auth req");
        assert_eq!(auth.status(), 200);
        let html = auth.text().await.unwrap();
        assert!(html.contains("<!DOCTYPE html>"));

        mirror.on_question_asked("Test Q", "Concept", 1000, Vec::new());
        mirror.on_answer_chunk("Chunk 1 ");
        mirror.on_answer_done();
        let staged = StagedScreenshot {
            id: 1,
            filename: "shot.jpg".into(),
            file_path: "C:\\tmp\\shot.jpg".into(),
            data_uri: "data:image/jpeg;base64,abc".into(),
        };
        assert_eq!(mirror.on_staged_screenshot(staged).len(), 1);
        assert_eq!(mirror.consume_staged_screenshots().len(), 1);
        assert_eq!(mirror.get_staged_count(), 0);

        mirror.stop().await;
    }
}
