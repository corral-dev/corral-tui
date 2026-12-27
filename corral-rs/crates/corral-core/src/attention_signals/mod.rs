//! Structured per-runtime attention signal extraction from bounded transcript/DB tails.
//!
//! Direct Rust port of Python `src/corral/attention_signals.py` covering all 6 active
//! runtimes (`claude`, `codex`, `pi`, `opencode`, `cursor`, `antigravity`).
//!
//! Design invariants:
//! - Only recognizes structured protocol events; never guesses state from natural language
//!   or raw file mtimes.
//! - Generates 24-hex SHA-256 tokens (`sha256("{runtime}\0{kind}\0{native}")[:24]`) byte-identical
//!   to legacy Python Corral so existing `session-attention.sqlite3` rows remain seamlessly compatible.
//! - JSONL reads are strictly bounded (512 KiB -> up to 8 MiB, last 768 entries); SQLite reads
//!   are strictly read-only with short busy timeouts and bounded `LIMIT 192` tail queries.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use chrono::DateTime;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::identity::PiClaim;
use crate::snapshot::SnapshotSession;

const JSONL_TAIL_BYTES: u64 = 512 * 1024;
const JSONL_TAIL_ENTRIES: usize = 768;
const JSONL_TAIL_MIN_ENTRIES: usize = 32;
const JSONL_TAIL_MAX_BYTES: u64 = 8 * 1024 * 1024;
const DB_TAIL_ROWS: i64 = 192;

const QUESTION_TOOLS: &[&str] = &[
    "AskUserQuestion",
    "request_user_input",
    "question",
    "AskQuestion",
    "ask_question",
];

#[derive(Clone, Debug, PartialEq)]
pub struct AttentionEvidence {
    pub phase: String,
    pub activity_token: Option<String>,
    pub question_token: Option<String>,
    pub observed_at: f64,
    pub source: String,
    pub background_only: bool,
    pub stale_pre_birth: bool,
}

impl AttentionEvidence {
    pub fn unknown(observed_at: f64) -> Self {
        Self {
            phase: "unknown".to_string(),
            activity_token: None,
            question_token: None,
            observed_at,
            source: "history".to_string(),
            background_only: false,
            stale_pre_birth: false,
        }
    }

    pub fn history(
        phase: &str,
        activity_token: Option<String>,
        question_token: Option<String>,
        observed_at: f64,
    ) -> Self {
        Self {
            phase: phase.to_string(),
            activity_token,
            question_token,
            observed_at,
            source: "history".to_string(),
            background_only: false,
            stale_pre_birth: false,
        }
    }

    pub fn with_background_only(mut self, background_only: bool) -> Self {
        self.background_only = background_only;
        self
    }

