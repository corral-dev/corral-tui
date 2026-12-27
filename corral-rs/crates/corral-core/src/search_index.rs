//! Persistent, background-warmed full-text conversation search index and complete metadata catalog.
//!
//! Architecture (restoring the measured Corral search design in pure Rust):
//! - `SearchCacheDb`: SQLite WAL derived cache (`~/.cache/corral/search-index.sqlite3`) storing
//!   zlib-compressed cleaned conversation lines keyed by `session_key`, file/session signature,
//!   and format revision. Honors `CORRAL_CACHE_DIR`, `CORRAL_CACHE=0`, and `CORRAL_CACHE_MAX_MB`.
//! - `ConversationIndex`: Lock-free two-pass query engine over immutable `Arc<IndexSnapshot>`.
//!   Pass 1 checks literal whitespace-AND terms (including 1-2 char CJK) against current
//!   titles/metadata + pre-lowercased body blobs, computes exact `total`, and sorts newest-first.
//!   Pass 2 extracts bounded snippets and Unicode highlight `spans` only for the top `top` hits.
//! - `SearchCatalog`: Complete-corpus metadata scanner across the 6 active runtimes (excluding
//!   dormant `kimi`) with no 200-session ceiling.
//! - `SearchService`: Dedicated background warmer/reconciler for `corral-rs serve` (fast Stage-1
//!   warm from `sidebar-snapshot.json` + SQLite restore, Stage-2 complete corpus expansion, and
//!   Stage-3 incremental signature reconciliation). Queries never block on background refreshes.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use seshkit_core::models::ConversationMessage;
use seshkit_core::parsers::{parser_by_id, registered_parsers, ScanOptions};

use crate::paths::{home_dir, search_index_db_path, sidebar_snapshot_path};
use crate::search::{
    build_fulltext_snippet_and_spans, is_active_search_runtime, split_terms,
    text_contains_all_terms, text_contains_term, FulltextLine, FulltextSessionMatch,
    ACTIVE_SEARCH_RUNTIMES,
};
use crate::snapshot::{SidebarSnapshot, SnapshotSession};

/// Bump whenever line-cleaning rules or serialized entry schema change.
pub const SEARCH_ENTRY_FORMAT_VERSION: i64 = 1;
const DEFAULT_CACHE_MAX_MB: u64 = 128;
const MIN_CACHE_MAX_MB: u64 = 16;
const MAX_MESSAGE_BYTES: usize = 128 * 1024;
const COMPLETE_CATALOG_INITIAL_LIMIT: usize = 100_000;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 2000;
const SQLITE_INIT_RETRIES: usize = 6;
const WARM_INDEX_WORKERS: usize = 2;

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Returns whether persistent search caching is enabled (`CORRAL_CACHE=0` / `SC_CACHE=0` disables it).
pub fn search_cache_enabled() -> bool {
    for key in ["CORRAL_CACHE", "SC_CACHE"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if trimmed == "0"
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("off")
            {
                return false;
            }
        }
    }
    true
}

fn search_cache_max_bytes() -> u64 {
    let mb = std::env::var("CORRAL_CACHE_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CACHE_MAX_MB)
        .max(MIN_CACHE_MAX_MB);
    mb.saturating_mul(1024 * 1024)
}

/// A cleaned, indexable conversation message line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexedLine {
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_index: Option<usize>,
}

const COMPACT_BLOB_MAGIC: &[u8; 4] = b"CB01";
const BLOOM_WORDS: usize = 32; // 2,048 bits (256 bytes per session)
const BLOOM_BYTES: usize = BLOOM_WORDS * 8;

#[inline]
fn bloom_set_hash(bloom: &mut [u64; BLOOM_WORDS], h: u64) {
    let bit1 = (h & 2047) as usize;
    let bit2 = ((h >> 16) & 2047) as usize;
    bloom[bit1 >> 6] |= 1u64 << (bit1 & 63);
    bloom[bit2 >> 6] |= 1u64 << (bit2 & 63);
}

#[inline]
fn mix_u64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn feed_lowercased_bloom(text: &str, bloom: &mut [u64; BLOOM_WORDS]) {
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        for lc in ch.to_lowercase() {
            if lc.is_whitespace() {
                prev = None;
                continue;
            }
            let code = lc as u64;
            bloom_set_hash(bloom, mix_u64(code ^ 0x517c_c1b7_2722_0a95));
            if let Some(p) = prev {
                let pair = ((p as u64) << 32) | code;
                bloom_set_hash(bloom, mix_u64(pair ^ 0x9e37_79b9_7f4a_7c15));
            }
            prev = Some(lc);
        }
    }
}

/// Builds the required 2,048-bit Bloom mask for an already-lowercased non-whitespace query term.
pub(crate) fn bloom_mask_for_term(lower_term: &str) -> [u64; BLOOM_WORDS] {
    let mut mask = [0u64; BLOOM_WORDS];
    let mut prev: Option<char> = None;
    for lc in lower_term.chars() {
        if lc.is_whitespace() {
            prev = None;
            continue;
        }
        let code = lc as u64;
        bloom_set_hash(&mut mask, mix_u64(code ^ 0x517c_c1b7_2722_0a95));
        if let Some(p) = prev {
            let pair = ((p as u64) << 32) | code;
            bloom_set_hash(&mut mask, mix_u64(pair ^ 0x9e37_79b9_7f4a_7c15));
        }
        prev = Some(lc);
    }
    mask
}

#[inline]
fn bloom_contains_mask(bloom: &[u64; BLOOM_WORDS], mask: &[u64; BLOOM_WORDS]) -> bool {
    for i in 0..BLOOM_WORDS {
        if (bloom[i] & mask[i]) != mask[i] {
            return false;
        }
    }
    true
}

fn encode_compact_cache_blob(bloom: &[u64; BLOOM_WORDS], zlib_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + BLOOM_BYTES + zlib_payload.len());
    out.extend_from_slice(COMPACT_BLOB_MAGIC);
    for &word in bloom {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(zlib_payload);
    out
}

fn decode_compact_cache_blob(blob: &[u8]) -> Option<([u64; BLOOM_WORDS], &[u8])> {
    if blob.len() < 4 + BLOOM_BYTES || &blob[..4] != COMPACT_BLOB_MAGIC {
        return None;
    }
    let mut bloom = [0u64; BLOOM_WORDS];
    for (i, chunk) in blob[4..4 + BLOOM_BYTES]
        .as_chunks::<8>()
        .0
        .iter()
        .enumerate()
    {
        bloom[i] = u64::from_le_bytes(*chunk);
    }
    Some((bloom, &blob[4 + BLOOM_BYTES..]))
}

/// Compact in-memory indexed representation of one session's conversation body:
/// keeps only a 256-byte Unicode character/bigram Bloom filter + compressed zlib payload
/// instead of uncompressed `Vec<IndexedLine>` + duplicate lowercased fulltext (~80% RAM reduction).
#[derive(Clone, Debug)]
pub struct IndexedEntry {
    pub signature: String,
    bloom: [u64; BLOOM_WORDS],
    compressed_lines: Box<[u8]>,
}

impl IndexedEntry {
    pub fn from_lines(signature: String, lines: Vec<IndexedLine>) -> Self {
        let compressed = compress_lines(&lines).unwrap_or_default();
        Self::from_lines_and_zlib(signature, &lines, compressed)
    }

    pub(crate) fn from_lines_and_zlib(
        signature: String,
        lines: &[IndexedLine],
        zlib_payload: Vec<u8>,
    ) -> Self {
        let mut bloom = [0u64; BLOOM_WORDS];
        for line in lines {
            feed_lowercased_bloom(&line.text, &mut bloom);
        }
        Self {
            signature,
            bloom,
            compressed_lines: zlib_payload.into_boxed_slice(),
        }
    }

    pub(crate) fn from_cache_blob(signature: String, blob: &[u8]) -> Option<Self> {
        if let Some((bloom, zlib_slice)) = decode_compact_cache_blob(blob) {
            return Some(Self {
                signature,
                bloom,
                compressed_lines: zlib_slice.to_vec().into_boxed_slice(),
            });
        }
        // Backward-compatible path for raw v1 zlib payloads already in search-index.sqlite3:
        // decode once to compute the 256-byte Bloom filter, then retain only compressed bytes.
        let lines = decompress_lines(blob)?;
        Some(Self::from_lines_and_zlib(signature, &lines, blob.to_vec()))
    }

    pub(crate) fn to_cache_blob(&self) -> Vec<u8> {
        encode_compact_cache_blob(&self.bloom, &self.compressed_lines)
    }

    #[inline]
    pub fn may_contain_term_mask(&self, mask: &[u64; BLOOM_WORDS]) -> bool {
        bloom_contains_mask(&self.bloom, mask)
    }

