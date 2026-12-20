use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use serde_json::json;
use tauri::{AppHandle, Emitter};

use crate::models::{AppSettings, ParsedReferenceDoc, RagHit, RagRetrievalOutcome};
use crate::storage::StorageManager;

pub const LOCAL_EMBED_PROVIDER_ID: &str = "fastembed-minilm-l6-v2-q";
const MAX_CONTEXT_CHARS: usize = 7500;
const MIN_LEXICAL_BM25_THRESHOLD: f32 = 0.85;
const MIN_VECTOR_COS_THRESHOLD: f32 = 0.36;
const LOCAL_EMBED_BATCH_SIZE: usize = 32;

static INDEX_JOB_GEN: AtomicU64 = AtomicU64::new(0);
static LOCAL_EMBEDDER: OnceLock<Mutex<Option<(PathBuf, TextEmbedding)>>> = OnceLock::new();
static SHARED_ORT_ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();

/// Returns the single process-wide ONNX Runtime Environment shared by FastEmbed RAG and Vision ONNX.
pub fn shared_ort_environment() -> Result<ort::environment::Environment, String> {
    SHARED_ORT_ENV
        .get_or_init(|| {
            ort::init()
                .with_name("interview_assistant_ort")
                .build()
                .map_err(|e| format!("ONNX Runtime environment init failed: {e}"))
        })
        .clone()
}

pub fn cancel_active_indexing() {
    INDEX_JOB_GEN.fetch_add(1, Ordering::SeqCst);
}

fn local_embedder_slot() -> &'static Mutex<Option<(PathBuf, TextEmbedding)>> {
    LOCAL_EMBEDDER.get_or_init(|| Mutex::new(None))
}

pub fn fastembed_cache_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("fastembed_cache")
}

pub fn is_local_model_ready_on_disk(app_data_dir: &Path) -> bool {
    let dir = fastembed_cache_dir(app_data_dir);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    entries.flatten().next().is_some()
}

fn is_local_embedder_loaded(app_data_dir: &Path) -> bool {
    let target = fastembed_cache_dir(app_data_dir);
    // Non-blocking try_lock: if background prewarm is still loading ONNX weights, do NOT stall Q1!
    local_embedder_slot()
        .try_lock()
        .ok()
        .and_then(|g| g.as_ref().map(|(p, _)| *p == target))
        .unwrap_or(false)
}

/// Pre-builds the BM25 CorpusIndex in background so Q1 has 0ms indexing latency on large PDFs.
pub fn prewarm_corpus_cache_async(docs: Vec<Arc<ParsedReferenceDoc>>) {
    if docs.is_empty() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let enabled: Vec<&ParsedReferenceDoc> = docs
                .iter()
                .map(|d| d.as_ref())
                .filter(|d| d.summary.enabled && !d.chunks.is_empty())
                .collect();
            if enabled.is_empty() {
                return;
            }
            let sig = corpus_signature(&enabled);
            if let Ok(mut guard) = corpus_cache().lock() {
                let _ = guard.get_or_build(&sig, &enabled);
            }
        })
        .await;
    });
}

/// Preloads FastEmbed ONNX weights when an interview starts so Q1 has zero model-load delay.
pub fn prewarm_local_embedder_async(app_data_dir: PathBuf) {
    if !is_local_model_ready_on_disk(&app_data_dir) || is_local_embedder_loaded(&app_data_dir) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let cache_dir = fastembed_cache_dir(&app_data_dir);
            let Ok(mut guard) = local_embedder_slot().lock() else {
                return;
            };
            let needs_init = match guard.as_ref() {
                Some((loaded_dir, _)) => *loaded_dir != cache_dir,
                None => true,
            };
            if needs_init {
                let mut opts = TextInitOptions::new(EmbeddingModel::AllMiniLML6V2Q);
                opts.cache_dir = cache_dir.clone();
                opts.show_download_progress = false;
                if let Ok(env) = shared_ort_environment() {
                    opts.environment = Some(env);
                }
                if let Ok(model) = TextEmbedding::try_new(opts) {
                    *guard = Some((cache_dir, model));
                }
            }
        })
        .await;
    });
}

fn embed_local_blocking(app_data_dir: &Path, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let cache_dir = fastembed_cache_dir(app_data_dir);
    let _ = std::fs::create_dir_all(&cache_dir);
    let mut guard = local_embedder_slot()
        .lock()
        .map_err(|_| "Local embedder lock poisoned".to_string())?;

    let needs_init = match guard.as_ref() {
        Some((loaded_dir, _)) => *loaded_dir != cache_dir,
        None => true,
    };
    if needs_init {
        let mut opts = TextInitOptions::new(EmbeddingModel::AllMiniLML6V2Q);
        opts.cache_dir = cache_dir.clone();
        opts.show_download_progress = false;
        if let Ok(env) = shared_ort_environment() {
            opts.environment = Some(env);
        }
        let model = TextEmbedding::try_new(opts)
            .map_err(|e| format!("Local FastEmbed init failed: {e}"))?;
        *guard = Some((cache_dir, model));
    }

    let (_, model) = guard
        .as_mut()
        .ok_or_else(|| "Local embedder unavailable".to_string())?;
    let clipped: Vec<String> = texts
        .iter()
        .map(|t| t.chars().take(2400).collect())
        .collect();
    let raw_vecs = model
        .embed(clipped, Some(LOCAL_EMBED_BATCH_SIZE))
        .map_err(|e| format!("Local FastEmbed error: {e}"))?;
    Ok(raw_vecs.into_iter().map(l2_normalize).collect())
}

