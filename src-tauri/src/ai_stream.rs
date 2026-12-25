use chrono::Utc;
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::sync::oneshot;

use crate::docs_parser::build_resume_context;
use crate::rag_engine::retrieve_enterprise_rag_refs;
use crate::mobile_mirror::MobileMirror;
use crate::models::{AppSettings, InterviewSession, SessionQaItem};
use crate::storage::StorageManager;

/// Reasoning think-tag markers, written with unicode escapes so the raw
/// tag sequences never appear verbatim in string literals.
pub(crate) const THINK_OPEN: &str = "\u{3c}think\u{3e}";
pub(crate) const THINK_CLOSE: &str = "\u{3c}/think\u{3e}";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskQuestionRequest {
    pub question: String,
    #[serde(default)]
    pub screenshots: Vec<String>,
    #[serde(default)]
    pub screenshot_path: Option<String>,
    #[serde(default)]
    pub test_mode: bool,
    #[serde(default)]
    pub follow_up: bool,
    #[serde(default)]
    pub history_qa: Vec<SessionQaItem>,
    #[serde(default)]
    pub models_to_try: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct QuestionEventPayload {
    question: String,
    intent: String,
    start_time: i64,
    screenshots: Vec<String>,
}

pub struct AiOrchestrator {
    pub http: Client,
    active_gen: AtomicU64,
    cancel_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl AiOrchestrator {
    pub fn new() -> Self {
        let http = Client::builder()
            .tcp_keepalive(std::time::Duration::from_secs(20))
            .pool_idle_timeout(std::time::Duration::from_secs(300))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            active_gen: AtomicU64::new(0),
            cancel_tx: Mutex::new(None),
        }
    }

    pub fn warm_provider(&self, provider: &str) {
        let url = match provider {
            "chatgpt" => "https://api.openai.com/v1/models",
            "gemini" | "gemini2" => "https://generativelanguage.googleapis.com/v1beta/models",
            "groq" => "https://api.groq.com/openai/v1/models",
            "cerebras" => "https://api.cerebras.ai/v1/models",
            "deepseek" => "https://api.deepseek.com/models",
            "sarvam" => "https://api.sarvam.ai/v1",
            _ => return,
        };
        let client = self.http.clone();
        let u = url.to_string();
        tauri::async_runtime::spawn(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(2500), client.head(&u).send()).await;
        });
    }

    pub fn abort_active(&self) {
        self.active_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut tx) = self.cancel_tx.lock() {
            if let Some(sender) = tx.take() {
                let _ = sender.send(());
            }
        }
    }

    pub async fn ask_question(
        &self,
        app: AppHandle,
        storage: Arc<StorageManager>,
        mobile: Arc<MobileMirror>,
        mut req: AskQuestionRequest,
        session_id: u64,
        session_date: String,
    ) {
        self.abort_active();
        let my_gen = self.active_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        if let Ok(mut guard) = self.cancel_tx.lock() {
            *guard = Some(cancel_tx);
        }

        if req.history_qa.is_empty() {
            req.history_qa = storage.get_session_qa_by_id(session_id);
        }

        let start_ms = Utc::now().timestamp_millis();
        let settings = storage.get_settings();
        let provider = if settings.provider == "zai" {
            "cerebras".to_string()
        } else if settings.provider.is_empty() {
            "chatgpt".to_string()
        } else {
            settings.provider.clone()
        };
        // Admin-curated model catalog: silently route non-admin users away from
        // models the administrator disabled (their cache holds only enabled
        // entries, so the fallback picks an approved model of the same provider
        // — or any enabled provider if that one was fully turned off).
        let (provider, catalog_forced_model) =
            match crate::model_catalog::enforce_catalog(
                &settings,
                &provider,
                req.models_to_try.first().map(|s| s.as_str()),
            ) {
                Some((p, m)) => (p, Some(m)),
                None => (provider, None),
            };

        let mut question = clean_question_prefix(&req.question);
        let safe_shots: Vec<String> = req
            .screenshots
            .into_iter()
            .filter(|s| s.starts_with("data:image/"))
            .collect();
        let mut active_images = safe_shots.clone();

        // Text-only providers use fast Vision OCR first when screenshots exist
        let vision_providers = ["gemini", "gemini2", "groq", "chatgpt"];
        if !active_images.is_empty() && !vision_providers.contains(&provider.as_str()) {
            let _ = app.emit("ai-status", "🔍 Reading screen via Vision OCR…");
            let groq_key = resolve_provider_key(&settings, "groq");
            let gem_key = resolve_provider_key(&settings, "gemini2");
            let mut ocr_futures = Vec::new();
            for img in &active_images {
                ocr_futures.push(run_fast_ocr(&self.http, &groq_key, &gem_key, img));
            }
            let ocr_res = tokio::select! {
                _ = &mut cancel_rx => {
                    return;
                }
                res = futures_util::future::join_all(ocr_futures) => res
            };
            let extracted: Vec<String> = ocr_res
                .into_iter()
                .enumerate()
                .filter_map(|(idx, s)| {
                    if s.trim().is_empty() {
                        None
                    } else if active_images.len() > 1 {
                        Some(format!("\n\n--- Part {} ---\n{}", idx + 1, s.trim()))
                    } else {
                        Some(s.trim().to_string())
                    }
                })
                .collect();
            let joined = extracted.join("").trim().to_string();
            if !joined.is_empty() {
                question = format!("[SCREEN CONTENT — EXTRACTED FROM SCREENSHOT]\n{joined}{}", if question.is_empty() { String::new() } else { format!("\n\n{question}") });
            } else {
                question = format!("{}\n\n[Screenshot captured; selected model is text-only and OCR was unavailable.]", question);
            }
            active_images.clear();
        }

        let base_intent = classify_intent(&question);
        let detected_intent = if req.follow_up {
            format!("Follow-up · {base_intent}")
        } else {
            base_intent.clone()
        };

        let q_payload = QuestionEventPayload {
            question: question.clone(),
            intent: detected_intent.clone(),
            start_time: start_ms,
            screenshots: safe_shots.clone(),
        };
        let _ = app.emit("show-question", &q_payload);
        mobile.on_question_asked(&question, &detected_intent, start_ms, safe_shots.clone());

        if req.test_mode {
            let mock = "### 🗣️ Quick Talking Points\n\n- **Core Concept**: Native Rust WASAPI + Tokio backend drives zero-jitter real-time answers.\n- **Impact**: Eliminates Chromium IPC bottlenecks while preserving full WebView2 styling.\n\n---\n### 📌 Cheat Sheet / Code\n\n```rust\nprintln!(\"Native Rust streaming active\");\n```\n\n### 🔮 Anticipated Follow-Ups\n\n- How does WASAPI loopback avoid screen capture overhead?";
            let _ = app.emit("answer-chunk", mock);
            mobile.on_answer_chunk(mock);
            let _ = app.emit("answer-done", json!({ "totalSec": 0.2, "answer": mock, "question": question }));
            mobile.on_answer_done();
            persist_turn(&storage, session_id, &session_date, &settings, req.history_qa, question, mock.to_string(), 0.2, req.screenshot_path, None);
            return;
        }

        let api_key = resolve_provider_key(&settings, &provider);
        let has_cloud_session = !settings.auth_portal_url.trim().is_empty()
            && !settings.auth_session_token.trim().is_empty();
        if api_key.trim().is_empty() && !has_cloud_session {
            let err_chunk = format!("⚠ **Missing API Key**\nSign in to Talently AI to use cloud keys, or enter your {} API key in the AI Models tab.", provider.to_uppercase());
            let _ = app.emit("answer-chunk", &err_chunk);
            mobile.on_answer_chunk(&err_chunk);
            let _ = app.emit("answer-done", json!({ "error": "Missing API key" }));
            mobile.on_answer_done();
            return;
        }

        // Run the resume-context build + SQLite FTS5 keyword query on the blocking
        // pool so the disk/SQLite work never stalls the async runtime worker.
        let (resume_ctx, ref_docs_arc, fts5_scores) = {
            let storage_kb = Arc::clone(&storage);
            let question_kb = question.clone();
            let rag_enabled = settings.rag_enabled;
            tokio::task::spawn_blocking(move || {
                let res_guard = storage_kb.resume_docs.lock().ok();
                let rc = res_guard
                    .map(|d| build_resume_context(&d, &question_kb))
                    .unwrap_or_default();
                let refs = storage_kb.get_reference_docs_arc();
                let fts5 = if rag_enabled && !refs.is_empty() {
                    Some(storage_kb.search_fts5_scores(&question_kb, 40))
                } else {
                    None
                };
                (rc, refs, fts5)
            })
            .await
            .unwrap_or_else(|_| (String::new(), Vec::new(), None))
        };
        let ref_docs: Vec<&crate::models::ParsedReferenceDoc> =
            ref_docs_arc.iter().map(|d| d.as_ref()).collect();

        let rag_outcome = if settings.rag_enabled && !ref_docs.is_empty() {
            let rag_res = tokio::select! {
                _ = &mut cancel_rx => {
                    let _ = app.emit("ai-status", "Generation cancelled.");
                    let _ = app.emit("answer-done", json!({ "aborted": true }));
                    mobile.on_answer_done();
                    return;
                }
                r = retrieve_enterprise_rag_refs(
                    &storage.data_dir,
                    &settings,
                    &ref_docs,
                    fts5_scores.as_ref(),
                    &question,
                    &settings.setup_techs,
                ) => r
            };
            rag_res
        } else {
            crate::models::RagRetrievalOutcome {
                confidence: "none".to_string(),
                strategy: "ai_knowledge_fallback".to_string(),
                ..Default::default()
            }
        };

        let _ = app.emit(
            "rag-sources",
            json!({
                "matchedDocs": rag_outcome.matched_docs,
                "hitCount": rag_outcome.hits.len(),
                "confidence": rag_outcome.confidence,
                "strategy": rag_outcome.strategy,
                "queryMs": rag_outcome.query_ms,
                "hasKbDocs": ref_docs.iter().any(|d| d.summary.enabled && !d.chunks.is_empty()),
            }),
        );

        let mut sys_prompt = build_system_prompt_with_intent(&settings, &resume_ctx, &base_intent);
        if !rag_outcome.context_block.is_empty() {
            sys_prompt.push_str(
                "\n\n[ENTERPRISE RAG GROUNDING POLICY]\n\
                - High-signal technical passages retrieved from the candidate's uploaded documents appear under `[ENTERPRISE RAG KNOWLEDGE BASE EVIDENCE]`.\n\
                - Prioritize the exact architectures, implementations, numbers, APIs, commands, and patterns from those passages FIRST.\n\
                - Seamlessly blend retrieved facts with your senior engineering AI expertise to produce a crisp, natural, complete spoken interview answer.\n\
                - Never say 'According to chunk 1'; speak naturally and fill any unmentioned edge cases or examples using your AI knowledge.",
            );
        }

        let history_msgs = build_history_messages(&req.history_qa, req.follow_up);
        let mut user_text = String::new();
        if req.follow_up && !history_msgs.is_empty() {
            user_text.push_str("[FOLLOW-UP TO PREVIOUS Q&A — answer ONLY this probe concisely using prior context.]\n\n");
        }
        if !rag_outcome.context_block.is_empty() {
            user_text.push_str(&format!(
                "[ENTERPRISE RAG KNOWLEDGE BASE EVIDENCE ({} hits, {}, {}ms)]\n",
                rag_outcome.hits.len(),
                rag_outcome.strategy,
                rag_outcome.query_ms
            ));
            user_text.push_str(&rag_outcome.context_block);
            user_text.push_str("\n\n");
        }
        if provider == "deepseek" && settings.deepseek_web_search && should_auto_search_web(&question) {
            let _ = app.emit("ai-status", "🌐 DeepSeek querying live web docs…");
            if let Some(web_ctx) = deepseek_auto_web_context(&self.http, &question, &api_key).await {
                user_text.push_str(&web_ctx);
                user_text.push_str("\n\n");
            }
        }
        user_text.push_str(&question);

        let models = if let Some(forced) = &catalog_forced_model {
            vec![forced.clone()]
        } else if req.models_to_try.is_empty() {
            vec![default_model_for(&settings, &provider)]
        } else {
            req.models_to_try.clone()
        };

        let is_fast_effort = settings.reasoning_effort == "none";
        let result = tokio::select! {
            _ = &mut cancel_rx => {
                let _ = app.emit("ai-status", "Generation cancelled.");
                let _ = app.emit("answer-done", json!({ "aborted": true }));
                mobile.on_answer_done();
                return;
            }
            r = self.execute_streaming_with_fallback(&app, &mobile, &settings, &provider, &api_key, &models, &sys_prompt, &history_msgs, &user_text, &active_images, is_fast_effort) => r
        };

        if self.active_gen.load(Ordering::SeqCst) != my_gen {
            return;
        }

        let elapsed_sec = ((Utc::now().timestamp_millis() - start_ms) as f64 / 1000.0 * 10.0).round() / 10.0;
        match result {
            Ok(final_answer) => {
                let _ = app.emit("answer-done", json!({
                    "totalSec": elapsed_sec,
                    "answer": final_answer,
                    "question": question
                }));
                mobile.on_answer_done();
                let rag_meta = if settings.rag_enabled && !ref_docs.is_empty() {
                    Some((
                        rag_outcome.hits.len(),
                        rag_outcome.matched_docs.clone(),
                        rag_outcome.confidence.clone(),
                        rag_outcome.strategy.clone(),
                    ))
                } else {
                    None
                };
                persist_turn(&storage, session_id, &session_date, &settings, req.history_qa, question, final_answer, elapsed_sec, req.screenshot_path, rag_meta);
            }
            Err(err_msg) => {
                let display = format!("\n\n⚠ **API Error**: {err_msg}\n*(Verify your API key and selected model)*");
                let _ = app.emit("answer-chunk", &display);
                mobile.on_answer_chunk(&display);
                let _ = app.emit("answer-done", json!({ "error": err_msg }));
                mobile.on_answer_done();
            }
        }
    }

    async fn execute_streaming_with_fallback(
        &self,
        app: &AppHandle,
        mobile: &MobileMirror,
        settings: &AppSettings,
        provider: &str,
        api_key: &str,
        models: &[String],
        sys_prompt: &str,
        history: &[(String, String)],
        user_text: &str,
        images: &[String],
        is_fast_effort: bool,
    ) -> Result<String, String> {
        let mut last_err = "Unknown AI provider failure".to_string();

        for (idx, model) in models.iter().enumerate() {
            let has_fallback = idx + 1 < models.len();
            let attempt_timeout = if has_fallback {
                if is_fast_effort { 4500 } else { 8000 }
            } else {
                32000
            };

            let (endpoint, mut body, auth_mode) =
                build_request_spec(settings, provider, model, sys_prompt, history, user_text, images);

            let mut param_retries = 0u8;
            loop {
                let req_fut = self.send_spec_request_routed(
                    settings,
                    provider,
                    model,
                    &endpoint,
                    &body,
                    api_key,
                    auth_mode,
                    true,
                );
                let stream_res = tokio::time::timeout(
                    std::time::Duration::from_millis(attempt_timeout),
                    req_fut,
                )
                .await;

                let resp = match stream_res {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => {
                        last_err = e;
                        if has_fallback {
                            let _ = app.emit("ai-status", format!("⚠ {model} failed, switching to {}…", models[idx + 1]));
                        }
                        break;
                    }
                    Err(_) => {
                        last_err = format!("{model} timed out connecting ({attempt_timeout}ms)");
                        if has_fallback {
                            let _ = app.emit("ai-status", format!("⚠ {model} timed out, switching to {}…", models[idx + 1]));
                        }
                        break;
                    }
                };

                if resp.status().as_u16() == 400 && param_retries < 3 {
                    let txt = resp.text().await.unwrap_or_default();
                    if strip_unsupported_param(&mut body, &txt) {
                        param_retries += 1;
                        continue;
                    }
                    last_err = format!("HTTP 400 Bad Request: {}", txt.chars().take(280).collect::<String>());
                    if has_fallback {
                        let _ = app.emit("ai-status", format!("⚠ {model} returned HTTP 400, switching…"));
                    }
                    break;
                }

                if !resp.status().is_success() {
                    let code = resp.status();
                    let txt = resp.text().await.unwrap_or_default();
                    last_err = format!("HTTP {code}: {}", txt.chars().take(280).collect::<String>());
                    if has_fallback {
                        let _ = app.emit("ai-status", format!("⚠ {model} returned HTTP {code}, switching…"));
                    }
                    break;
                }

                return self
                    .consume_sse_stream(app, mobile, provider, resp)
                    .await;
            }
        }
        Err(last_err)
    }

    async fn send_spec_request(
        &self,
        endpoint: &str,
        body: &Value,
        api_key: &str,
        gemini_auth: bool,
    ) -> Result<reqwest::Response, String> {
        let builder = self.http.post(endpoint);
        let builder = if gemini_auth {
            builder.header("x-goog-api-key", api_key)
        } else {
            builder.bearer_auth(api_key)
        };
        builder.json(body).send().await.map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_spec_request_routed(
        &self,
        settings: &AppSettings,
        provider: &str,
        model: &str,
        endpoint: &str,
        body: &Value,
        local_api_key: &str,
        gemini_auth: bool,
        stream: bool,
    ) -> Result<reqwest::Response, String> {
        let portal = settings.auth_portal_url.trim().trim_end_matches('/');
        let token = settings.auth_session_token.trim();
        let prov_lc = provider.trim().to_lowercase();
        let server_has_key = settings
            .cloud_relay_providers
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&prov_lc));
        let use_relay = !portal.is_empty()
            && !token.is_empty()
            && (!settings.is_admin || server_has_key || local_api_key.trim().is_empty());

        if use_relay {
            let relay_url = format!("{portal}/api/ai/stream");
            let payload = json!({
                "provider": prov_lc,
                "model": model,
                "body": body,
                "responsesApi": prov_lc == "chatgpt" && settings.chatgpt_responses,
                "stream": stream
            });
            let resp = self
                .http
                .post(&relay_url)
                .bearer_auth(token)
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.to_string())?;

            // Strict cloud-only for non-admin users: NEVER fall back to local BYOK keys.
            // Admins keep BYOK fallback when a provider key isn't set on Cloudflare yet.
            if settings.is_admin && resp.status().as_u16() == 503 && !local_api_key.trim().is_empty() {
                return self
                    .send_spec_request(endpoint, body, local_api_key, gemini_auth)
                    .await;
            }
            return Ok(resp);
        }

        self.send_spec_request(endpoint, body, local_api_key, gemini_auth)
            .await
    }
}