    pub fn decode_lines(&self) -> Vec<IndexedLine> {
        if self.compressed_lines.is_empty() {
            return Vec::new();
        }
        decompress_lines(&self.compressed_lines).unwrap_or_default()
    }
}

/// Full-text search result including exact total match count before `top` truncation.
#[derive(Clone, Debug)]
pub struct FulltextSearchOutcome {
    pub total: usize,
    pub matches: Vec<(SnapshotSession, FulltextSessionMatch)>,
}

/// Returned when `SearchService` is running in daemon mode and initial warm-up has not
/// produced its first complete snapshot yet.
#[derive(Clone, Debug)]
pub struct SearchNotReady;

/// Computes an incremental freshness signature for a session.
///
/// - File-backed runtimes (`claude`, `codex`, `pi`, JSONL `antigravity`): stats the file for
///   `(dev, ino, size, mtime_sec, mtime_nsec)` so writes between catalog scans and same-size
///   replacements are detected immediately.
/// - Shared-DB runtimes (`opencode`, `cursor`, non-JSONL `antigravity`): uses per-session
///   metadata (`size_bytes`, `file_mtime`, `effective_mtime`) so unrelated DB writes do not
///   invalidate every conversation.
pub fn compute_session_signature(
    runtime: &str,
    id: &str,
    path: &str,
    size_bytes: u64,
    file_mtime: f64,
    effective_mtime: f64,
) -> String {
    let is_file_backed = matches!(runtime, "claude" | "codex" | "pi")
        || (runtime == "antigravity" && path.ends_with(".jsonl"));

    if is_file_backed && !path.is_empty() {
        if let Ok(meta) = std::fs::metadata(path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                return format!(
                    "f:{}:{}:{}:{}:{}:{}",
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    id
                );
            }
            #[cfg(not(unix))]
            {
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                return format!("f:{}:{}:{}", meta.len(), mtime_ms, id);
            }
        }
    }

    format!(
        "db:{}:{}:{}:{}:{}",
        runtime,
        id,
        size_bytes,
        (file_mtime * 1000.0).round() as i64,
        (effective_mtime * 1000.0).round() as i64
    )
}

pub fn signature_for_snapshot_session(s: &SnapshotSession) -> String {
    compute_session_signature(
        &s.source,
        &s.id,
        &s.path,
        s.size_bytes,
        s.file_mtime,
        s.effective_mtime(),
    )
}

/// Cleans Markdown structural noise (fences, horizontal rules, table separator lines)
/// and collapses whitespace so search snippets stay compact and readable without regex overhead.
pub fn clean_message_text(raw: &str) -> String {
    let bounded = if raw.len() > MAX_MESSAGE_BYTES {
        let mut end = MAX_MESSAGE_BYTES;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        &raw[..end]
    } else {
        raw
    };

    let mut out = String::with_capacity(bounded.len().min(4096));
    for raw_line in bounded.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_markdown_noise_line(trimmed) {
            continue;
        }
        let cleaned = strip_markdown_line_prefix(trimmed);
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        let mut prev_space = false;
        for ch in cleaned.chars() {
            if ch.is_control() && ch != '\t' {
                continue;
            }
            if ch == '\t' || ch == ' ' {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(ch);
                prev_space = false;
            }
        }
    }
    out.trim().to_string()
}

fn is_markdown_noise_line(trimmed: &str) -> bool {
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        return true;
    }
    // Horizontal rules: --- / *** / ___
    if trimmed.len() >= 3
        && trimmed
            .bytes()
            .all(|b| b == b'-' || b == b'*' || b == b'_' || b == b' ')
        && trimmed.bytes().filter(|&b| b != b' ').count() >= 3
    {
        return true;
    }
    // Markdown table divider: | --- | :---: |
    if trimmed.contains('-')
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':' | b' '))
        && trimmed.bytes().filter(|&b| b == b'-').count() >= 3
    {
        return true;
    }
    false
}

fn strip_markdown_line_prefix(mut line: &str) -> &str {
    // Strip heading prefix `# ...`
    if line.starts_with('#') {
        let hashes = line.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            if let Some(rest) = line.get(hashes..) {
                if rest.starts_with(' ') {
                    line = rest.trim_start();
                }
            }
        }
    }
    // Strip blockquote `> `
    while let Some(rest) = line.strip_prefix('>') {
        line = rest.trim_start();
    }
    // Strip unordered list marker `- ` / `* ` / `+ ` and optional task checkbox `[ ] ` / `[x] `
    if let Some(rest) = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))
    {
        line = rest.trim_start();
        if let Some(after_box) = line
            .strip_prefix("[ ] ")
            .or_else(|| line.strip_prefix("[x] "))
            .or_else(|| line.strip_prefix("[X] "))
        {
            line = after_box.trim_start();
        }
    }
    line
}

pub fn build_indexed_lines(messages: &[ConversationMessage]) -> Vec<IndexedLine> {
    let mut lines = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        let cleaned = clean_message_text(&msg.text);
        if cleaned.is_empty() {
            continue;
        }
        lines.push(IndexedLine {
            role: msg.role.to_string(),
            text: cleaned,
            ts: msg.timestamp,
            msg_index: Some(idx + 1),
        });
    }
    lines
}

fn compress_lines(lines: &[IndexedLine]) -> Option<Vec<u8>> {
    let raw = serde_json::to_vec(lines).ok()?;
    let mut enc = ZlibEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    enc.write_all(&raw).ok()?;
    enc.finish().ok()
}

