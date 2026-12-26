use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_keys: HashMap<String, String>,
    #[serde(default = "default_stt_engine")]
    pub stt_engine: String,
    #[serde(default)]
    pub deepgram_api_key: String,
    #[serde(default)]
    pub gemini_stt_api_key: String,
    #[serde(default)]
    pub selected_mic_device_id: String,
    #[serde(default = "default_sys_device")]
    pub selected_sys_device_id: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_opacity")]
    pub opacity: f64,
    #[serde(default = "default_font_size")]
    pub font_size: u32,
    #[serde(default)]
    pub overlay_x: Option<i32>,
    #[serde(default)]
    pub overlay_y: Option<i32>,
    #[serde(default)]
    pub overlay_width: Option<u32>,
    #[serde(default)]
    pub overlay_height: Option<u32>,
    #[serde(default = "default_true")]
    pub anti_tab_switch_shield: bool,
    #[serde(default = "default_true")]
    pub hide_taskbar_in_setup: bool,
    #[serde(default = "default_true")]
    pub launch_to_logo: bool,
    /// Toggleable stealth mode for the main control window ONLY (screen-capture
    /// exclusion + taskbar/Alt+Tab hiding). The overlay window always stays stealthed.
    #[serde(default = "default_true")]
    pub app_stealth_enabled: bool,
    #[serde(default = "default_auth_portal_url")]
    pub auth_portal_url: String,
    #[serde(default)]
    pub auth_session_token: String,
    #[serde(default)]
    pub auth_user_email: String,
    #[serde(default)]
    pub auth_user_name: String,
    #[serde(default)]
    pub auth_user_provider: String,
    #[serde(default)]
    pub auth_user_avatar: String,
    /// Wire key is snake_case because the WebView reads `settings.is_admin`.
    #[serde(default, rename = "is_admin")]
    pub is_admin: bool,
    #[serde(default, rename = "enabled_providers")]
    pub enabled_providers: Vec<String>,
    #[serde(default, rename = "enabled_stt_engines")]
    pub enabled_stt_engines: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_send: bool,    #[serde(default)]
    pub practice_mode: bool,
    #[serde(default = "default_silence_db")]
    pub silence_threshold_db: f64,
    #[serde(default = "default_silence_ms")]
    pub silence_delay_ms: u64,
    #[serde(default = "default_role")]
    pub setup_role: String,
    #[serde(default)]
    pub setup_custom_role: String,
    #[serde(default)]
    pub setup_techs: Vec<String>,
    #[serde(default)]
    pub setup_company: String,
    #[serde(default)]
    pub setup_jd: String,
    #[serde(default = "default_style")]
    pub setup_style: String,
    #[serde(default = "default_answer_depth")]
    pub answer_depth: String,
    #[serde(default = "default_true")]
    pub single_card_mode: bool,
    #[serde(default)]
    pub chatgpt_prompt_override: String,
    #[serde(default = "default_temp")]
    pub model_temperature: f64,
    #[serde(default = "default_effort")]
    pub reasoning_effort: String,
    #[serde(default = "default_effort")]
    pub luna_reasoning_effort: String,
    #[serde(default = "default_true")]
    pub deepseek_web_search: bool,
    #[serde(default = "default_true")]
    pub chatgpt_responses: bool,
    #[serde(default = "default_true")]
    pub chatgpt_fast_tier: bool,
    #[serde(default = "default_true")]
    pub rag_enabled: bool,
    #[serde(default = "default_true")]
    pub rag_use_ai_embeddings: bool,
    #[serde(default = "default_rag_top_k")]
    pub rag_top_k: usize,
    /// Admin-curated LLM catalog synced from the auth portal. For regular users
    /// this cache holds ONLY the models the admin enabled (the server filters
    /// before sending); for admins it holds every entry with toggle state.
    /// Wire keys are snake_case to match the WebView's `settings.llm_catalog`.
    #[serde(default, rename = "llm_catalog")]
    pub llm_catalog: Vec<LlmCatalogEntry>,
    #[serde(default, rename = "llm_catalog_updated_at")]
    pub llm_catalog_updated_at: String,
    #[serde(default = "default_true", rename = "llm_auto_enable_new")]
    pub llm_auto_enable_new: bool,
    #[serde(default)]
    pub cloud_relay_providers: Vec<String>,
    #[serde(default)]
    pub cloud_relay_stt: Vec<String>,
    /// Saved HuddleMate-style interview assistants for 1-click launch.
    #[serde(default)]
    pub assistants: Vec<AssistantProfile>,
    #[serde(default)]
    pub active_assistant_id: String,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