pub(crate) fn supports_openai_temperature(model: &str) -> bool {
    let m = model.to_lowercase();
    !(m.contains("luna")
        || m.contains("gpt-6")
        || m.contains("gpt-5")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.contains("reasoner"))
}

pub(crate) fn build_request_spec(
    settings: &AppSettings,
    provider: &str,
    model: &str,
    sys_prompt: &str,
    history: &[(String, String)],
    user_text: &str,
    images: &[String],
) -> (String, Value, bool) {
    if provider == "gemini" || provider == "gemini2" {
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:streamGenerateContent?alt=sse"
        );
        let mut contents = Vec::new();
        for (role, text) in history {
            contents.push(json!({
                "role": if role == "assistant" { "model" } else { "user" },
                "parts": [{ "text": text }]
            }));
        }
        let mut user_parts = vec![json!({ "text": user_text })];
        for img in images {
            if let Some((mime, data)) = parse_data_uri(img) {
                user_parts.push(json!({ "inline_data": { "mime_type": mime, "data": data } }));
            }
        }
        contents.push(json!({ "role": "user", "parts": user_parts }));

        let mut gen_cfg = json!({
            "temperature": settings.model_temperature.clamp(0.0, 2.0),
            "maxOutputTokens": 4096
        });
        if model.contains("3.5") || model.contains("3.8") || model.contains("hydrogen") || model.contains("2.5") {
            let budget = match settings.reasoning_effort.as_str() {
                "none" => 0,
                "low" => 1024,
                "medium" => 4096,
                _ => 8192,
            };
            if model.contains("3.5") || model.contains("3.8") {
                gen_cfg["thinkingConfig"] = json!({
                    "thinkingLevel": if settings.reasoning_effort == "none" { "minimal" } else { settings.reasoning_effort.as_str() }
                });
            } else {
                gen_cfg["thinkingConfig"] = json!({ "thinkingBudget": budget });
            }
        }

        let body = json!({
            "system_instruction": { "parts": [{ "text": sys_prompt }] },
            "contents": contents,
            "generationConfig": gen_cfg
        });
        return (endpoint, body, true);
    }

    let endpoint = match provider {
        "groq" => "https://api.groq.com/openai/v1/chat/completions",
        "cerebras" => "https://api.cerebras.ai/v1/chat/completions",
        "deepseek" => "https://api.deepseek.com/chat/completions",
        "sarvam" => "https://api.sarvam.ai/v1/chat/completions",
        "chatgpt" if settings.chatgpt_responses => "https://api.openai.com/v1/responses",
        _ => "https://api.openai.com/v1/chat/completions",
    }
    .to_string();

    if provider == "chatgpt" && settings.chatgpt_responses {
        let mut input_items = vec![json!({ "role": "system", "content": sys_prompt })];
        for (role, text) in history {
            input_items.push(json!({ "role": role, "content": text }));
        }
        let mut user_parts = vec![json!({ "type": "input_text", "text": user_text })];
        for img in images {
            user_parts.push(json!({ "type": "input_image", "image_url": img }));
        }
        input_items.push(json!({ "role": "user", "content": user_parts }));

        let mut body = json!({
            "model": model,
            "input": input_items,
            "stream": true,
            "max_output_tokens": 4096
        });
        if settings.reasoning_effort != "none" {
            body["reasoning"] = json!({ "effort": settings.reasoning_effort });
        } else if !supports_openai_temperature(model) {
            body["reasoning"] = json!({ "effort": "none" });
        } else {
            body["temperature"] = json!(settings.model_temperature.clamp(0.0, 2.0));
        }
        if settings.chatgpt_fast_tier && model.contains("luna") {
            body["service_tier"] = json!("fast");
        }
        return (endpoint, body, false);
    }

    let mut messages = vec![json!({ "role": "system", "content": sys_prompt })];
    for (role, text) in history {
        messages.push(json!({ "role": role, "content": text }));
    }
    if images.is_empty() {
        messages.push(json!({ "role": "user", "content": user_text }));
    } else {
        let mut parts = vec![json!({ "type": "text", "text": user_text })];
        for img in images {
            parts.push(json!({ "type": "image_url", "image_url": { "url": img } }));
        }
        messages.push(json!({ "role": "user", "content": parts }));
    }

    let effective_model = if provider == "deepseek" {
        canonical_deepseek_model(model)
    } else {
        model.to_string()
    };
    let model = effective_model.as_str();

    let is_openai_restricted = provider == "chatgpt" && !supports_openai_temperature(model);
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true
    });
    if is_openai_restricted {
        body["max_completion_tokens"] = json!(4096);
        if settings.reasoning_effort != "none" {
            body["reasoning_effort"] = json!(settings.reasoning_effort);
        }
    } else {
        body["max_tokens"] = json!(4096);
        if settings.reasoning_effort == "none" && supports_openai_temperature(model) {
            body["temperature"] = json!(settings.model_temperature.clamp(0.0, 2.0));
        }
        if (provider == "groq" || provider == "cerebras") && model.contains("qwen") {
            body["reasoning_effort"] = json!(settings.reasoning_effort);
        } else if provider == "deepseek" {
            let deepseek_thinking = model.contains("reasoner") || settings.reasoning_effort != "none";
            body["thinking"] = json!({ "type": if deepseek_thinking { "enabled" } else { "disabled" } });
        }
    }
    (endpoint, body, false)
}