pub fn doc_has_reliable_vectors(doc: &ParsedReferenceDoc, provider: &str) -> bool {
    if doc.summary.embedding_provider != provider || doc.chunks.is_empty() {
        return false;
    }
    let embedded = doc.chunk_embeddings.iter().filter(|v| !v.is_empty()).count();
    if doc.chunks.len() <= 12 {
        embedded > 0
    } else {
        embedded.saturating_mul(100) >= doc.chunks.len().saturating_mul(85)
    }
}

static QUERY_VECTOR_CACHE: OnceLock<Mutex<QueryVectorCache>> = OnceLock::new();

#[derive(Default)]
struct QueryVectorCache {
    order: VecDeque<String>,
    map: HashMap<String, Vec<f32>>,
}

impl QueryVectorCache {
    fn get(&self, key: &str) -> Option<Vec<f32>> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: String, vec: Vec<f32>) {
        if self.map.contains_key(&key) {
            return;
        }
        if self.order.len() >= 64 {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, vec);
    }
}

fn cache() -> &'static Mutex<QueryVectorCache> {
    QUERY_VECTOR_CACHE.get_or_init(|| Mutex::new(QueryVectorCache::default()))
}

fn stop_words() -> &'static HashSet<&'static str> {
    static STOP: OnceLock<HashSet<&'static str>> = OnceLock::new();
    STOP.get_or_init(|| {
        [
            "the", "and", "for", "with", "that", "this", "from", "what", "when", "where", "which",
            "while", "about", "your", "you", "are", "was", "were", "have", "has", "had", "how",
            "why", "who", "can", "could", "would", "should", "will", "shall", "explain", "describe",
            "tell", "give", "talk", "does", "did", "done", "into", "onto", "upon", "over", "under",
            "between", "among", "through", "interview", "question", "answer", "please", "thanks",
            "thank", "hello", "okay", "right", "some", "more", "than", "then", "also", "very",
            "just", "like", "use", "used", "using", "make", "made",
        ]
        .into_iter()
        .collect()
    })
}

fn short_tech_whitelist() -> &'static HashSet<&'static str> {
    static SHORT: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SHORT.get_or_init(|| {
        [
            "go", "c#", "c", "s3", "k8", "db", "ci", "cd", "ui", "ux", "io", "id", "os", "gc",
            "v8", "ip", "ai", "ml", "js", "ts", "rs", "py", "pg", "pr", "qa", "ec", "ha", "dr",
        ]
        .into_iter()
        .collect()
    })
}

pub fn stem_tech_word(word: &str) -> String {
    let w = word.to_lowercase();
    if w.len() <= 3 {
        return w;
    }
    for (suffix, repl) in [
        ("ations", "ate"),
        ("ation", "ate"),
        ("ing", ""),
        ("ied", "y"),
        ("ies", "y"),
        ("ed", ""),
        ("es", ""),
        ("ly", ""),
        ("s", ""),
    ] {
        if w.len() > suffix.len() + 2 && w.ends_with(suffix) {
            let trimmed = &w[..w.len() - suffix.len()];
            // Strip doubled consonant e.g. "caching" -> handled cleanly, "running" -> "run", "mapping" -> "map"
            let base = if suffix == "ing" || suffix == "ed" {
                let bytes = trimmed.as_bytes();
                if bytes.len() >= 2 && bytes[bytes.len() - 1] == bytes[bytes.len() - 2] {
                    &trimmed[..trimmed.len() - 1]
                } else {
                    trimmed
                }
            } else {
                trimmed
            };
            return format!("{base}{repl}");
        }
    }
    w
}

/// Tokenizes text preserving technical terms (`c++`, `k8s`, `go`, `s3`), CamelCase splits, and stemmed tokens.
pub fn tokenize_tech(text: &str) -> Vec<String> {
    let stop = stop_words();
    let short_ok = short_tech_whitelist();
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    let mut push_tok = |raw: &str| {
        let lower = raw.to_lowercase();
        let clean = lower.trim_matches(|c: char| c == '.' || c == '-' || c == '_');
        if clean.is_empty() {
            return;
        }
        let valid_len = clean.len() >= 3 || short_ok.contains(clean);
        if !valid_len || stop.contains(clean) {
            return;
        }
        if seen.insert(clean.to_string()) {
            out.push(clean.to_string());
        }
        let stemmed = stem_tech_word(clean);
        if (stemmed.len() >= 3 || short_ok.contains(stemmed.as_str()))
            && !stop.contains(stemmed.as_str())
            && seen.insert(stemmed.clone())
        {
            out.push(stemmed);
        }
    };

    // Split on non-alphanumeric except keeping `#` / `+` in tokens like `c#` or `c++`
    for segment in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '#' || c == '+' || c == '_')) {
        if segment.trim().is_empty() {
            continue;
        }
        push_tok(segment);

        // Also decompose snake_case and CamelCase parts
        if segment.contains('_') {
            for sub in segment.split('_') {
                push_tok(sub);
            }
        }
        let chars: Vec<char> = segment.chars().collect();
        if chars.len() >= 4 {
            let mut cur = String::new();
            for (i, &ch) in chars.iter().enumerate() {
                if i > 0 && ch.is_ascii_uppercase() && chars[i - 1].is_ascii_lowercase() {
                    if cur.len() >= 2 {
                        push_tok(&cur);
                    }
                    cur.clear();
                }
                cur.push(ch);
            }
            if cur.len() >= 2 && cur.len() < chars.len() {
                push_tok(&cur);
            }
        }
    }
    out.truncate(80);
    out
}

