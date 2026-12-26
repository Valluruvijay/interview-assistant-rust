use chrono::{DateTime, Local, Utc};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::kb_db::KbDatabase;
use crate::models::{
    AppSettings, InterviewSession, ParsedReferenceDoc, PersistedKnowledgeBase, ReferenceDocSummary,
    SessionSummary,
};

const MAX_SAVED_SESSIONS: usize = 40;
pub const MAX_RESUME_DOCS: usize = 5;
const MAX_REFERENCE_DOCS: usize = 10;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct StorageManager {
    app_data_root: PathBuf,
    pub data_dir: PathBuf,
    pub resumes_dir: PathBuf,
    pub screenshots_dir: PathBuf,
    settings_file: PathBuf,
    /// Sessions are stored as ONE file per session id under `sessions_dir`;
    /// only lightweight summaries are kept in RAM (see `sessions`).
    sessions_dir: PathBuf,
    sessions_index_file: PathBuf,
    kb_db: KbDatabase,
    settings: Mutex<AppSettings>,
    /// In-RAM session list is summaries only (id/name/date/role/company/qa_count):
    /// a full `Vec<InterviewSession>` with up to 40 sessions x 300 Q&A items
    /// used to stay resident for the whole process lifetime AND got re-serialized
    /// into one giant JSON string on EVERY turn persist. Summaries are a few KB total;
    /// full session files are read on demand (export, history build, analytics).
    sessions: Mutex<Vec<SessionSummary>>,
    pub resume_docs: Mutex<Vec<ParsedReferenceDoc>>,
    pub reference_docs: Mutex<Vec<Arc<ParsedReferenceDoc>>>,
}

impl StorageManager {
    pub fn new(app_data_root: &Path) -> Self {
        let data_dir = app_data_root.join("interview-assistant-rust");
        let resumes_dir = data_dir.join("resumes");
        let screenshots_dir = data_dir.join("screenshots");
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&resumes_dir);
        let _ = std::fs::create_dir_all(&screenshots_dir);

        let settings_file = data_dir.join("settings.json");
        let sessions_file = data_dir.join("sessions.json");
        let kb_file = data_dir.join("knowledge_base.json");
        let sessions_dir = data_dir.join("sessions");
        let sessions_index_file = sessions_dir.join("index.json");
        let _ = std::fs::create_dir_all(&sessions_dir);
        let db_path = KbDatabase::db_path_for(&data_dir);
        let kb_db = KbDatabase::open(&db_path).expect("open SQLite knowledge_base.db");

        let mut settings = std::fs::read_to_string(&settings_file)
            .ok()
            .and_then(|s| serde_json::from_str::<AppSettings>(&s).ok())
            .unwrap_or_default();
        enforce_fixed_stealth_defaults(&mut settings);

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

        let sessions = load_session_summaries(
            &sessions_dir,
            &sessions_index_file,
            &sessions_file,
        );

        // One-time migration from legacy knowledge_base.json into SQLite + FTS5
        if kb_db.is_empty() && kb_file.exists() {
            if let Ok(raw) = std::fs::read_to_string(&kb_file) {
                if let Ok(mut legacy_kb) = serde_json::from_str::<PersistedKnowledgeBase>(&raw) {
                    for doc in legacy_kb.resumes.iter_mut().chain(legacy_kb.refs.iter_mut()) {
                        if doc.chunk_hashes.len() != doc.chunks.len() {
                            doc.chunk_hashes = doc
                                .chunks
                                .iter()
                                .enumerate()
                                .map(|(i, c)| {
                                    let h = doc.chunk_headings.get(i).map(String::as_str).unwrap_or("");
                                    crate::docs_parser::fnv1a_text_hash(h, c)
                                })
                                .collect();
                        }
                    }
                    let _ = kb_db.replace_kind_docs("resume", &legacy_kb.resumes);
                    let _ = kb_db.replace_kind_docs("ref", &legacy_kb.refs);
                    let _ = std::fs::rename(&kb_file, data_dir.join("knowledge_base.json.migrated"));
                }
            }
        }

        let kb = kb_db.load_all();

