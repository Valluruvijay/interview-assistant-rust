use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use crate::models::{AppSettings, ParsedReferenceDoc, RagHit, RagRetrievalOutcome};
use crate::storage::StorageManager;

const MAX_CONTEXT_CHARS: usize = 7500;
const MIN_LEXICAL_BM25_THRESHOLD: f32 = 0.85;
const MIN_VECTOR_COS_THRESHOLD: f32 = 0.36;
const QUERY_EMBED_TIMEOUT_MS: u64 = 950;
const EMBED_BATCH_SIZE: usize = 24;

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

pub fn select_embedding_provider(settings: &AppSettings) -> Option<(String, String)> {
    let gem_key = if !settings.gemini_stt_api_key.trim().is_empty() {
        settings.gemini_stt_api_key.trim().to_string()
    } else if let Some(k) = settings.api_keys.get("gemini2").filter(|s| !s.trim().is_empty()) {
        k.trim().to_string()
    } else if let Some(k) = settings.api_keys.get("gemini").filter(|s| !s.trim().is_empty()) {
        k.trim().to_string()
    } else {
        String::new()
    };
    if !gem_key.is_empty() {
        return Some(("gemini".to_string(), gem_key));
    }
    if let Some(oai_key) = settings.api_keys.get("chatgpt").filter(|s| !s.trim().is_empty()) {
        return Some(("openai".to_string(), oai_key.trim().to_string()));
    }
    None
}

pub async fn embed_texts(
    http: &Client,
    provider: &str,
    api_key: &str,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    if provider == "gemini" {
        let url = "https://generativelanguage.googleapis.com/v1beta/models/gemini-embedding-001:batchEmbedContents";
        let reqs: Vec<Value> = texts
            .iter()
            .map(|t| {
                let clipped: String = t.chars().take(6000).collect();
                json!({
                    "model": "models/gemini-embedding-001",
                    "content": { "parts": [{ "text": clipped }] }
                })
            })
            .collect();
        let resp = http
            .post(url)
            .header("x-goog-api-key", api_key)
            .header("Content-Type", "application/json")
            .json(&json!({ "requests": reqs }))
            .send()
            .await
            .map_err(|e| format!("Gemini embed network error: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Gemini embed HTTP {status}: {body}"));
        }
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        let arr = v
            .get("embeddings")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "Gemini embed response missing embeddings array".to_string())?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let vec: Vec<f32> = item
                .get("values")
                .and_then(|x| x.as_array())
                .map(|vs| vs.iter().filter_map(|n| n.as_f64().map(|f| f as f32)).collect())
                .unwrap_or_default();
            out.push(l2_normalize(vec));
        }
        if out.len() != texts.len() {
            return Err(format!("Gemini embed count mismatch ({} vs {})", out.len(), texts.len()));
        }
        return Ok(out);
    }

    if provider == "openai" {
        let url = "https://api.openai.com/v1/embeddings";
        let inputs: Vec<String> = texts.iter().map(|t| t.chars().take(6000).collect()).collect();
        let resp = http
            .post(url)
            .bearer_auth(api_key)
            .header("Content-Type", "application/json")
            .json(&json!({
                "model": "text-embedding-3-small",
                "input": inputs,
                "encoding_format": "float"
            }))
            .send()
            .await
            .map_err(|e| format!("OpenAI embed network error: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("OpenAI embed HTTP {status}: {body}"));
        }
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        let arr = v
            .get("data")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "OpenAI embed response missing data array".to_string())?;
        let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(arr.len());
        for item in arr {
            let idx = item.get("index").and_then(|x| x.as_u64()).unwrap_or(indexed.len() as u64) as usize;
            let vec: Vec<f32> = item
                .get("embedding")
                .and_then(|x| x.as_array())
                .map(|vs| vs.iter().filter_map(|n| n.as_f64().map(|f| f as f32)).collect())
                .unwrap_or_default();
            indexed.push((idx, l2_normalize(vec)));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        let out: Vec<Vec<f32>> = indexed.into_iter().map(|(_, v)| v).collect();
        if out.len() != texts.len() {
            return Err(format!("OpenAI embed count mismatch ({} vs {})", out.len(), texts.len()));
        }
        return Ok(out);
    }

    Err(format!("Unsupported embedding provider: {provider}"))
}