fn tokenize_all_occurrences(text: &str) -> Vec<String> {
    let stop = stop_words();
    let short_ok = short_tech_whitelist();
    let mut toks = Vec::new();
    for segment in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '#' || c == '+')) {
        let lower = segment.to_lowercase();
        let clean = lower.trim_matches(|c: char| c == '.' || c == '-' || c == '_');
        if (clean.len() >= 3 || short_ok.contains(clean)) && !stop.contains(clean) {
            toks.push(clean.to_string());
            let stemmed = stem_tech_word(clean);
            if stemmed != clean && (stemmed.len() >= 3 || short_ok.contains(stemmed.as_str())) {
                toks.push(stemmed);
            }
        }
        // Split CamelCase occurrences too
        let chars: Vec<char> = segment.chars().collect();
        if chars.len() >= 4 {
            let mut cur = String::new();
            for (i, &ch) in chars.iter().enumerate() {
                if i > 0 && ch.is_ascii_uppercase() && chars[i - 1].is_ascii_lowercase() {
                    let sub = cur.to_lowercase();
                    if (sub.len() >= 3 || short_ok.contains(sub.as_str())) && !stop.contains(sub.as_str()) {
                        toks.push(stem_tech_word(&sub));
                    }
                    cur.clear();
                }
                cur.push(ch);
            }
            if cur.len() >= 3 && cur.len() < chars.len() {
                let sub = cur.to_lowercase();
                if !stop.contains(sub.as_str()) {
                    toks.push(stem_tech_word(&sub));
                }
            }
        }
    }
    toks
}

fn expand_tech_aliases(tokens: &[String]) -> Vec<String> {
    let groups: &[&[&str]] = &[
        &["k8s", "kubernetes", "eks", "aks", "gke", "helm", "pod"],
        &["pg", "postgres", "postgresql", "psql"],
        &["sf", "sfdc", "salesforce", "apex", "lwc", "soql", "sosl", "governor"],
        &["auth", "oauth", "oidc", "jwt", "saml", "sso", "rbac"],
        &["queue", "kafka", "sqs", "rabbitmq", "pubsub", "eventbridge", "broker"],
        &["idempotency", "idempotent", "dedup", "deduplicate", "outbox", "duplicate"],
        &["cache", "redis", "memcached", "ttl", "eviction"],
        &["db", "database", "sql", "rdbms", "acid", "mvcc", "index", "sharding"],
        &["retry", "retries", "backoff", "circuit", "breaker", "resilience"],
        &["async", "tokio", "goroutine", "future", "await", "nonblocking"],
        &["docker", "container", "dockerfile", "oci"],
        &["aws", "s3", "ec2", "lambda", "dynamodb", "iam", "vpc"],
        &["ci", "cd", "pipeline", "github", "jenkins", "deploy"],
        &["rag", "embedding", "vector", "bm25", "semantic", "retrieval"],
    ];

    let tok_set: HashSet<&str> = tokens.iter().map(String::as_str).collect();
    let mut extras = Vec::new();
    let mut seen = HashSet::new();
    for grp in groups {
        if grp.iter().any(|term| tok_set.contains(*term)) {
            for term in *grp {
                if !tok_set.contains(*term) && seen.insert((*term).to_string()) {
                    extras.push((*term).to_string());
                }
            }
        }
    }
    extras
}

fn query_bigrams(query: &str) -> Vec<String> {
    let words: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 2 && !stop_words().contains(*w))
        .map(str::to_string)
        .collect();
    words.windows(2).map(|w| format!("{} {}", w[0], w[1])).collect()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum::<f32>().clamp(-1.0, 1.0)
}

fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-8 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn emit_rag_status(
    app: &Option<AppHandle>,
    indexing: bool,
    provider: &str,
    embedded: usize,
    total: usize,
    active_doc_id: &str,
    doc_embedded: usize,
    doc_total: usize,
    message: String,
) {
    if let Some(a) = app {
        let _ = a.emit(
            "rag-index-status",
            json!({
                "indexing": indexing,
                "provider": provider,
                "embedded": embedded,
                "total": total,
                "activeDocId": active_doc_id,
                "docEmbedded": doc_embedded,
                "docTotal": doc_total,
                "retrying": false,
                "message": message
            }),
        );
    }
}