    pub fn is_meaningful(&self) -> bool {
        self.phase != "unknown"
            || self
                .activity_token
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self
                .question_token
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

/// Generates a 24-char lowercase hex SHA-256 digest matching Python `_token(runtime, kind, native)`.
pub fn make_token(runtime: &str, kind: &str, native: &str) -> Option<String> {
    if native.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(runtime.as_bytes());
    hasher.update(b"\0");
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(native.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

/// Computes a cache signature for a non-live session's backing file (including per-session SQLite `-wal`).
/// Returns `None` if the session has no inspectable file path.
pub fn evidence_cache_sig(session: &SnapshotSession) -> Option<String> {
    let raw_path = session.path.trim();
    if raw_path.is_empty() {
        return None;
    }
    let path = if session.source == "cursor" {
        cursor_store_path(raw_path)
    } else {
        PathBuf::from(raw_path)
    };
    let meta = std::fs::metadata(&path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let size = meta.len();

    // OpenCode shares one global `opencode.db` across all sessions; keying cold sessions
    // on global `opencode.db-wal` would broadcast-invalidate all 200 cold sessions on every
    // single write. Key on this session's own SeshKit-projected identity/freshness fields instead.
    if session.source == "opencode" {
        return Some(format!(
            "opencode:{}:{}:{}:{}:{}:{}",
            path.display(),
            session.mtime.to_bits(),
            session.size_bytes,
            session.status_tag,
            session.completion_id,
            session.last_msg_role.as_deref().unwrap_or(""),
        ));
    }

    let mut sig = format!("{}:{}:{mtime_ns}:{size}", session.source, path.display());
    if session.source == "cursor" {
        let wal = PathBuf::from(format!("{}-wal", path.display()));
        if let Ok(wm) = std::fs::metadata(&wal) {
            if wm.len() > 0 {
                let wm_ns = wm
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                sig.push_str(&format!(":wal:{wm_ns}:{}", wm.len()));
            }
        }
    }
    if session.source == "antigravity" {
        if let Some(root) = antigravity_root_from_path(&path) {
            let cid = session.id.trim();
            // Include ONLY this session's own companion DB and non-empty WAL, plus this
            // session's own row from `conversation_summaries.db` (never the global DB/WAL
            // mtime, which would otherwise invalidate all ~200 cold sessions on every write).
            let cdb = root.join("conversations").join(format!("{cid}.db"));
            if let Ok(dm) = std::fs::metadata(&cdb) {
                let dm_ns = dm
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                sig.push_str(&format!(":cdb:{dm_ns}:{}", dm.len()));
            }
            let cdbwal = root.join("conversations").join(format!("{cid}.db-wal"));
            if let Ok(wm) = std::fs::metadata(&cdbwal) {
                if wm.len() > 0 {
                    let wm_ns = wm
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    sig.push_str(&format!(":cdbwal:{wm_ns}:{}", wm.len()));
                }
            }
            if !cid.is_empty() {
                if let Some(row) = read_antigravity_summary(cid, &path) {
                    let lmt = row
                        .last_modified_time
                        .as_ref()
                        .map(Value::to_string)
                        .unwrap_or_default();
                    let sc = row.step_count.unwrap_or(-1);
                    let d = &row.activity_detail;
                    sig.push_str(&format!(
                        ":sum2:{}:{}:{}:{}:{}:{}:{}:{}",
                        row.status,
                        u8::from(row.not_fully_idle),
                        u8::from(row.killed),
                        lmt,
                        sc,
                        u8::from(d.has_raw_summary),
                        u8::from(d.has_concrete_activity()),
                        d.background_task_count
                    ));
                }
            }
        }
    }
    Some(sig)
}

fn value_to_native_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn event_native(entry: &Value, keys: &[&str]) -> Option<String> {
    let obj = entry.as_object()?;
    for k in keys {
        if let Some(v) = obj.get(*k).and_then(value_to_native_string) {
            return Some(v);
        }
    }
    None
}

pub fn parse_timestamp_value(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    if let Some(n) = v.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        // Millisecond epochs (Pi/OpenCode) vs second epochs.
        return Some(if n > 10_000_000_000.0 { n / 1000.0 } else { n });
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9);
        }
        // SQLite / Antigravity timestamps frequently use space instead of `T`,
        // e.g. `2026-12-06 05:33:46.576518+00:00`.
        if trimmed.len() >= 19 && trimmed.as_bytes()[10] == b' ' {
            let mut iso = trimmed.to_string();
            iso.replace_range(10..11, "T");
            if let Ok(dt) = DateTime::parse_from_rfc3339(&iso) {
                return Some(dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9);
            }
        }
        if let Ok(n) = trimmed.parse::<f64>() {
            if n.is_finite() && n > 0.0 {
                return Some(if n > 10_000_000_000.0 { n / 1000.0 } else { n });
            }
        }
    }
    None
}

fn path_mtime(path: &Path) -> f64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn stable_observed_at(session: &SnapshotSession) -> f64 {
    if let Some(et) = session.event_time.filter(|t| *t > 0.0 && t.is_finite()) {
        return et;
    }
    if session.file_mtime > 0.0 && session.file_mtime.is_finite() {
        return session.file_mtime;
    }
    if session.mtime > 0.0 && session.mtime.is_finite() {
        return session.mtime;
    }
    if !session.path.is_empty() {
        return path_mtime(Path::new(&session.path));
    }
    0.0
}

fn advance_observed(current: f64, vals: &[Option<&Value>]) -> f64 {
    for v in vals {
        if let Some(ts) = parse_timestamp_value(*v) {
            return ts;
        }
    }
    current
}

/// Clock/startup slack when comparing historical transcript timestamps against the current
/// live process's OS birth time. An unclosed turn or background task whose last event predates
/// the current process by more than this slack belongs to a dead predecessor process.
pub const PROCESS_BIRTH_SLACK_SECS: f64 = 5.0;

fn effective_process_start_secs(session: &SnapshotSession) -> Option<f64> {
    if !session.live {
        return None;
    }
    session.pid_started_at.filter(|&s| s > 0).map(|s| s as f64)
}

fn apply_process_birth_guard(
    session: &SnapshotSession,
    mut ev: AttentionEvidence,
) -> AttentionEvidence {
    if !session.live
        || ev.source != "history"
        || !matches!(ev.phase.as_str(), "working" | "waiting")
    {
        return ev;
    }
    if let Some(proc_start) = effective_process_start_secs(session) {
        if ev.observed_at > 0.0 && ev.observed_at < proc_start - PROCESS_BIRTH_SLACK_SECS {
            ev.phase = "idle".to_string();
            ev.question_token = None;
            ev.background_only = false;
            ev.stale_pre_birth = true;
        }
    }
    ev
}

fn finalize_history_phase(phase: &str, live: bool) -> &'static str {
    if matches!(phase, "working" | "waiting") && !live {
        return "idle";
    }
    match phase {
        "working" => "working",
        "waiting" => "waiting",
        "idle" => "idle",
        _ => "idle",
    }
}

fn read_jsonl_tail(path: &Path) -> Vec<Value> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let size = meta.len();
    if size == 0 {
        return Vec::new();
    }

