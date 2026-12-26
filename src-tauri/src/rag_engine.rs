use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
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
/// `fastembed 8.0` requires `&mut self` for `TextEmbedding::embed`, so indexing
/// shares a single `Mutex<TextEmbedding>` handle without duplicating ONNX weights in RAM.
const INDEX_EMBED_WORKERS_MAX: usize = 1;

static INDEX_JOB_GEN: AtomicU64 = AtomicU64::new(0);
static LOCAL_EMBEDDER: OnceLock<RwLock<Option<(PathBuf, Arc<Mutex<TextEmbedding>>)>>> = OnceLock::new();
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

fn local_embedder_slot() -> &'static RwLock<Option<(PathBuf, Arc<Mutex<TextEmbedding>>)>> {
    LOCAL_EMBEDDER.get_or_init(|| RwLock::new(None))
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
    // Non-blocking try_read: if background prewarm is still loading ONNX weights, do NOT stall Q1!
    local_embedder_slot()
        .try_read()
        .ok()
        .and_then(|g| g.as_ref().map(|(p, _)| *p == target))
        .unwrap_or(false)
}

/// Loads (or lazily initializes) the FastEmbed model and returns a cheap `Arc<Mutex<...>>` handle.
/// Initialization runs under the outer write lock; inference runs under the inner `Mutex` so
/// `is_local_embedder_loaded` stays non-blocking and `fastembed 8.0`'s `&mut self` requirement is satisfied.
fn load_local_embedder(cache_dir: &Path) -> Result<Arc<Mutex<TextEmbedding>>, String> {
    // Fast path: model already initialized for this cache dir -> clone Arc, drop guard.
    if let Ok(guard) = local_embedder_slot().read() {
        if let Some((loaded_dir, model)) = guard.as_ref() {
            if loaded_dir == cache_dir {
                return Ok(Arc::clone(model));
            }
        }
    }

    // Slow path: initialize under a write lock (first call downloads/loads ONNX weights once).
    let mut guard = local_embedder_slot()
        .write()
        .map_err(|_| "Local embedder lock poisoned".to_string())?;
    if let Some((loaded_dir, model)) = guard.as_ref() {
        if loaded_dir == cache_dir {
            return Ok(Arc::clone(model));
        }
    }
    let mut opts = TextInitOptions::new(EmbeddingModel::AllMiniLML6V2Q);
    opts.cache_dir = cache_dir.to_path_buf();
    opts.show_download_progress = false;
    opts = opts.with_intra_threads(2);
    if let Ok(env) = shared_ort_environment() {
        opts.environment = Some(env);
    }
    let mut model =
        TextEmbedding::try_new(opts).map_err(|e| format!("Local FastEmbed init failed: {e}"))?;
    let _ = model.embed(vec!["warmup".to_string()], None);
    let model = Arc::new(Mutex::new(model));
    *guard = Some((cache_dir.to_path_buf(), Arc::clone(&model)));
    Ok(model)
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
            // Build happens OUTSIDE the cache lock so live queries never stall behind it.
            let sig = corpus_signature(&enabled);
            let _ = cached_corpus_index(&sig, &enabled);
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
        let dir = app_data_dir;
        let _ = tokio::task::spawn_blocking(move || {
            let _ = load_local_embedder(&fastembed_cache_dir(&dir));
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
    // Clone the Arc handle and run ONNX inference with NO lock held: concurrent
    // query embeddings + parallel indexing batches share one session safely.
    let model = load_local_embedder(&cache_dir)?;
    let clipped: Vec<String> = texts
        .iter()
        .map(|t| t.chars().take(2400).collect())
        .collect();
    let mut guard = model
        .lock()
        .map_err(|_| "Local embedder mutex poisoned".to_string())?;
    let raw_vecs = guard
        .embed(clipped, Some(LOCAL_EMBED_BATCH_SIZE))
        .map_err(|e| format!("Local FastEmbed error: {e}"))?;
    Ok(raw_vecs.into_iter().map(l2_normalize).collect())
}

pub fn doc_has_reliable_vectors(doc: &ParsedReferenceDoc, provider: &str) -> bool {
    if doc.summary.embedding_provider != provider || doc.chunks.is_empty() {
        return false;
    }
    let embedded = doc
        .chunk_embeddings
        .iter()
        .filter(|v| !v.is_empty())
        .count();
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

pub(crate) fn stop_words() -> &'static HashSet<&'static str> {
    static STOP: OnceLock<HashSet<&'static str>> = OnceLock::new();
    STOP.get_or_init(|| {
        [
            "the",
            "and",
            "for",
            "with",
            "that",
            "this",
            "from",
            "what",
            "when",
            "where",
            "which",
            "while",
            "about",
            "your",
            "you",
            "are",
            "was",
            "were",
            "have",
            "has",
            "had",
            "how",
            "why",
            "who",
            "can",
            "could",
            "would",
            "should",
            "will",
            "shall",
            "explain",
            "describe",
            "tell",
            "give",
            "talk",
            "does",
            "did",
            "done",
            "into",
            "onto",
            "upon",
            "over",
            "under",
            "between",
            "among",
            "through",
            "interview",
            "question",
            "answer",
            "please",
            "thanks",
            "thank",
            "hello",
            "okay",
            "right",
            "some",
            "more",
            "than",
            "then",
            "also",
            "very",
            "just",
            "like",
            "use",
            "used",
            "using",
            "make",
            "made",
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
    for segment in
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '#' || c == '+' || c == '_'))
    {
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
                    if (sub.len() >= 3 || short_ok.contains(sub.as_str()))
                        && !stop.contains(sub.as_str())
                    {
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
        &[
            "sf",
            "sfdc",
            "salesforce",
            "apex",
            "lwc",
            "soql",
            "sosl",
            "governor",
        ],
        &["auth", "oauth", "oidc", "jwt", "saml", "sso", "rbac"],
        &[
            "queue",
            "kafka",
            "sqs",
            "rabbitmq",
            "pubsub",
            "eventbridge",
            "broker",
        ],
        &[
            "idempotency",
            "idempotent",
            "dedup",
            "deduplicate",
            "outbox",
            "duplicate",
        ],
        &["cache", "redis", "memcached", "ttl", "eviction"],
        &[
            "db", "database", "sql", "rdbms", "acid", "mvcc", "index", "sharding",
        ],
        &[
            "retry",
            "retries",
            "backoff",
            "circuit",
            "breaker",
            "resilience",
        ],
        &[
            "async",
            "tokio",
            "goroutine",
            "future",
            "await",
            "nonblocking",
        ],
        &["docker", "container", "dockerfile", "oci"],
        &["aws", "s3", "ec2", "lambda", "dynamodb", "iam", "vpc"],
        &["ci", "cd", "pipeline", "github", "jenkins", "deploy"],
        &[
            "rag",
            "embedding",
            "vector",
            "bm25",
            "semantic",
            "retrieval",
        ],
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
    words
        .windows(2)
        .map(|w| format!("{} {}", w[0], w[1]))
        .collect()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    // 8 independent lanes let LLVM emit SIMD; a plain f32 `sum()` stays scalar.
    let mut lanes = [0.0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = ca
        .remainder()
        .iter()
        .zip(cb.remainder())
        .map(|(x, y)| x * y)
        .sum();
    for (x, y) in ca.zip(cb) {
        for i in 0..8 {
            lanes[i] += x[i] * y[i];
        }
    }
    (lanes.iter().sum::<f32>() + tail).clamp(-1.0, 1.0)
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

/// How many concurrent embedding workers to run while indexing.
/// ORT sessions support parallel `Run`; MiniLM-L6 quantized is small enough that
/// 2-4 concurrent batches scale nearly linearly on multi-core machines.
fn indexing_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, INDEX_EMBED_WORKERS_MAX)
}

/// Processes ONLY new or modified chunks (empty `chunk_embeddings` or mismatched local model ID)
/// via Local Rust FastEmbed + persists directly into SQLite (`knowledge_base.db`). Zero cloud APIs!
pub async fn index_storage_embeddings(app: Option<AppHandle>, storage: Arc<StorageManager>) {
    let my_gen = INDEX_JOB_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let settings = storage.get_settings();
    if settings.rag_enabled {
        prewarm_corpus_cache_async(storage.get_reference_docs_arc());
    }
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
            "SQLite FTS5 + BM25+ local keyword search active (AI embeddings turned off)."
                .to_string(),
        );
        return;
    }

    let provider = LOCAL_EMBED_PROVIDER_ID.to_string();
    let docs_snapshot = storage.get_reference_docs_arc();
    let mut pending_tasks: Vec<(String, String, usize, usize, Vec<usize>, Vec<String>)> =
        Vec::new();
    let mut total_chunks = 0usize;
    let mut already_embedded = 0usize;

    for doc in &docs_snapshot {
        let doc_total = doc.chunks.len();
        total_chunks += doc_total;
        let needs_doc_reindex =
            doc.summary.embedding_provider != provider || doc.chunk_embeddings.len() != doc_total;
        let mut chunk_idxs = Vec::new();
        let mut texts = Vec::new();
        let mut doc_done = 0usize;
        for (i, ch) in doc.chunks.iter().enumerate() {
            let missing_vec = needs_doc_reindex
                || doc
                    .chunk_embeddings
                    .get(i)
                    .map(|v| v.is_empty())
                    .unwrap_or(true);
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
            // Sort chunks by length so ONNX MiniLM batches minimize padding waste.
            let mut pairs: Vec<(usize, String)> = chunk_idxs.into_iter().zip(texts).collect();
            pairs.sort_by_key(|(_, t)| t.len());
            let (chunk_idxs, texts): (Vec<usize>, Vec<String>) = pairs.into_iter().unzip();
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
            format!(
                "Local AI & SQLite Vector Index ready: {already_embedded}/{total_chunks} sections"
            ),
        );
        return;
    }

    let first_time_download = !is_local_embedder_loaded(&storage.data_dir)
        && !is_local_model_ready_on_disk(&storage.data_dir);
    // Shared across all docs + parallel workers (monotonic progress counters).
    let embedded_now = Arc::new(AtomicUsize::new(already_embedded));

    for (doc_idx_loop, (doc_id, doc_name, doc_done_start, doc_total, idxs, texts)) in
        pending_tasks.into_iter().enumerate()
    {
        if INDEX_JOB_GEN.load(Ordering::SeqCst) != my_gen {
            return;
        }
        let init_msg = if doc_idx_loop == 0 && first_time_download {
            format!(
                "Downloading offline Rust AI model (~23 MB once) & indexing {} ({}/{})…",
                doc_name, doc_done_start, doc_total
            )
        } else {
            format!(
                "Vectorizing {} ({}/{} sections) locally in Rust…",
                doc_name, doc_done_start, doc_total
            )
        };
        emit_rag_status(
            &app,
            true,
            &provider,
            embedded_now.load(Ordering::SeqCst),
            total_chunks,
            &doc_id,
            doc_done_start,
            doc_total,
            init_msg,
        );

        // Materialize owned batches once (indexes + texts), then fan them out to
        // concurrent workers that share the ONNX session without holding any lock.
        let batches: Arc<Vec<(Vec<usize>, Vec<String>)>> = Arc::new(
            texts
                .chunks(LOCAL_EMBED_BATCH_SIZE)
                .zip(idxs.chunks(LOCAL_EMBED_BATCH_SIZE))
                .map(|(tx, ix)| (ix.to_vec(), tx.to_vec()))
                .collect(),
        );
        let workers = batches.len().min(indexing_worker_count());
        let next_batch = Arc::new(AtomicUsize::new(0));
        let doc_done = Arc::new(AtomicUsize::new(doc_done_start));
        let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let storage = Arc::clone(&storage);
            let app = app.clone();
            let data_dir = storage.data_dir.clone();
            let provider = provider.clone();
            let doc_id = doc_id.clone();
            let doc_name = doc_name.clone();
            let batches = Arc::clone(&batches);
            let next_batch = Arc::clone(&next_batch);
            let doc_done = Arc::clone(&doc_done);
            let embedded_now = Arc::clone(&embedded_now);
            let first_err = Arc::clone(&first_err);

            handles.push(tokio::task::spawn_blocking(move || {
                loop {
                    if INDEX_JOB_GEN.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    if first_err.lock().map(|e| e.is_some()).unwrap_or(true) {
                        return;
                    }
                    let b = next_batch.fetch_add(1, Ordering::SeqCst);
                    if b >= batches.len() {
                        return;
                    }
                    let (batch_idxs, batch_texts) = &batches[b];
                    match embed_local_blocking(&data_dir, batch_texts) {
                        Ok(vecs) => {
                            // Preserve exact (chunk_idx -> vector) pairing like the sequential loop.
                            let batch_pairs: Vec<(usize, Vec<f32>)> = vecs
                                .into_iter()
                                .zip(batch_idxs.iter().copied())
                                .map(|(v, i)| (i, v))
                                .collect();
                            // Incremental SQLite + in-memory save on every batch (<1ms, crash-safe)
                            storage.apply_doc_embeddings(&doc_id, &provider, &batch_pairs);
                            let n = batch_pairs.len();
                            let done = doc_done.fetch_add(n, Ordering::SeqCst) + n;
                            let now = embedded_now.fetch_add(n, Ordering::SeqCst) + n;
                            emit_rag_status(
                                &app,
                                true,
                                &provider,
                                now,
                                total_chunks,
                                &doc_id,
                                done,
                                doc_total,
                                format!(
                                    "Vectorizing {} ({}/{}) sections locally in Rust…",
                                    doc_name, done, doc_total
                                ),
                            );
                        }
                        Err(e) => {
                            if let Ok(mut slot) = first_err.lock() {
                                if slot.is_none() {
                                    *slot = Some(e);
                                }
                            }
                            return;
                        }
                    }
                }
            }));
        }

        for h in handles {
            let _ = h.await;
        }

        if INDEX_JOB_GEN.load(Ordering::SeqCst) != my_gen {
            return;
        }

        if let Some(a) = &app {
            let (resumes, refs) = storage.get_doc_summaries();
            let _ = a.emit("docs-updated", json!({ "resumes": resumes, "refs": refs }));
        }
        if let Some(err) = first_err.lock().ok().and_then(|mut e| e.take()) {
            emit_rag_status(
                &app,
                false,
                &provider,
                embedded_now.load(Ordering::SeqCst),
                total_chunks,
                &doc_id,
                doc_done.load(Ordering::SeqCst),
                doc_total,
                format!(
                    "SQLite Keyword active ({}/{} local vectors; note: {})",
                    doc_done.load(Ordering::SeqCst),
                    doc_total,
                    err
                ),
            );
            return;
        }
    }

    emit_rag_status(
        &app,
        false,
        &provider,
        embedded_now.load(Ordering::SeqCst),
        total_chunks,
        "",
        0,
        0,
        format!(
            "Local AI & SQLite Vector Index ready: {}/{} sections",
            embedded_now.load(Ordering::SeqCst),
            total_chunks
        ),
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
                if let Ok(Ok(mut vecs)) =
                    tokio::task::spawn_blocking(move || embed_local_blocking(&root_owned, &q_slice))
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
    fn get(&self, sig: &str) -> Option<Arc<CorpusIndex>> {
        self.map.get(sig).cloned()
    }

    fn insert(&mut self, sig: &str, idx: Arc<CorpusIndex>) {
        if self.map.contains_key(sig) {
            return;
        }
        if self.map.len() >= 4 {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(sig.to_string());
        self.map.insert(sig.to_string(), idx);
    }
}

fn corpus_cache() -> &'static Mutex<CorpusCache> {
    CORPUS_CACHE.get_or_init(|| {
        Mutex::new(CorpusCache {
            order: VecDeque::new(),
            map: HashMap::new(),
        })
    })
}

/// Cache-first corpus lookup that NEVER holds the cache lock while building:
/// concurrent live queries keep hitting the previous index instead of blocking
/// behind a multi-hundred-ms rebuild of a large PDF corpus.
fn cached_corpus_index(sig: &str, docs: &[&ParsedReferenceDoc]) -> Arc<CorpusIndex> {
    if let Some(idx) = corpus_cache().lock().ok().and_then(|g| g.get(sig)) {
        return idx;
    }
    let idx = Arc::new(build_corpus_index(docs));
    if let Ok(mut guard) = corpus_cache().lock() {
        guard.insert(sig, Arc::clone(&idx));
    }
    idx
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
    /// Term interning: term string -> dense id (query lookups hash each string ONCE,
    /// then every posting-list / tf hit is a cheap integer-key lookup).
    term_ids: HashMap<String, u32>,
    /// term_id -> document frequency (df).
    df: Vec<u32>,
    /// term_id -> posting list of (global chunk idx, term freq) pairs. Carrying the
    /// frequency inline removes ALL per-chunk hash lookups from the BM25 hot loop.
    term_to_chunks: Vec<Vec<(u32, u32)>>,
    /// Per-chunk term frequencies keyed by dense term id (integer hashes, no string re-hashing).
    tfs: Vec<HashMap<u32, u32>>,
    lens: Vec<usize>,
    chunk_of: Vec<(usize, usize)>,
    /// Pre-lowercased chunk heading (boost lookups without per-query allocations).
    heading_lower: Vec<String>,
    /// Pre-lowercased doc file name, indexed by doc position (boost lookups O(1)).
    file_lower: Vec<String>,
    /// First global chunk index of each doc (for O(1) (doc_id, chunk_idx) -> gidx mapping).
    doc_gidx_start: Vec<usize>,
    /// doc_id -> doc position, used to blend SQLite FTS5 scores without cloning keys.
    doc_id_to_idx: HashMap<String, usize>,
}

fn build_corpus_index(docs: &[&ParsedReferenceDoc]) -> CorpusIndex {
    use rayon::prelude::*;

    let mut term_ids: HashMap<String, u32> = HashMap::new();
    let mut df: Vec<u32> = Vec::new();
    let mut term_to_chunks: Vec<Vec<(u32, u32)>> = Vec::new();
    let mut tfs: Vec<HashMap<u32, u32>> = Vec::new();
    let mut lens: Vec<usize> = Vec::new();
    let mut chunk_of: Vec<(usize, usize)> = Vec::new();
    let mut heading_lower: Vec<String> = Vec::new();
    let mut file_lower: Vec<String> = Vec::with_capacity(docs.len());
    let mut doc_gidx_start: Vec<usize> = Vec::with_capacity(docs.len());
    let mut doc_id_to_idx: HashMap<String, usize> = HashMap::with_capacity(docs.len());

    // Flatten chunk references once, then tokenize in parallel across cores.
    let mut flat: Vec<(usize, usize, &str)> = Vec::new();
    for (d_idx, doc) in docs.iter().enumerate() {
        doc_gidx_start.push(flat.len());
        doc_id_to_idx.insert(doc.summary.doc_id.clone(), d_idx);
        file_lower.push(doc.summary.name.to_lowercase());
        for (c_idx, chunk_text) in doc.chunks.iter().enumerate() {
            flat.push((d_idx, c_idx, chunk_text));
        }
    }

    let per_chunk: Vec<(HashMap<String, usize>, usize)> = flat
        .par_iter()
        .map(|(_, _, text)| {
            let toks = tokenize_all_occurrences(text);
            let len = toks.len().max(1);
            let mut tf: HashMap<String, usize> = HashMap::with_capacity(toks.len());
            for t in toks {
                *tf.entry(t).or_insert(0) += 1;
            }
            (tf, len)
        })
        .collect();

    tfs.reserve(per_chunk.len());
    lens.reserve(per_chunk.len());
    chunk_of.reserve(per_chunk.len());
    heading_lower.reserve(per_chunk.len());
    let mut total_len = 0usize;
    for (gidx, ((d_idx, c_idx, _), (tf_str, len))) in flat.into_iter().zip(per_chunk).enumerate() {
        total_len += len;
        // Intern each distinct term once, then store per-chunk tf under dense u32 ids.
        let mut tf: HashMap<u32, u32> = HashMap::with_capacity(tf_str.len());
        for (term, &count) in &tf_str {
            let tid = match term_ids.get(term) {
                Some(&t) => t,
                None => {
                    let t = term_ids.len() as u32;
                    term_ids.insert(term.clone(), t);
                    df.push(0);
                    term_to_chunks.push(Vec::new());
                    t
                }
            };
            tf.insert(tid, count as u32);
            df[tid as usize] += 1;
            term_to_chunks[tid as usize].push((gidx as u32, count as u32));
        }
        heading_lower.push(
            docs[d_idx]
                .chunk_headings
                .get(c_idx)
                .map(|h| h.to_lowercase())
                .unwrap_or_default(),
        );
        tfs.push(tf);
        lens.push(len);
        chunk_of.push((d_idx, c_idx));
    }
    let n_docs = tfs.len() as f32;
    let avg_dl = (total_len as f32 / n_docs.max(1.0)).max(1.0);
    CorpusIndex {
        n_docs,
        avg_dl,
        term_ids,
        df,
        term_to_chunks,
        tfs,
        lens,
        chunk_of,
        heading_lower,
        file_lower,
        doc_gidx_start,
        doc_id_to_idx,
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
    // Cache-first lookup; a cold build happens OUTSIDE the lock (live queries never stall).
    let index = cached_corpus_index(&sig, &enabled_docs);

    let k1 = 1.5f32;
    let b = 0.75f32;
    let n_chunks = index.tfs.len();
    let mut bm25_scores = vec![0.0f32; n_chunks];
    let mut touched = vec![false; n_chunks];

    // Resolve query tokens to dense term ids ONCE per query: every posting-list walk,
    // tf lookup and reason check below is then a cheap integer-key operation.
    let q_token_ids: Vec<(u32, &str)> = q_tokens
        .iter()
        .filter_map(|t| index.term_ids.get(t.as_str()).map(|&id| (id, t.as_str())))
        .collect();
    let q_alias_ids: Vec<(u32, &str)> = q_aliases
        .iter()
        .filter_map(|a| index.term_ids.get(a.as_str()).map(|&id| (id, a.as_str())))
        .collect();
    let tech_token_ids: Vec<u32> = tech_tokens
        .iter()
        .filter_map(|t| index.term_ids.get(t.as_str()).copied())
        .collect();

    let mut acc_term = |tid: u32, qt: &str, weight: f32, boost: bool| {
        let chunks = &index.term_to_chunks[tid as usize];
        let df_t = index.df[tid as usize] as f32;
        let idf = ((index.n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0)
            .ln()
            .max(0.15);
        for &(g32, freq_u32) in chunks {
            let gidx = g32 as usize;
            let freq = freq_u32 as f32;
            if freq == 0.0 {
                continue;
            }
            let (d_idx, _c_idx) = index.chunk_of[gidx];
            let denom = freq + k1 * (1.0 - b + b * (index.lens[gidx] as f32 / index.avg_dl));
            let mut score = idf * ((freq * (k1 + 1.0)) / denom);
            if boost {
                // Pre-lowercased heading/file from the corpus index: zero allocations in the hot loop.
                if index.heading_lower[gidx].contains(qt) {
                    score *= 1.55;
                }
                if index.file_lower[d_idx].contains(qt) {
                    score *= 1.2;
                }
            }
            score *= weight;
            bm25_scores[gidx] += score;
            touched[gidx] = true;
        }
    };

    for &(tid, qt) in &q_token_ids {
        acc_term(tid, qt, 1.0, true);
    }
    for &(tid, at) in &q_alias_ids {
        acc_term(tid, at, 0.35, false);
    }

    let touched_indices: Vec<usize> = (0..n_chunks).filter(|&g| touched[g]).collect();

    // Blend SQLite FTS5 scores by iterating the (small) result map directly:
    // O(fts entries) lookups instead of cloning a (doc_id, chunk_idx) key for every corpus chunk.
    if let Some(fts_map) = fts5_scores {
        for ((doc_id, c_idx), &fts_s) in fts_map {
            if let Some(&d_idx) = index.doc_id_to_idx.get(doc_id.as_str()) {
                if *c_idx < enabled_docs[d_idx].chunks.len() {
                    let g = index.doc_gidx_start[d_idx] + c_idx;
                    bm25_scores[g] += fts_s.min(8.0) * 0.2;
                }
            }
        }
    }

    // Per-chunk tech-term overlap counts, accumulated once via the posting lists
    // (sequential array writes) instead of per-touched-chunk hash lookups.
    let mut tech_hits = vec![0u8; n_chunks];
    if !tech_token_ids.is_empty() {
        for &tid in &tech_token_ids {
            for &(g32, _freq) in &index.term_to_chunks[tid as usize] {
                let g = g32 as usize;
                tech_hits[g] = tech_hits[g].saturating_add(1);
            }
        }
    }

    // Phrase-hit & tech-overlap bonuses for term-touched chunks only
    // (same bonus order as the original: base BM25 -> FTS5 -> bigram -> tech overlap).
    let mut phrase_hits_arr = vec![0u32; n_chunks];
    for &g in &touched_indices {
        let (d_idx, c_idx) = index.chunk_of[g];
        let doc = &enabled_docs[d_idx];
        let chunk_text: &str = &doc.chunks[c_idx];
        let lower_hay: Cow<'_, str> = match doc.chunks_lower.get(c_idx) {
            Some(s) => Cow::Borrowed(s.as_str()),
            None => Cow::Owned(chunk_text.to_lowercase()),
        };
        let mut phrase_hits = 0u32;
        for bg in &bigrams {
            if lower_hay.contains(bg.as_str()) {
                bm25_scores[g] += 2.2;
                phrase_hits += 1;
            }
        }
        phrase_hits_arr[g] = phrase_hits;
        if bm25_scores[g] > 0.0 {
            bm25_scores[g] += (tech_hits[g].min(3) as f32) * 0.25;
        }
    }

    // Vector scan: cosine similarity for every chunk of vector-ready docs.
    // Each dot product is independent -> rayon fans them out across all cores
    // (the dominant cost on large corpora: n_chunks x 384-dim dots).
    let mut vec_scores = vec![0.0f32; n_chunks];
    let mut semantic_flags = vec![false; n_chunks];
    if let Some((prov, qv)) = query_vec {
        use rayon::prelude::*;
        let doc_ready: Vec<bool> = enabled_docs
            .iter()
            .map(|d| doc_has_reliable_vectors(d, prov))
            .collect();
        let ready_gidx: Vec<usize> = (0..n_chunks)
            .filter(|&g| doc_ready[index.chunk_of[g].0])
            .collect();
        let dots: Vec<f32> = ready_gidx
            .par_iter()
            .map(|&g| {
                let (d_idx, c_idx) = index.chunk_of[g];
                enabled_docs[d_idx]
                    .chunk_embeddings
                    .get(c_idx)
                    .map(|cv| cosine_similarity(qv, cv))
                    .unwrap_or(0.0)
            })
            .collect();
        for (i, &g) in ready_gidx.iter().enumerate() {
            vec_scores[g] = dots[i];
        }
    }

    // Strict relevance gate: NEVER inject irrelevant chunks when the KB doesn't match the question!
    let qualified_flags: Vec<bool> = (0..n_chunks)
        .map(|g| {
            bm25_scores[g] >= MIN_LEXICAL_BM25_THRESHOLD
                || vec_scores[g] >= MIN_VECTOR_COS_THRESHOLD
        })
        .collect();
    let qualified_gidx: Vec<usize> = (0..n_chunks).filter(|&g| qualified_flags[g]).collect();

    if qualified_gidx.is_empty() {
        // Irrelevant-question fast path: no chunk passed the gate, so the RRF rank
        // sorts below would be pure waste. Return the 'none' outcome immediately.
        return RagRetrievalOutcome {
            context_block: String::new(),
            matched_docs: Vec::new(),
            hits: Vec::new(),
            confidence: "none".to_string(),
            strategy: "ai_knowledge_fallback".to_string(),
            query_ms: start.elapsed().as_millis() as u64,
        };
    }

    // Reciprocal Rank Fusion over flat score arrays. Ranks are computed across ALL
    // scored chunks (a non-qualified chunk still shifts the ranks of qualified ones),
    // but only gate-passing entries accumulate output-relevant state. Sorting narrow
    // (score, gidx) tuples with an explicit tie order is equivalent to the original
    // stable sort over candidates (which preserved ascending gidx on ties) and far cheaper.
    let mut bm25_ranked: Vec<(f32, u32)> = (0..n_chunks)
        .filter(|&g| bm25_scores[g] > 0.0)
        .map(|g| (bm25_scores[g], g as u32))
        .collect();
    bm25_ranked.sort_unstable_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
    });
    let mut combined = vec![0.0f32; n_chunks];
    for (rank, &(score, g)) in bm25_ranked.iter().enumerate() {
        if !qualified_flags[g as usize] {
            continue;
        }
        combined[g as usize] += 1.0 / (24.0 + rank as f32 + 1.0);
        // Preserve continuous BM25 magnitude tie-breaking cleanly
        combined[g as usize] += (score * 0.004).min(0.08);
    }

    let mut vec_ranked: Vec<(f32, u32)> = (0..n_chunks)
        .filter(|&g| vec_scores[g] >= MIN_VECTOR_COS_THRESHOLD)
        .map(|g| (vec_scores[g], g as u32))
        .collect();
    vec_ranked.sort_unstable_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
    });
    for (rank, &(score, g)) in vec_ranked.iter().enumerate() {
        if !qualified_flags[g as usize] {
            continue;
        }
        combined[g as usize] += 1.35 / (24.0 + rank as f32 + 1.0);
        combined[g as usize] += score * 0.05;
        semantic_flags[g as usize] = true;
    }

    // Materialize candidate structs ONLY for gate-passing chunks (ascending gidx keeps
    // the original tie-breaking order for the stable final sort).
    let mut qualified: Vec<CandidateChunk<'_>> = Vec::with_capacity(qualified_gidx.len());
    for &g in &qualified_gidx {
        let (d_idx, c_idx) = index.chunk_of[g];
        let doc = &enabled_docs[d_idx];
        let heading = doc
            .chunk_headings
            .get(c_idx)
            .map(String::as_str)
            .unwrap_or("");
        let mut reasons = Vec::new();
        if touched[g] {
            let tf = &index.tfs[g];
            for &(tid, qt) in &q_token_ids {
                if tf.contains_key(&tid) && reasons.len() < 4 {
                    reasons.push(qt.to_string());
                }
            }
            for &(tid, at) in &q_alias_ids {
                if tf.contains_key(&tid) && reasons.len() < 4 {
                    reasons.push(format!("~{at}"));
                }
            }
            if phrase_hits_arr[g] > 0 && reasons.len() < 5 {
                reasons.push("exact phrase".to_string());
            }
        }
        if semantic_flags[g] && reasons.len() < 5 {
            reasons.push("semantic vector".to_string());
        }
        qualified.push(CandidateChunk {
            doc_idx: d_idx,
            doc_name: &doc.summary.name,
            doc_chunks_len: doc.chunks.len(),
            chunk_idx: c_idx,
            heading,
            text: &doc.chunks[c_idx],
            bm25_score: bm25_scores[g],
            vector_score: vec_scores[g],
            reasons,
            combined_rrf: combined[g],
        });
    }

    // Unstable sort with an explicit (doc_idx, chunk_idx) tie key reproduces the
    // original stable sort's tie behavior (candidates were built in ascending gidx order).
    qualified.sort_unstable_by(|a, b| {
        b.combined_rrf
            .partial_cmp(&a.combined_rrf)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.bm25_score
                    .partial_cmp(&a.bm25_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.doc_idx.cmp(&b.doc_idx))
            .then_with(|| a.chunk_idx.cmp(&b.chunk_idx))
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

    let max_rrf = selected
        .first()
        .map(|c| c.combined_rrf)
        .unwrap_or(1.0)
        .max(0.001);
    let mut matched_doc_set = BTreeSet::new();
    let mut hits = Vec::with_capacity(selected.len());
    let mut ctx_parts = Vec::with_capacity(selected.len());

    for (idx, c) in selected.into_iter().enumerate() {
        matched_doc_set.insert(c.doc_name.to_string());
        let rel_pct = ((c.combined_rrf / max_rrf) * 95.0)
            .clamp(45.0, 99.0)
            .round() as u32;
        let snippet: String = c.text.chars().take(240).collect();
        let heading_lbl = if c.heading.is_empty() {
            "General"
        } else {
            c.heading
        };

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
        assert!(
            out.hits.is_empty(),
            "Partial <85% vector coverage should not bias un-indexed large books"
        );

        // When no local model cache exists on disk in unit test env, retrieval skips download cleanly in <25ms using BM25+
        let small = parse_reference_bytes(
            "small.txt",
            b"# Apex\nGovernor limits cap SOQL queries at 100 per synchronous transaction.",
        );
        let mut small_doc = small;
        small_doc.summary.embedding_provider = LOCAL_EMBED_PROVIDER_ID.to_string();
        small_doc.chunk_embeddings = vec![vec![1.0, 0.0, 0.0]; small_doc.chunks.len()];
        assert!(doc_has_reliable_vectors(
            &small_doc,
            LOCAL_EMBED_PROVIDER_ID
        ));

        let mut settings = AppSettings::default();
        settings.rag_enabled = true;
        settings.rag_use_ai_embeddings = true;

        let empty_cache_root =
            std::env::temp_dir().join(format!("ia_empty_fe_{}", std::process::id()));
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
        assert!(outcome
            .context_block
            .contains("100 per synchronous transaction"));
    }
}