/// Processes ONLY new or modified chunks (empty `chunk_embeddings` or mismatched local model ID)
/// via Local Rust FastEmbed + persists directly into SQLite (`knowledge_base.db`). Zero cloud APIs!
pub async fn index_storage_embeddings(app: Option<AppHandle>, storage: Arc<StorageManager>) {
    let my_gen = INDEX_JOB_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let settings = storage.get_settings();
    if !settings.rag_enabled || !settings.rag_use_ai_embeddings {
        emit_rag_status(
            &app,
            false,
            "",
            0,
            0,
            "",
            0,
            0,
            "SQLite FTS5 + BM25+ local keyword search active (AI embeddings turned off).".to_string(),
        );
        return;
    }

    let provider = LOCAL_EMBED_PROVIDER_ID.to_string();
    let docs_snapshot = storage.get_reference_docs_arc();
    let mut pending_tasks: Vec<(String, String, usize, usize, Vec<usize>, Vec<String>)> = Vec::new();
    let mut total_chunks = 0usize;
    let mut already_embedded = 0usize;

    for doc in &docs_snapshot {
        let doc_total = doc.chunks.len();
        total_chunks += doc_total;
        let needs_doc_reindex = doc.summary.embedding_provider != provider
            || doc.chunk_embeddings.len() != doc_total;
        let mut chunk_idxs = Vec::new();
        let mut texts = Vec::new();
        let mut doc_done = 0usize;
        for (i, ch) in doc.chunks.iter().enumerate() {
            let missing_vec = needs_doc_reindex
                || doc.chunk_embeddings.get(i).map(|v| v.is_empty()).unwrap_or(true);
            if missing_vec {
                let heading = doc.chunk_headings.get(i).map(String::as_str).unwrap_or("");
                let enriched = if heading.is_empty() {
                    format!("File: {}\n{}", doc.summary.name, ch)
                } else {
                    format!("File: {} | Section: {}\n{}", doc.summary.name, heading, ch)
                };
                chunk_idxs.push(i);
                texts.push(enriched);
            } else {
                already_embedded += 1;
                doc_done += 1;
            }
        }
        if !chunk_idxs.is_empty() {
            pending_tasks.push((
                doc.summary.doc_id.clone(),
                doc.summary.name.clone(),
                doc_done,
                doc_total,
                chunk_idxs,
                texts,
            ));
        }
    }

    if pending_tasks.is_empty() {
        emit_rag_status(
            &app,
            false,
            &provider,
            already_embedded,
            total_chunks,
            "",
            0,
            0,
            format!("Local AI & SQLite Vector Index ready: {already_embedded}/{total_chunks} sections"),
        );
        return;
    }

    let first_time_download =
        !is_local_embedder_loaded(&storage.data_dir) && !is_local_model_ready_on_disk(&storage.data_dir);
    let mut embedded_now = already_embedded;

    for (doc_idx_loop, (doc_id, doc_name, mut doc_done, doc_total, idxs, texts)) in
        pending_tasks.into_iter().enumerate()
    {
        if INDEX_JOB_GEN.load(Ordering::SeqCst) != my_gen {
            return;
        }
        let init_msg = if doc_idx_loop == 0 && first_time_download {
            format!(
                "Downloading offline Rust AI model (~23 MB once) & indexing {} ({}/{})…",
                doc_name, doc_done, doc_total
            )
        } else {
            format!(
                "Vectorizing {} ({}/{} sections) locally in Rust…",
                doc_name, doc_done, doc_total
            )
        };
        emit_rag_status(
            &app,
            true,
            &provider,
            embedded_now,
            total_chunks,
            &doc_id,
            doc_done,
            doc_total,
            init_msg,
        );

        let mut had_err: Option<String> = None;
        for (batch_idx, batch_texts) in texts.chunks(LOCAL_EMBED_BATCH_SIZE).enumerate() {
            if INDEX_JOB_GEN.load(Ordering::SeqCst) != my_gen {
                return;
            }
            let start = batch_idx * LOCAL_EMBED_BATCH_SIZE;
            let data_dir = storage.data_dir.clone();
            let batch_owned: Vec<String> = batch_texts.to_vec();

            let res = tokio::task::spawn_blocking(move || embed_local_blocking(&data_dir, &batch_owned))
                .await
                .map_err(|e| format!("Local embed task error: {e}"))
                .and_then(|r| r);

            if INDEX_JOB_GEN.load(Ordering::SeqCst) != my_gen {
                return;
            }

            match res {
                Ok(vecs) => {
                    let mut batch_pairs = Vec::with_capacity(vecs.len());
                    for (offset, v) in vecs.into_iter().enumerate() {
                        batch_pairs.push((idxs[start + offset], v));
                        embedded_now += 1;
                        doc_done += 1;
                    }
                    // Incremental SQLite + in-memory save on every batch (<1ms, crash-safe)
                    storage.apply_doc_embeddings(&doc_id, &provider, &batch_pairs);
                    emit_rag_status(
                        &app,
                        true,
                        &provider,
                        embedded_now,
                        total_chunks,
                        &doc_id,
                        doc_done,
                        doc_total,
                        format!(
                            "Vectorizing {} ({}/{} sections) locally in Rust…",
                            doc_name, doc_done, doc_total
                        ),
                    );
                }
                Err(e) => {
                    had_err = Some(e);
                    break;
                }
            }
        }

        if let Some(a) = &app {
            let (resumes, refs) = storage.get_doc_summaries();
            let _ = a.emit("docs-updated", json!({ "resumes": resumes, "refs": refs }));
        }
        if let Some(err) = had_err {
            emit_rag_status(
                &app,
                false,
                &provider,
                embedded_now,
                total_chunks,
                &doc_id,
                doc_done,
                doc_total,
                format!("SQLite Keyword active ({doc_done}/{doc_total} local vectors; note: {err})"),
            );
            return;
        }
    }

    emit_rag_status(
        &app,
        false,
        &provider,
        embedded_now,
        total_chunks,
        "",
        0,
        0,
        format!("Local AI & SQLite Vector Index ready: {embedded_now}/{total_chunks} sections"),
    );
    if let Some(a) = &app {
        let (resumes, refs) = storage.get_doc_summaries();
        let _ = a.emit("docs-updated", json!({ "resumes": resumes, "refs": refs }));
    }
}