pub async fn index_storage_embeddings(
    http: Client,
    app: Option<AppHandle>,
    storage: Arc<StorageManager>,
) {
    let settings = storage.get_settings();
    if !settings.rag_enabled || !settings.rag_use_ai_embeddings {
        return;
    }
    let Some((provider, api_key)) = select_embedding_provider(&settings) else {
        if let Some(a) = &app {
            let _ = a.emit(
                "rag-index-status",
                json!({
                    "indexing": false,
                    "provider": "",
                    "embedded": 0,
                    "total": 0,
                    "message": "BM25+ local index ready (add a Gemini or OpenAI key for AI Vector Search)."
                }),
            );
        }
        return;
    };

    let docs_snapshot = storage.get_reference_docs_cloned();
    let mut pending_tasks: Vec<(String, Vec<usize>, Vec<String>)> = Vec::new();
    let mut total_chunks = 0usize;
    let mut already_embedded = 0usize;

    for doc in &docs_snapshot {
        total_chunks += doc.chunks.len();
        let needs_doc_reindex = doc.summary.embedding_provider != provider
            || doc.chunk_embeddings.len() != doc.chunks.len();
        let mut chunk_idxs = Vec::new();
        let mut texts = Vec::new();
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
            }
        }
        if !chunk_idxs.is_empty() {
            pending_tasks.push((doc.summary.doc_id.clone(), chunk_idxs, texts));
        }
    }

    if pending_tasks.is_empty() {
        if let Some(a) = &app {
            let _ = a.emit(
                "rag-index-status",
                json!({
                    "indexing": false,
                    "provider": provider,
                    "embedded": already_embedded,
                    "total": total_chunks,
                    "message": format!("AI Vector Index ({}) ready: {}/{} chunks", provider.to_uppercase(), already_embedded, total_chunks)
                }),
            );
        }
        return;
    }

    if let Some(a) = &app {
        let _ = a.emit(
            "rag-index-status",
            json!({
                "indexing": true,
                "provider": provider,
                "embedded": already_embedded,
                "total": total_chunks,
                "message": format!("Vectorizing chunks via {} ({}/{})…", provider.to_uppercase(), already_embedded, total_chunks)
            }),
        );
    }

    let mut embedded_now = already_embedded;
    for (doc_id, idxs, texts) in pending_tasks {
        let mut new_vecs: Vec<(usize, Vec<f32>)> = Vec::new();
        let mut had_err = None;
        for (batch_idx, batch_texts) in texts.chunks(EMBED_BATCH_SIZE).enumerate() {
            let start = batch_idx * EMBED_BATCH_SIZE;
            match embed_texts(&http, &provider, &api_key, batch_texts).await {
                Ok(vecs) => {
                    for (offset, v) in vecs.into_iter().enumerate() {
                        new_vecs.push((idxs[start + offset], v));
                        embedded_now += 1;
                    }
                    if let Some(a) = &app {
                        let _ = a.emit(
                            "rag-index-status",
                            json!({
                                "indexing": true,
                                "provider": provider,
                                "embedded": embedded_now,
                                "total": total_chunks,
                                "message": format!("Vectorizing via {} ({}/{})…", provider.to_uppercase(), embedded_now, total_chunks)
                            }),
                        );
                    }
                }
                Err(e) => {
                    had_err = Some(e);
                    break;
                }
            }
        }
        if !new_vecs.is_empty() {
            storage.apply_doc_embeddings(&doc_id, &provider, &new_vecs);
        }
        if let Some(err) = had_err {
            if let Some(a) = &app {
                let _ = a.emit(
                    "rag-index-status",
                    json!({
                        "indexing": false,
                        "provider": provider,
                        "embedded": embedded_now,
                        "total": total_chunks,
                        "message": format!("BM25+ active; AI Vector partial ({err})")
                    }),
                );
            }
            return;
        }
    }

    if let Some(a) = &app {
        let _ = a.emit(
            "rag-index-status",
            json!({
                "indexing": false,
                "provider": provider,
                "embedded": embedded_now,
                "total": total_chunks,
                "message": format!("AI Vector Index ({}) ready: {}/{} chunks", provider.to_uppercase(), embedded_now, total_chunks)
            }),
        );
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
    retrieve_with_optional_query_vector(docs, question, techs, top_k, None, "bm25_plus_structural")
}