/// Automatically adapts/strips parameters rejected by a specific model snapshot on HTTP 400.
pub(crate) fn strip_unsupported_param(body: &mut Value, err_text: &str) -> bool {
    let lower = err_text.to_lowercase();
    let Some(obj) = body.as_object_mut() else {
        return false;
    };
    if lower.contains("'temperature'") || lower.contains("\"temperature\"") || (lower.contains("temperature") && obj.contains_key("temperature")) {
        if obj.remove("temperature").is_some() {
            return true;
        }
    }
    if lower.contains("service_tier") && obj.remove("service_tier").is_some() {
        return true;
    }
    if (lower.contains("'reasoning'") || lower.contains("reasoning.effort") || lower.contains("reasoning")) && obj.remove("reasoning").is_some() {
        return true;
    }
    if lower.contains("reasoning_effort") && obj.remove("reasoning_effort").is_some() {
        return true;
    }
    if lower.contains("thinking") && obj.remove("thinking").is_some() {
        return true;
    }
    if lower.contains("max_tokens") {
        if let Some(v) = obj.remove("max_tokens") {
            obj.insert("max_completion_tokens".to_string(), v);
            return true;
        }
    }
    if let Some(Value::Object(gen_cfg)) = obj.get_mut("generationConfig") {
        if (lower.contains("thinking") || lower.contains("thinkinglevel") || lower.contains("thinkingbudget"))
            && gen_cfg.remove("thinkingConfig").is_some()
        {
            return true;
        }
        if lower.contains("temperature") && gen_cfg.remove("temperature").is_some() {
            return true;
        }
    }
    false
}