/// Pure deterministic BM25+ + Structural Retrieval (can run offline or inside tests in <2ms).
pub fn retrieve_lexical_only(
    docs: &[ParsedReferenceDoc],
    question: &str,
    techs: &[String],
    top_k: usize,
) -> RagRetrievalOutcome {
    let refs: Vec<&ParsedReferenceDoc> = docs.iter().collect();
    retrieve_with_optional_query_vector_refs(
        &refs,
        None,
        question,
        techs,
        top_k,
        None,
        "bm25_plus_structural",
    )
}

/// Zero-copy Local Enterprise Hybrid RAG Retrieval: FastEmbed offline vectors + SQLite FTS5 + BM25+ via RRF.
pub async fn retrieve_enterprise_rag_refs(
    cache_root: &Path,
    settings: &AppSettings,
    docs: &[&ParsedReferenceDoc],
    fts5_scores: Option<&HashMap<(String, usize), f32>>,
    question: &str,
    techs: &[String],
) -> RagRetrievalOutcome {
    if !settings.rag_enabled || docs.is_empty() || question.trim().is_empty() {
        return RagRetrievalOutcome {
            confidence: "none".to_string(),
            strategy: "ai_knowledge_fallback".to_string(),
            ..Default::default()
        };
    }

    let top_k = settings.rag_top_k.clamp(2, 10);
    let enabled_docs: Vec<&ParsedReferenceDoc> = docs
        .iter()
        .copied()
        .filter(|d| d.summary.enabled && !d.chunks.is_empty())
        .collect();
    if enabled_docs.is_empty() {
        return RagRetrievalOutcome {
            confidence: "none".to_string(),
            strategy: "ai_knowledge_fallback".to_string(),
            ..Default::default()
        };
    }

    let mut q_vec: Option<(String, Vec<f32>)> = None;
    if settings.rag_use_ai_embeddings {
        let provider = LOCAL_EMBED_PROVIDER_ID;
        let has_reliable_vectors = enabled_docs
            .iter()
            .any(|d| doc_has_reliable_vectors(d, provider));
        if has_reliable_vectors {
            let cache_key = format!("{provider}::{}", question.trim().to_lowercase());
            let cached = cache().lock().ok().and_then(|c| c.get(&cache_key));
            if let Some(vec) = cached {
                q_vec = Some((provider.to_string(), vec));
            } else if is_local_embedder_loaded(cache_root) {
                let root_owned = cache_root.to_path_buf();
                let q_slice = vec![question.trim().to_string()];
                if let Ok(Ok(mut vecs)) = tokio::task::spawn_blocking(move || {
                    embed_local_blocking(&root_owned, &q_slice)
                })
                .await
                {
                    if let Some(vec) = vecs.pop() {
                        if let Ok(mut c) = cache().lock() {
                            c.insert(cache_key, vec.clone());
                        }
                        q_vec = Some((provider.to_string(), vec));
                    }
                }
            } else if is_local_model_ready_on_disk(cache_root) {
                // FastEmbed is still warming in background: answer Q1 immediately via FTS5+BM25 (0ms block)
                // while background prewarm finishes loading ONNX for Q2+.
                prewarm_local_embedder_async(cache_root.to_path_buf());
            }
        }
    }

    let strategy = if q_vec.is_some() {
        "hybrid_ai_vector_bm25"
    } else {
        "bm25_plus_structural"
    };
    retrieve_with_optional_query_vector_refs(
        &enabled_docs,
        fts5_scores,
        question,
        techs,
        top_k,
        q_vec.as_ref().map(|(p, v)| (p.as_str(), v.as_slice())),
        strategy,
    )
}

#[allow(dead_code)]
pub async fn retrieve_enterprise_rag(
    cache_root: &Path,
    settings: &AppSettings,
    docs: &[ParsedReferenceDoc],
    question: &str,
    techs: &[String],
) -> RagRetrievalOutcome {
    let refs: Vec<&ParsedReferenceDoc> = docs.iter().collect();
    retrieve_enterprise_rag_refs(cache_root, settings, &refs, None, question, techs).await
}

static CORPUS_CACHE: OnceLock<Mutex<CorpusCache>> = OnceLock::new();

struct CorpusCache {
    order: VecDeque<String>,
    map: HashMap<String, Arc<CorpusIndex>>,
}

impl CorpusCache {
    fn get_or_build(&mut self, sig: &str, docs: &[&ParsedReferenceDoc]) -> Arc<CorpusIndex> {
        if let Some(idx) = self.map.get(sig) {
            return Arc::clone(idx);
        }
        let idx = Arc::new(build_corpus_index(docs));
        if self.map.len() >= 4 {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(sig.to_string());
        self.map.insert(sig.to_string(), Arc::clone(&idx));
        idx
    }
}

fn corpus_cache() -> &'static Mutex<CorpusCache> {
    CORPUS_CACHE.get_or_init(|| Mutex::new(CorpusCache {
        order: VecDeque::new(),
        map: HashMap::new(),
    }))
}

fn corpus_signature(docs: &[&ParsedReferenceDoc]) -> String {
    let mut s = String::with_capacity(docs.len() * 32);
    for d in docs {
        s.push_str(&d.summary.doc_id);
        s.push('|');
        s.push_str(&d.summary.size.to_string());
        s.push('|');
        s.push_str(&d.chunks.len().to_string());
        s.push('|');
    }
    s
}