/// Full Enterprise Hybrid RAG Retrieval: embeds query cleanly within strict latency guard and fuses Vector + BM25+ via RRF.
pub async fn retrieve_enterprise_rag(
    http: &Client,
    settings: &AppSettings,
    docs: &[ParsedReferenceDoc],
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
    let enabled_docs: Vec<ParsedReferenceDoc> = docs
        .iter()
        .filter(|d| d.summary.enabled && !d.chunks.is_empty())
        .cloned()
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
        if let Some((provider, api_key)) = select_embedding_provider(settings) {
            let has_matching_vectors = enabled_docs.iter().any(|d| {
                d.summary.embedding_provider == provider
                    && d.chunk_embeddings.iter().any(|v| !v.is_empty())
            });
            if has_matching_vectors {
                let cache_key = format!("{provider}::{}", question.trim().to_lowercase());
                let cached = cache().lock().ok().and_then(|c| c.get(&cache_key));
                if let Some(vec) = cached {
                    q_vec = Some((provider.clone(), vec));
                } else {
                    let q_slice = [question.trim().to_string()];
                    if let Ok(Ok(mut vecs)) = tokio::time::timeout(
                        Duration::from_millis(QUERY_EMBED_TIMEOUT_MS),
                        embed_texts(http, &provider, &api_key, &q_slice),
                    )
                    .await
                    {
                        if let Some(vec) = vecs.pop() {
                            if let Ok(mut c) = cache().lock() {
                                c.insert(cache_key, vec.clone());
                            }
                            q_vec = Some((provider.clone(), vec));
                        }
                    }
                }
            }
        }
    }

    let strategy = if q_vec.is_some() {
        "hybrid_ai_vector_bm25"
    } else {
        "bm25_plus_structural"
    };
    retrieve_with_optional_query_vector(
        &enabled_docs,
        question,
        techs,
        top_k,
        q_vec.as_ref().map(|(p, v)| (p.as_str(), v.as_slice())),
        strategy,
    )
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