impl AiOrchestrator {

    async fn consume_sse_stream(
        &self,
        app: &AppHandle,
        mobile: &MobileMirror,
        provider: &str,
        resp: reqwest::Response,
    ) -> Result<String, String> {
        let is_gemini = provider == "gemini" || provider == "gemini2";
        let mut stream = resp.bytes_stream();
        let mut line_buf = String::new();
        let mut raw_answer = String::new();
        let mut raw_reasoning = String::new();
        let mut streamed_len = 0usize;
        let mut is_reasoning_active = false;
        let mut think_state = 0u8; // think-filter state: 0 = before any open tag, 1 = inside think-open, 2 = past think-close
        let mut think_search_from = 0usize;
        let mut visible_start = 0usize;

        let mut process_line = |line: &str| -> Result<(), String> {
            let trimmed = line.trim_end();
            if trimmed.starts_with(": keep-alive") {
                return Ok(());
            }
            if !trimmed.starts_with("data:") {
                return Ok(());
            }
            let data_str = trimmed[5..].trim();
            if data_str.is_empty() || data_str == "[DONE]" {
                return Ok(());
            }
            let Ok(v) = serde_json::from_str::<Value>(data_str) else {
                return Ok(());
            };
            if let Some(err_msg) = v.pointer("/error/message").and_then(|x| x.as_str()) {
                return Err(err_msg.to_string());
            }

            let mut delta = String::new();
            if is_gemini {
                if let Some(parts) = v.pointer("/candidates/0/content/parts").and_then(|p| p.as_array()) {
                    for part in parts {
                        let txt = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        if txt.is_empty() {
                            continue;
                        }
                        if part.get("thought").and_then(|t| t.as_bool()) == Some(true) {
                            raw_reasoning.push_str(txt);
                            if !is_reasoning_active {
                                is_reasoning_active = true;
                                let _ = app.emit("reasoning-status", json!({ "isReasoning": true }));
                                mobile.on_reasoning_status(true);
                            }
                        } else {
                            delta.push_str(txt);
                        }
                    }
                }
            } else if let Some(ev_type) = v.get("type").and_then(|x| x.as_str()) {
                if ev_type == "response.output_text.delta" {
                    if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                        delta.push_str(d);
                    }
                } else if ev_type == "response.reasoning_summary_text.delta" {
                    if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                        raw_reasoning.push_str(d);
                    }
                    if !is_reasoning_active {
                        is_reasoning_active = true;
                        let _ = app.emit("reasoning-status", json!({ "isReasoning": true }));
                        mobile.on_reasoning_status(true);
                    }
                } else if ev_type == "response.failed" || ev_type == "error" {
                    let msg = v.pointer("/response/error/message").and_then(|x| x.as_str()).unwrap_or("Responses stream error");
                    return Err(msg.to_string());
                }
            } else {
                if let Some(rd) = v.pointer("/choices/0/delta/reasoning_content").or_else(|| v.pointer("/choices/0/delta/reasoning")).and_then(|x| x.as_str()) {
                    raw_reasoning.push_str(rd);
                    if !is_reasoning_active {
                        is_reasoning_active = true;
                        let _ = app.emit("reasoning-status", json!({ "isReasoning": true }));
                        mobile.on_reasoning_status(true);
                    }
                }
                if let Some(c) = v.pointer("/choices/0/delta/content").or_else(|| v.pointer("/choices/0/text")).and_then(|x| x.as_str()) {
                    delta.push_str(c);
                }
            }