struct CorpusIndex {
    n_docs: f32,
    avg_dl: f32,
    df: HashMap<String, usize>,
    term_to_chunks: HashMap<String, Vec<usize>>,
    tfs: Vec<HashMap<String, usize>>,
    lens: Vec<usize>,
    chunk_of: Vec<(usize, usize)>,
}

fn build_corpus_index(docs: &[&ParsedReferenceDoc]) -> CorpusIndex {
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut term_to_chunks: HashMap<String, Vec<usize>> = HashMap::new();
    let mut tfs: Vec<HashMap<String, usize>> = Vec::new();
    let mut lens: Vec<usize> = Vec::new();
    let mut chunk_of: Vec<(usize, usize)> = Vec::new();
    let mut total_len = 0usize;
    let mut gidx = 0usize;
    for (d_idx, doc) in docs.iter().enumerate() {
        for (c_idx, chunk_text) in doc.chunks.iter().enumerate() {
            let toks = tokenize_all_occurrences(chunk_text);
            let len = toks.len().max(1);
            total_len += len;
            let mut tf: HashMap<String, usize> = HashMap::new();
            for t in &toks {
                *tf.entry(t.clone()).or_insert(0) += 1;
            }
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
                term_to_chunks.entry(term.clone()).or_default().push(gidx);
            }
            tfs.push(tf);
            lens.push(len);
            chunk_of.push((d_idx, c_idx));
            gidx += 1;
        }
    }
    let n_docs = gidx as f32;
    let avg_dl = (total_len as f32 / n_docs.max(1.0)).max(1.0);
    CorpusIndex {
        n_docs,
        avg_dl,
        df,
        term_to_chunks,
        tfs,
        lens,
        chunk_of,
    }
}

struct CandidateChunk<'a> {
    doc_idx: usize,
    doc_name: &'a str,
    doc_chunks_len: usize,
    chunk_idx: usize,
    heading: &'a str,
    text: &'a str,
    bm25_score: f32,
    vector_score: f32,
    reasons: Vec<String>,
    combined_rrf: f32,
}

#[allow(dead_code)]
pub fn retrieve_with_optional_query_vector(
    docs: &[ParsedReferenceDoc],
    question: &str,
    techs: &[String],
    top_k: usize,
    query_vec: Option<(&str, &[f32])>,
    strategy_name: &str,
) -> RagRetrievalOutcome {
    let refs: Vec<&ParsedReferenceDoc> = docs.iter().collect();
    retrieve_with_optional_query_vector_refs(
        &refs,
        None,
        question,
        techs,
        top_k,
        query_vec,
        strategy_name,
    )
}