    let mut window = JSONL_TAIL_BYTES;
    let lines: Vec<Vec<u8>> = loop {
        let offset = size.saturating_sub(window);
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity((size - offset).min(window) as usize);
        if file.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let mut split: Vec<Vec<u8>> = buf
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| l.to_vec())
            .collect();
        if offset > 0 && !split.is_empty() {
            split.remove(0);
        }
        if offset == 0 || split.len() >= JSONL_TAIL_MIN_ENTRIES || window >= JSONL_TAIL_MAX_BYTES {
            break split;
        }
        window = (window * 4).min(JSONL_TAIL_MAX_BYTES);
    };

    let start = lines.len().saturating_sub(JSONL_TAIL_ENTRIES);
    let mut out = Vec::with_capacity(lines.len() - start);
    for raw in &lines[start..] {
        if let Ok(val) = serde_json::from_slice::<Value>(raw) {
            if val.is_object() {
                out.push(val);
            }
        }
    }
    out
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn has_nonempty_sidecar(path: &Path, suffix: &str) -> bool {
    std::fs::metadata(sqlite_sidecar_path(path, suffix))
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

fn sqlite_immutable_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let raw = path.to_str()?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    #[cfg(windows)]
    {
        encoded.push_str("///");
    }
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            #[cfg(windows)]
            '\\' => encoded.push('/'),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Some(encoded)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SqliteFileSig {
    pub db_mtime_ns: u128,
    pub db_len: u64,
    pub wal_mtime_ns: u128,
    pub wal_len: u64,
}

fn mtime_ns_and_len(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((mtime_ns, meta.len()))
}

pub(crate) fn sqlite_file_sig(path: &Path) -> Option<SqliteFileSig> {
    let (db_mtime_ns, db_len) = mtime_ns_and_len(path)?;
    let wal = sqlite_sidecar_path(path, "-wal");
    let (wal_mtime_ns, wal_len) = match mtime_ns_and_len(&wal) {
        Some((m, l)) if l > 0 => (m, l),
        _ => (0, 0),
    };
    Some(SqliteFileSig {
        db_mtime_ns,
        db_len,
        wal_mtime_ns,
        wal_len,
    })
}

/// Opens a SQLite database read-only while avoiding `-shm` WAL-index write amplification
/// whenever neither `-wal` nor `-journal` holds uncheckpointed frames (`len == 0` or absent).
pub(crate) fn open_sqlite_ro(path: &Path, immutable: bool) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    let use_immutable = immutable
        || (!has_nonempty_sidecar(path, "-wal") && !has_nonempty_sidecar(path, "-journal"));
    if use_immutable {
        if let Some(uri) = sqlite_immutable_uri(path) {
            if let Ok(conn) = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = conn.busy_timeout(Duration::from_millis(150));
                return Some(conn);
            }
        }
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(150));
    Some(conn)
}

fn parse_json_str(raw: Option<String>) -> Value {
    raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or(Value::Null)
}

fn content_parts(entry: &Value) -> &[Value] {
    entry
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

mod antigravity;
mod claude;
mod codex;
mod cursor;
mod opencode;
mod pi;
#[cfg(test)]
mod tests;

pub use antigravity::{antigravity_pending_async, inspect_antigravity};
use antigravity::{antigravity_root_from_path, read_antigravity_summary};
pub use claude::inspect_claude;
pub use codex::{codex_async_question_state, inspect_codex, CodexAsyncQuestionState};
use cursor::cursor_store_path;
pub use cursor::inspect_cursor;
pub use opencode::inspect_opencode;
pub use pi::inspect_pi;

/// Dispatches structured attention evidence extraction for any active runtime.
pub fn inspect_session(session: &SnapshotSession, pi_claims: &[PiClaim]) -> AttentionEvidence {
    let ev = match session.source.as_str() {
        "pi" => inspect_pi(session, pi_claims),
        "claude" => inspect_claude(session),
        "codex" => inspect_codex(session),
        "opencode" => inspect_opencode(session),
        "cursor" => inspect_cursor(session),
        "antigravity" => inspect_antigravity(session),
        _ => AttentionEvidence::unknown(stable_observed_at(session)),
    };
    apply_process_birth_guard(session, ev)
}
