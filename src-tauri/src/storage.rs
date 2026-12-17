use chrono::{DateTime, Local, Utc};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::models::{
    AppSettings, InterviewSession, ParsedReferenceDoc, PersistedKnowledgeBase, ReferenceDocSummary,
    SessionSummary,
};

const MAX_SAVED_SESSIONS: usize = 40;
const MAX_REFERENCE_DOCS: usize = 40;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct StorageManager {
    app_data_root: PathBuf,
    pub data_dir: PathBuf,
    pub screenshots_dir: PathBuf,
    settings_file: PathBuf,
    sessions_file: PathBuf,
    kb_file: PathBuf,
    settings: Mutex<AppSettings>,
    sessions: Mutex<Vec<InterviewSession>>,
    pub resume_docs: Mutex<Vec<ParsedReferenceDoc>>,
    pub reference_docs: Mutex<Vec<Arc<ParsedReferenceDoc>>>,
    kb_write_lock: Mutex<()>,
}

impl StorageManager {
    pub fn new(app_data_root: &Path) -> Self {
        let data_dir = app_data_root.join("interview-assistant-rust");
        let screenshots_dir = data_dir.join("screenshots");
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&screenshots_dir);

        let settings_file = data_dir.join("settings.json");
        let sessions_file = data_dir.join("sessions.json");
        let kb_file = data_dir.join("knowledge_base.json");

        let mut settings = std::fs::read_to_string(&settings_file)
            .ok()
            .and_then(|s| serde_json::from_str::<AppSettings>(&s).ok())
            .unwrap_or_default();

        // Automatically import missing API keys from existing Electron config (`%APPDATA%\interviewai-pro\settings.json`)
        if let Some(legacy_path) = find_electron_settings_path(app_data_root) {
            if let Ok(raw) = std::fs::read_to_string(&legacy_path) {
                if let Ok(legacy_parsed) = serde_json::from_str::<AppSettings>(&raw) {
                    let imported = merge_keys_from_electron(&mut settings, &legacy_parsed);
                    if imported > 0 || !settings_file.exists() {
                        if let Ok(pretty) = serde_json::to_string_pretty(&settings) {
                            let _ = write_file_atomic_sync(&settings_file, &pretty);
                        }
                    }
                }
            }
        }

        let sessions = std::fs::read_to_string(&sessions_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<InterviewSession>>(&s).ok())
            .unwrap_or_default();

        let kb = std::fs::read_to_string(&kb_file)
            .ok()
            .and_then(|s| serde_json::from_str::<PersistedKnowledgeBase>(&s).ok())
            .unwrap_or_default();