        Self {
            app_data_root: app_data_root.to_path_buf(),
            data_dir,
            resumes_dir,
            screenshots_dir,
            settings_file,
            sessions_dir,
            sessions_index_file,
            kb_db,
            settings: Mutex::new(settings),
            sessions: Mutex::new(sessions),
            resume_docs: Mutex::new(kb.resumes),
            reference_docs: Mutex::new(kb.refs.into_iter().map(Arc::new).collect()),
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
        let mut next: AppSettings = serde_json::from_value(merged).map_err(|e| e.to_string())?;
        enforce_fixed_stealth_defaults(&mut next);
        *guard = next.clone();
        drop(guard);

        let pretty = serde_json::to_string_pretty(&next).map_err(|e| e.to_string())?;
        write_file_atomic_sync(&self.settings_file, &pretty)?;
        Ok(next)
    }

    pub fn save_full_settings(&self, mut next: AppSettings) -> Result<(), String> {
        enforce_fixed_stealth_defaults(&mut next);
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
                qa_count: s.qa_count,
            })
            .collect()
    }

    pub fn get_session_by_index(&self, index: usize) -> Option<InterviewSession> {
        let id = self
            .sessions
            .lock()
            .ok()
            .and_then(|g| g.get(index).map(|s| s.id))?;
        self.read_session_file(id)
    }

    pub fn get_session_qa_by_id(&self, id: u64) -> Vec<crate::models::SessionQaItem> {
        self.read_session_file(id)
            .map(|s| s.qa)
            .unwrap_or_default()
    }

    /// Reads `sessions/<id>.json` for one session on demand. The file holds only
    /// that session, so the allocation is proportional to a single session
    /// instead of the full 40-session archive.
    fn read_session_file(&self, id: u64) -> Option<InterviewSession> {
        let path = self.sessions_dir.join(format!("{id}.json"));
        let raw = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str::<InterviewSession>(&raw).ok()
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
        if session.id == 0 {
            session.id = Utc::now().timestamp_millis().max(1) as u64;
        }

        let summary = SessionSummary {
            index: 0,
            id: session.id,
            name: session.name.clone(),
            date: session.date.clone(),
            role: session.role.clone(),
            company: session.company.clone(),
            qa_count: session.qa.len(),
        };

        let evicted = {
            let mut guard = self.sessions.lock().map_err(|e| e.to_string())?;
            let mut evicted: Vec<u64> = Vec::new();
            match guard.iter().position(|s| s.id == session.id) {
                Some(pos) => guard[pos] = summary,
                None => {
                    guard.insert(0, summary);
                    while guard.len() > MAX_SAVED_SESSIONS {
                        // Oldest entries live at the tail; drop both their summary
                        // and their per-session file.
                        if let Some(dropped) = guard.pop() {
                            evicted.push(dropped.id);
                        }
                    }
                }
            }
            evicted
        };

        // Persist ONE session file + the tiny summary index. Previously this
        // re-serialized ALL 40 sessions (full Q&A text) into one String on
        // every interview turn — a large transient spike plus a full-archive
        // rewrite per turn.
        let session_json = serde_json::to_string(&session).map_err(|e| e.to_string())?;
        write_file_atomic_sync(&self.sessions_dir.join(format!("{}.json", session.id)), &session_json)?;
        self.persist_sessions_index()?;
        for id in evicted {
            let _ = std::fs::remove_file(self.sessions_dir.join(format!("{id}.json")));
        }
        Ok(())
    }

    fn persist_sessions_index(&self) -> Result<(), String> {
        let snapshot = {
            let guard = self.sessions.lock().map_err(|e| e.to_string())?;
            serde_json::to_string(&*guard).map_err(|e| e.to_string())?
        };
        write_file_atomic_sync(&self.sessions_index_file, &snapshot)
    }

    pub fn checkpoint_kb(&self) {
        self.kb_db.checkpoint_wal();
    }

    pub fn search_fts5_scores(&self, query: &str, limit: usize) -> HashMap<(String, usize), f32> {
        self.kb_db.search_fts5_scores(query, limit)
    }

    pub fn get_reference_docs_arc(&self) -> Vec<Arc<ParsedReferenceDoc>> {
        self.reference_docs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn get_all_rag_docs_arc(&self) -> Vec<Arc<ParsedReferenceDoc>> {
        let mut out = Vec::new();
        if let Ok(r) = self.resume_docs.lock() {
            for doc in r.iter() {
                out.push(Arc::new(doc.clone()));
            }
        }
        if let Ok(g) = self.reference_docs.lock() {
            out.extend(g.iter().cloned());
        }
        out
    }

    fn safe_resume_path(&self, filename: &str) -> PathBuf {
        let base = Path::new(filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("resume.bin");
        let clean: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = clean.trim();
        let final_name = if trimmed.is_empty() { "resume.bin" } else { trimmed };
        self.resumes_dir.join(final_name)
    }

    pub fn save_resume_file_bytes(&self, filename: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let _ = std::fs::create_dir_all(&self.resumes_dir);
        let _ = std::fs::write(self.safe_resume_path(filename), bytes);
    }

    fn remove_resume_file_bytes(&self, filename: &str) {
        let _ = std::fs::remove_file(self.safe_resume_path(filename));
    }

    fn clear_resume_dir(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.resumes_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }

    pub fn add_resume_doc(&self, mut doc: ParsedReferenceDoc) -> Result<Vec<ReferenceDocSummary>, String> {
        let mut deleted_id: Option<String> = None;
        let upsert_item: Option<(usize, ParsedReferenceDoc)>;
        let out = if let Ok(mut guard) = self.resume_docs.lock() {
            let existing_pos = guard
                .iter()
                .position(|x| x.summary.name.eq_ignore_ascii_case(&doc.summary.name))
                .or_else(|| guard.iter().position(|x| x.summary.doc_id == doc.summary.doc_id));
            if let Some(pos) = existing_pos {
                let existing = &guard[pos];
                if existing.summary.embedding_provider == crate::rag_engine::LOCAL_EMBED_PROVIDER_ID
                    && !existing.chunk_embeddings.is_empty()
                {
                    let mut hash_to_vec: HashMap<&str, &Vec<f32>> = HashMap::new();
                    for (idx, h) in existing.chunk_hashes.iter().enumerate() {
                        if let Some(vec) = existing.chunk_embeddings.get(idx) {
                            if !vec.is_empty() && !h.is_empty() {
                                hash_to_vec.insert(h.as_str(), vec);
                            }
                        }
                    }
                    if !hash_to_vec.is_empty() {
                        let mut carried = vec![Vec::new(); doc.chunks.len()];
                        let mut carried_count = 0usize;
                        for (i, ch_hash) in doc.chunk_hashes.iter().enumerate() {
                            if let Some(prev_vec) = hash_to_vec.get(ch_hash.as_str()) {
                                carried[i] = (*prev_vec).clone();
                                carried_count += 1;
                            }
                        }
                        if carried_count > 0 {
                            doc.chunk_embeddings = carried;
                            doc.summary.embedded_chunks = carried_count;
                            doc.summary.embedding_provider =
                                crate::rag_engine::LOCAL_EMBED_PROVIDER_ID.to_string();
                        }
                    }
                }
                if existing.summary.doc_id != doc.summary.doc_id {
                    deleted_id = Some(existing.summary.doc_id.clone());
                }
                let mut ram_copy = doc.clone();
                ram_copy.chunks_lower = Vec::new();
                guard[pos] = ram_copy;
                upsert_item = Some((pos, doc));
            } else {
                if guard.len() >= MAX_RESUME_DOCS {
                    return Err(format!(
                        "Maximum {MAX_RESUME_DOCS} resumes allowed in the Resumes folder. Remove a resume to upload another."
                    ));
                }
                let pos = guard.len();
                let mut ram_copy = doc.clone();
                ram_copy.chunks_lower = Vec::new();
                guard.push(ram_copy);
                upsert_item = Some((pos, doc));
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            return Err("Resume storage lock unavailable.".to_string());
        };
        if let Some(old_id) = deleted_id {
            let _ = self.kb_db.delete_resume_doc(&old_id);
        }
        if let Some((pos, d)) = upsert_item {
            let _ = self.kb_db.upsert_resume_doc(pos, &d);
        }
        Ok(out)
    }

    pub fn remove_resume_doc(&self, index: usize) -> (Vec<ReferenceDocSummary>, Option<String>) {
        crate::rag_engine::cancel_active_indexing();
        let mut removed_id = None;
        let mut removed_name = None;
        let out = if let Ok(mut guard) = self.resume_docs.lock() {
            if index < guard.len() {
                let removed = guard.remove(index);
                removed_id = Some(removed.summary.doc_id.clone());
                removed_name = Some(removed.summary.name.clone());
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        if let Some(doc_id) = removed_id {
            let _ = self.kb_db.delete_resume_doc(&doc_id);
        }
        if let Some(ref name) = removed_name {
            self.remove_resume_file_bytes(name);
        }
        (out, removed_name)
    }

    pub fn toggle_resume_doc(&self, index: usize, enabled: bool) -> Vec<ReferenceDocSummary> {
        let mut target_id = None;
        let out = if let Ok(mut guard) = self.resume_docs.lock() {
            if let Some(doc) = guard.get_mut(index) {
                doc.summary.enabled = enabled;
                target_id = Some(doc.summary.doc_id.clone());
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        if let Some(doc_id) = target_id {
            let _ = self.kb_db.set_doc_enabled("resume", &doc_id, enabled);
        }
        out
    }

    pub fn set_resume_doc(&self, doc: Option<ParsedReferenceDoc>) -> Vec<ReferenceDocSummary> {
        match doc {
            Some(d) => self.add_resume_doc(d).unwrap_or_else(|_| self.get_doc_summaries().0),
            None => {
                crate::rag_engine::cancel_active_indexing();
                if let Ok(mut guard) = self.resume_docs.lock() {
                    guard.clear();
                }
                self.clear_resume_dir();
                let _ = self.kb_db.replace_kind_docs("resume", &[]);
                Vec::new()
            }
        }
    }

    pub fn add_reference_docs(&self, docs: Vec<ParsedReferenceDoc>) -> Vec<ReferenceDocSummary> {
        let mut deleted_ids: Vec<String> = Vec::new();
        let mut upserts: Vec<(usize, ParsedReferenceDoc)> = Vec::new();
        let out = if let Ok(mut guard) = self.reference_docs.lock() {
            for mut d in docs {
                // Incremental chunk diff: carry over persisted local vectors for any unchanged chunk hashes
                let existing_pos = guard
                    .iter()
                    .position(|x| x.summary.name.eq_ignore_ascii_case(&d.summary.name))
                    .or_else(|| guard.iter().position(|x| x.summary.doc_id == d.summary.doc_id));

                if let Some(pos) = existing_pos {
                    let existing = &guard[pos];
                    if existing.summary.embedding_provider == crate::rag_engine::LOCAL_EMBED_PROVIDER_ID
                        && !existing.chunk_embeddings.is_empty()
                    {
                        let mut hash_to_vec: HashMap<&str, &Vec<f32>> = HashMap::new();
                        for (idx, h) in existing.chunk_hashes.iter().enumerate() {
                            if let Some(vec) = existing.chunk_embeddings.get(idx) {
                                if !vec.is_empty() && !h.is_empty() {
                                    hash_to_vec.insert(h.as_str(), vec);
                                }
                            }
                        }
                        if !hash_to_vec.is_empty() {
                            let mut carried = vec![Vec::new(); d.chunks.len()];
                            let mut carried_count = 0usize;
                            for (i, ch_hash) in d.chunk_hashes.iter().enumerate() {
                                if let Some(prev_vec) = hash_to_vec.get(ch_hash.as_str()) {
                                    carried[i] = (*prev_vec).clone();
                                    carried_count += 1;
                                }
                            }
                            if carried_count > 0 {
                                d.chunk_embeddings = carried;
                                d.summary.embedded_chunks = carried_count;
                                d.summary.embedding_provider =
                                    crate::rag_engine::LOCAL_EMBED_PROVIDER_ID.to_string();
                            }
                        }
                    }
                    if existing.summary.doc_id != d.summary.doc_id {
                        deleted_ids.push(existing.summary.doc_id.clone());
                    }
                    // RAM copy drops the lowercase duplicate (re-derived on the fly
                    // by query-time consumers); the `d` in `upserts` keeps it for the
                    // DB write so `text_lower` is written without recomputation.
                    let mut ram_copy = d.clone();
                    ram_copy.chunks_lower = Vec::new();
                    let arc_d = Arc::new(ram_copy);
                    guard[pos] = arc_d;
                    upserts.push((pos, d));
                    continue;
                }
                if guard.len() >= MAX_REFERENCE_DOCS {
                    break;
                }
                let pos = guard.len();
                let mut ram_copy = d.clone();
                ram_copy.chunks_lower = Vec::new();
                let arc_d = Arc::new(ram_copy);
                guard.push(arc_d);
                upserts.push((pos, d));
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };

        for old_id in deleted_ids {
            let _ = self.kb_db.delete_ref_doc(&old_id);
        }
        for (pos, d) in upserts {
            let _ = self.kb_db.upsert_ref_doc(pos, &d);
        }
        out
    }

    pub fn remove_reference_doc(&self, index: usize) -> Vec<ReferenceDocSummary> {
        crate::rag_engine::cancel_active_indexing();
        let mut removed_id = None;
        let out = if let Ok(mut guard) = self.reference_docs.lock() {
            if index < guard.len() {
                let removed = guard.remove(index);
                removed_id = Some(removed.summary.doc_id.clone());
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        if let Some(doc_id) = removed_id {
            let _ = self.kb_db.delete_ref_doc(&doc_id);
        }
        out
    }

    pub fn toggle_reference_doc(&self, index: usize, enabled: bool) -> Vec<ReferenceDocSummary> {
        let mut target_id = None;
        let out = if let Ok(mut guard) = self.reference_docs.lock() {
            if let Some(doc_arc) = guard.get_mut(index) {
                let doc = Arc::make_mut(doc_arc);
                doc.summary.enabled = enabled;
                target_id = Some(doc.summary.doc_id.clone());
            }
            guard.iter().map(|d| d.summary.clone()).collect()
        } else {
            Vec::new()
        };
        if let Some(doc_id) = target_id {
            let _ = self.kb_db.set_ref_doc_enabled(&doc_id, enabled);
        }
        out
    }

    pub fn clear_reference_docs(&self) -> Vec<ReferenceDocSummary> {
        crate::rag_engine::cancel_active_indexing();
        if let Ok(mut guard) = self.reference_docs.lock() {
            guard.clear();
        }
        let _ = self.kb_db.replace_kind_docs("ref", &[]);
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

    pub fn apply_doc_embeddings_mem(&self, doc_id: &str, provider: &str, vecs: &[(usize, Vec<f32>)]) -> usize {
        let mut total_embedded = 0usize;
        let mut found = false;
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
                total_embedded = doc
                    .chunk_embeddings
                    .iter()
                    .filter(|v| !v.is_empty())
                    .count();
                doc.summary.embedded_chunks = total_embedded;
                doc.summary.embedding_provider = provider.to_string();
                found = true;
            }
        }
        if !found {
            if let Ok(mut guard) = self.resume_docs.lock() {
                if let Some(doc) = guard.iter_mut().find(|d| d.summary.doc_id == doc_id) {
                    if doc.summary.embedding_provider != provider || doc.chunk_embeddings.len() != doc.chunks.len() {
                        doc.chunk_embeddings = vec![Vec::new(); doc.chunks.len()];
                    }
                    for (idx, v) in vecs {
                        if *idx < doc.chunk_embeddings.len() {
                            doc.chunk_embeddings[*idx] = v.clone();
                        }
                    }
                    total_embedded = doc
                        .chunk_embeddings
                        .iter()
                        .filter(|v| !v.is_empty())
                        .count();
                    doc.summary.embedded_chunks = total_embedded;
                    doc.summary.embedding_provider = provider.to_string();
                }
            }
        }
        total_embedded
    }

    pub fn apply_doc_embeddings(&self, doc_id: &str, provider: &str, vecs: &[(usize, Vec<f32>)]) {
        let total_embedded = self.apply_doc_embeddings_mem(doc_id, provider, vecs);
        let _ = self
            .kb_db
            .save_chunk_embeddings(doc_id, provider, total_embedded, vecs);
    }

    pub fn has_unindexed_rag_docs(&self) -> bool {
        let provider = crate::rag_engine::LOCAL_EMBED_PROVIDER_ID;
        let check = |doc: &ParsedReferenceDoc| {
            !doc.chunks.is_empty()
                && (doc.summary.embedding_provider != provider
                    || doc.summary.embedded_chunks < doc.chunks.len())
        };
        if let Ok(r) = self.resume_docs.lock() {
            if r.iter().any(check) {
                return true;
            }
        }
        if let Ok(g) = self.reference_docs.lock() {
            if g.iter().any(|d| check(d.as_ref())) {
                return true;
            }
        }
        false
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

pub fn enforce_fixed_stealth_defaults(settings: &mut AppSettings) {
    settings.anti_tab_switch_shield = true;
    settings.hide_taskbar_in_setup = true;
    settings.launch_to_logo = true;
    settings.auth_portal_url = crate::models::default_auth_portal_url();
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

/// Loads the in-RAM session summary list at startup.
///
/// Layout: each session lives in `sessions/<id>.json`, and `sessions/index.json`
/// holds the lightweight summary list. The legacy single `sessions.json` (all
/// sessions in one file) is migrated once: split into per-session files, then
/// renamed away so it is never loaded in full again.
fn load_session_summaries(
    sessions_dir: &Path,
    sessions_index_file: &Path,
    legacy_sessions_file: &Path,
) -> Vec<SessionSummary> {
    let mut migrated = false;
    if legacy_sessions_file.is_file() {
        if let Ok(raw) = std::fs::read_to_string(legacy_sessions_file) {
            if let Ok(list) = serde_json::from_str::<Vec<InterviewSession>>(&raw) {
                let _ = std::fs::create_dir_all(sessions_dir);
                for sess in &list {
                    let json = serde_json::to_string(sess).unwrap_or_default();
                    let _ = write_file_atomic_sync(
                        &sessions_dir.join(format!("{}.json", sess.id)),
                        &json,
                    );
                }
                migrated = true;
            }
        }
        if migrated {
            // The legacy archive has been split; keep it around (like the KB
            // migration) but under a name startup will never pick up again.
            let _ = std::fs::rename(
                legacy_sessions_file,
                legacy_sessions_file.with_extension("json.migrated"),
            );
        }
    }

    if let Ok(raw) = std::fs::read_to_string(sessions_index_file) {
        if let Ok(mut list) = serde_json::from_str::<Vec<SessionSummary>>(&raw) {
            for (i, s) in list.iter_mut().enumerate() {
                s.index = i; // `index` is derived from list position, never stored state
            }
            return list;
        }
    }

    // Rebuild the index from per-session files (first run after migration, or a
    // missing/corrupt index). Reads each session file once, transiently.
    let mut summaries: Vec<SessionSummary> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(sessions_dir) {
        let mut ids: Vec<u64> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let name = name.to_str()?;
                let id = name.strip_suffix(".json")?;
                id.parse::<u64>().ok()
            })
            .collect();
        ids.sort_unstable_by(|a, b| b.cmp(a)); // newest-first, matching legacy order
        for id in ids {
            if let Ok(raw) = std::fs::read_to_string(sessions_dir.join(format!("{id}.json"))) {
                if let Ok(sess) = serde_json::from_str::<InterviewSession>(&raw) {
                    summaries.push(SessionSummary {
                        index: 0,
                        id,
                        name: sess.name.clone(),
                        date: sess.date.clone(),
                        role: sess.role.clone(),
                        company: sess.company.clone(),
                        qa_count: sess.qa.len(),
                    });
                }
            }
        }
    }
    if migrated || summaries.len() > MAX_SAVED_SESSIONS {
        summaries.truncate(MAX_SAVED_SESSIONS);
    }
    if migrated {
        if let Ok(json) = serde_json::to_string(&summaries) {
            let _ = write_file_atomic_sync(sessions_index_file, &json);
        }
    }
    summaries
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
                    ..Default::default()
                }],
                ..Default::default()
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