pub(crate) fn default_auth_portal_url() -> String { "https://talently-ai-portal.talently-ai.workers.dev".to_string() }
fn default_provider() -> String { "chatgpt".to_string() }
fn default_stt_engine() -> String { "gemini-transcribe-live-1".to_string() }
fn default_sys_device() -> String { "desktop".to_string() }
fn default_theme() -> String { "dark".to_string() }
fn default_opacity() -> f64 { 0.92 }
fn default_font_size() -> u32 { 13 }
fn default_true() -> bool { true }
fn default_silence_db() -> f64 { -45.0 }
fn default_silence_ms() -> u64 { 700 }
fn default_role() -> String { "Software Engineer".to_string() }
fn default_style() -> String { "Professional Indian English (Default)".to_string() }
fn default_answer_depth() -> String { "balanced".to_string() }
fn default_temp() -> f64 { 0.30 }
fn default_effort() -> String { "none".to_string() }
fn default_rag_top_k() -> usize { 6 }

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            api_key: String::new(),
            api_keys: HashMap::new(),
            stt_engine: default_stt_engine(),
            deepgram_api_key: String::new(),
            gemini_stt_api_key: String::new(),
            selected_mic_device_id: String::new(),
            selected_sys_device_id: default_sys_device(),
            theme: default_theme(),
            opacity: default_opacity(),
            font_size: default_font_size(),
            overlay_x: None,
            overlay_y: None,
            overlay_width: Some(460),
            overlay_height: Some(580),
            anti_tab_switch_shield: true,
            hide_taskbar_in_setup: true,
            launch_to_logo: true,
            app_stealth_enabled: true,
            auth_portal_url: default_auth_portal_url(),
            auth_session_token: String::new(),
            auth_user_email: String::new(),
            auth_user_name: String::new(),
            auth_user_provider: String::new(),
            auth_user_avatar: String::new(),
            is_admin: false,
            enabled_providers: Vec::new(),
            enabled_stt_engines: Vec::new(),
            auto_send: true,
            practice_mode: false,
            silence_threshold_db: default_silence_db(),
            silence_delay_ms: default_silence_ms(),
            setup_role: default_role(),
            setup_custom_role: String::new(),
            setup_techs: Vec::new(),
            setup_company: String::new(),
            setup_jd: String::new(),
            setup_style: default_style(),
            answer_depth: default_answer_depth(),
            single_card_mode: true,
            chatgpt_prompt_override: String::new(),
            model_temperature: default_temp(),
            reasoning_effort: default_effort(),
            luna_reasoning_effort: default_effort(),
            deepseek_web_search: true,
            chatgpt_responses: true,
            chatgpt_fast_tier: true,
            rag_enabled: true,
            rag_use_ai_embeddings: true,
            rag_top_k: default_rag_top_k(),
            llm_catalog: Vec::new(),
            llm_catalog_updated_at: String::new(),
            llm_auto_enable_new: true,
            cloud_relay_providers: Vec::new(),
            cloud_relay_stt: Vec::new(),
            assistants: Vec::new(),
            active_assistant_id: String::new(),
            extra: HashMap::new(),
        }
    }
}

fn default_copilot_type() -> String {
    "interview".to_string()
}

/// Saved reusable assistant configuration (name, co-pilot type, model, role/JD,
/// system prompt, materials, response types, and answer mode) for instant launch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantProfile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_copilot_type")]
    pub copilot_type: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub company: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub jd: String,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default = "default_style")]
    pub style: String,
    #[serde(default = "default_true")]
    pub auto_send: bool,
    #[serde(default)]
    pub doc_ids: Vec<String>,
    #[serde(default)]
    pub response_types: Vec<String>,
    #[serde(default)]
    pub updated_at: String,
}

fn default_tier_all() -> String {
    "all".to_string()
}