pub fn retrieve_with_optional_query_vector(
    docs: &[ParsedReferenceDoc],
    question: &str,
    techs: &[String],
    top_k: usize,
    query_vec: Option<(&str, &[f32])>,
    strategy_name: &str,
) -> RagRetrievalOutcome {
    let start = Instant::now();
    let enabled_docs: Vec<&ParsedReferenceDoc> =
        docs.iter().filter(|d| d.summary.enabled && !d.chunks.is_empty()).collect();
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

    // Corpus statistics across all enabled chunks for true IDF
    struct ChunkToks<'a> {
        doc_idx: usize,
        chunk_idx: usize,
        doc: &'a ParsedReferenceDoc,
        heading: &'a str,
        text: &'a str,
        lower_hay: String,
        tf: HashMap<String, usize>,
        len: usize,
    }

    let mut corpus = Vec::new();
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut total_len = 0usize;

    for (d_idx, doc) in enabled_docs.iter().enumerate() {
        for (c_idx, chunk_text) in doc.chunks.iter().enumerate() {
            let heading = doc.chunk_headings.get(c_idx).map(String::as_str).unwrap_or("");
            let toks = tokenize_all_occurrences(chunk_text);
            let len = toks.len().max(1);
            total_len += len;
            let mut tf: HashMap<String, usize> = HashMap::new();
            for t in toks {
                *tf.entry(t).or_insert(0) += 1;
            }
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
            let lower_hay = doc
                .chunks_lower
                .get(c_idx)
                .cloned()
                .unwrap_or_else(|| chunk_text.to_lowercase());
            corpus.push(ChunkToks {
                doc_idx: d_idx,
                chunk_idx: c_idx,
                doc,
                heading,
                text: chunk_text,
                lower_hay,
                tf,
                len,
            });
        }
    }

    let n_docs = corpus.len() as f32;
    let avg_dl = (total_len as f32 / n_docs.max(1.0)).max(1.0);
    let k1 = 1.5f32;
    let b = 0.75f32;

    let mut candidates: Vec<CandidateChunk<'_>> = corpus
        .iter()
        .map(|entry| {
            let mut bm25 = 0.0f32;
            let mut matched_terms = 0usize;
            let mut reasons = Vec::new();
            let heading_lower = entry.heading.to_lowercase();
            let file_lower = entry.doc.summary.name.to_lowercase();

            // 1. Primary question BM25 terms (weight 1.0)
            for qt in &q_tokens {
                if let Some(&freq_raw) = entry.tf.get(qt) {
                    let freq = freq_raw as f32;
                    let df_t = *df.get(qt).unwrap_or(&1) as f32;
                    let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln().max(0.15);
                    let denom = freq + k1 * (1.0 - b + b * (entry.len as f32 / avg_dl));
                    let mut score = idf * ((freq * (k1 + 1.0)) / denom);
                    if heading_lower.contains(qt.as_str()) {
                        score *= 1.55;
                    }
                    if file_lower.contains(qt.as_str()) {
                        score *= 1.2;
                    }
                    bm25 += score;
                    matched_terms += 1;
                    if reasons.len() < 4 {
                        reasons.push(qt.clone());
                    }
                }
            }

            // 2. Expanded technical concept bridge (weight 0.35 — helps synonym recall without overriding exact hits)
            for at in &q_aliases {
                if let Some(&freq_raw) = entry.tf.get(at) {
                    let freq = freq_raw as f32;
                    let df_t = *df.get(at).unwrap_or(&1) as f32;
                    let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln().max(0.15);
                    let denom = freq + k1 * (1.0 - b + b * (entry.len as f32 / avg_dl));
                    bm25 += 0.35 * idf * ((freq * (k1 + 1.0)) / denom);
                    if reasons.len() < 4 {
                        reasons.push(format!("~{at}"));
                    }
                }
            }

            // 3. Exact phrase/bigram continuity boost
            let mut phrase_hits = 0usize;
            for bg in &bigrams {
                if entry.lower_hay.contains(bg.as_str()) {
                    bm25 += 2.2;
                    phrase_hits += 1;
                }
            }
            if phrase_hits > 0 && reasons.len() < 5 {
                reasons.push("exact phrase".to_string());
            }

            // 4. Tech-stack tiebreaker (ONLY when chunk already has question signal!)
            if bm25 > 0.0 {
                let tech_overlap = tech_tokens
                    .iter()
                    .filter(|tt| entry.tf.contains_key(*tt))
                    .count();
                bm25 += (tech_overlap.min(3) as f32) * 0.25;
            }

            // 5. Dense cosine vector score if available for this chunk and provider
            let vec_score = if let Some((prov, qv)) = query_vec {
                if entry.doc.summary.embedding_provider == prov {
                    entry
                        .doc
                        .chunk_embeddings
                        .get(entry.chunk_idx)
                        .map(|cv| cosine_similarity(qv, cv))
                        .unwrap_or(0.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };

            let _ = matched_terms;
            CandidateChunk {
                doc_idx: entry.doc_idx,
                doc_name: &entry.doc.summary.name,
                doc_chunks_len: entry.doc.chunks.len(),
                chunk_idx: entry.chunk_idx,
                heading: entry.heading,
                text: entry.text,
                bm25_score: bm25,
                vector_score: vec_score,
                reasons,
                combined_rrf: 0.0,
            }
        })
        .collect();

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