fn decompress_lines(payload: &[u8]) -> Option<Vec<IndexedLine>> {
    let mut dec = ZlibDecoder::new(payload);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// SQLite WAL persistent store for compressed derived search entries.
#[derive(Clone, Debug)]
pub struct SearchCacheDb {
    path: PathBuf,
}

impl SearchCacheDb {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_store() -> Self {
        Self::new(search_index_db_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_ro(&self) -> Option<Connection> {
        if !search_cache_enabled() || !self.path.exists() {
            return None;
        }
        crate::attention_signals::open_sqlite_ro(&self.path, false)
    }

    fn with_rw_conn<T>(&self, f: impl FnOnce(&Connection) -> T) -> Option<T> {
        if !search_cache_enabled() {
            return None;
        }
        #[cfg(not(unix))]
        {
            let conn = self.open_rw()?;
            Some(f(&conn))
        }

        #[cfg(unix)]
        {
            if self.path.starts_with(std::env::temp_dir()) {
                let conn = self.open_rw()?;
                return Some(f(&conn));
            }
            use std::os::unix::fs::MetadataExt;
            type SearchConnPool = HashMap<PathBuf, ((u64, u64), Connection)>;
            static POOL: OnceLock<Mutex<SearchConnPool>> = OnceLock::new();

            let pool = POOL.get_or_init(|| Mutex::new(HashMap::new()));
            let cur_id = std::fs::metadata(&self.path)
                .ok()
                .map(|m| (m.dev(), m.ino()));
            let reused = {
                let mut guard = pool.lock().unwrap_or_else(|e| e.into_inner());
                match (cur_id, guard.remove(&self.path)) {
                    (Some(cid), Some((pid, conn))) if cid == pid => Some(conn),
                    _ => None,
                }
            };
            let conn = match reused {
                Some(c) => c,
                None => self.open_rw()?,
            };
            let out = f(&conn);
            if let Ok(meta) = std::fs::metadata(&self.path) {
                let id = (meta.dev(), meta.ino());
                let mut guard = pool.lock().unwrap_or_else(|e| e.into_inner());
                if guard.len() >= 4 && !guard.contains_key(&self.path) {
                    guard.clear();
                }
                guard.insert(self.path.clone(), (id, conn));
            }
            Some(out)
        }
    }

    fn open_rw(&self) -> Option<Connection> {
        if !search_cache_enabled() {
            return None;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        for attempt in 0..SQLITE_INIT_RETRIES {
            let Ok(conn) = Connection::open_with_flags(
                &self.path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) else {
                return None;
            };
            let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap_or_default();
            if !mode.eq_ignore_ascii_case("wal") {
                let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
            }
            let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");

            let has_table: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='search_entries'",
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if has_table {
                return Some(conn);
            }

            let ddl = "
                BEGIN IMMEDIATE;
                CREATE TABLE IF NOT EXISTS search_entries (
                    session_key TEXT PRIMARY KEY,
                    signature TEXT NOT NULL,
                    format_version INTEGER NOT NULL,
                    payload BLOB NOT NULL,
                    byte_size INTEGER NOT NULL,
                    accessed_at REAL NOT NULL
                );
                CREATE INDEX IF NOT EXISTS search_entries_lru
                    ON search_entries(accessed_at);
                COMMIT;
            ";
            match conn.execute_batch(ddl) {
                Ok(()) => return Some(conn),
                Err(_) if attempt + 1 < SQLITE_INIT_RETRIES => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    std::thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
                }
                Err(_) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    return None;
                }
            }
        }
        None
    }

    /// Reads persisted entries matching exact `(session_key, signature, format_version)`.
    /// Degrades silently to partial/empty results on corruption or lock errors.
    pub fn get_matching_entries(
        &self,
        expected_sigs: &HashMap<String, String>,
    ) -> HashMap<String, Arc<IndexedEntry>> {
        let mut out = HashMap::new();
        if expected_sigs.is_empty() {
            return out;
        }
        let Some(conn) = self.open_ro() else {
            return out;
        };

        let keys: Vec<&String> = expected_sigs.keys().collect();
        for chunk in keys.chunks(400) {
            let placeholders: String = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT session_key, signature, payload FROM search_entries \
                 WHERE format_version = ?1 AND session_key IN ({placeholders})"
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            let mut bind_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind_vals.push(rusqlite::types::Value::Integer(SEARCH_ENTRY_FORMAT_VERSION));
            for k in chunk {
                bind_vals.push(rusqlite::types::Value::Text((*k).clone()));
            }
            let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(bind_vals), |r| {
                let k: String = r.get(0)?;
                let sig: String = r.get(1)?;
                let blob: Vec<u8> = r.get(2)?;
                Ok((k, sig, blob))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (key, sig, blob) = row;
                if expected_sigs.get(&key).is_some_and(|want| want == &sig) {
                    if let Some(entry) = IndexedEntry::from_cache_blob(sig, &blob) {
                        out.insert(key, Arc::new(entry));
                    }
                }
            }
        }
        out
    }

    /// Batch-writes prepared entries in a single `BEGIN IMMEDIATE` transaction and enforces
    /// the bounded LRU byte budget.
    pub fn put_entries(&self, rows: &[(String, String, Vec<u8>)]) {
        if rows.is_empty() {
            return;
        }
        let _ = self.with_rw_conn(|conn| {
            let now = now_unix_f64();
            let tx_ok = (|| -> rusqlite::Result<()> {
                conn.execute_batch("BEGIN IMMEDIATE;")?;
                {
                    let mut stmt = conn.prepare_cached(
                        "INSERT OR REPLACE INTO search_entries \
                         (session_key, signature, format_version, payload, byte_size, accessed_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?;
                    for (key, sig, blob) in rows {
                        stmt.execute(params![
                            key,
                            sig,
                            SEARCH_ENTRY_FORMAT_VERSION,
                            blob,
                            blob.len() as i64,
                            now
                        ])?;
                    }
                }
                // Enforce bounded byte budget via LRU eviction if exceeded.
                let total_bytes: i64 = conn
                    .query_row(
                        "SELECT COALESCE(SUM(byte_size), 0) FROM search_entries",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let max_bytes = search_cache_max_bytes() as i64;
                if total_bytes > max_bytes {
                    let target_bytes = (max_bytes * 4) / 5;
                    let mut excess = total_bytes - target_bytes;
                    let mut to_delete: Vec<String> = Vec::new();
                    {
                        let mut lru = conn.prepare(
                            "SELECT session_key, byte_size FROM search_entries ORDER BY accessed_at ASC",
                        )?;
                        let iter = lru.query_map([], |r| {
                            let k: String = r.get(0)?;
                            let sz: i64 = r.get(1)?;
                            Ok((k, sz))
                        })?;
                        for item in iter.flatten() {
                            if excess <= 0 {
                                break;
                            }
                            to_delete.push(item.0);
                            excess -= item.1.max(1);
                        }
                    }
                    if !to_delete.is_empty() {
                        let mut del = conn
                            .prepare_cached("DELETE FROM search_entries WHERE session_key = ?1")?;
                        for k in &to_delete {
                            let _ = del.execute(params![k]);
                        }
                    }
                }
                conn.execute_batch("COMMIT;")?;
                Ok(())
            })();

            if tx_ok.is_err() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
        });
    }
}

/// Scans the complete eligible session metadata catalog across the 6 active runtimes
/// (excluding dormant `kimi`), widening automatically if any runtime hits the requested limit.
pub fn scan_complete_catalog(
    home: &Path,
    runtime_filter: Option<&[String]>,
) -> Vec<SnapshotSession> {
    let allowed: HashSet<String> = match runtime_filter {
        Some(rts) => rts
            .iter()
            .filter(|r| is_active_search_runtime(r))
            .cloned()
            .collect(),
        None => ACTIVE_SEARCH_RUNTIMES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    if allowed.is_empty() {
        return Vec::new();
    }

    let parsers: Vec<_> = registered_parsers()
        .into_iter()
        .filter(|p| allowed.contains(p.id()))
        .collect();

    let mut sessions: Vec<SnapshotSession> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(parsers.len());
        for parser in parsers {
            handles.push(scope.spawn(move || {
                let mut limit = COMPLETE_CATALOG_INITIAL_LIMIT;
                loop {
                    let opts = ScanOptions {
                        limit,
                        include_missing_cwd: true,
                        home: home.to_path_buf(),
                    };
                    let scanned = match parser.scan_projected(&opts, false) {
                        Ok(list) => list,
                        Err(_) => return Vec::new(),
                    };
                    if scanned.len() < limit || limit >= 1_000_000 {
                        return scanned
                            .into_iter()
                            .map(|info| SnapshotSession::from_seshkit(info, None, None))
                            .collect::<Vec<_>>();
                    }
                    limit = limit.saturating_mul(4);
                }
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            if let Ok(part) = h.join() {
                all.extend(part);
            }
        }
        all
    });

    sessions.sort_by(|a, b| {
        b.effective_mtime()
            .total_cmp(&a.effective_mtime())
            .then_with(|| a.key().cmp(&b.key()))
    });
    dedup_sessions(&mut sessions);
    sessions
}

fn dedup_sessions(sessions: &mut Vec<SnapshotSession>) {
    let mut seen = HashSet::with_capacity(sessions.len());
    sessions.retain(|s| seen.insert(s.key()));
}

/// Merges fresh live/sidebar sessions on top of a complete catalog snapshot so
/// live/hosted/provisional sessions and fresh timestamps always win.
pub fn merge_catalog_with_overlay(
    catalog: &[SnapshotSession],
    overlay: &[SnapshotSession],
) -> Vec<SnapshotSession> {
    if overlay.is_empty() {
        return catalog.to_vec();
    }
    if catalog.is_empty() {
        return overlay.to_vec();
    }
    let mut by_key: HashMap<String, SnapshotSession> =
        HashMap::with_capacity(catalog.len() + overlay.len());
    for s in catalog {
        by_key.insert(s.key(), s.clone());
    }
    for s in overlay {
        by_key.insert(s.key(), s.clone());
    }
    let mut merged: Vec<SnapshotSession> = by_key.into_values().collect();
    merged.sort_by(|a, b| {
        b.effective_mtime()
            .total_cmp(&a.effective_mtime())
            .then_with(|| a.key().cmp(&b.key()))
    });
    merged
}

/// Immutable indexed snapshot served lock-free to concurrent search queries.
#[derive(Clone, Debug, Default)]
pub struct SearchSnapshot {
    pub catalog: Vec<SnapshotSession>,
    pub entries: HashMap<String, Arc<IndexedEntry>>,
    pub updated_at: f64,
}

impl SearchSnapshot {
    /// Two-pass in-memory full-text search (page starting at `offset = 0`):
    /// - Pass 1 checks literal whitespace-AND terms against current metadata + pre-lowercased
    ///   body blobs, records exact `total`, and sorts newest-first.
    /// - Pass 2 extracts bounded snippets and Unicode highlight spans only for the top `top` hits.
    pub fn search(
        &self,
        sessions: &[SnapshotSession],
        query: &str,
        runtime_filter: Option<&[String]>,
        top: usize,
        max_lines_per_session: usize,
        titles_map: &HashMap<String, String>,
    ) -> FulltextSearchOutcome {
        self.search_page(
            sessions,
            query,
            runtime_filter,
            0,
            top,
            max_lines_per_session,
            titles_map,
        )
    }

    /// Paginated two-pass in-memory full-text search starting at `offset` (0-based).
    /// Pass 1 computes exact `total` and sorts newest-first; Pass 2 extracts snippets
    /// and highlight spans only for `matched[offset..offset+top]`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_page(
        &self,
        sessions: &[SnapshotSession],
        query: &str,
        runtime_filter: Option<&[String]>,
        offset: usize,
        top: usize,
        max_lines_per_session: usize,
        titles_map: &HashMap<String, String>,
    ) -> FulltextSearchOutcome {
        let terms = split_terms(query);
        if terms.is_empty() || top == 0 || sessions.is_empty() {
            return FulltextSearchOutcome {
                total: 0,
                matches: Vec::new(),
            };
        }

        let max_lines = max_lines_per_session.clamp(1, 20);
        let allowed: Option<HashSet<&str>> = runtime_filter.map(|rts| {
            rts.iter()
                .map(String::as_str)
                .filter(|r| is_active_search_runtime(r))
                .collect()
        });
        if let Some(ref set) = allowed {
            if set.is_empty() {
                return FulltextSearchOutcome {
                    total: 0,
                    matches: Vec::new(),
                };
            }
        }

        // Pass 1: filter across all sessions using metadata + 2,048-bit Bloom prefilter,
        // decompressing compressed body payloads ONLY for the few Bloom-positive candidates.
        let term_masks: Vec<[u64; BLOOM_WORDS]> =
            terms.iter().map(|t| bloom_mask_for_term(t)).collect();
        let mut decoded_cache: HashMap<String, Vec<IndexedLine>> = HashMap::new();
        let mut matched: Vec<(usize, f64, String, String, bool)> = Vec::new();
        for (idx, session) in sessions.iter().enumerate() {
            if !is_active_search_runtime(&session.source) {
                continue;
            }
            if let Some(ref set) = allowed {
                if !set.contains(session.source.as_str()) {
                    continue;
                }
            }
            let key = session.key();
            let title = resolve_display_title(session, titles_map);
            let entry = self.entries.get(&key);

            let mut need_body_terms: Vec<usize> = Vec::new();
            let mut possible = true;
            for (ti, term) in terms.iter().enumerate() {
                if session_meta_contains_term(session, &title, term) {
                    continue;
                }
                match entry {
                    Some(e) if e.may_contain_term_mask(&term_masks[ti]) => {
                        need_body_terms.push(ti);
                    }
                    _ => {
                        possible = false;
                        break;
                    }
                }
            }
            if !possible {
                continue;
            }
            if !need_body_terms.is_empty() {
                let Some(e) = entry else {
                    continue;
                };
                let lines = e.decode_lines();
                let body_ok = need_body_terms.iter().all(|&ti| {
                    let term = &terms[ti];
                    lines.iter().any(|l| text_contains_term(&l.text, term))
                });
                if !body_ok {
                    continue;
                }
                decoded_cache.insert(key.clone(), lines);
            }
            let title_matches = text_contains_all_terms(&title, &terms);
            matched.push((idx, session.effective_mtime(), key, title, title_matches));
        }

        let total = matched.len();
        if total == 0 || offset >= total {
            return FulltextSearchOutcome {
                total,
                matches: Vec::new(),
            };
        }

        // Sort newest-first (exact product contract across Mac ⌘F, iPhone, and TUI Ctrl+F).
        matched.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        let page: Vec<_> = matched.into_iter().skip(offset).take(top).collect();

        // Pass 2: extract snippets and spans only for the requested page of sessions.
        let mut out_matches = Vec::with_capacity(page.len());
        for (idx, mtime, key, title, title_matches) in page {
            let session = &sessions[idx];
            let decoded_lines = decoded_cache
                .remove(&key)
                .or_else(|| self.entries.get(&key).map(|e| e.decode_lines()));
            let (mut total_hits, mut lines) = match decoded_lines {
                Some(ref ls) if !ls.is_empty() => extract_matched_lines(ls, &terms, max_lines),
                _ => (0, Vec::new()),
            };

            if total_hits == 0 {
                let (fallback_role, fallback_src) = choose_meta_fallback(session, &title, &terms);
                let (snippet, spans) = build_fulltext_snippet_and_spans(fallback_src, &terms, 220);
                total_hits = 1;
                lines.push(FulltextLine {
                    role: fallback_role.to_string(),
                    text: snippet,
                    spans,
                    ts: Some(mtime),
                    msg_index: None,
                });
            }

            let mut score = (total_hits.min(20) as i32) * 10;
            if title_matches {
                score += 60;
            }
            if session.live {
                score += 10;
            }

            let ft = FulltextSessionMatch {
                key,
                runtime: session.source.clone(),
                id: session.id.clone(),
                short_id: session.short_id.clone(),
                title,
                cwd: session.cwd.clone(),
                cwd_display: session.cwd_display.clone(),
                mtime,
                total_hits,
                lines,
                score,
            };
            out_matches.push((session.clone(), ft));
        }

        FulltextSearchOutcome {
            total,
            matches: out_matches,
        }
    }

    /// Fast two-pass search over a TUI `FulltextCandidate` slice using pre-indexed
    /// `entries` (falling back to on-disk scan only for candidates not yet indexed).
    pub fn search_candidates(
        &self,
        candidates: &[crate::search::FulltextCandidate],
        query: &str,
        top: usize,
        max_lines_per_session: usize,
        cancel: &AtomicBool,
    ) -> Vec<FulltextSessionMatch> {
        let terms = split_terms(query);
        if terms.is_empty() || top == 0 || candidates.is_empty() || cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let max_lines = max_lines_per_session.clamp(1, 20);
        let mut matches: Vec<FulltextSessionMatch> = Vec::new();
        let mut unindexed: Vec<&crate::search::FulltextCandidate> = Vec::new();

        let term_masks: Vec<[u64; BLOOM_WORDS]> =
            terms.iter().map(|t| bloom_mask_for_term(t)).collect();

        for c in candidates {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if !is_active_search_runtime(&c.runtime) {
                continue;
            }
            let Some(entry) = self.entries.get(&c.key) else {
                unindexed.push(c);
                continue;
            };
            let mut need_body_terms: Vec<usize> = Vec::new();
            let mut possible = true;
            for (ti, term) in terms.iter().enumerate() {
                let meta_hit = text_contains_term(&c.title, term)
                    || text_contains_term(&c.cwd, term)
                    || text_contains_term(&c.id, term)
                    || text_contains_term(&c.first_user_msg, term)
                    || text_contains_term(&c.last_user_msg, term)
                    || text_contains_term(&c.last_agent_msg, term);
                if meta_hit {
                    continue;
                }
                if entry.may_contain_term_mask(&term_masks[ti]) {
                    need_body_terms.push(ti);
                } else {
                    possible = false;
                    break;
                }
            }
            if !possible {
                continue;
            }
            let decoded_lines = entry.decode_lines();
            if !need_body_terms.is_empty() {
                let body_ok = need_body_terms.iter().all(|&ti| {
                    let term = &terms[ti];
                    decoded_lines
                        .iter()
                        .any(|l| text_contains_term(&l.text, term))
                });
                if !body_ok {
                    continue;
                }
            }
            let title_matches = text_contains_all_terms(&c.title, &terms);
            let (mut total_hits, mut lines) =
                extract_matched_lines(&decoded_lines, &terms, max_lines);
            if total_hits == 0 {
                let (role, src) = crate::search::choose_matching_meta_fallback(
                    &[
                        ("title", c.title.as_str()),
                        ("user", c.first_user_msg.as_str()),
                        ("user", c.last_user_msg.as_str()),
                        ("assistant", c.last_agent_msg.as_str()),
                        ("title", c.cwd.as_str()),
                        ("title", c.id.as_str()),
                    ],
                    &terms,
                    c.title.as_str(),
                );
                let (snippet, spans) = build_fulltext_snippet_and_spans(src, &terms, 220);
                total_hits = 1;
                lines.push(FulltextLine {
                    role: role.to_string(),
                    text: snippet,
                    spans,
                    ts: Some(c.mtime),
                    msg_index: None,
                });
            }
            let mut score = (total_hits.min(20) as i32) * 10;
            if title_matches {
                score += 60;
            }
            if c.live {
                score += 10;
            }
            let short_id: String = c.id.chars().take(8).collect();
            matches.push(FulltextSessionMatch {
                key: c.key.clone(),
                runtime: c.runtime.clone(),
                id: c.id.clone(),
                short_id,
                title: c.title.clone(),
                cwd: c.cwd.clone(),
                cwd_display: c.cwd.clone(),
                mtime: c.mtime,
                total_hits,
                lines,
                score,
            });
        }

        // Only scan unindexed candidates (typically 0-1 brand-new sessions).
        for c in unindexed {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if let Some(m) = crate::search::search_one_candidate(c, &terms, max_lines, cancel) {
                matches.push(m);
            }
        }

        matches.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.total_hits.cmp(&a.total_hits))
                .then_with(|| b.mtime.total_cmp(&a.mtime))
                .then_with(|| a.key.cmp(&b.key))
        });
        matches.truncate(top);
        matches
    }
}

fn resolve_display_title(s: &SnapshotSession, titles_map: &HashMap<String, String>) -> String {
    let key = s.key();
    if let Some(gen) = titles_map.get(&key).filter(|t| !t.trim().is_empty()) {
        return gen.clone();
    }
    if let Some(nat) = s.native_title.as_deref().filter(|t| !t.trim().is_empty()) {
        return nat.to_string();
    }
    s.fallback_title.clone()
}

fn session_meta_contains_term(s: &SnapshotSession, title: &str, term: &str) -> bool {
    text_contains_term(title, term)
        || text_contains_term(&s.fallback_title, term)
        || s.native_title
            .as_deref()
            .is_some_and(|nt| text_contains_term(nt, term))
        || text_contains_term(&s.cwd, term)
        || text_contains_term(&s.cwd_display, term)
        || text_contains_term(&s.id, term)
        || text_contains_term(&s.first_user_msg, term)
        || text_contains_term(&s.last_user_msg, term)
        || text_contains_term(&s.last_agent_msg, term)
}

fn choose_meta_fallback<'a>(
    s: &'a SnapshotSession,
    title: &'a str,
    terms: &[String],
) -> (&'static str, &'a str) {
    let default_title = if !title.is_empty() {
        title
    } else {
        s.cwd_display.as_str()
    };
    crate::search::choose_matching_meta_fallback(
        &[
            ("title", title),
            ("user", s.first_user_msg.as_str()),
            ("user", s.last_user_msg.as_str()),
            ("assistant", s.last_agent_msg.as_str()),
            ("title", s.cwd_display.as_str()),
            ("title", s.cwd.as_str()),
            ("title", s.fallback_title.as_str()),
            ("title", s.native_title.as_deref().unwrap_or("")),
            ("title", s.id.as_str()),
        ],
        terms,
        default_title,
    )
}

fn extract_matched_lines(
    indexed_lines: &[IndexedLine],
    terms: &[String],
    max_lines: usize,
) -> (usize, Vec<FulltextLine>) {
    let mut total_hits = 0usize;
    let mut lines = Vec::new();

    for line in indexed_lines {
        if text_contains_all_terms(&line.text, terms) {
            total_hits += 1;
            if lines.len() < max_lines {
                let (snippet, spans) = build_fulltext_snippet_and_spans(&line.text, terms, 220);
                lines.push(FulltextLine {
                    role: line.role.clone(),
                    text: snippet,
                    spans,
                    ts: line.ts,
                    msg_index: line.msg_index,
                });
            }
        }
    }

    // If a multi-term query matched across separate messages (or title + body),
    // surface lines containing any query term so real body context is still highlighted.
    if total_hits == 0 && terms.len() > 1 {
        for line in indexed_lines {
            if terms.iter().any(|t| text_contains_term(&line.text, t)) {
                total_hits += 1;
                if lines.len() < max_lines {
                    let (snippet, spans) = build_fulltext_snippet_and_spans(&line.text, terms, 220);
                    lines.push(FulltextLine {
                        role: line.role.clone(),
                        text: snippet,
                        spans,
                        ts: line.ts,
                        msg_index: line.msg_index,
                    });
                }
            }
        }
    }

    (total_hits, lines)
}

fn snapshot_session_to_seshkit(s: &SnapshotSession) -> seshkit_core::models::SessionInfo {
    seshkit_core::models::SessionInfo {
        source: s.source.clone(),
        id: s.id.clone(),
        short_id: s.short_id.clone(),
        path: s.path.clone(),
        cwd: s.cwd.clone(),
        cwd_display: s.cwd_display.clone(),
        mtime: s.mtime,
        display_time: s.display_time.clone(),
        time_source: s.time_source.clone(),
        event_time: s.event_time,
        file_mtime: s.file_mtime,
        size_bytes: s.size_bytes,
        size_kb: s.size_kb,
        native_title: s.native_title.clone(),
        fallback_title: s.fallback_title.clone(),
        status_tag: s.status_tag.clone(),
        completion_id: s.completion_id.clone(),
        terminal_error_kind: s.terminal_error_kind.clone(),
        terminal_error_retryable: s.terminal_error_retryable,
        superseded_by: s.superseded_by.clone(),
        live: s.live,
        pid: s.pid,
        pid_started_at: s.pid_started_at,
        first_user_msg: s.first_user_msg.clone(),
        last_user_msg: s.last_user_msg.clone(),
        last_agent_msg: s.last_agent_msg.clone(),
        last_msg_role: s.last_msg_role.clone(),
        loop_count: s.loop_count,
    }
}

/// Parses one session's conversation through `seshkit-core` and builds an `IndexedEntry`
/// alongside its compressed SQLite payload. Returns `None` on transient parser errors so
/// failures are not persisted as empty successes.
fn parse_session_entry(
    session: &SnapshotSession,
    signature: String,
) -> Option<(IndexedEntry, Vec<u8>)> {
    if session.path.is_empty() || !is_active_search_runtime(&session.source) {
        return None;
    }
    let conv = if let Some(parser) = parser_by_id(&session.source) {
        let info = snapshot_session_to_seshkit(session);
        parser.load_conversation(&info, false).ok()?
    } else {
        seshkit_core::commands::read_history(&session.source, &session.id, &session.path, false)
            .ok()?
    };

    let lines = build_indexed_lines(&conv);
    let zlib_bytes = compress_lines(&lines)?;
    let entry = IndexedEntry::from_lines_and_zlib(signature, &lines, zlib_bytes);
    let cache_blob = entry.to_cache_blob();
    Some((entry, cache_blob))
}

/// Refreshes entries for `sessions` against `previous` + `cache_db`, parsing only missing or
/// changed conversations with bounded worker parallelism (`WARM_INDEX_WORKERS`).
pub fn refresh_entries_incremental(
    sessions: &[SnapshotSession],
    previous: &HashMap<String, Arc<IndexedEntry>>,
    cache_db: &SearchCacheDb,
    stop: Option<&AtomicBool>,
) -> (HashMap<String, Arc<IndexedEntry>>, usize) {
    let mut fresh: HashMap<String, Arc<IndexedEntry>> = HashMap::with_capacity(sessions.len());
    let mut need_cache_lookup: HashMap<String, String> = HashMap::new();
    let mut sig_by_key: HashMap<String, String> = HashMap::with_capacity(sessions.len());

    for s in sessions {
        if !is_active_search_runtime(&s.source) {
            continue;
        }
        let key = s.key();
        let sig = signature_for_snapshot_session(s);
        if let Some(existing) = previous.get(&key) {
            if existing.signature == sig {
                fresh.insert(key, Arc::clone(existing));
                continue;
            }
        }
        need_cache_lookup.insert(key.clone(), sig.clone());
        sig_by_key.insert(key, sig);
    }

    if need_cache_lookup.is_empty() {
        return (fresh, 0);
    }

    let restored = cache_db.get_matching_entries(&need_cache_lookup);
    for (k, entry) in restored {
        fresh.insert(k, entry);
    }

    let to_parse: Vec<(&SnapshotSession, String)> = sessions
        .iter()
        .filter_map(|s| {
            let key = s.key();
            if fresh.contains_key(&key) {
                return None;
            }
            let sig = sig_by_key.get(&key)?.clone();
            Some((s, sig))
        })
        .collect();

    if to_parse.is_empty() {
        return (fresh, 0);
    }

    let parsed_count = to_parse.len();
    let workers = WARM_INDEX_WORKERS.min(to_parse.len()).max(1);
    let next_idx = AtomicUsize::new(0);
    let results: Vec<(String, String, Arc<IndexedEntry>, Vec<u8>)> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let to_parse_ref = &to_parse;
            let next_ref = &next_idx;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    if stop.is_some_and(|f| f.load(Ordering::Relaxed)) {
                        break;
                    }
                    let i = next_ref.fetch_add(1, Ordering::Relaxed);
                    if i >= to_parse_ref.len() {
                        break;
                    }
                    let (session, sig) = &to_parse_ref[i];
                    if let Some((entry, compressed)) = parse_session_entry(session, sig.clone()) {
                        local.push((session.key(), sig.clone(), Arc::new(entry), compressed));
                    }
                }
                local
            }));
        }
        let mut combined = Vec::new();
        for h in handles {
            if let Ok(part) = h.join() {
                combined.extend(part);
            }
        }
        combined
    });

    let mut writes: Vec<(String, String, Vec<u8>)> = Vec::with_capacity(results.len());
    for (key, sig, entry, compressed) in results {
        fresh.insert(key.clone(), entry);
        writes.push((key, sig, compressed));
    }

    if !writes.is_empty() {
        cache_db.put_entries(&writes);
    }

    (fresh, parsed_count)
}