            if !delta.is_empty() {
                raw_answer.push_str(&delta);
                if think_state == 0 {
                    let from = raw_answer.len().saturating_sub(delta.len() + 8);
                    let search_slice = floor_char_boundary(&raw_answer, from);
                    if let Some(rel) = raw_answer[search_slice..].find(THINK_OPEN) {
                        think_state = 1;
                        think_search_from = search_slice + rel + 7;
                        if !is_reasoning_active {
                            is_reasoning_active = true;
                            let _ = app.emit("reasoning-status", json!({ "isReasoning": true }));
                            mobile.on_reasoning_status(true);
                        }
                    }
                }
                if think_state == 1 {
                    let from = think_search_from.max(raw_answer.len().saturating_sub(delta.len() + 9));
                    let search_slice = floor_char_boundary(&raw_answer, from);
                    if let Some(rel) = raw_answer[search_slice..].find(THINK_CLOSE) {
                        think_state = 2;
                        visible_start = search_slice + rel + 8;
                        if is_reasoning_active {
                            is_reasoning_active = false;
                            let _ = app.emit("reasoning-status", json!({ "isReasoning": false }));
                            mobile.on_reasoning_status(false);
                        }
                    }
                }
                if think_state != 1 {
                    let visible = &raw_answer[visible_start..];
                    if visible.len() > streamed_len {
                        if is_reasoning_active {
                            is_reasoning_active = false;
                            let _ = app.emit("reasoning-status", json!({ "isReasoning": false }));
                            mobile.on_reasoning_status(false);
                        }
                        let new_chunk = &visible[streamed_len..];
                        streamed_len = visible.len();
                        let _ = app.emit("answer-chunk", new_chunk);
                        mobile.on_answer_chunk(new_chunk);
                    }
                }
            }
            Ok(())
        };

        loop {
            let chunk_res = tokio::time::timeout(std::time::Duration::from_secs(18), stream.next())
                .await
                .map_err(|_| "Stream stalled for 18s without new data".to_string())?;
            let Some(item) = chunk_res else {
                break;
            };
            let bytes = item.map_err(|e| e.to_string())?;
            line_buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = line_buf.find('\n') {
                let line: String = line_buf.drain(..=pos).collect();
                process_line(&line)?;
            }
        }
        if !line_buf.trim().is_empty() {
            let rem = std::mem::take(&mut line_buf);
            process_line(&rem)?;
        }

        let clean = strip_think_blocks(&raw_answer);
        if !clean.is_empty() {
            if streamed_len == 0 {
                let _ = app.emit("answer-chunk", &clean);
                mobile.on_answer_chunk(&clean);
            }
            return Ok(clean);
        }
        if raw_reasoning.trim().len() > 50 {
            let salvaged = format!("### 🗣️ Quick Answer (Extracted from Reasoning)\n\n{}", raw_reasoning.trim());
            let _ = app.emit("answer-chunk", &salvaged);
            mobile.on_answer_chunk(&salvaged);
            return Ok(salvaged);
        }
        let notice = "⚠️ **Reasoning Budget Exhausted**: Switch Reasoning Mode to **Option A: Fast Mode** or choose a faster model.".to_string();
        let _ = app.emit("answer-chunk", &notice);
        mobile.on_answer_chunk(&notice);
        Ok(notice)
    }

    pub async fn run_deepseek_tool(&self, mode: &str, query_or_url: &str, api_key: &str) -> Result<Value, String> {
        let (endpoint, body) = if mode == "fetch" {
            ("https://api.deepseek.com/v1/tools/fetch", json!({ "url": query_or_url }))
        } else {
            ("https://api.deepseek.com/v1/tools/search", json!({ "query": query_or_url.chars().take(128).collect::<String>(), "count": 5, "need_content": false }))
        };
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            self.http.post(endpoint).bearer_auth(api_key).json(&body).send(),
        )
        .await
        .map_err(|_| "DeepSeek tool request timed out".to_string())?
        .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json::<Value>().await.map_err(|e| e.to_string())
    }

    /// Non-streaming prompt completion reusing active provider routing, keys, and HTTP 400 healing.
    pub async fn complete_prompt(
        &self,
        settings: &AppSettings,
        sys_prompt: &str,
        user_prompt: &str,
        max_tokens_override: Option<u32>,
    ) -> Result<String, String> {
        let mut s = settings.clone();
        s.chatgpt_responses = false;
        let provider = if s.provider == "zai" {
            "cerebras".to_string()
        } else if s.provider.is_empty() {
            "chatgpt".to_string()
        } else {
            s.provider.clone()
        };
        let model = default_model_for(&s, &provider);
        // Admin-curated catalog enforcement for non-admin users (analytics and
        // other background completions follow the same visibility rules).
        let (provider, model) =
            match crate::model_catalog::enforce_catalog(&s, &provider, Some(model.as_str())) {
                Some((p, m)) => (p, m),
                None => (provider, model),
            };
        let api_key = resolve_provider_key(&s, &provider);
        let has_cloud_session =
            !s.auth_portal_url.trim().is_empty() && !s.auth_session_token.trim().is_empty();
        if api_key.trim().is_empty() && !has_cloud_session {
            return Err(format!(
                "Missing {} API key. Sign in to Talently AI or add your key in AI Models & STT settings.",
                provider.to_uppercase()
            ));
        }
        let (mut endpoint, mut body, gemini_auth) =
            build_request_spec(&s, &provider, &model, sys_prompt, &[], user_prompt, &[]);
        if gemini_auth {
            endpoint = endpoint.replace(":streamGenerateContent?alt=sse", ":generateContent");
            if let Some(mt) = max_tokens_override {
                let capped = mt.clamp(128, 4096);
                if let Some(gc) = body.get_mut("generationConfig").and_then(|v| v.as_object_mut()) {
                    gc.insert("maxOutputTokens".to_string(), json!(capped));
                }
            }
        } else if let Some(obj) = body.as_object_mut() {
            obj.insert("stream".to_string(), json!(false));
            obj.remove("stream_options");
            if let Some(mt) = max_tokens_override {
                let capped = mt.clamp(128, 4096);
                if obj.contains_key("max_completion_tokens") {
                    obj.insert("max_completion_tokens".to_string(), json!(capped));
                } else {
                    obj.insert("max_tokens".to_string(), json!(capped));
                }
            }
        }

        let mut param_retries = 0usize;
        loop {
            let res = tokio::time::timeout(
                std::time::Duration::from_secs(35),
                self.send_spec_request_routed(
                    &s,
                    &provider,
                    &model,
                    &endpoint,
                    &body,
                    &api_key,
                    gemini_auth,
                    false,
                ),
            )
            .await
            .map_err(|_| format!("{model} analytics request timed out"))?
            .map_err(|e| format!("Network error ({model}): {e}"))?;

            if res.status().as_u16() == 400 && param_retries < 3 {
                let txt = res.text().await.unwrap_or_default();
                if strip_unsupported_param(&mut body, &txt) {
                    param_retries += 1;
                    continue;
                }
                return Err(format!(
                    "HTTP 400 Bad Request: {}",
                    txt.chars().take(280).collect::<String>()
                ));
            }

            if !res.status().is_success() {
                let code = res.status();
                let txt = res.text().await.unwrap_or_default();
                return Err(format!(
                    "HTTP {code}: {}",
                    txt.chars().take(280).collect::<String>()
                ));
            }

            let data: Value = res
                .json()
                .await
                .map_err(|e| format!("Invalid JSON from {model}: {e}"))?;

            let content = if gemini_auth {
                data.pointer("/candidates/0/content/parts")
                    .and_then(|v| v.as_array())
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default()
            } else {
                data.pointer("/choices/0/message/content")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };

            let cleaned = strip_think_blocks(&content);
            if cleaned.is_empty() {
                return Err(format!("{model} returned an empty response."));
            }
            return Ok(cleaned);
        }
    }
}