        Self {
            app_data_root: app_data_root.to_path_buf(),
            data_dir,
            screenshots_dir,
            settings_file,
            sessions_file,
            kb_file,
            settings: Mutex::new(settings),
            sessions: Mutex::new(sessions),
            resume_docs: Mutex::new(kb.resumes),
            reference_docs: Mutex::new(kb.refs.into_iter().map(Arc::new).collect()),
            kb_write_lock: Mutex::new(()),
        }
    }

    pub fn import_api_keys_from_electron(&self) -> Result<(AppSettings, usize), String> {
        let Some(legacy_path) = find_electron_settings_path(&self.app_data_root) else {
            return Err("Could not find Electron settings.json under interviewai-pro app data.".to_string());
        };
        let raw = std::fs::read_to_string(&legacy_path).map_err(|e| e.to_string())?;
        let legacy_parsed: AppSettings = serde_json::from_str(&raw).map_err(|e| e.to_string())?;

        let (updated, imported) = {
            let mut guard = self.settings.lock().map_err(|e| e.to_string())?;
            let count = merge_keys_from_electron(&mut guard, &legacy_parsed);
            (guard.clone(), count)
        };

        if imported > 0 || !self.settings_file.exists() {
            let pretty = serde_json::to_string_pretty(&updated).map_err(|e| e.to_string())?;
            write_file_atomic_sync(&self.settings_file, &pretty)?;
        }
        Ok((updated, imported))
    }

    pub fn get_settings(&self) -> AppSettings {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn update_settings_patch(&self, patch: Value) -> Result<AppSettings, String> {
        let mut guard = self.settings.lock().map_err(|e| e.to_string())?;
        let mut merged = serde_json::to_value(&*guard).map_err(|e| e.to_string())?;
        if let (Some(base_obj), Some(patch_obj)) = (merged.as_object_mut(), patch.as_object()) {
            merge_json_objects(base_obj, patch_obj);
        }
        let next: AppSettings = serde_json::from_value(merged).map_err(|e| e.to_string())?;
        *guard = next.clone();
        drop(guard);

        let pretty = serde_json::to_string_pretty(&next).map_err(|e| e.to_string())?;
        write_file_atomic_sync(&self.settings_file, &pretty)?;
        Ok(next)
    }

    pub fn save_full_settings(&self, next: AppSettings) -> Result<(), String> {
        {
            let mut guard = self.settings.lock().map_err(|e| e.to_string())?;
            *guard = next.clone();
        }
        let pretty = serde_json::to_string_pretty(&next).map_err(|e| e.to_string())?;
        write_file_atomic_sync(&self.settings_file, &pretty)
    }

    pub fn get_session_summaries(&self) -> Vec<SessionSummary> {
        let guard = match self.sessions.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        guard
            .iter()
            .enumerate()
            .map(|(index, s)| SessionSummary {
                index,
                id: s.id,
                name: if s.name.is_empty() {
                    build_session_name(&s.company, &s.date)
                } else {
                    s.name.clone()
                },
                date: s.date.clone(),
                role: if s.role.is_empty() { "General".into() } else { s.role.clone() },
                company: s.company.clone(),
                qa_count: s.qa.len(),
            })
            .collect()
    }

    pub fn get_session_by_index(&self, index: usize) -> Option<InterviewSession> {
        self.sessions.lock().ok().and_then(|g| g.get(index).cloned())
    }

    pub fn get_session_qa_by_id(&self, id: u64) -> Vec<crate::models::SessionQaItem> {
        self.sessions
            .lock()
            .ok()
            .and_then(|g| g.iter().find(|s| s.id == id).map(|s| s.qa.clone()))
            .unwrap_or_default()
    }

    pub fn save_session(&self, mut session: InterviewSession) -> Result<(), String> {
        if session.date.trim().is_empty() {
            session.date = Utc::now().to_rfc3339();
        }
        session.company = session.company.trim().chars().take(120).collect();
        if session.name.trim().is_empty() {
            session.name = build_session_name(&session.company, &session.date);
        } else {
            session.name = session.name.trim().chars().take(180).collect();
        }
        if session.qa.len() > 300 {
            let drop_count = session.qa.len() - 300;
            session.qa.drain(0..drop_count);
        }

        let snapshot = {
            let mut guard = self.sessions.lock().map_err(|e| e.to_string())?;
            if session.id == 0 {
                session.id = Utc::now().timestamp_millis().max(1) as u64;
            }
            if let Some(pos) = guard.iter().position(|s| s.id == session.id) {
                guard[pos] = session;
            } else {
                guard.insert(0, session);
                if guard.len() > MAX_SAVED_SESSIONS {
                    guard.truncate(MAX_SAVED_SESSIONS);
                }
            }
            serde_json::to_string(&*guard).map_err(|e| e.to_string())?
        };
        write_file_atomic_sync(&self.sessions_file, &snapshot)
    }

    fn persist_kb(&self) {
        let _io_guard = self.kb_write_lock.lock().ok();
        let resumes = self
            .resume_docs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let refs = self
            .reference_docs
            .lock()
            .map(|g| g.iter().map(|d| d.as_ref().clone()).collect())
            .unwrap_or_default();
        let kb = PersistedKnowledgeBase { resumes, refs };
        if let Ok(json_str) = serde_json::to_string(&kb) {
            let _ = write_file_atomic_sync(&self.kb_file, &json_str);
        }
    }

    pub fn persist_kb_snapshot(&self) {
        self.persist_kb();
    }

    pub fn has_reference_docs(&self) -> bool {
        self.reference_docs.lock().map(|g| !g.is_empty()).unwrap_or(false)
    }

    pub fn get_reference_docs_arc(&self) -> Vec<Arc<ParsedReferenceDoc>> {
        self.reference_docs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set_resume_doc(&self, doc: Option<ParsedReferenceDoc>) -> Vec<ReferenceDocSummary> {
        let out = if let Ok(mut guard) = self.resume_docs.lock() {
            guard.clear();
            if let Some(d) = doc {
                guard.push(d);
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        self.persist_kb();
        out
    }

    pub fn add_reference_docs(&self, docs: Vec<ParsedReferenceDoc>) -> Vec<ReferenceDocSummary> {
        let out = if let Ok(mut guard) = self.reference_docs.lock() {
            for d in docs {
                if let Some(existing_pos) = guard
                    .iter()
                    .position(|x| x.summary.name.eq_ignore_ascii_case(&d.summary.name))
                {
                    guard[existing_pos] = Arc::new(d);
                    continue;
                }
                if guard.len() >= MAX_REFERENCE_DOCS {
                    break;
                }
                guard.push(Arc::new(d));
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        self.persist_kb();
        out
    }

    pub fn remove_reference_doc(&self, index: usize) -> Vec<ReferenceDocSummary> {
        crate::rag_engine::cancel_active_indexing();
        let out = if let Ok(mut guard) = self.reference_docs.lock() {
            if index < guard.len() {
                guard.remove(index);
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        self.persist_kb();
        out
    }

    pub fn toggle_reference_doc(&self, index: usize, enabled: bool) -> Vec<ReferenceDocSummary> {
        let out = if let Ok(mut guard) = self.reference_docs.lock() {
            if let Some(doc_arc) = guard.get_mut(index) {
                Arc::make_mut(doc_arc).summary.enabled = enabled;
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        self.persist_kb();
        out
    }

    pub fn clear_reference_docs(&self) -> Vec<ReferenceDocSummary> {
        crate::rag_engine::cancel_active_indexing();
        if let Ok(mut guard) = self.reference_docs.lock() {
            guard.clear();
        }
        self.persist_kb();
        Vec::new()
    }

    pub fn get_reference_docs_cloned(&self) -> Vec<ParsedReferenceDoc> {
        self.reference_docs
            .lock()
            .map(|g| g.iter().map(|d| d.as_ref().clone()).collect())
            .unwrap_or_default()
    }

    pub fn get_reference_doc_chunks(&self, index: usize) -> Vec<Value> {
        let Ok(guard) = self.reference_docs.lock() else {
            return Vec::new();
        };
        let Some(doc) = guard.get(index) else {
            return Vec::new();
        };
        doc.chunks
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let heading = doc.chunk_headings.get(i).cloned().unwrap_or_default();
                let embedded = doc
                    .chunk_embeddings
                    .get(i)
                    .map(|v| !v.is_empty())
                    .unwrap_or(false);
                serde_json::json!({
                    "index": i + 1,
                    "heading": if heading.is_empty() { "Overview".to_string() } else { heading },
                    "text": text,
                    "embedded": embedded
                })
            })
            .collect()
    }

    pub fn apply_doc_embeddings_mem(&self, doc_id: &str, provider: &str, vecs: &[(usize, Vec<f32>)]) {
        if let Ok(mut guard) = self.reference_docs.lock() {
            if let Some(doc_arc) = guard.iter_mut().find(|d| d.summary.doc_id == doc_id) {
                let doc = Arc::make_mut(doc_arc);
                if doc.summary.embedding_provider != provider || doc.chunk_embeddings.len() != doc.chunks.len() {
                    doc.chunk_embeddings = vec![Vec::new(); doc.chunks.len()];
                }
                for (idx, v) in vecs {
                    if *idx < doc.chunk_embeddings.len() {
                        doc.chunk_embeddings[*idx] = v.clone();
                    }
                }
                doc.summary.embedded_chunks = doc
                    .chunk_embeddings
                    .iter()
                    .filter(|v| !v.is_empty())
                    .count();
                doc.summary.embedding_provider = provider.to_string();
            }
        }
    }

    pub fn apply_doc_embeddings(&self, doc_id: &str, provider: &str, vecs: &[(usize, Vec<f32>)]) {
        self.apply_doc_embeddings_mem(doc_id, provider, vecs);
        self.persist_kb();
    }

    pub fn get_doc_summaries(&self) -> (Vec<ReferenceDocSummary>, Vec<ReferenceDocSummary>) {
        let resumes = self
            .resume_docs
            .lock()
            .map(|g| g.iter().map(|d| d.summary.clone()).collect())
            .unwrap_or_default();
        let refs = self
            .reference_docs
            .lock()
            .map(|g| g.iter().map(|d| d.summary.clone()).collect())
            .unwrap_or_default();
        (resumes, refs)
    }
}

fn merge_json_objects(base: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (k, v) in patch {
        match (base.get_mut(k), v) {
            (Some(Value::Object(b_obj)), Value::Object(p_obj)) => {
                merge_json_objects(b_obj, p_obj);
            }
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

pub fn build_session_name(company: &str, iso_date: &str) -> String {
    let dt: DateTime<Local> = DateTime::parse_from_rfc3339(iso_date)
        .map(|d| d.with_timezone(&Local))
        .unwrap_or_else(|_| Local::now());
    let stamp = dt.format("%a %d %b, %I:%M %p").to_string();
    let comp = company.trim();
    if comp.is_empty() {
        format!("Interview — {stamp}")
    } else {
        format!("{comp} — {stamp}")
    }
}

pub fn write_file_atomic_sync(target: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = target.with_file_name(format!(
        "{}.{}.{}.tmp",
        target.file_name().and_then(|n| n.to_str()).unwrap_or("data"),
        std::process::id(),
        seq
    ));
    std::fs::write(&tmp, content.as_bytes()).map_err(|e| e.to_string())?;
    for attempt in 0..3u64 {
        match std::fs::rename(&tmp, target) {
            Ok(_) => return Ok(()),
            Err(err) => {
                if attempt == 2 {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
            }
        }
    }
    Ok(())
}

fn find_electron_settings_path(app_data_root: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(parent) = app_data_root.parent() {
        candidates.push(parent.join("interviewai-pro").join("settings.json"));
    }
    candidates.push(app_data_root.join("interviewai-pro").join("settings.json"));
    if cfg!(not(test)) {
        if let Some(roaming) = std::env::var_os("APPDATA") {
            candidates.push(PathBuf::from(roaming).join("interviewai-pro").join("settings.json"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub(crate) fn merge_keys_from_electron(dst: &mut AppSettings, src: &AppSettings) -> usize {
    let mut imported = 0usize;

    for (prov, key) in &src.api_keys {
        let clean = key.trim();
        if clean.is_empty() {
            continue;
        }
        let missing = dst
            .api_keys
            .get(prov)
            .map(|v| v.trim().is_empty())
            .unwrap_or(true);
        if missing {
            dst.api_keys.insert(prov.clone(), clean.to_string());
            imported += 1;
        }
    }

    if dst.deepgram_api_key.trim().is_empty() {
        let candidate = if !src.deepgram_api_key.trim().is_empty() {
            Some(src.deepgram_api_key.trim())
        } else {
            src.api_keys
                .get("deepgram")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        };
        if let Some(k) = candidate {
            dst.deepgram_api_key = k.to_string();
            imported += 1;
        }
    }

    if dst.gemini_stt_api_key.trim().is_empty() {
        let candidate = if !src.gemini_stt_api_key.trim().is_empty() {
            Some(src.gemini_stt_api_key.trim())
        } else {
            src.api_keys
                .get("gemini")
                .or_else(|| src.api_keys.get("gemini2"))
                .map(|s| s.trim())
                .filter(|s| s.starts_with("AIza"))
        };
        if let Some(k) = candidate {
            dst.gemini_stt_api_key = k.to_string();
            imported += 1;
        }
    }

    if dst.api_key.trim().is_empty() {
        let active_key = dst
            .api_keys
            .get(&dst.provider)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let s = src.api_key.trim();
                if s.is_empty() { None } else { Some(s) }
            });
        if let Some(k) = active_key {
            dst.api_key = k.to_string();
            imported += 1;
        }
    }

    // Preserve valid non-obsolete model selections if not customized in Rust yet
    for model_key in [
        "chatgptModel",
        "geminiModel",
        "deepseekModel",
        "sarvamModel",
        "cerebrasModel",
        "groqModel",
    ] {
        let has_dst = dst
            .extra
            .get(model_key)
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_dst {
            if let Some(val) = src.extra.get(model_key) {
                if val.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                    dst.extra.insert(model_key.to_string(), val.clone());
                }
            }
        }
    }

    imported
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SessionQaItem;

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ia_rust_test_{}_{}", tag, std::process::id()))
    }

    #[test]
    fn session_naming_formats_with_and_without_company() {
        let named = build_session_name("Acme Corp", "2026-12-12T10:30:00Z");
        assert!(named.starts_with("Acme Corp — "));
        let generic = build_session_name("   ", "2026-12-12T10:30:00Z");
        assert!(generic.starts_with("Interview — "));
    }

    #[test]
    fn storage_persists_patches_and_caps_sessions() {
        let root = temp_root("storage");
        let _ = std::fs::remove_dir_all(&root);
        let mgr = StorageManager::new(&root);

        let updated = mgr
            .update_settings_patch(serde_json::json!({
                "provider": "gemini2",
                "theme": "light",
                "setupCompany": "Stripe"
            }))
            .expect("patch failed");
        assert_eq!(updated.provider, "gemini2");
        assert_eq!(updated.theme, "light");
        assert_eq!(updated.setup_company, "Stripe");

        // Verify disk reload recovers identical settings
        let reloaded = StorageManager::new(&root);
        assert_eq!(reloaded.get_settings().provider, "gemini2");
        assert_eq!(reloaded.get_settings().theme, "light");

        // Verify session cap (40 max) and Q&A retrieval by id
        for i in 1..=45u64 {
            mgr.save_session(InterviewSession {
                id: i,
                name: String::new(),
                date: "2026-12-12T10:00:00Z".into(),
                role: "Backend".into(),
                company: format!("Co-{i}"),
                qa: vec![SessionQaItem {
                    role: Some("interviewer".into()),
                    text: None,
                    question: Some(format!("Q-{i}")),
                    answer: Some(format!("A-{i}")),
                    time: None,
                    duration_sec: Some(1.2),
                    screenshot: None,
                }],
            })
            .expect("save session failed");
        }

        let summaries = mgr.get_session_summaries();
        assert_eq!(summaries.len(), MAX_SAVED_SESSIONS);
        assert_eq!(summaries[0].id, 45);
        assert_eq!(mgr.get_session_qa_by_id(45).len(), 1);
        assert!(mgr.get_session_qa_by_id(1).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn imports_electron_keys_without_clobbering_existing() {
        let base = temp_root("electron_import");
        let _ = std::fs::remove_dir_all(&base);
        let electron_dir = base.join("interviewai-pro");
        let rust_app_dir = base.join("com.interviewassistant.rust");
        std::fs::create_dir_all(&electron_dir).unwrap();
        std::fs::create_dir_all(&rust_app_dir).unwrap();

        let electron_json = serde_json::json!({
            "provider": "chatgpt",
            "apiKey": "sk-electron-openai",
            "deepgramApiKey": "dg-electron-key",
            "geminiSttApiKey": "AIza-electron-stt",
            "gemini2Model": "gemini-3.8-flash",
            "chatgptModel": "gpt-6-luna",
            "apiKeys": {
                "chatgpt": "sk-electron-openai",
                "gemini": "AIza-electron-gem1",
                "gemini2": "AIza-electron-gem2",
                "groq": "gsk-electron-groq",
                "deepseek": "sk-electron-ds"
            }
        });
        std::fs::write(
            electron_dir.join("settings.json"),
            serde_json::to_string_pretty(&electron_json).unwrap(),
        )
        .unwrap();

        // Pre-populate an existing custom key for groq in Rust; startup sync must keep it!
        let existing_mgr = StorageManager::new(&rust_app_dir);
        assert_eq!(existing_mgr.get_settings().api_keys.get("chatgpt").map(String::as_str), Some("sk-electron-openai"));
        assert_eq!(existing_mgr.get_settings().api_keys.get("gemini2").map(String::as_str), Some("AIza-electron-gem2"));
        assert_eq!(existing_mgr.get_settings().deepgram_api_key, "dg-electron-key");
        assert_eq!(existing_mgr.get_settings().gemini_stt_api_key, "AIza-electron-stt");
        // Obsolete 3.8 model must not overwrite Rust default gemini2Model
        assert!(!existing_mgr.get_settings().extra.contains_key("gemini2Model"));

        existing_mgr
            .update_settings_patch(serde_json::json!({
                "apiKeys": { "groq": "gsk-custom-rust-kept" }
            }))
            .unwrap();
        let (reimported, count) = existing_mgr.import_api_keys_from_electron().unwrap();
        assert_eq!(count, 0);
        assert_eq!(reimported.api_keys.get("groq").map(String::as_str), Some("gsk-custom-rust-kept"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
