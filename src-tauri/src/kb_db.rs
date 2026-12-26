use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::models::{ParsedReferenceDoc, PersistedKnowledgeBase, ReferenceDocSummary};

pub struct KbDatabase {
    conn: Mutex<Connection>,
}

fn encode_f32_blob(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &f in vec {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

fn decode_f32_blob(bytes: &[u8]) -> Vec<f32> {
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Vec::new();
    }
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

fn sanitize_fts5_query(query: &str) -> Option<String> {
    let mut terms = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in query.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '+' && c != '#') {
        let clean = raw.trim_matches(|c: char| c == '_' || c == '+' || c == '#');
        let lower = clean.to_lowercase();
        // Stop words match almost every chunk and only slow the FTS5 scan.
        if lower.len() >= 2
            && !crate::rag_engine::stop_words().contains(lower.as_str())
            && seen.insert(lower.clone())
        {
            terms.push(format!("\"{}\"", lower.replace('"', "")));
            if terms.len() >= 16 {
                break;
            }
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

impl KbDatabase {
    pub fn open(db_path: &Path) -> Result<Self, String> {
        let conn = Connection::open(db_path).map_err(|e| format!("SQLite open error: {e}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS kb_docs (
                 kind TEXT NOT NULL,
                 doc_order INTEGER NOT NULL,
                 doc_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 size INTEGER NOT NULL,
                 doc_type TEXT NOT NULL,
                 chunk_count INTEGER NOT NULL,
                 preview_text TEXT NOT NULL,
                 warning TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 embedded_chunks INTEGER NOT NULL DEFAULT 0,
                 embedding_provider TEXT NOT NULL DEFAULT '',
                 indexed_at TEXT NOT NULL,
                 PRIMARY KEY (kind, doc_id)
             );
             CREATE TABLE IF NOT EXISTS kb_chunks (
                 kind TEXT NOT NULL,
                 doc_id TEXT NOT NULL,
                 chunk_idx INTEGER NOT NULL,
                 heading TEXT NOT NULL,
                 text TEXT NOT NULL,
                 text_lower TEXT NOT NULL,
                 chunk_hash TEXT NOT NULL,
                 embedding BLOB,
                 PRIMARY KEY (kind, doc_id, chunk_idx)
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS kb_chunks_fts USING fts5(
                 kind UNINDEXED,
                 doc_id UNINDEXED,
                 chunk_idx UNINDEXED,
                 doc_name,
                 heading,
                 text,
                 tokenize = 'porter unicode61'
             );",
        )
        .map_err(|e| format!("SQLite schema init error: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn is_empty(&self) -> bool {
        let Ok(guard) = self.conn.lock() else {
            return true;
        };
        let cnt: i64 = guard
            .query_row("SELECT COUNT(*) FROM kb_docs", [], |r| r.get(0))
            .unwrap_or(0);
        cnt == 0
    }

    pub fn load_all(&self) -> PersistedKnowledgeBase {
        let Ok(guard) = self.conn.lock() else {
            return PersistedKnowledgeBase::default();
        };

        let mut resumes = Vec::new();
        let mut refs = Vec::new();

        let Ok(mut doc_stmt) = guard.prepare(
            "SELECT kind, doc_id, name, size, doc_type, chunk_count, preview_text, warning,
                    enabled, embedded_chunks, embedding_provider, indexed_at
             FROM kb_docs
             ORDER BY kind ASC, doc_order ASC",
        ) else {
            return PersistedKnowledgeBase::default();
        };

        // text_lower is intentionally NOT selected: materializing it would
        // allocate a full lowercase duplicate of every chunk even though nothing
        // in RAM needs it (see the note below).
        let Ok(mut chunk_stmt) = guard.prepare(
            "SELECT heading, text, chunk_hash, embedding
             FROM kb_chunks
             WHERE kind = ?1 AND doc_id = ?2
             ORDER BY chunk_idx ASC",
        ) else {
            return PersistedKnowledgeBase::default();
        };

        let rows = doc_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ReferenceDocSummary {
                    doc_id: r.get(1)?,
                    name: r.get(2)?,
                    size: r.get::<_, i64>(3)?.max(0) as u64,
                    doc_type: r.get(4)?,
                    chunk_count: r.get::<_, i64>(5)?.max(0) as usize,
                    preview_text: r.get(6)?,
                    warning: r.get(7)?,
                    enabled: r.get::<_, i64>(8)? != 0,
                    embedded_chunks: r.get::<_, i64>(9)?.max(0) as usize,
                    embedding_provider: r.get(10)?,
                    indexed_at: r.get(11)?,
                },
            ))
        });

        let Ok(doc_iter) = rows else {
            return PersistedKnowledgeBase::default();
        };

        for item in doc_iter.flatten() {
            let (kind, mut summary) = item;
            let mut chunks = Vec::with_capacity(summary.chunk_count);
            let mut chunk_headings = Vec::with_capacity(summary.chunk_count);
            let mut chunk_hashes = Vec::with_capacity(summary.chunk_count);
            let mut chunk_embeddings = Vec::with_capacity(summary.chunk_count);

            // NOTE: the `text_lower` column is intentionally NOT loaded into RAM.
            // It is a full byte-for-byte lowercase duplicate of every chunk; keeping
            // it resident doubled the KB text footprint (up to ~25 MB per max-size
            // doc, x 11 docs). Both consumers already handle a missing entry:
            // the RAG bigram scan falls back to lowercasing term-touched chunks
            // per query, and DB re-writes recompute `to_lowercase()` per chunk.
            if let Ok(c_iter) = chunk_stmt.query_map(params![kind, summary.doc_id], |c| {
                let blob: Option<Vec<u8>> = c.get(3)?;
                Ok((
                    c.get::<_, String>(0)?,
                    c.get::<_, String>(1)?,
                    c.get::<_, String>(2)?,
                    blob.map(|b| decode_f32_blob(&b)).unwrap_or_default(),
                ))
            }) {
                for ch in c_iter.flatten() {
                    chunk_headings.push(ch.0);
                    chunks.push(ch.1);
                    chunk_hashes.push(ch.2);
                    chunk_embeddings.push(ch.3);
                }
            }

            summary.chunk_count = chunks.len();
            summary.embedded_chunks = chunk_embeddings.iter().filter(|v| !v.is_empty()).count();

            let parsed = ParsedReferenceDoc {
                summary,
                chunks,
                // Empty in RAM: query-time consumers use the on-the-fly fallback.
                chunks_lower: Vec::new(),
                chunk_headings,
                chunk_hashes,
                chunk_embeddings,
            };
            if kind == "resume" {
                resumes.push(parsed);
            } else {
                refs.push(parsed);
            }
        }

        PersistedKnowledgeBase { resumes, refs }
    }

    pub fn replace_kind_docs(&self, kind: &str, docs: &[ParsedReferenceDoc]) -> Result<(), String> {
        let mut guard = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;

        tx.execute("DELETE FROM kb_chunks WHERE kind = ?1", params![kind])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM kb_docs WHERE kind = ?1", params![kind])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM kb_chunks_fts WHERE kind = ?1", params![kind])
            .map_err(|e| e.to_string())?;

        for (order, doc) in docs.iter().enumerate() {
            Self::insert_doc_in_tx(&tx, kind, order, doc)?;
        }

        tx.commit().map_err(|e| e.to_string())?;
        if docs.is_empty() {
            Self::reclaim_space_locked(&guard);
        }
        Ok(())
    }

    pub fn upsert_ref_doc(&self, order: usize, doc: &ParsedReferenceDoc) -> Result<(), String> {
        let mut guard = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        Self::delete_doc_in_tx(&tx, "ref", &doc.summary.doc_id)?;
        Self::insert_doc_in_tx(&tx, "ref", order, doc)?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn set_doc_enabled(&self, kind: &str, doc_id: &str, enabled: bool) -> Result<(), String> {
        let guard = self.conn.lock().map_err(|e| e.to_string())?;
        guard
            .execute(
                "UPDATE kb_docs SET enabled = ?1 WHERE kind = ?2 AND doc_id = ?3",
                params![if enabled { 1 } else { 0 }, kind, doc_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_ref_doc_enabled(&self, doc_id: &str, enabled: bool) -> Result<(), String> {
        self.set_doc_enabled("ref", doc_id, enabled)
    }

    pub fn upsert_resume_doc(&self, order: usize, doc: &ParsedReferenceDoc) -> Result<(), String> {
        let mut guard = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        Self::delete_doc_in_tx(&tx, "resume", &doc.summary.doc_id)?;
        Self::insert_doc_in_tx(&tx, "resume", order, doc)?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn delete_resume_doc(&self, doc_id: &str) -> Result<(), String> {
        let mut guard = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        Self::delete_doc_in_tx(&tx, "resume", doc_id)?;
        tx.commit().map_err(|e| e.to_string())?;
        Self::reclaim_space_locked(&guard);
        Ok(())
    }

    pub fn delete_ref_doc(&self, doc_id: &str) -> Result<(), String> {
        let mut guard = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        Self::delete_doc_in_tx(&tx, "ref", doc_id)?;
        tx.commit().map_err(|e| e.to_string())?;
        Self::reclaim_space_locked(&guard);
        Ok(())
    }

    pub fn checkpoint_wal(&self) {
        if let Ok(guard) = self.conn.lock() {
            let _ = guard.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    fn reclaim_space_locked(conn: &Connection) {
        let _ = conn.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE);
             VACUUM;
             PRAGMA wal_checkpoint(TRUNCATE);",
        );
    }

    pub fn save_chunk_embeddings(
        &self,
        doc_id: &str,
        provider: &str,
        embedded_total: usize,
        vecs: &[(usize, Vec<f32>)],
    ) -> Result<(), String> {
        let mut guard = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE kb_chunks SET embedding = ?1
                     WHERE kind IN ('ref', 'resume') AND doc_id = ?2 AND chunk_idx = ?3",
                )
                .map_err(|e| e.to_string())?;
            for (idx, vec) in vecs {
                let blob = if vec.is_empty() {
                    None
                } else {
                    Some(encode_f32_blob(vec))
                };
                stmt.execute(params![blob, doc_id, *idx as i64])
                    .map_err(|e| e.to_string())?;
            }
        }
        tx.execute(
            "UPDATE kb_docs SET embedded_chunks = ?1, embedding_provider = ?2
             WHERE kind IN ('ref', 'resume') AND doc_id = ?3",
            params![embedded_total as i64, provider, doc_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Queries the persistent SQLite FTS5 keyword index (BM25 ranking directly from disk/page-cache).
    pub fn search_fts5_scores(&self, query: &str, limit: usize) -> HashMap<(String, usize), f32> {
        let mut scores = HashMap::new();
        let Some(fts_query) = sanitize_fts5_query(query) else {
            return scores;
        };
        let Ok(guard) = self.conn.lock() else {
            return scores;
        };
        let Ok(mut stmt) = guard.prepare(
            "SELECT f.doc_id, f.chunk_idx, (-bm25(kb_chunks_fts, 1.2, 2.0, 1.0)) AS rank_score
             FROM kb_chunks_fts f
             JOIN kb_docs d ON d.kind = f.kind AND d.doc_id = f.doc_id
             WHERE f.kind IN ('ref', 'resume') AND d.enabled = 1 AND kb_chunks_fts MATCH ?1
             ORDER BY rank_score DESC
             LIMIT ?2",
        ) else {
            return scores;
        };
        if let Ok(rows) = stmt.query_map(params![fts_query, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?.max(0) as usize,
                r.get::<_, f64>(2)? as f32,
            ))
        }) {
            for r in rows.flatten() {
                scores.insert((r.0, r.1), r.2.max(0.0));
            }
        }
        scores
    }

    fn delete_doc_in_tx(tx: &rusqlite::Transaction<'_>, kind: &str, doc_id: &str) -> Result<(), String> {
        tx.execute(
            "DELETE FROM kb_chunks WHERE kind = ?1 AND doc_id = ?2",
            params![kind, doc_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM kb_docs WHERE kind = ?1 AND doc_id = ?2",
            params![kind, doc_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM kb_chunks_fts WHERE kind = ?1 AND doc_id = ?2",
            params![kind, doc_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn insert_doc_in_tx(
        tx: &rusqlite::Transaction<'_>,
        kind: &str,
        order: usize,
        doc: &ParsedReferenceDoc,
    ) -> Result<(), String> {
        let s = &doc.summary;
        tx.execute(
            "INSERT INTO kb_docs (
                kind, doc_order, doc_id, name, size, doc_type, chunk_count,
                preview_text, warning, enabled, embedded_chunks, embedding_provider, indexed_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                kind,
                order as i64,
                s.doc_id,
                s.name,
                s.size as i64,
                s.doc_type,
                doc.chunks.len() as i64,
                s.preview_text,
                s.warning,
                if s.enabled { 1 } else { 0 },
                s.embedded_chunks as i64,
                s.embedding_provider,
                s.indexed_at,
            ],
        )
        .map_err(|e| e.to_string())?;

        let mut chunk_stmt = tx
            .prepare_cached(
                "INSERT INTO kb_chunks (kind, doc_id, chunk_idx, heading, text, text_lower, chunk_hash, embedding)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(|e| e.to_string())?;

        let mut fts_stmt = tx
            .prepare_cached(
                "INSERT INTO kb_chunks_fts (kind, doc_id, chunk_idx, doc_name, heading, text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| e.to_string())?;

        for (i, text) in doc.chunks.iter().enumerate() {
            let heading = doc.chunk_headings.get(i).map(String::as_str).unwrap_or("");
            let lower = doc
                .chunks_lower
                .get(i)
                .cloned()
                .unwrap_or_else(|| text.to_lowercase());
            let hash = doc
                .chunk_hashes
                .get(i)
                .cloned()
                .unwrap_or_else(|| crate::docs_parser::fnv1a_text_hash(heading, text));
            let blob = doc
                .chunk_embeddings
                .get(i)
                .filter(|v| !v.is_empty())
                .map(|v| encode_f32_blob(v));

            chunk_stmt
                .execute(params![kind, s.doc_id, i as i64, heading, text, lower, hash, blob])
                .map_err(|e| e.to_string())?;

            fts_stmt
                .execute(params![kind, s.doc_id, i as i64, s.name, heading, text])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn db_path_for(data_dir: &Path) -> PathBuf {
        data_dir.join("knowledge_base.db")
    }
}