fn build_answer_depth_policy(depth: &str, intent: &str) -> &'static str {
    let is_behavioral = intent.starts_with("Project") || intent.starts_with("Debugging");
    match depth.trim().to_lowercase().as_str() {
        "cues" => {
            if intent == "Coding / Query" {
                "\n\n[ANSWER DEPTH: SHORT CUES]\n\
                - Output ONLY `### 🗣️ Quick Talking Points` with 3 ultra-short memory cue bullets (max 12 words each) + a concise code block under `### 📌 Cheat Sheet / Code`.\n\
                - Omit long explanations and follow-ups so the candidate can glance in 2 seconds."
            } else {
                "\n\n[ANSWER DEPTH: SHORT CUES]\n\
                - Output ONLY `### 🗣️ Quick Talking Points` with 3 ultra-short memory cue bullets (max 12 words each) containing key facts/numbers.\n\
                - Do NOT include `📌 Cheat Sheet` or `🔮 Anticipated Follow-Ups` unless essential code was explicitly requested."
            }
        }
        "star" => {
            if is_behavioral {
                "\n\n[ANSWER DEPTH: SMART STAR]\n\
                - This question asks about real experience, a project, debugging, or a scenario.\n\
                - Format `### 🗣️ Quick Talking Points` cleanly into 4 concise STAR bullets grounded in the candidate's Resume/Notes: **Situation**, **Task**, **Action**, and **Result** (include concrete metrics/outcomes when available)."
            } else {
                "\n\n[ANSWER DEPTH: SMART STAR — DIRECT MODE]\n\
                - This is a straightforward technical/conceptual/coding question, NOT a behavioral prompt.\n\
                - Do NOT force a fake Situation/Task/Action/Result story. Answer directly and concisely in `### 🗣️ Quick Talking Points` + `### 📌 Cheat Sheet / Code`, adding at most one real project tie-in if present in Resume/Notes."
            }
        }
        "deep" => {
            "\n\n[ANSWER DEPTH: FULL / CODE]\n\
            - Keep `### 🗣️ Quick Talking Points` sharp (3-4 spoken summary bullets), then make `### 📌 Cheat Sheet / Code` comprehensive with complete runnable code, time/space complexity, architecture trade-offs, and production edge cases."
        }
        _ => "",
    }
}

pub fn build_system_prompt(settings: &AppSettings, resume_ctx: &str) -> String {
    build_system_prompt_with_intent(settings, resume_ctx, "Concept / Difference")
}

pub fn build_system_prompt_with_intent(
    settings: &AppSettings,
    resume_ctx: &str,
    intent: &str,
) -> String {
    let custom = settings.chatgpt_prompt_override.trim();
    let role = if settings.setup_role == "Custom" || settings.setup_role == "Other" {
        if settings.setup_custom_role.trim().is_empty() {
            "Candidate".to_string()
        } else {
            settings.setup_custom_role.trim().to_string()
        }
    } else if settings.setup_role.trim().is_empty() {
        "Software Engineer".to_string()
    } else {
        settings.setup_role.trim().to_string()
    };
    let tech_summary = if settings.setup_techs.is_empty() {
        "core engineering concepts, system design, debugging, and domain fundamentals".to_string()
    } else {
        settings.setup_techs.join(", ")
    };

    let mut prompt = if !custom.is_empty() {
        custom.to_string()
    } else {
        format!(
            "You are an elite real-time technical interview co-pilot helping a candidate answer live.\n\
            Candidate Profile:\n- Target Role: {role}\n- Key Technologies: {tech_summary}\n- Speaking Style: {}\n\n\
            Formatting rules (ALWAYS follow cleanly):\n\
            1. Start with `### 🗣️ Quick Talking Points` with 3-5 crisp, natural first-person spoken bullets ready to say aloud.\n\
            2. Add `---` then `### 📌 Cheat Sheet / Code` with concrete commands, trade-offs, complexity, or runnable code when helpful.\n\
            3. End with `### 🔮 Anticipated Follow-Ups` containing 2-3 likely follow-up probes.\n\
            Never include preambles like 'Sure' or 'Here is an answer'.",
            settings.setup_style
        )
    };

    let comp = settings.setup_company.trim();
    if !comp.is_empty() && !prompt.contains(comp) {
        prompt.push_str(&format!("\n- Target Company: {comp}"));
    }
    let jd = settings.setup_jd.trim();
    if !jd.is_empty() {
        let clipped: String = jd.chars().take(1800).collect();
        if !prompt.contains(&clipped) {
            prompt.push_str(&format!("\n- Job Description Focus:\n{clipped}"));
        }
    }
    let res = resume_ctx.trim();
    if !res.is_empty() && !prompt.contains(res) {
        prompt.push_str(&format!("\n- Candidate Resume Highlights:\n{res}"));
    }
    prompt.push_str(build_answer_depth_policy(&settings.answer_depth, intent));
    prompt
}