/// One entry of the admin-curated LLM catalog (provider + model id + visibility + tier lock).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlmCatalogEntry {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_tier_all")]
    pub tier_access: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryMetrics {
    #[serde(default)]
    pub duration_sec: f64,
    #[serde(default)]
    pub active_speaking_sec: f64,
    #[serde(default)]
    pub word_count: usize,
    #[serde(default)]
    pub wpm: f32,
    #[serde(default)]
    pub filler_count: usize,
    #[serde(default)]
    pub filler_breakdown: HashMap<String, usize>,
    #[serde(default)]
    pub long_pause_count: usize,
    #[serde(default)]
    pub avg_db: f32,
    #[serde(default)]
    pub volume_stability_score: f32,
    #[serde(default)]
    pub sentence_completion_pct: f32,
    #[serde(default)]
    pub clarity_score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoBehaviorSummary {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub frames_analyzed: usize,
    #[serde(default)]
    pub face_visibility_pct: f32,
    #[serde(default)]
    pub eye_contact_pct: f32,
    #[serde(default)]
    pub head_stability_pct: f32,
    #[serde(default)]
    pub posture_stability_pct: f32,
    #[serde(default)]
    pub look_away_events: usize,
    #[serde(default)]
    pub excessive_movement_events: usize,
    #[serde(default)]
    pub engagement_score: f32,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QaAiEvaluation {
    #[serde(default)]
    pub overall_score: f32,
    #[serde(default)]
    pub relevance_score: f32,
    #[serde(default)]
    pub technical_accuracy_score: f32,
    #[serde(default)]
    pub clarity_score: f32,
    #[serde(default)]
    pub star_structure_score: f32,
    #[serde(default)]
    pub rag_grounding_pct: f32,
    #[serde(default)]
    pub answered_question: bool,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub gaps: Vec<String>,
    #[serde(default)]
    pub coach_tip: String,
    #[serde(default)]
    pub improved_sample_answer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionAnalyticsReport {
    #[serde(default)]
    pub overall_score: f32,
    #[serde(default)]
    pub answer_quality_score: f32,
    #[serde(default)]
    pub speaking_delivery_score: f32,
    #[serde(default)]
    pub body_language_score: f32,
    #[serde(default)]
    pub rag_grounding_pct: f32,
    #[serde(default)]
    pub ai_usage_pct: f32,
    #[serde(default)]
    pub avg_wpm: f32,
    #[serde(default)]
    pub total_fillers: usize,
    #[serde(default)]
    pub total_long_pauses: usize,
    #[serde(default)]
    pub eye_contact_pct: Option<f32>,
    #[serde(default)]
    pub posture_stability_pct: Option<f32>,
    #[serde(default)]
    pub face_visibility_pct: Option<f32>,
    #[serde(default)]
    pub executive_summary: String,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub improvements: Vec<String>,
    #[serde(default)]
    pub practice_drills: Vec<String>,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub privacy_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionQaItem {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub time: Option<String>,
    #[serde(default)]
    pub duration_sec: Option<f64>,
    #[serde(default)]
    pub screenshot: Option<String>,
    #[serde(default)]
    pub rag_hit_count: Option<usize>,
    #[serde(default)]
    pub rag_matched_docs: Option<Vec<String>>,
    #[serde(default)]
    pub rag_confidence: Option<String>,
    #[serde(default)]
    pub rag_strategy: Option<String>,
    #[serde(default)]
    pub candidate_answer: Option<String>,
    #[serde(default)]
    pub delivery: Option<DeliveryMetrics>,
    #[serde(default)]
    pub video: Option<VideoBehaviorSummary>,
    #[serde(default)]
    pub ai_review: Option<QaAiEvaluation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct InterviewSession {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub company: String,
    #[serde(default)]
    pub qa: Vec<SessionQaItem>,
    #[serde(default)]
    pub session_report: Option<SessionAnalyticsReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub index: usize,
    pub id: u64,
    pub name: String,
    pub date: String,
    pub role: String,
    pub company: String,
    pub qa_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceDocSummary {
    pub name: String,
    pub size: u64,
    pub doc_type: String,
    pub chunk_count: usize,
    pub preview_text: String,
    pub warning: String,
    #[serde(default)]
    pub doc_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub embedded_chunks: usize,
    #[serde(default)]
    pub embedding_provider: String,
    #[serde(default)]
    pub indexed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedReferenceDoc {
    pub summary: ReferenceDocSummary,
    pub chunks: Vec<String>,
    #[serde(default)]
    pub chunks_lower: Vec<String>,
    #[serde(default)]
    pub chunk_headings: Vec<String>,
    #[serde(default)]
    pub chunk_hashes: Vec<String>,
    #[serde(default)]
    pub chunk_embeddings: Vec<Vec<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PersistedKnowledgeBase {
    #[serde(default)]
    pub resumes: Vec<ParsedReferenceDoc>,
    #[serde(default)]
    pub refs: Vec<ParsedReferenceDoc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RagHit {
    pub doc_name: String,
    pub heading: String,
    pub chunk_index: usize,
    pub chunk_count: usize,
    pub snippet: String,
    pub full_text: String,
    pub score_pct: u32,
    pub bm25_score: f32,
    pub vector_score: f32,
    pub match_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RagRetrievalOutcome {
    pub context_block: String,
    pub matched_docs: Vec<String>,
    pub hits: Vec<RagHit>,
    pub confidence: String,
    pub strategy: String,
    pub query_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StagedScreenshot {
    pub id: u64,
    pub filename: String,
    pub file_path: String,
    pub data_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    pub index: usize,
    pub label: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceList {
    pub mics: Vec<AudioDeviceItem>,
    pub outputs: Vec<AudioDeviceItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceItem {
    pub id: String,
    pub label: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanInterface {
    pub name: String,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileMirrorInfo {
    pub running: bool,
    pub port: u16,
    pub active_ip: String,
    pub url: String,
    pub qr_data_url: String,
    pub interfaces: Vec<LanInterface>,
    pub connected_clients: usize,
}
