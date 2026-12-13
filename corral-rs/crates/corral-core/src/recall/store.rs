//! SQLite WAL persistence for `agent-search-v1.sqlite3`.
//!
//! Concurrency contract (per `LOCAL_STATE_OWNERSHIP.md`):
//! - Writers open read-write with `WAL`, `synchronous=NORMAL`, `busy_timeout >= 1500ms`,
//!   and wrap mutations in `BEGIN IMMEDIATE`.
//! - Readers open with `OpenFlags::SQLITE_OPEN_READ_ONLY` + `busy_timeout >= 1500ms`.
//! - Vectors are stored as int8 scalar-quantized blobs (`D` bytes/chunk, ~4x smaller
//!   than f32 with <0.001 cosine error).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags};

use super::chunker::SessionChunk;
use super::tokenizer::tokenize_cjk_code;

pub const SCHEMA_VERSION: &str = "1";
const BUSY_TIMEOUT_MS: u64 = 3000;

/// Metadata for a session stored in `recall_sessions`.
#[derive(Clone, Debug)]
pub struct RecallSessionRecord {
    pub session_key: String,
    pub runtime: String,
    pub session_id: String,
    pub project_path: String,
    pub title: String,
    pub updated_at: i64,
    pub source_signature: String,
}

/// Raw lexical hit returned by FTS5.
#[derive(Clone, Debug)]
pub struct FtsChunkHit {
    pub chunk_id: i64,
    pub session_key: String,
    pub bm25_score: f64,
}

/// Raw dense hit returned by int8 vector scan.
#[derive(Clone, Debug)]
pub struct DenseChunkHit {
    pub chunk_id: i64,
    pub session_key: String,
    pub cosine: f64,
}

/// Hydrated chunk details for final response assembly.
#[derive(Clone, Debug)]
pub struct HydratedChunk {
    pub chunk_id: i64,
    pub session_key: String,
    pub chunk_index: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub role_summary: String,
    pub snippet: String,
    pub has_pitfall: bool,
}

/// Aggregate index statistics.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct RecallIndexStats {
    pub db_path: String,
    pub schema_version: String,
    pub sessions: usize,
    pub chunks: usize,
    pub embedded_chunks: usize,
    pub embed_model_id: Option<String>,
    pub embed_dim: Option<usize>,
    pub db_size_bytes: u64,
    pub last_indexed_at: Option<i64>,
}

/// Quantizes an L2-normalized `f32` vector into `(vec_q8_bytes, scale)`.
pub fn quantize_f32_to_q8(vec: &[f32]) -> (Vec<u8>, f32) {
    let max_abs = vec.iter().fold(0.0f32, |acc, &v| acc.max(v.abs()));
    let scale = if max_abs > 1e-12 {
        max_abs / 127.0
    } else {
        1.0
    };
    let inv = 1.0 / scale;
    let mut out = Vec::with_capacity(vec.len());
    for &v in vec {
        let q = (v * inv).round().clamp(-127.0, 127.0) as i8;
        out.push(q as u8);
    }
    (out, scale)
}

/// Computes dot product between a normalized `f32` query vector and a quantized `i8` doc vector.
#[inline]
pub fn dot_f32_q8(query: &[f32], q8: &[u8], scale: f32) -> f32 {
    if query.len() != q8.len() {
        return 0.0;
    }
    let mut acc = 0.0f32;
    for (&qf, &db) in query.iter().zip(q8.iter()) {
        acc += qf * (db as i8 as f32);
    }
    acc * scale
}