pub(crate) fn canonical_deepseek_model(model: &str) -> String {
    let trimmed = model.trim();
    if matches!(
        trimmed,
        "" | "deepseek-flash" | "deepseek-chat" | "deepseek-v4.1-flash-1017" | "deepseek-v4.1-flash-1214"
    ) {
        "deepseek-flash".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn default_model_for(s: &AppSettings, provider: &str) -> String {
    let key = format!("{provider}Model");
    if let Some(m) = s.extra.get(&key).and_then(|v| v.as_str()) {
        let trimmed = m.trim();
        if !trimmed.is_empty() {
            if provider == "deepseek" {
                return canonical_deepseek_model(trimmed);
            }
            return trimmed.to_string();
        }
    }
    match provider {
        "gemini" => "gemini-3.5-flash-lite".to_string(),
        "gemini2" => "gemini-4-hydrogen".to_string(),
        "groq" => "qwen/qwen3.8-27b".to_string(),
        "cerebras" => "qwen-3.8-27b".to_string(),
        "deepseek" => "deepseek-flash".to_string(),
        "sarvam" => "deepseekv4.1-flash-1017-interactive".to_string(),
        _ => "gpt-6-luna".to_string(),
    }
}

pub fn resolve_provider_key(s: &AppSettings, provider: &str) -> String {
    if let Some(k) = s.api_keys.get(provider) {
        if !k.trim().is_empty() {
            return k.trim().to_string();
        }
    }
    if provider == "gemini" || provider == "gemini2" {
        for alt in ["gemini2", "gemini"] {
            if let Some(k) = s.api_keys.get(alt) {
                if k.trim().starts_with("AIza") {
                    return k.trim().to_string();
                }
            }
        }
        if s.gemini_stt_api_key.trim().starts_with("AIza") {
            return s.gemini_stt_api_key.trim().to_string();
        }
    }
    s.api_key.trim().to_string()
}

fn build_history_messages(qa: &[SessionQaItem], follow_up: bool) -> Vec<(String, String)> {
    let recent: Vec<&SessionQaItem> = qa
        .iter()
        .filter(|x| x.question.as_deref().map(|s| !s.is_empty()).unwrap_or(false) && x.answer.as_deref().map(|s| !s.is_empty()).unwrap_or(false))
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut out = Vec::new();
    for (idx, item) in recent.iter().enumerate() {
        let q = item.question.as_deref().unwrap_or("");
        let ans = strip_think_blocks(item.answer.as_deref().unwrap_or(""));
        if ans.is_empty() || ans.starts_with("⚠") {
            continue;
        }
        let max_len = if follow_up && idx + 1 == recent.len() { 1100 } else { 450 };
        let clipped: String = ans.chars().take(max_len).collect();
        out.push(("user".to_string(), q.to_string()));
        out.push(("assistant".to_string(), clipped));
    }
    out
}

async fn run_fast_ocr(http: &Client, groq_key: &str, gem_key: &str, img: &str) -> String {
    let prompt = "Transcribe only the visible question, options, code, and key text concisely. Plain text only.";
    if !groq_key.trim().is_empty() {
        let body = json!({
            "model": "qwen/qwen3.8-27b",
            "max_tokens": 900,
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": prompt }, { "type": "image_url", "image_url": { "url": img } }] }]
        });
        if let Ok(Ok(res)) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            http.post("https://api.groq.com/openai/v1/chat/completions").bearer_auth(groq_key).json(&body).send(),
        ).await {
            if let Ok(d) = res.json::<Value>().await {
                if let Some(txt) = d.pointer("/choices/0/message/content").and_then(|x| x.as_str()) {
                    if !txt.trim().is_empty() {
                        return txt.trim().to_string();
                    }
                }
            }
        }
    }
    if !gem_key.trim().is_empty() {
        if let Some((mime, data)) = parse_data_uri(img) {
            let body = json!({
                "contents": [{ "role": "user", "parts": [{ "text": prompt }, { "inline_data": { "mime_type": mime, "data": data } }] }],
                "generationConfig": { "temperature": 0.1, "maxOutputTokens": 900 }
            });
            if let Ok(Ok(res)) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                http.post("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent").header("x-goog-api-key", gem_key).json(&body).send(),
            ).await {
                if let Ok(d) = res.json::<Value>().await {
                    if let Some(parts) = d.pointer("/candidates/0/content/parts").and_then(|x| x.as_array()) {
                        let txt: String = parts.iter().filter_map(|p| p.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("");
                        if !txt.trim().is_empty() {
                            return txt.trim().to_string();
                        }
                    }
                }
            }
        }
    }
    String::new()
}

async fn deepseek_auto_web_context(http: &Client, question: &str, api_key: &str) -> Option<String> {
    let body = json!({ "query": question.chars().take(128).collect::<String>(), "count": 3, "need_content": false });
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        http.post("https://api.deepseek.com/v1/tools/search").bearer_auth(api_key).json(&body).send(),
    ).await.ok()?.ok()?;
    if !res.status().is_success() {
        return None;
    }
    let data = res.json::<Value>().await.ok()?;
    let results = data.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    let summary: Vec<String> = results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            format!(
                "Source {}: {} ({})\n{}",
                i + 1,
                r.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                r.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                r.get("summary").or_else(|| r.get("snippet")).and_then(|v| v.as_str()).unwrap_or("")
            )
        })
        .collect();
    Some(format!("[LIVE WEB SEARCH CONTEXT via DeepSeek]:\n{}", summary.join("\n\n")))
}

fn should_auto_search_web(question: &str) -> bool {
    let lower = question.to_lowercase();
    lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("latest version")
        || lower.contains("release notes")
        || lower.contains("search the web")
}

fn parse_data_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    Some((meta, data))
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn strip_think_blocks(raw: &str) -> String {
    let mut s = raw.to_string();
    while let (Some(a), Some(b)) = (s.find(THINK_OPEN), s.find(THINK_CLOSE)) {
        if b > a {
            s.replace_range(a..(b + 8), "");
        } else {
            break;
        }
    }
    if let Some(a) = s.find(THINK_OPEN) {
        s.truncate(a);
    }
    s.trim().to_string()
}