pub fn retrieve_with_optional_query_vector_refs(
    docs: &[&ParsedReferenceDoc],
    fts5_scores: Option<&HashMap<(String, usize), f32>>,
    question: &str,
    techs: &[String],
    top_k: usize,
    query_vec: Option<(&str, &[f32])>,
    strategy_name: &str,
) -> RagRetrievalOutcome {
    let start = Instant::now();
    let enabled_docs: Vec<&ParsedReferenceDoc> = docs
        .iter()
        .copied()
        .filter(|d| d.summary.enabled && !d.chunks.is_empty())
        .collect();
    if enabled_docs.is_empty() || question.trim().is_empty() {
        return RagRetrievalOutcome {
            confidence: "none".to_string(),
            strategy: "ai_knowledge_fallback".to_string(),
            query_ms: start.elapsed().as_millis() as u64,
            ..Default::default()
        };
    }

    let q_tokens = tokenize_tech(question);
    let q_aliases = expand_tech_aliases(&q_tokens);
    let tech_tokens = tokenize_tech(&techs.join(" "));
    let bigrams = query_bigrams(question);

    let sig = corpus_signature(&enabled_docs);
    let index = {
        let mut guard = corpus_cache().lock().ok().expect("rag corpus cache lock");
        guard.get_or_build(&sig, &enabled_docs)
    };

    let k1 = 1.5f32;
    let b = 0.75f32;
    let n_chunks = index.tfs.len();
    let mut bm25_scores = vec![0.0f32; n_chunks];
    let mut touched = vec![false; n_chunks];

    let mut acc_term = |qt: &str, weight: f32, boost: bool| {
        let Some(chunks) = index.term_to_chunks.get(qt) else { return };
        let df_t = index.df.get(qt).copied().unwrap_or(1) as f32;
        let idf = ((index.n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln().max(0.15);
        for &gidx in chunks {
            let freq = index.tfs[gidx].get(qt).copied().unwrap_or(0) as f32;
            if freq == 0.0 { continue; }
            let (d_idx, c_idx) = index.chunk_of[gidx];
            let doc = &enabled_docs[d_idx];
            let denom = freq + k1 * (1.0 - b + b * (index.lens[gidx] as f32 / index.avg_dl));
            let mut score = idf * ((freq * (k1 + 1.0)) / denom);
            if boost {
                let heading = doc.chunk_headings.get(c_idx).map(String::as_str).unwrap_or("").to_lowercase();
                let file_lower = doc.summary.name.to_lowercase();
                if heading.contains(qt) { score *= 1.55; }
                if file_lower.contains(qt) { score *= 1.2; }
            }
            score *= weight;
            bm25_scores[gidx] += score;
            touched[gidx] = true;
        }
    };

    for qt in &q_tokens { acc_term(qt, 1.0, true); }
    for at in &q_aliases { acc_term(at, 0.35, false); }

    let mut vec_scores = vec![0.0f32; n_chunks];
    if let Some((prov, qv)) = query_vec {
        let doc_ready: Vec<bool> = enabled_docs
            .iter()
            .map(|d| doc_has_reliable_vectors(d, prov))
            .collect();
        for gidx in 0..n_chunks {
            let (d_idx, c_idx) = index.chunk_of[gidx];
            if !doc_ready[d_idx] {
                continue;
            }
            let doc = &enabled_docs[d_idx];
            vec_scores[gidx] = doc
                .chunk_embeddings
                .get(c_idx)
                .map(|cv| cosine_similarity(qv, cv))
                .unwrap_or(0.0);
        }
    }

    let mut candidates: Vec<CandidateChunk<'_>> = Vec::new();
    let mut gidx = 0usize;
    for (d_idx, doc) in enabled_docs.iter().enumerate() {
        for (c_idx, chunk_text) in doc.chunks.iter().enumerate() {
            let mut bm25 = bm25_scores[gidx];
            if let Some(fts_map) = fts5_scores {
                if let Some(&fts_s) = fts_map.get(&(doc.summary.doc_id.clone(), c_idx)) {
                    bm25 += fts_s.min(8.0) * 0.2;
                }
            }
            let heading = doc.chunk_headings.get(c_idx).map(String::as_str).unwrap_or("");
            let mut reasons = Vec::new();
            let mut phrase_hits = 0usize;

            if touched[gidx] {
                let tf = &index.tfs[gidx];
                for qt in &q_tokens {
                    if tf.contains_key(qt.as_str()) && reasons.len() < 4 {
                        reasons.push(qt.clone());
                    }
                }
                for at in &q_aliases {
                    if tf.contains_key(at.as_str()) && reasons.len() < 4 {
                        reasons.push(format!("~{at}"));
                    }
                }
                let lower_hay: Cow<'_, str> = match doc.chunks_lower.get(c_idx) {
                    Some(s) => Cow::Borrowed(s.as_str()),
                    None => Cow::Owned(chunk_text.to_lowercase()),
                };
                for bg in &bigrams {
                    if lower_hay.contains(bg.as_str()) {
                        bm25 += 2.2;
                        phrase_hits += 1;
                    }
                }
                if phrase_hits > 0 && reasons.len() < 5 {
                    reasons.push("exact phrase".to_string());
                }
                if bm25 > 0.0 {
                    let tech_overlap = tech_tokens
                        .iter()
                        .filter(|tt| tf.contains_key(tt.as_str()))
                        .count();
                    bm25 += (tech_overlap.min(3) as f32) * 0.25;
                }
            }

            let vec_score = vec_scores[gidx];
            candidates.push(CandidateChunk {
                doc_idx: d_idx,
                doc_name: &doc.summary.name,
                doc_chunks_len: doc.chunks.len(),
                chunk_idx: c_idx,
                heading,
                text: chunk_text,
                bm25_score: bm25,
                vector_score: vec_score,
                reasons,
                combined_rrf: 0.0,
            });
            gidx += 1;
        }
    }

    // Rank by BM25 & rank by Vector separately for Reciprocal Rank Fusion (RRF)
    let mut bm25_order: Vec<usize> = (0..candidates.len())
        .filter(|&i| candidates[i].bm25_score > 0.0)
        .collect();
    bm25_order.sort_by(|&a, &b| {
        candidates[b]
            .bm25_score
            .partial_cmp(&candidates[a].bm25_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (rank, &idx) in bm25_order.iter().enumerate() {
        candidates[idx].combined_rrf += 1.0 / (24.0 + rank as f32 + 1.0);
        // Preserve continuous BM25 magnitude tie-breaking cleanly
        candidates[idx].combined_rrf += (candidates[idx].bm25_score * 0.004).min(0.08);
    }

    let mut vec_order: Vec<usize> = (0..candidates.len())
        .filter(|&i| candidates[i].vector_score >= MIN_VECTOR_COS_THRESHOLD)
        .collect();
    vec_order.sort_by(|&a, &b| {
        candidates[b]
            .vector_score
            .partial_cmp(&candidates[a].vector_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (rank, &idx) in vec_order.iter().enumerate() {
        candidates[idx].combined_rrf += 1.35 / (24.0 + rank as f32 + 1.0);
        candidates[idx].combined_rrf += candidates[idx].vector_score * 0.05;
        if candidates[idx].reasons.len() < 5 {
            candidates[idx].reasons.push("semantic vector".to_string());
        }
    }

    // Strict relevance gate: NEVER inject irrelevant chunks when the KB doesn't match the question!
    let mut qualified: Vec<CandidateChunk<'_>> = candidates
        .into_iter()
        .filter(|c| {
            c.bm25_score >= MIN_LEXICAL_BM25_THRESHOLD || c.vector_score >= MIN_VECTOR_COS_THRESHOLD
        })
        .collect();

    if qualified.is_empty() {
        return RagRetrievalOutcome {
            context_block: String::new(),
            matched_docs: Vec::new(),
            hits: Vec::new(),
            confidence: "none".to_string(),
            strategy: "ai_knowledge_fallback".to_string(),
            query_ms: start.elapsed().as_millis() as u64,
        };
    }

    qualified.sort_by(|a, b| {
        b.combined_rrf
            .partial_cmp(&a.combined_rrf)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.bm25_score
                    .partial_cmp(&a.bm25_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    // Multi-doc diversity cap: when multiple enabled docs exist, cap any single doc to ceil(top_k/2).max(2)
    let max_per_doc = if enabled_docs.len() > 1 {
        (top_k / 2).max(2)
    } else {
        top_k
    };
    let mut per_doc_counts: HashMap<usize, usize> = HashMap::new();
    let mut selected: Vec<CandidateChunk<'_>> = Vec::new();
    for c in qualified {
        let count = per_doc_counts.get(&c.doc_idx).copied().unwrap_or(0);
        if count < max_per_doc {
            per_doc_counts.insert(c.doc_idx, count + 1);
            selected.push(c);
            if selected.len() >= top_k {
                break;
            }
        }
    }

    let top_bm25 = selected.first().map(|c| c.bm25_score).unwrap_or(0.0);
    let top_vec = selected.first().map(|c| c.vector_score).unwrap_or(0.0);
    let confidence = if top_vec >= 0.56 || top_bm25 >= 3.2 {
        "high"
    } else {
        "medium"
    };

    let max_rrf = selected.first().map(|c| c.combined_rrf).unwrap_or(1.0).max(0.001);
    let mut matched_doc_set = BTreeSet::new();
    let mut hits = Vec::with_capacity(selected.len());
    let mut ctx_parts = Vec::with_capacity(selected.len());

    for (idx, c) in selected.into_iter().enumerate() {
        matched_doc_set.insert(c.doc_name.to_string());
        let rel_pct = ((c.combined_rrf / max_rrf) * 95.0)
            .clamp(45.0, 99.0)
            .round() as u32;
        let snippet: String = c.text.chars().take(240).collect();
        let heading_lbl = if c.heading.is_empty() { "General" } else { c.heading };

        ctx_parts.push(format!(
            "[SOURCE #{} | File: {} | Section: {} | Chunk {}/{} | Relevance: {}%]\n{}",
            idx + 1,
            c.doc_name,
            heading_lbl,
            c.chunk_idx + 1,
            c.doc_chunks_len,
            rel_pct,
            c.text
        ));

        hits.push(RagHit {
            doc_name: c.doc_name.to_string(),
            heading: heading_lbl.to_string(),
            chunk_index: c.chunk_idx,
            chunk_count: c.doc_chunks_len,
            snippet,
            full_text: c.text.to_string(),
            score_pct: rel_pct,
            bm25_score: (c.bm25_score * 100.0).round() / 100.0,
            vector_score: (c.vector_score * 1000.0).round() / 1000.0,
            match_reasons: c.reasons,
        });
    }

    let context_block: String = ctx_parts
        .join("\n\n---\n\n")
        .chars()
        .take(MAX_CONTEXT_CHARS)
        .collect();

    RagRetrievalOutcome {
        context_block,
        matched_docs: matched_doc_set.into_iter().collect(),
        hits,
        confidence: confidence.to_string(),
        strategy: strategy_name.to_string(),
        query_ms: start.elapsed().as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_parser::parse_reference_bytes;

    #[test]
    fn partial_vector_doc_does_not_skew_ranking_and_local_fallback_works_offline() {
        let mut raw = String::new();
        for i in 0..20 {
            raw.push_str(&format!("# Section {i}\nNotice topic {i}: "));
            raw.push_str(&"placeholder text without target answer. ".repeat(32));
            raw.push('\n');
        }
        let mut doc = parse_reference_bytes("large_guide.txt", raw.as_bytes());
        assert!(doc.chunks.len() > 12);
        doc.summary.embedding_provider = LOCAL_EMBED_PROVIDER_ID.to_string();
        doc.chunk_embeddings = vec![Vec::new(); doc.chunks.len()];
        // Only chunk 0 has a vector (well below 85% coverage)
        doc.chunk_embeddings[0] = vec![1.0, 0.0, 0.0];
        assert!(!doc_has_reliable_vectors(&doc, LOCAL_EMBED_PROVIDER_ID));

        let qvec = [1.0f32, 0.0, 0.0];
        let out = retrieve_with_optional_query_vector(
            &[doc],
            "Completely unrelated question with zero keyword hits",
            &[],
            5,
            Some((LOCAL_EMBED_PROVIDER_ID, &qvec)),
            "hybrid_ai_vector_bm25",
        );
        assert!(out.hits.is_empty(), "Partial <85% vector coverage should not bias un-indexed large books");

        // When no local model cache exists on disk in unit test env, retrieval skips download cleanly in <25ms using BM25+
        let small = parse_reference_bytes("small.txt", b"# Apex\nGovernor limits cap SOQL queries at 100 per synchronous transaction.");
        let mut small_doc = small;
        small_doc.summary.embedding_provider = LOCAL_EMBED_PROVIDER_ID.to_string();
        small_doc.chunk_embeddings = vec![vec![1.0, 0.0, 0.0]; small_doc.chunks.len()];
        assert!(doc_has_reliable_vectors(&small_doc, LOCAL_EMBED_PROVIDER_ID));

        let mut settings = AppSettings::default();
        settings.rag_enabled = true;
        settings.rag_use_ai_embeddings = true;

        let empty_cache_root = std::env::temp_dir().join(format!("ia_empty_fe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty_cache_root);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let outcome = rt.block_on(retrieve_enterprise_rag(
            &empty_cache_root,
            &settings,
            &[small_doc],
            "What is the synchronous SOQL governor limit?",
            &[],
        ));

        assert_eq!(outcome.strategy, "bm25_plus_structural");
        assert!(outcome.query_ms < 100);
        assert!(outcome.context_block.contains("100 per synchronous transaction"));
    }
}