/// Dedicated background search index & complete-catalog service owned by `corral-rs serve`.
pub struct SearchService {
    snapshot: Arc<RwLock<Arc<SearchSnapshot>>>,
    ready: Arc<AtomicBool>,
    catalog_complete: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    refresh_signal: Arc<(Mutex<bool>, Condvar)>,
    home: PathBuf,
    cache_db: SearchCacheDb,
}

static GLOBAL_SEARCH_SERVICE: OnceLock<SearchService> = OnceLock::new();

pub fn global_search_service() -> &'static SearchService {
    GLOBAL_SEARCH_SERVICE
        .get_or_init(|| SearchService::new(home_dir(), SearchCacheDb::default_store()))
}

impl SearchService {
    pub fn new(home: PathBuf, cache_db: SearchCacheDb) -> Self {
        Self {
            snapshot: Arc::new(RwLock::new(Arc::new(SearchSnapshot::default()))),
            ready: Arc::new(AtomicBool::new(false)),
            catalog_complete: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicBool::new(false)),
            refresh_signal: Arc::new((Mutex::new(false), Condvar::new())),
            home,
            cache_db,
        }
    }

    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn is_catalog_complete(&self) -> bool {
        self.catalog_complete.load(Ordering::Acquire)
    }

    /// Returns a lock-free clone of the latest immutable `SearchSnapshot`.
    pub fn snapshot(&self) -> Arc<SearchSnapshot> {
        self.snapshot
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|_| Arc::new(SearchSnapshot::default()))
    }

    /// Wakes the background reconciler promptly (e.g. after `corral-daemon` refreshes `sidebar-snapshot.json`).
    pub fn notify_snapshot_updated(&self) {
        let (lock, cvar) = &*self.refresh_signal;
        if let Ok(mut pending) = lock.lock() {
            *pending = true;
            cvar.notify_one();
        }
    }

    fn publish(&self, snap: SearchSnapshot, mark_ready: bool, mark_complete: bool) {
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = Arc::new(snap);
        }
        if mark_ready {
            self.ready.store(true, Ordering::Release);
        }
        if mark_complete {
            self.catalog_complete.store(true, Ordering::Release);
        }
    }

    /// Starts the dedicated low-priority background warmer and incremental reconciler thread.
    /// Safe to call multiple times; only the first call spawns the worker.
    pub fn start_background(&self, stop: Arc<AtomicBool>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let snapshot_lock = Arc::clone(&self.snapshot);
        let ready_flag = Arc::clone(&self.ready);
        let complete_flag = Arc::clone(&self.catalog_complete);
        let signal = Arc::clone(&self.refresh_signal);
        let home = self.home.clone();
        let cache_db = self.cache_db.clone();

        let _ = std::thread::Builder::new()
            .name("corral-search-index".into())
            .spawn(move || {
                // Brief startup defer so initial `sessions.list` stays uncontended.
                for _ in 0..5 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }

                // Stage 1: Fast warm from existing sidebar snapshot + SQLite derived cache.
                let mut current_catalog = load_seed_sessions(&home);
                let mut current_entries: HashMap<String, Arc<IndexedEntry>> = HashMap::new();
                if !current_catalog.is_empty() && !stop.load(Ordering::Relaxed) {
                    let (entries, _) = refresh_entries_incremental(
                        &current_catalog,
                        &current_entries,
                        &cache_db,
                        Some(&stop),
                    );
                    current_entries = entries;
                    if let Ok(mut guard) = snapshot_lock.write() {
                        *guard = Arc::new(SearchSnapshot {
                            catalog: current_catalog.clone(),
                            entries: current_entries.clone(),
                            updated_at: now_unix_f64(),
                        });
                    }
                    ready_flag.store(true, Ordering::Release);
                }

                // Stage 2: Expand to complete metadata catalog (no 200-session ceiling)
                // and index missing entries in incremental batches so partial progress publishes cleanly.
                if !stop.load(Ordering::Relaxed) {
                    let full_catalog = scan_complete_catalog(&home, None);
                    if !full_catalog.is_empty() {
                        current_catalog =
                            merge_catalog_with_overlay(&full_catalog, &current_catalog);
                    }
                    // Publish complete metadata catalog immediately while body index warms.
                    if let Ok(mut guard) = snapshot_lock.write() {
                        *guard = Arc::new(SearchSnapshot {
                            catalog: current_catalog.clone(),
                            entries: current_entries.clone(),
                            updated_at: now_unix_f64(),
                        });
                    }
                    ready_flag.store(true, Ordering::Release);

                    // Index in chunks of 128 so first-ever cold builds publish incrementally
                    // and flush to SQLite frequently.
                    for chunk in current_catalog.chunks(128) {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let (chunk_entries, parsed) = refresh_entries_incremental(
                            chunk,
                            &current_entries,
                            &cache_db,
                            Some(&stop),
                        );
                        for (k, v) in chunk_entries {
                            current_entries.insert(k, v);
                        }
                        if parsed > 0 {
                            if let Ok(mut guard) = snapshot_lock.write() {
                                *guard = Arc::new(SearchSnapshot {
                                    catalog: current_catalog.clone(),
                                    entries: current_entries.clone(),
                                    updated_at: now_unix_f64(),
                                });
                            }
                        }
                    }

                    if let Ok(mut guard) = snapshot_lock.write() {
                        *guard = Arc::new(SearchSnapshot {
                            catalog: current_catalog.clone(),
                            entries: current_entries.clone(),
                            updated_at: now_unix_f64(),
                        });
                    }
                    ready_flag.store(true, Ordering::Release);
                    complete_flag.store(true, Ordering::Release);
                }

                // Stage 3: Incremental signature reconciliation loop.
                let mut last_full_catalog_sync = Instant::now();
                let mut last_snapshot_sig: Option<(u128, u64)> = None;
                let mut failed_sigs: HashMap<String, String> = HashMap::new();
                while !stop.load(Ordering::Relaxed) {
                    let (lock, cvar) = &*signal;
                    if let Ok(mut pending) = lock.lock() {
                        if !*pending {
                            let res = cvar.wait_timeout(pending, Duration::from_secs(15));
                            if let Ok((mut g, _)) = res {
                                *g = false;
                            }
                        } else {
                            *pending = false;
                        }
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }

                    let need_full_catalog =
                        last_full_catalog_sync.elapsed() >= Duration::from_secs(120);
                    let snap_sig = std::fs::metadata(sidebar_snapshot_path()).ok().map(|m| {
                        let mtime = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        (mtime, m.len())
                    });
                    if !need_full_catalog && snap_sig.is_some() && snap_sig == last_snapshot_sig {
                        continue;
                    }
                    last_snapshot_sig = snap_sig;
                    let recent = load_sidebar_snapshot_sessions();
                    let changed_scope: Vec<SnapshotSession> = if need_full_catalog {
                        last_full_catalog_sync = Instant::now();
                        let scanned = scan_complete_catalog(&home, None);
                        if !scanned.is_empty() {
                            current_catalog = merge_catalog_with_overlay(&scanned, &recent);
                        } else if !recent.is_empty() {
                            current_catalog = merge_catalog_with_overlay(&current_catalog, &recent);
                        }
                        current_catalog.clone()
                    } else if !recent.is_empty() {
                        current_catalog = merge_catalog_with_overlay(&current_catalog, &recent);
                        recent
                    } else {
                        continue;
                    };

                    // Fast check: only invoke cache/parse if at least one parseable session's
                    // signature changed (skipping provisional empty-path sessions and already
                    // failed signatures until the backing file changes).
                    let any_dirty = changed_scope.iter().any(|s| {
                        if !is_active_search_runtime(&s.source) || s.path.is_empty() {
                            return false;
                        }
                        let key = s.key();
                        let sig = signature_for_snapshot_session(s);
                        if failed_sigs.get(&key).is_some_and(|fs| fs == &sig) {
                            return false;
                        }
                        current_entries.get(&key).is_none_or(|e| e.signature != sig)
                    });
                    if !any_dirty && !need_full_catalog {
                        continue;
                    }

                    if any_dirty {
                        let (updated_entries, _) = refresh_entries_incremental(
                            &changed_scope,
                            &current_entries,
                            &cache_db,
                            Some(&stop),
                        );
                        for s in &changed_scope {
                            if !is_active_search_runtime(&s.source) || s.path.is_empty() {
                                continue;
                            }
                            let key = s.key();
                            let sig = signature_for_snapshot_session(s);
                            if updated_entries.contains_key(&key) {
                                failed_sigs.remove(&key);
                            } else if current_entries.get(&key).is_none_or(|e| e.signature != sig) {
                                failed_sigs.insert(key, sig);
                            }
                        }
                        for (k, v) in updated_entries {
                            current_entries.insert(k, v);
                        }
                    }

                    // Prune entries no longer in catalog to keep memory bounded.
                    if need_full_catalog {
                        let live_keys: HashSet<String> =
                            current_catalog.iter().map(SnapshotSession::key).collect();
                        current_entries.retain(|k, _| live_keys.contains(k));
                        failed_sigs.retain(|k, _| live_keys.contains(k));
                    }

                    if let Ok(mut guard) = snapshot_lock.write() {
                        *guard = Arc::new(SearchSnapshot {
                            catalog: current_catalog.clone(),
                            entries: current_entries.clone(),
                            updated_at: now_unix_f64(),
                        });
                    }
                    ready_flag.store(true, Ordering::Release);
                }
            });
    }

    /// Synchronously warms this `SearchService` in the current thread (used by library callers
    /// and deterministic tests that do not spawn the background daemon thread).
    pub fn refresh_sync(&self, runtime_filter: Option<&[String]>) -> Arc<SearchSnapshot> {
        let catalog = scan_complete_catalog(&self.home, runtime_filter);
        let prev = self.snapshot();
        let (entries, _) =
            refresh_entries_incremental(&catalog, &prev.entries, &self.cache_db, None);
        let snap = SearchSnapshot {
            catalog,
            entries,
            updated_at: now_unix_f64(),
        };
        self.publish(snap, true, runtime_filter.is_none());
        self.snapshot()
    }

    /// Queries the live index.
    ///
    /// - When background daemon mode is active (`is_started()`), waits briefly (up to 1.5s) on
    ///   cold startup if Stage 1 has not completed yet, then returns `Err(SearchNotReady)` rather
    ///   than blocking the RPC thread; once ready, every query runs lock-free against the latest
    ///   immutable `Arc<SearchSnapshot>` in milliseconds.
    /// - When not started (unit tests / direct library callers), refreshes synchronously through
    ///   the persistent SQLite cache so callers get complete, accurate results.
    pub fn query_fulltext(
        &self,
        query: &str,
        runtime_filter: Option<&[String]>,
        top: usize,
        max_lines_per_session: usize,
        titles_map: &HashMap<String, String>,
        overlay_sessions: &[SnapshotSession],
    ) -> Result<FulltextSearchOutcome, SearchNotReady> {
        self.query_fulltext_page(
            query,
            runtime_filter,
            0,
            top,
            max_lines_per_session,
            titles_map,
            overlay_sessions,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn query_fulltext_page(
        &self,
        query: &str,
        runtime_filter: Option<&[String]>,
        offset: usize,
        top: usize,
        max_lines_per_session: usize,
        titles_map: &HashMap<String, String>,
        overlay_sessions: &[SnapshotSession],
    ) -> Result<FulltextSearchOutcome, SearchNotReady> {
        let snap = if self.is_started() {
            if !self.is_ready() {
                let deadline = Instant::now() + Duration::from_millis(1500);
                while !self.is_ready() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if !self.is_ready() {
                    return Err(SearchNotReady);
                }
            }
            self.snapshot()
        } else {
            // Library / test path: reuse existing ready snapshot or warm synchronously once.
            if self.is_ready() {
                self.snapshot()
            } else {
                self.refresh_sync(runtime_filter)
            }
        };

        let merged = merge_catalog_with_overlay(&snap.catalog, overlay_sessions);
        Ok(snap.search_page(
            &merged,
            query,
            runtime_filter,
            offset,
            top,
            max_lines_per_session,
            titles_map,
        ))
    }

    /// Returns the complete session catalog merged with `overlay_sessions` when ready,
    /// for complete-corpus sidebar metadata search (`sessions.list q=...`).
    pub fn complete_catalog_with_overlay(
        &self,
        overlay_sessions: &[SnapshotSession],
    ) -> Option<Vec<SnapshotSession>> {
        if !self.is_ready() {
            return None;
        }
        let snap = self.snapshot();
        if snap.catalog.is_empty() {
            return None;
        }
        Some(merge_catalog_with_overlay(&snap.catalog, overlay_sessions))
    }

    /// Looks up a single session by canonical key from the in-memory complete catalog so
    /// opening out-of-window historical search hits (`session.get` / `session.watch` /
    /// `session.locate_message`) resolves in microseconds without a bounded 500-session scan.
    pub fn find_snapshot_session(&self, key: &str) -> Option<SnapshotSession> {
        if !self.is_ready() {
            return None;
        }
        let snap = self.snapshot();
        if let Some(exact) = snap.catalog.iter().find(|s| s.key() == key) {
            return Some(exact.clone());
        }
        if crate::corral_id::looks_like_corral_id(key) {
            return snap
                .catalog
                .iter()
                .find(|s| crate::corral_id::matches_corral_id(&s.source, &s.id, key))
                .cloned();
        }
        None
    }

    /// Looks up a single non-provisional session by canonical key from the in-memory complete
    /// catalog and verifies that its backing history file still exists on disk.
    pub fn find_existing_snapshot_session(&self, key: &str) -> Option<SnapshotSession> {
        let s = self.find_snapshot_session(key)?;
        if s.path.is_empty() || !Path::new(&s.path).exists() {
            return None;
        }
        Some(s)
    }

    /// Looks up a single existing formal session matching a hosted tmux pane's `(runtime, ident)`
    /// (exact ID first, then unique prefix match via `ident_matches_session_id`), skipping random
    /// non-`ses_` OpenCode idents. Returns `None` when the catalog is not ready or ambiguous.
    pub fn find_snapshot_session_for_hosted(
        &self,
        runtime: &str,
        ident: &str,
    ) -> Option<SnapshotSession> {
        if !self.is_ready() || ident.is_empty() {
            return None;
        }
        if runtime == "opencode" && !ident.starts_with("ses_") {
            return None;
        }
        let snap = self.snapshot();
        let mut unique: Option<&SnapshotSession> = None;
        let mut match_count = 0usize;
        for s in &snap.catalog {
            if s.source != runtime
                || (s.time_source == "provisional" && s.path.is_empty())
                || s.path.is_empty()
            {
                continue;
            }
            if s.id == ident {
                if Path::new(&s.path).exists() {
                    return Some(s.clone());
                }
                continue;
            }
            if crate::scanner::ident_matches_session_id(ident, &s.id) && Path::new(&s.path).exists()
            {
                match_count += 1;
                if match_count == 1 {
                    unique = Some(s);
                } else {
                    return None;
                }
            }
        }
        unique.cloned()
    }

    /// Looks up a single session as `seshkit_core::models::SessionInfo` from the in-memory
    /// complete catalog (verifying the backing path still exists on disk).
    pub fn find_session_info(&self, key: &str) -> Option<seshkit_core::models::SessionInfo> {
        let s = self.find_existing_snapshot_session(key)?;
        Some(snapshot_session_to_seshkit(&s))
    }
}

fn load_sidebar_snapshot_sessions() -> Vec<SnapshotSession> {
    let Ok(snap) = SidebarSnapshot::read_from(&sidebar_snapshot_path()) else {
        return Vec::new();
    };
    let mut rows: Vec<SnapshotSession> = snap
        .sessions
        .into_values()
        .flatten()
        .filter(|s| is_active_search_runtime(&s.source))
        .collect();
    rows.sort_by(|a, b| {
        b.effective_mtime()
            .total_cmp(&a.effective_mtime())
            .then_with(|| a.key().cmp(&b.key()))
    });
    dedup_sessions(&mut rows);
    rows
}

fn load_seed_sessions(home: &Path) -> Vec<SnapshotSession> {
    let from_snap = load_sidebar_snapshot_sessions();
    if !from_snap.is_empty() {
        return from_snap;
    }
    let parsers: Vec<_> = registered_parsers()
        .into_iter()
        .filter(|p| is_active_search_runtime(p.id()))
        .collect();
    let opts = ScanOptions {
        limit: 200,
        include_missing_cwd: true,
        home: home.to_path_buf(),
    };
    let mut rows: Vec<SnapshotSession> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(parsers.len());
        for parser in parsers {
            let opts_ref = &opts;
            handles.push(scope.spawn(move || {
                parser
                    .scan_projected(opts_ref, false)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|info| SnapshotSession::from_seshkit(info, None, None))
                    .collect::<Vec<_>>()
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            if let Ok(part) = h.join() {
                all.extend(part);
            }
        }
        all
    });
    rows.sort_by(|a, b| {
        b.effective_mtime()
            .total_cmp(&a.effective_mtime())
            .then_with(|| a.key().cmp(&b.key()))
    });
    dedup_sessions(&mut rows);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{nanos}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clean_message_text_strips_markdown_noise_and_preserves_cjk() {
        let raw = "```rust\nfn main() {}\n```\n---\n| A | B |\n| --- | :---: |\n## 第二行 标题\n> - [x] 请检查 **第二行** 渲染";
        let cleaned = clean_message_text(raw);
        assert!(cleaned.contains("第二行 标题"), "cleaned={cleaned}");
        assert!(cleaned.contains("请检查"), "cleaned={cleaned}");
        assert!(!cleaned.contains("```"), "cleaned={cleaned}");
        assert!(!cleaned.contains("---"), "cleaned={cleaned}");
    }

    #[test]
    fn cache_db_roundtrip_signature_invalidation_and_cjk_search() {
        let root = mk_temp_dir("corral-search-index-test");
        let fake_home = root.join("home");
        let cache_path = root.join("search-index.sqlite3");
        let proj = fake_home.join(".claude/projects/-tmp-cjk");
        std::fs::create_dir_all(&proj).unwrap();

        // Include ANSI `\u001b` escape in an unrelated session AND real CJK in target session.
        let s1 = proj.join("11111111-1111-1111-1111-111111111111.jsonl");
        let s2 = proj.join("22222222-2222-2222-2222-222222222222.jsonl");
        let jsonl1 = [
            r#"{"type":"user","timestamp":"2026-12-05T10:00:00Z","cwd":"/tmp/cjk","message":{"role":"user","content":"请把项目名移到第二行靠左"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:00:05Z","cwd":"/tmp/cjk","message":{"role":"assistant","content":[{"type":"text","text":"好的，已经记录第二行方案并还原。"}]}}"#,
        ]
        .join("\n")
            + "\n";
        let jsonl2 = [
            r#"{"type":"user","timestamp":"2026-12-05T10:05:00Z","cwd":"/tmp/cjk","message":{"role":"user","content":"Terminal output \u001b[32mOK\u001b[0m"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:05:05Z","cwd":"/tmp/cjk","message":{"role":"assistant","content":[{"type":"text","text":"All green."}]}}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(&s1, &jsonl1).unwrap();
        std::fs::write(&s2, &jsonl2).unwrap();

        let db = SearchCacheDb::new(cache_path.clone());
        let svc1 = SearchService::new(fake_home.clone(), db.clone());
        let snap1 = svc1.refresh_sync(None);
        assert_eq!(snap1.catalog.len(), 2);
        assert_eq!(snap1.entries.len(), 2);

        // Second fresh SearchService instance restores from SQLite without re-parsing!
        let svc2 = SearchService::new(fake_home.clone(), db.clone());
        let catalog2 = scan_complete_catalog(&fake_home, None);
        let (entries2, parsed_count) =
            refresh_entries_incremental(&catalog2, &HashMap::new(), &db, None);
        assert_eq!(parsed_count, 0, "warm SQLite cache should parse 0 sessions");
        assert_eq!(entries2.len(), 2);

        let outcome = svc1
            .query_fulltext("第二行", None, 10, 5, &HashMap::new(), &[])
            .unwrap();
        assert_eq!(outcome.total, 1);
        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(outcome.matches[0].1.total_hits, 2);
        assert_eq!(outcome.matches[0].1.lines.len(), 2);
        assert!(!outcome.matches[0].1.lines[0].spans.is_empty());

        // Short 1-character Chinese query must also match literally.
        let one_char = svc1
            .query_fulltext("第", None, 10, 5, &HashMap::new(), &[])
            .unwrap();
        assert_eq!(one_char.total, 1);

        // Append a new message to s2 -> signature changes -> incremental refresh picks it up.
        let jsonl2_updated = format!(
            "{}{}\n",
            jsonl2,
            r#"{"type":"user","timestamp":"2026-12-05T10:06:00Z","cwd":"/tmp/cjk","message":{"role":"user","content":"现在这里也出现了第二行关键词"}}"#
        );
        std::fs::write(&s2, jsonl2_updated).unwrap();
        let snap_updated = svc2.refresh_sync(None);
        let outcome2 =
            snap_updated.search(&snap_updated.catalog, "第二行", None, 1, 5, &HashMap::new());
        // Total is 2 even when top is truncated to 1!
        assert_eq!(outcome2.total, 2);
        assert_eq!(outcome2.matches.len(), 1);

        // Paginated search must return the second hit at offset=1 with no overlap,
        // and empty matches (still preserving total=2) at offset>=total.
        let page2 = snap_updated.search_page(
            &snap_updated.catalog,
            "第二行",
            None,
            1,
            1,
            5,
            &HashMap::new(),
        );
        assert_eq!(page2.total, 2);
        assert_eq!(page2.matches.len(), 1);
        assert_ne!(outcome2.matches[0].1.key, page2.matches[0].1.key);

        let page_past = snap_updated.search_page(
            &snap_updated.catalog,
            "第二行",
            None,
            2,
            1,
            5,
            &HashMap::new(),
        );
        assert_eq!(page_past.total, 2);
        assert!(page_past.matches.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_db_signature_does_not_depend_on_file_stat() {
        let sig_a = compute_session_signature(
            "opencode",
            "ses_1",
            "/nonexistent/db.sqlite",
            100,
            10.0,
            20.0,
        );
        let sig_b = compute_session_signature(
            "opencode",
            "ses_1",
            "/nonexistent/db.sqlite",
            100,
            10.0,
            20.0,
        );
        let sig_c = compute_session_signature(
            "opencode",
            "ses_1",
            "/nonexistent/db.sqlite",
            100,
            10.0,
            21.0,
        );
        assert_eq!(sig_a, sig_b);
        assert_ne!(sig_a, sig_c);
    }

    #[test]
    fn compact_bloom_entry_upgrades_raw_v1_zlib_and_matches_unicode_exactly() {
        let lines = vec![
            IndexedLine {
                role: "user".into(),
                text: "排查 MacSidebar 首次滚动 854ms 卡顿".into(),
                ts: Some(100.0),
                msg_index: Some(1),
            },
            IndexedLine {
                role: "assistant".into(),
                text: "定位到 HoverAnchorView 与 SelectionAppearanceView 双桥接开销".into(),
                ts: Some(105.0),
                msg_index: Some(2),
            },
        ];
        // Raw v1 zlib payload (no CB01 header) must still restore cleanly.
        let raw_v1 = compress_lines(&lines).unwrap();
        assert!(!raw_v1.starts_with(COMPACT_BLOB_MAGIC));
        let from_v1 = IndexedEntry::from_cache_blob("sig-v1".into(), &raw_v1).unwrap();
        assert_eq!(from_v1.decode_lines(), lines);

        // CB01 compact blob roundtrips without re-decompressing on load.
        let cb01 = from_v1.to_cache_blob();
        assert!(cb01.starts_with(COMPACT_BLOB_MAGIC));
        let from_cb01 = IndexedEntry::from_cache_blob("sig-v2".into(), &cb01).unwrap();
        for present in ["854ms", "macsidebar", "桥", "双桥接", "hoveranchorview"] {
            let mask = bloom_mask_for_term(present);
            assert!(from_cb01.may_contain_term_mask(&mask), "missing {present}");
        }
        let absent_mask = bloom_mask_for_term("completely_absent_token_xyz987");
        assert!(!from_cb01.may_contain_term_mask(&absent_mask));
        assert_eq!(from_cb01.decode_lines(), lines);
    }

    #[test]
    fn choose_meta_fallback_highlights_cwd_or_id_only_matches() {
        let s = SnapshotSession {
            source: "pi".into(),
            id: "alpha-session-99".into(),
            short_id: "alpha-se".into(),
            keepalive_name: None,
            path: String::new(),
            cwd: "/Users/alice/Codes".into(),
            cwd_display: "~/Codes".into(),
            mtime: 100.0,
            display_time: "just now".into(),
            time_source: "provisional".into(),
            event_time: None,
            file_mtime: 100.0,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title: "Pi · 新会话".into(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: true,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            loop_count: None,
            viewed_at: None,
        };

        // Match exists only in `cwd` (not in `title` "Pi · 新会话" or `cwd_display` "~/Codes").
        let terms = split_terms("alice");
        let (role, src) = choose_meta_fallback(&s, "Pi · 新会话", &terms);
        let (snippet, spans) = build_fulltext_snippet_and_spans(src, &terms, 220);
        assert_eq!(role, "title");
        assert_eq!(snippet, "/Users/alice/Codes");
        assert!(!spans.is_empty());

        // Match exists only in `id`.
        let id_terms = split_terms("session-99");
        let (_, id_src) = choose_meta_fallback(&s, "Pi · 新会话", &id_terms);
        let (id_snippet, id_spans) = build_fulltext_snippet_and_spans(id_src, &id_terms, 220);
        assert_eq!(id_snippet, "alpha-session-99");
        assert!(!id_spans.is_empty());
    }
}