pub fn classify_intent(q: &str) -> String {
    let l = q.to_lowercase();
    for kw in ["write", "query", "code", "select", "sql", "algorithm", "function", "implement", "build"] {
        if l.contains(kw) {
            return "Coding / Query".to_string();
        }
    }
    for kw in ["debug", "troubleshoot", "investigate", "fix", "issue", "bug", "error", "timeout", "latency", "memory leak", "deadlock", "crash"] {
        if l.contains(kw) {
            return "Debugging".to_string();
        }
    }
    for kw in [
        "built",
        "developed",
        "implemented",
        "project",
        "experience",
        "architecture",
        "design a",
        "scenario",
        "tell me about a time",
        "worked on",
        "challenge",
        "conflict",
        "disagree",
        "mistake",
        "tight deadline",
        "proud of",
        "situation",
        "handle a",
    ] {
        if l.contains(kw) {
            return "Project / Experience".to_string();
        }
    }
    "Concept / Difference".to_string()
}

fn clean_question_prefix(q: &str) -> String {
    let mut s = q.trim().to_string();
    for prefix in ["[FOLLOW-UP QUESTION]:", "Prompt:", "Question:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }
    s
}

fn persist_turn(
    storage: &StorageManager,
    session_id: u64,
    session_date: &str,
    settings: &AppSettings,
    mut history: Vec<SessionQaItem>,
    question: String,
    answer: String,
    duration_sec: f64,
    screenshot: Option<String>,
    rag_meta: Option<(usize, Vec<String>, String, String)>,
) {
    let (rag_hit_count, rag_matched_docs, rag_confidence, rag_strategy) = match rag_meta {
        Some((hits, docs, conf, strat)) => (Some(hits), Some(docs), Some(conf), Some(strat)),
        None => (None, None, None, None),
    };
    history.push(SessionQaItem {
        role: Some("interviewer".to_string()),
        text: None,
        question: Some(question),
        answer: Some(answer),
        time: Some(Utc::now().to_rfc3339()),
        duration_sec: Some(duration_sec),
        screenshot,
        rag_hit_count,
        rag_matched_docs,
        rag_confidence,
        rag_strategy,
        ..Default::default()
    });
    let sess = InterviewSession {
        id: session_id,
        name: String::new(),
        date: if session_date.is_empty() { Utc::now().to_rfc3339() } else { session_date.to_string() },
        role: settings.setup_role.clone(),
        company: settings.setup_company.clone(),
        qa: history,
        ..Default::default()
    };
    let _ = storage.save_session(sess);
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_and_model_resolution_work() {
        assert_eq!(classify_intent("Write a SQL query to find second highest"), "Coding / Query");
        assert_eq!(classify_intent("How do you debug a memory leak?"), "Debugging");
        assert_eq!(classify_intent("Tell me about a system design architecture you built"), "Project / Experience");
        assert_eq!(classify_intent("Compare REST and GraphQL"), "Concept / Difference");

        let s = AppSettings::default();
        assert_eq!(default_model_for(&s, "chatgpt"), "gpt-6-luna");
        assert_eq!(default_model_for(&s, "gemini2"), "gemini-4-hydrogen");
        assert_eq!(default_model_for(&s, "gemini"), "gemini-3.5-flash-lite");

        let mut custom = AppSettings::default();
        custom.chatgpt_prompt_override = "Custom Prompt Only".into();
        custom.setup_company = "Anthropic".into();
        let built = build_system_prompt(&custom, "Rust Tokio");
        assert!(built.contains("Custom Prompt Only"));
        assert!(built.contains("- Target Company: Anthropic"));
        assert!(built.contains("Rust Tokio"));
    }

    #[test]
    fn think_filters_handle_utf8_and_boundaries() {
        assert_eq!(strip_think_blocks(&format!("{THINK_OPEN}hidden{THINK_CLOSE}Visible answer")), "Visible answer");
        assert_eq!(strip_think_blocks(&format!("{THINK_OPEN}unclosed reasoning")), "");
        let txt = "Answer text 🎯 safe";
        // Mid-emoji byte offset must snap back cleanly to valid char boundary
        let b_mid = txt.find('🎯').unwrap() + 2;
        let boundary = floor_char_boundary(txt, b_mid);
        assert!(txt.is_char_boundary(boundary));
        assert_eq!(&txt[..boundary], "Answer text ");
    }

    #[test]
    fn openai_luna_and_self_healing_params_are_safe() {
        let mut s = AppSettings::default();
        s.provider = "chatgpt".into();
        s.chatgpt_responses = true;
        s.reasoning_effort = "none".into();
        let (ep, body, is_gem) = build_request_spec(
            &s,
            "chatgpt",
            "gpt-6-luna",
            "sys",
            &[],
            "What is API?",
            &[],
        );
        assert_eq!(ep, "https://api.openai.com/v1/responses");
        assert!(!is_gem);
        assert!(body.get("temperature").is_none());
        assert_eq!(body.pointer("/reasoning/effort").and_then(|v| v.as_str()), Some("none"));
        assert_eq!(body.get("service_tier").and_then(|v| v.as_str()), Some("fast"));

        // Chat Completions fallback mode on Luna must also omit temperature and use max_completion_tokens
        s.chatgpt_responses = false;
        let (_, cc_body, _) = build_request_spec(&s, "chatgpt", "gpt-6-luna", "sys", &[], "Hi", &[]);
        assert!(cc_body.get("temperature").is_none());
        assert!(cc_body.get("max_tokens").is_none());
        assert_eq!(cc_body.get("max_completion_tokens").and_then(|v| v.as_u64()), Some(4096));

        // Groq Qwen should disable thinking cleanly when effort == "none"
        let (_, groq_body, _) = build_request_spec(&s, "groq", "qwen/qwen3.8-27b", "sys", &[], "Hi", &[]);
        assert_eq!(groq_body.get("reasoning_effort").and_then(|v| v.as_str()), Some("none"));

        // Self-healing strips rejected params cleanly on HTTP 400
        let mut probe = json!({
            "model": "custom-model",
            "temperature": 0.2,
            "service_tier": "fast",
            "reasoning": { "effort": "none" },
            "max_tokens": 4096
        });
        assert!(strip_unsupported_param(&mut probe, "Unsupported parameter: 'temperature' is not supported with this model."));
        assert!(probe.get("temperature").is_none());
        assert!(strip_unsupported_param(&mut probe, "Invalid parameter: service_tier is unavailable."));
        assert!(probe.get("service_tier").is_none());
        assert!(strip_unsupported_param(&mut probe, "Unsupported parameter: 'reasoning.effort'."));
        assert!(probe.get("reasoning").is_none());
        assert!(strip_unsupported_param(&mut probe, "Unsupported parameter: 'max_tokens' use max_completion_tokens."));
        assert!(probe.get("max_tokens").is_none());
        assert_eq!(probe.get("max_completion_tokens").and_then(|v| v.as_u64()), Some(4096));
    }
}