/// L2-normalizes a vector in-place and returns its original norm.
pub fn l2_normalize(vec: &mut [f32]) -> f32 {
    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-12 {
        let inv = 1.0 / norm;
        for v in vec.iter_mut() {
            *v *= inv;
        }
    }
    norm
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Single-writer / multi-reader handle to `agent-search-v1.sqlite3`.
pub struct RecallStore {
    path: PathBuf,
}

impl RecallStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    fn open_rw(&self) -> Result<Connection> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
        let conn = Connection::open(&self.path)
            .with_context(|| format!("failed to open recall db {}", self.path.display()))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;",
        )?;
        self.ensure_schema(&conn)?;
        Ok(conn)
    }

    fn open_ro(&self) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open recall db read-only {}", self.path.display()))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
        Ok(conn)
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS recall_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS recall_sessions (
                session_key TEXT PRIMARY KEY,
                runtime TEXT NOT NULL,
                session_id TEXT NOT NULL,
                project_path TEXT NOT NULL,
                title TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                source_signature TEXT NOT NULL,
                chunk_count INTEGER NOT NULL,
                indexed_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_recall_sessions_runtime
                ON recall_sessions(runtime);
            CREATE INDEX IF NOT EXISTS idx_recall_sessions_updated
                ON recall_sessions(updated_at DESC);

            CREATE TABLE IF NOT EXISTS recall_chunks (
                chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                chunk_index INTEGER NOT NULL,
                start_line INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                role_summary TEXT NOT NULL,
                snippet TEXT NOT NULL,
                full_text TEXT NOT NULL,
                has_pitfall INTEGER NOT NULL DEFAULT 0,
                content_hash TEXT NOT NULL,
                FOREIGN KEY(session_key) REFERENCES recall_sessions(session_key) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_recall_chunks_session
                ON recall_chunks(session_key);

            CREATE VIRTUAL TABLE IF NOT EXISTS recall_fts USING fts5(
                chunk_id UNINDEXED,
                session_key UNINDEXED,
                title_tokens,
                body_tokens,
                tokenize='unicode61 remove_diacritics 0'
            );

            CREATE TABLE IF NOT EXISTS recall_vectors (
                chunk_id INTEGER PRIMARY KEY,
                model_id TEXT NOT NULL,
                dim INTEGER NOT NULL,
                scale REAL NOT NULL,
                vec_q8 BLOB NOT NULL,
                FOREIGN KEY(chunk_id) REFERENCES recall_chunks(chunk_id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_recall_vectors_model
                ON recall_vectors(model_id);",
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO recall_meta(key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION],
        )?;
        Ok(())
    }

    /// Initializes the database file and schema if it does not yet exist.
    pub fn init(&self) -> Result<()> {
        let _ = self.open_rw()?;
        Ok(())
    }

    /// Returns a map of `session_key -> source_signature` currently indexed.
    pub fn existing_signatures(&self) -> Result<HashMap<String, String>> {
        if !self.exists() {
            return Ok(HashMap::new());
        }
        let conn = self.open_ro()?;
        let mut stmt = conn.prepare("SELECT session_key, source_signature FROM recall_sessions")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = HashMap::new();
        for r in rows {
            let (k, v) = r?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// Upserts a batch of sessions and their chunks (without vectors yet) inside one `BEGIN IMMEDIATE` transaction.
    /// Returns the newly inserted `(chunk_id, full_text)` pairs for optional immediate embedding.
    pub fn upsert_sessions_batch(
        &self,
        batch: &[(RecallSessionRecord, Vec<SessionChunk>)],
    ) -> Result<Vec<(i64, String)>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix_secs();
        let mut inserted_chunks = Vec::new();

        {
            let mut del_fts = tx.prepare_cached("DELETE FROM recall_fts WHERE session_key = ?1")?;
            let mut del_chunks =
                tx.prepare_cached("DELETE FROM recall_chunks WHERE session_key = ?1")?;
            let mut ins_sess = tx.prepare_cached(
                "INSERT INTO recall_sessions
                 (session_key, runtime, session_id, project_path, title, updated_at, source_signature, chunk_count, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(session_key) DO UPDATE SET
                   runtime=excluded.runtime,
                   session_id=excluded.session_id,
                   project_path=excluded.project_path,
                   title=excluded.title,
                   updated_at=excluded.updated_at,
                   source_signature=excluded.source_signature,
                   chunk_count=excluded.chunk_count,
                   indexed_at=excluded.indexed_at",
            )?;
            let mut ins_chunk = tx.prepare_cached(
                "INSERT INTO recall_chunks
                 (session_key, chunk_index, start_line, end_line, role_summary, snippet, full_text, has_pitfall, content_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO recall_fts (chunk_id, session_key, title_tokens, body_tokens)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;

            for (rec, chunks) in batch {
                del_fts.execute(params![rec.session_key])?;
                del_chunks.execute(params![rec.session_key])?;

                ins_sess.execute(params![
                    rec.session_key,
                    rec.runtime,
                    rec.session_id,
                    rec.project_path,
                    rec.title,
                    rec.updated_at,
                    rec.source_signature,
                    chunks.len() as i64,
                    now,
                ])?;

                let title_tokens = tokenize_cjk_code(&rec.title);
                for ch in chunks {
                    ins_chunk.execute(params![
                        rec.session_key,
                        ch.chunk_index as i64,
                        ch.start_line as i64,
                        ch.end_line as i64,
                        ch.role_summary,
                        ch.snippet,
                        ch.full_text,
                        if ch.has_pitfall { 1i64 } else { 0i64 },
                        ch.content_hash,
                    ])?;
                    let chunk_id = tx.last_insert_rowid();
                    let body_tokens = tokenize_cjk_code(&ch.full_text);
                    ins_fts.execute(params![
                        chunk_id,
                        rec.session_key,
                        title_tokens,
                        body_tokens,
                    ])?;
                    inserted_chunks.push((chunk_id, ch.full_text.clone()));
                }
            }
        }

        tx.execute(
            "INSERT OR REPLACE INTO recall_meta(key, value) VALUES ('last_indexed_at', ?1)",
            params![now.to_string()],
        )?;
        tx.commit()?;
        Ok(inserted_chunks)
    }

    /// Returns chunks that do not yet have a vector for `model_id` (capped at `limit`).
    pub fn unembedded_chunks(&self, model_id: &str, limit: usize) -> Result<Vec<(i64, String)>> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        let conn = self.open_ro()?;
        let mut stmt = conn.prepare(
            "SELECT c.chunk_id, c.full_text
             FROM recall_chunks c
             LEFT JOIN recall_vectors v ON v.chunk_id = c.chunk_id AND v.model_id = ?1
             WHERE v.chunk_id IS NULL
             ORDER BY c.chunk_id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![model_id, limit as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Stores a batch of quantized int8 vectors in one `BEGIN IMMEDIATE` transaction.
    pub fn upsert_vectors_batch(
        &self,
        model_id: &str,
        dim: usize,
        vectors: &[(i64, Vec<u8>, f32)],
    ) -> Result<()> {
        if vectors.is_empty() {
            return Ok(());
        }
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO recall_vectors (chunk_id, model_id, dim, scale, vec_q8)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (chunk_id, q8, scale) in vectors {
                stmt.execute(params![chunk_id, model_id, dim as i64, *scale as f64, q8])?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO recall_meta(key, value) VALUES ('embed_model_id', ?1)",
            params![model_id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO recall_meta(key, value) VALUES ('embed_dim', ?1)",
            params![dim.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Removes sessions that are no longer present in the source catalog.
    pub fn prune_missing_sessions(&self, keep_keys: &HashSet<String>) -> Result<usize> {
        if !self.exists() {
            return Ok(0);
        }
        let existing = self.existing_signatures()?;
        let to_delete: Vec<String> = existing
            .keys()
            .filter(|k| !keep_keys.contains(*k))
            .cloned()
            .collect();
        if to_delete.is_empty() {
            return Ok(0);
        }
        let mut conn = self.open_rw()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut del_fts = tx.prepare_cached("DELETE FROM recall_fts WHERE session_key = ?1")?;
            let mut del_sess =
                tx.prepare_cached("DELETE FROM recall_sessions WHERE session_key = ?1")?;
            for k in &to_delete {
                del_fts.execute(params![k])?;
                del_sess.execute(params![k])?;
            }
        }
        tx.commit()?;
        Ok(to_delete.len())
    }

    /// Returns the set of `session_key`s matching optional metadata filters.
    /// Returns `None` when no filters are active (meaning all sessions qualify).
    pub fn filter_session_keys(
        &self,
        runtime: Option<&str>,
        project_substr: Option<&str>,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
    ) -> Result<Option<HashSet<String>>> {
        if runtime.is_none() && project_substr.is_none() && since_ts.is_none() && until_ts.is_none()
        {
            return Ok(None);
        }
        let conn = self.open_ro()?;
        let mut sql = String::from("SELECT session_key FROM recall_sessions WHERE 1=1");
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(rt) = runtime {
            sql.push_str(" AND lower(runtime) = lower(?)");
            values.push(rusqlite::types::Value::Text(rt.to_string()));
        }
        if let Some(proj) = project_substr {
            sql.push_str(" AND lower(project_path) LIKE ?");
            values.push(rusqlite::types::Value::Text(format!(
                "%{}%",
                proj.to_ascii_lowercase()
            )));
        }
        if let Some(since) = since_ts {
            sql.push_str(" AND updated_at >= ?");
            values.push(rusqlite::types::Value::Integer(since));
        }
        if let Some(until) = until_ts {
            sql.push_str(" AND updated_at <= ?");
            values.push(rusqlite::types::Value::Integer(until));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values.iter()), |r| {
            r.get::<_, String>(0)
        })?;
        let mut set = HashSet::new();
        for r in rows {
            set.insert(r?);
        }
        Ok(Some(set))
    }

    /// Runs an FTS5 BM25 query (title weighted 2.5x, body 1.0x).
    pub fn search_fts5(
        &self,
        fts_query: &str,
        allowed_sessions: Option<&HashSet<String>>,
        limit: usize,
    ) -> Result<Vec<FtsChunkHit>> {
        let conn = self.open_ro()?;
        // Fetch slightly more when post-filtering by allowed_sessions
        let fetch_limit = if allowed_sessions.is_some() {
            (limit * 4).max(400)
        } else {
            limit
        };
        let mut stmt = conn.prepare(
            "SELECT chunk_id, session_key, -bm25(recall_fts, 0.0, 0.0, 2.5, 1.0) AS score
             FROM recall_fts
             WHERE recall_fts MATCH ?1
             ORDER BY bm25(recall_fts, 0.0, 0.0, 2.5, 1.0) ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fts_query, fetch_limit as i64], |r| {
            Ok(FtsChunkHit {
                chunk_id: r.get(0)?,
                session_key: r.get(1)?,
                bm25_score: r.get(2)?,
            })
        })?;
        let mut out = Vec::with_capacity(limit);
        for r in rows {
            let hit = r?;
            if let Some(allowed) = allowed_sessions {
                if !allowed.contains(&hit.session_key) {
                    continue;
                }
            }
            out.push(hit);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Scans int8 quantized vectors for `model_id` and returns Top-`limit` chunks by cosine similarity.
    /// Avoids joining the large `recall_chunks` table during the full vector scan (only resolving
    /// `session_key` for the final Top-K chunk IDs), uses zero-copy column borrows, and maintains a
    /// bounded top-K cutoff so non-qualifying rows perform zero heap allocations.
    pub fn search_dense_q8(
        &self,
        model_id: &str,
        query_vec: &[f32],
        allowed_sessions: Option<&HashSet<String>>,
        limit: usize,
    ) -> Result<Vec<DenseChunkHit>> {
        if limit == 0 || query_vec.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.open_ro()?;

        // When metadata filters are active, pre-resolve allowed chunk_ids via the indexed
        // `recall_chunks(session_key)` index instead of joining during the 40k-row vector scan.
        let allowed_chunks: Option<HashMap<i64, String>> = if let Some(allowed) = allowed_sessions {
            if allowed.is_empty() {
                return Ok(Vec::new());
            }
            let mut map = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT chunk_id, session_key FROM recall_chunks WHERE session_key = ?1",
            )?;
            for sk in allowed {
                let mut rows = stmt.query(params![sk])?;
                while let Some(r) = rows.next()? {
                    map.insert(r.get::<_, i64>(0)?, sk.clone());
                }
            }
            if map.is_empty() {
                return Ok(Vec::new());
            }
            Some(map)
        } else {
            None
        };

        let mut stmt = conn.prepare(
            "SELECT chunk_id, scale, vec_q8
             FROM recall_vectors
             WHERE model_id = ?1 AND dim = ?2",
        )?;
        let mut rows = stmt.query(params![model_id, query_vec.len() as i64])?;

        let mut top: Vec<(i64, f64)> = Vec::with_capacity(limit + 1);
        let mut min_cos: f64 = 0.15;
        let mut min_idx: usize = 0;

        while let Some(r) = rows.next()? {
            let chunk_id = r.get::<_, i64>(0)?;
            if let Some(ref allowed) = allowed_chunks {
                if !allowed.contains_key(&chunk_id) {
                    continue;
                }
            }
            let scale = r.get::<_, f64>(1)? as f32;
            let q8 = r.get_ref(2)?.as_blob()?;
            let cos = dot_f32_q8(query_vec, q8, scale) as f64;
            if cos <= min_cos {
                continue;
            }
            if top.len() < limit {
                top.push((chunk_id, cos));
                if top.len() == limit {
                    let (wi, wc) = top
                        .iter()
                        .enumerate()
                        .min_by(|a, b| {
                            a.1 .1
                                .partial_cmp(&b.1 .1)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .map(|(i, &(_, c))| (i, c))
                        .unwrap_or((0, min_cos));
                    min_idx = wi;
                    min_cos = wc;
                }
            } else {
                top[min_idx] = (chunk_id, cos);
                let (wi, wc) = top
                    .iter()
                    .enumerate()
                    .min_by(|a, b| {
                        a.1 .1
                            .partial_cmp(&b.1 .1)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(i, &(_, c))| (i, c))
                    .unwrap_or((0, min_cos));
                min_idx = wi;
                min_cos = wc;
            }
        }

        if top.is_empty() {
            return Ok(Vec::new());
        }

        top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // Resolve `session_key` only for the final Top-K chunk IDs
        let mut key_map: HashMap<i64, String> = if let Some(allowed) = allowed_chunks {
            allowed
        } else {
            let placeholders = vec!["?"; top.len()].join(",");
            let sql = format!(
                "SELECT chunk_id, session_key FROM recall_chunks WHERE chunk_id IN ({placeholders})"
            );
            let mut kstmt = conn.prepare(&sql)?;
            let params_vec: Vec<rusqlite::types::Value> = top
                .iter()
                .map(|&(cid, _)| rusqlite::types::Value::Integer(cid))
                .collect();
            let mut krows = kstmt.query(rusqlite::params_from_iter(params_vec.iter()))?;
            let mut m = HashMap::with_capacity(top.len());
            while let Some(r) = krows.next()? {
                m.insert(r.get::<_, i64>(0)?, r.get::<_, String>(1)?);
            }
            m
        };

        let mut scored = Vec::with_capacity(top.len());
        for (chunk_id, cosine) in top {
            if let Some(session_key) = key_map.remove(&chunk_id) {
                scored.push(DenseChunkHit {
                    chunk_id,
                    session_key,
                    cosine,
                });
            }
        }
        Ok(scored)
    }

    /// Loads session metadata for a specific set of `session_key`s.
    pub fn load_sessions_by_keys(
        &self,
        keys: &[String],
    ) -> Result<HashMap<String, RecallSessionRecord>> {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.open_ro()?;
        let placeholders = vec!["?"; keys.len()].join(",");
        let sql = format!(
            "SELECT session_key, runtime, session_id, project_path, title, updated_at, source_signature
             FROM recall_sessions WHERE session_key IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> = keys
            .iter()
            .map(|k| rusqlite::types::Value::Text(k.clone()))
            .collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok(RecallSessionRecord {
                session_key: r.get(0)?,
                runtime: r.get(1)?,
                session_id: r.get(2)?,
                project_path: r.get(3)?,
                title: r.get(4)?,
                updated_at: r.get(5)?,
                source_signature: r.get(6)?,
            })
        })?;
        let mut map = HashMap::new();
        for r in rows {
            let rec = r?;
            map.insert(rec.session_key.clone(), rec);
        }
        Ok(map)
    }

    /// Loads chunk metadata/snippets for a specific set of `chunk_id`s.
    pub fn load_chunks_by_ids(&self, ids: &[i64]) -> Result<HashMap<i64, HydratedChunk>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.open_ro()?;
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT chunk_id, session_key, chunk_index, start_line, end_line, role_summary, snippet, has_pitfall
             FROM recall_chunks WHERE chunk_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> = ids
            .iter()
            .map(|&id| rusqlite::types::Value::Integer(id))
            .collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok(HydratedChunk {
                chunk_id: r.get(0)?,
                session_key: r.get(1)?,
                chunk_index: r.get::<_, i64>(2)? as usize,
                start_line: r.get::<_, i64>(3)? as usize,
                end_line: r.get::<_, i64>(4)? as usize,
                role_summary: r.get(5)?,
                snippet: r.get(6)?,
                has_pitfall: r.get::<_, i64>(7)? != 0,
            })
        })?;
        let mut map = HashMap::new();
        for r in rows {
            let ch = r?;
            map.insert(ch.chunk_id, ch);
        }
        Ok(map)
    }

    /// Returns index statistics.
    pub fn stats(&self) -> Result<RecallIndexStats> {
        let mut st = RecallIndexStats {
            db_path: self.path.display().to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            ..Default::default()
        };
        if !self.exists() {
            return Ok(st);
        }
        st.db_size_bytes = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let conn = self.open_ro()?;
        st.sessions = conn
            .query_row("SELECT COUNT(*) FROM recall_sessions", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as usize;
        st.chunks = conn
            .query_row("SELECT COUNT(*) FROM recall_chunks", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as usize;
        st.embedded_chunks = conn
            .query_row("SELECT COUNT(*) FROM recall_vectors", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as usize;

        let mut meta_stmt = conn.prepare("SELECT key, value FROM recall_meta")?;
        let meta_rows =
            meta_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for (k, v) in meta_rows.flatten() {
            match k.as_str() {
                "schema_version" => st.schema_version = v,
                "embed_model_id" => st.embed_model_id = Some(v),
                "embed_dim" => st.embed_dim = v.parse().ok(),
                "last_indexed_at" => st.last_indexed_at = v.parse().ok(),
                _ => {}
            }
        }
        Ok(st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantize_and_dot_preserves_cosine() {
        let mut a = vec![0.3f32, -0.7, 0.5, 0.1, -0.2, 0.8];
        let mut b = vec![0.2f32, -0.6, 0.4, 0.2, -0.1, 0.75];
        l2_normalize(&mut a);
        l2_normalize(&mut b);
        let exact: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let (q8, scale) = quantize_f32_to_q8(&b);
        let approx = dot_f32_q8(&a, &q8, scale);
        assert!(
            (exact - approx).abs() < 0.01,
            "exact={exact}, approx={approx}"
        );
    }
}
