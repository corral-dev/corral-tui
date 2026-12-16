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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use chrono::DateTime;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use seshkit_core::parsers::antigravity::{merge_turn_errors, AntigravityTurnTracker};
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
                    sig.push_str(&format!(
                        ":sum:{}:{}:{}:{}:{}",
                        row.status,
                        u8::from(row.not_fully_idle),
                        u8::from(row.killed),
                        lmt,
                        sc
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

// ---------------------------------------------------------------------------
// 1. Pi Inspector (`_inspect_pi` + `_merge_pi_claim_phase`)
// ---------------------------------------------------------------------------

fn find_matching_pi_claim<'a>(
    session: &SnapshotSession,
    pi_claims: &'a [PiClaim],
) -> Option<&'a PiClaim> {
    if pi_claims.is_empty() {
        return None;
    }
    let mut best: Option<(&'a PiClaim, f64)> = None;
    for claim in pi_claims {
        let id_match = !claim.session_id.is_empty()
            && (claim.session_id == session.id
                || (!session.short_id.is_empty() && claim.session_id == session.short_id)
                || session.id.starts_with(&claim.session_id)
                || claim.session_id.starts_with(&session.id));
        let file_match = !claim.session_file.is_empty()
            && !session.path.is_empty()
            && claim.session_file == session.path;
        if !id_match && !file_match {
            continue;
        }
        let ts = parse_timestamp_value(claim.agent_phase_at.as_ref())
            .or_else(|| parse_timestamp_value(claim.updated_at.as_ref()))
            .unwrap_or(0.0);
        if best.is_none_or(|(_, prev)| ts >= prev) {
            best = Some((claim, ts));
        }
    }
    best.map(|(c, _)| c)
}

fn merge_pi_claim_phase(
    session: &SnapshotSession,
    history: AttentionEvidence,
    pi_claims: &[PiClaim],
) -> AttentionEvidence {
    if !session.live {
        return history;
    }
    if history.phase == "waiting" && history.question_token.is_some() {
        return history;
    }
    let Some(claim) = find_matching_pi_claim(session, pi_claims) else {
        return history;
    };
    let claim_phase = claim.agent_phase.as_deref().map(str::trim).unwrap_or("");
    let claim_ts = parse_timestamp_value(claim.agent_phase_at.as_ref())
        .or_else(|| parse_timestamp_value(claim.updated_at.as_ref()))
        .unwrap_or_else(|| {
            if history.observed_at > 0.0 {
                history.observed_at
            } else {
                stable_observed_at(session)
            }
        });
    if claim_phase == "working" {
        // Stale claim working must not override a newer completed assistant stop.
        if history.phase == "idle"
            && history.activity_token.is_some()
            && history.observed_at > claim_ts
        {
            return history;
        }
        // Keep `history.activity_token` intact so a transient claim `working` never fabricates
        // a synthetic unread token if no new final assistant reply is written.
        return AttentionEvidence {
            phase: "working".to_string(),
            activity_token: history.activity_token,
            question_token: None,
            observed_at: claim_ts.max(history.observed_at),
            source: "observer".to_string(),
            background_only: false,
            stale_pre_birth: false,
        };
    }
    if claim_phase == "idle"
        && ((history.phase == "idle" && claim_ts >= history.observed_at)
            || (matches!(history.phase.as_str(), "working" | "unknown")
                && claim_ts > history.observed_at))
    {
        // Propagate `agent_settled` observer timestamp so a prior claim `working` row
        // (or an interrupted `toolUse` tail predating `agent_settled`) transitions
        // cleanly back to `idle` even if no new JSONL stop message was written.
        return AttentionEvidence {
            phase: "idle".to_string(),
            activity_token: history.activity_token,
            question_token: None,
            observed_at: claim_ts,
            source: "observer".to_string(),
            background_only: false,
            stale_pre_birth: false,
        };
    }
    history
}

pub fn inspect_pi(session: &SnapshotSession, pi_claims: &[PiClaim]) -> AttentionEvidence {
    let entries = read_jsonl_tail(Path::new(&session.path));
    let mut phase = "unknown";
    let mut activity_token: Option<String> = None;
    let mut observed_at = stable_observed_at(session);
    let mut seen_any = false;

    for entry in &entries {
        seen_any = true;
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let native = event_native(entry, &["id", "timestamp"]);
        let ts_val = message.get("timestamp").or_else(|| entry.get("timestamp"));

        if role == "user" {
            // User prompt is not execution evidence and must never mutate activity_token.
            observed_at = advance_observed(observed_at, &[ts_val]);
            continue;
        }
        if role != "assistant" {
            continue;
        }

        let has_tool_calls = content_parts(entry)
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("toolCall"));
        let stop_reason = message
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("");
        if has_tool_calls || stop_reason == "toolUse" {
            phase = "working";
        } else if matches!(stop_reason, "stop" | "error" | "aborted" | "length") {
            phase = "idle";
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("pi", "assistant", n))
            {
                activity_token = Some(tok);
            }
        }
        observed_at = advance_observed(observed_at, &[ts_val]);
    }

    if !seen_any {
        return merge_pi_claim_phase(
            session,
            AttentionEvidence::unknown(stable_observed_at(session)),
            pi_claims,
        );
    }
    let final_phase = finalize_history_phase(phase, session.live);
    let history = AttentionEvidence::history(final_phase, activity_token, None, observed_at);
    merge_pi_claim_phase(session, history, pi_claims)
}

// ---------------------------------------------------------------------------
// 2. Claude Code Inspector (`_inspect_claude`)
// ---------------------------------------------------------------------------

fn is_claude_interrupted_marker(text: &str) -> bool {
    let t = text.trim();
    t == "[Request interrupted by user]" || t == "[Request interrupted by user for tool use]"
}

fn claude_extract_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for block in arr {
            if let Some(t) = block
                .get("type")
                .and_then(Value::as_str)
                .filter(|&ty| ty == "text")
                .and_then(|_| block.get("text").and_then(Value::as_str))
            {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed);
                }
            } else if let Some(s) = block.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed);
                }
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn is_human_claude_user(entry: &Value) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(msg) = entry.get("message").and_then(Value::as_object) else {
        return false;
    };
    if let Some(role) = msg.get("role").and_then(Value::as_str) {
        if role != "user" {
            return false;
        }
    }
    let origin = entry.get("origin").or_else(|| msg.get("origin"));
    if let Some(kind) = origin
        .and_then(Value::as_object)
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
    {
        if kind != "human" {
            return false;
        }
    }
    match msg.get("content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(arr)) => arr
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("text")),
        _ => false,
    }
}

pub fn inspect_claude(session: &SnapshotSession) -> AttentionEvidence {
    let entries = read_jsonl_tail(Path::new(&session.path));
    let mut phase = "unknown";
    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_map: HashMap<String, String> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut observed_at = stable_observed_at(session);
    let mut seen_any = false;

    for entry in &entries {
        seen_any = true;
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let native = event_native(entry, &["uuid", "id", "timestamp"]);
        let ts_val = entry.get("timestamp");

        if is_human_claude_user(entry) {
            observed_at = advance_observed(observed_at, &[ts_val]);
            let text = claude_extract_text(entry.get("message").and_then(|m| m.get("content")));
            if is_claude_interrupted_marker(&text) {
                pending_map.clear();
                pending_order.clear();
                phase = "idle";
                activity_token = native
                    .as_deref()
                    .and_then(|n| make_token("claude", "interrupted", n));
            }
        }

        if entry_type == "assistant" {
            let is_api_err = entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true);
            let stop_reason = entry
                .get("message")
                .and_then(|m| m.get("stop_reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut has_agent_output = false;
            let mut has_tool_use = false;
            for part in content_parts(entry) {
                let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    ptype,
                    "text" | "thinking" | "redacted_thinking" | "tool_use"
                ) {
                    has_agent_output = true;
                }
                if ptype == "tool_use" {
                    has_tool_use = true;
                }
                if ptype == "tool_use"
                    && part.get("name").and_then(Value::as_str) == Some("AskUserQuestion")
                {
                    if let Some(call_id) = part
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let tok = make_token("claude", "question", call_id)
                            .unwrap_or_else(|| call_id.to_string());
                        if !pending_map.contains_key(call_id) {
                            pending_order.push(call_id.to_string());
                        }
                        pending_map.insert(call_id.to_string(), tok);
                        has_agent_output = true;
                    }
                } else if ptype == "tool_result" {
                    if let Some(tid) = part.get("tool_use_id").and_then(Value::as_str) {
                        pending_map.remove(tid);
                    }
                }
            }
            if is_api_err {
                pending_map.clear();
                pending_order.clear();
                phase = "idle";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("claude", "error", n))
                {
                    activity_token = Some(tok);
                }
                observed_at = advance_observed(observed_at, &[ts_val]);
            } else if has_agent_output {
                // Claude Code 2.1+ omits `system/turn_duration` on many completed turns,
                // ending cleanly on terminal stop reasons with no tool calls.
                let terminal_stop = matches!(
                    stop_reason,
                    "end_turn" | "max_tokens" | "stop_sequence" | "refusal"
                );
                phase = if terminal_stop && !has_tool_use && pending_map.is_empty() {
                    "idle"
                } else {
                    "working"
                };
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("claude", "assistant", n))
                {
                    activity_token = Some(tok);
                }
                observed_at = advance_observed(observed_at, &[ts_val]);
            }
        }

        // `tool_result` in Claude history is usually nested inside `type=user` content arrays.
        for part in content_parts(entry) {
            if part.get("type").and_then(Value::as_str) == Some("tool_result") {
                if let Some(tid) = part.get("tool_use_id").and_then(Value::as_str) {
                    if pending_map.remove(tid).is_some() {
                        phase = "working";
                        observed_at = advance_observed(observed_at, &[ts_val]);
                    }
                }
            }
        }

        let subtype = entry.get("subtype").and_then(Value::as_str).unwrap_or("");
        let hook_name = entry
            .get("hook_name")
            .or_else(|| entry.get("hookName"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_system_err = entry_type == "system"
            && (matches!(subtype, "api_error" | "error")
                || entry.get("error").is_some_and(|e| !e.is_null()));
        if (entry_type == "system" && subtype == "turn_duration")
            || matches!(hook_name, "Stop" | "StopFailure")
            || is_system_err
        {
            pending_map.clear();
            pending_order.clear();
            phase = "idle";
            let kind = if is_system_err { "error" } else { "stop" };
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("claude", kind, n))
            {
                activity_token = Some(tok);
            }
            observed_at = advance_observed(observed_at, &[ts_val]);
        }
    }

    if !seen_any {
        return AttentionEvidence::unknown(stable_observed_at(session));
    }
    if session.live {
        if let Some(qtok) = pending_order
            .iter()
            .rev()
            .find_map(|id| pending_map.get(id).cloned())
        {
            return AttentionEvidence::history("waiting", activity_token, Some(qtok), observed_at);
        }
    }
    let final_phase = finalize_history_phase(phase, session.live);
    AttentionEvidence::history(final_phase, activity_token, None, observed_at)
}

// ---------------------------------------------------------------------------
// 3. Codex Inspector (`_inspect_codex`)
// ---------------------------------------------------------------------------

fn codex_user_message_text(entry: &Value) -> Option<String> {
    let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");
    let payload = entry.get("payload")?.as_object()?;
    let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if etype == "event_msg" && ptype == "user_message" {
        let msg = payload.get("message").and_then(Value::as_str)?.trim();
        return (!msg.is_empty()).then(|| msg.to_string());
    }
    if etype == "response_item"
        && ptype == "message"
        && payload.get("role").and_then(Value::as_str) == Some("user")
    {
        if let Some(arr) = payload.get("content").and_then(Value::as_array) {
            let mut out = Vec::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                }
            }
            if !out.is_empty() {
                return Some(out.join("\n"));
            }
        }
    }
    None
}

fn is_codex_async_acceptance_receipt(output: Option<&Value>) -> bool {
    let Some(val) = output else {
        return false;
    };
    let parsed = if let Some(s) = val.as_str() {
        serde_json::from_str::<Value>(s).ok()
    } else if val.is_object() {
        Some(val.clone())
    } else {
        None
    };
    let Some(obj) = parsed.as_ref().and_then(Value::as_object) else {
        return false;
    };
    obj.get("accepted").and_then(Value::as_bool) == Some(true)
        || obj.get("status").and_then(Value::as_str) == Some("accepted")
}

fn parse_codex_question_identity(raw: &str) -> Option<(String, usize)> {
    let trimmed = raw.trim();
    for sep in [":", "#", "__", "/"] {
        if let Some((call_id, idx_str)) = trimmed.rsplit_once(sep) {
            if !call_id.is_empty() {
                if let Ok(idx) = idx_str.parse::<usize>() {
                    return Some((call_id.to_string(), idx));
                }
            }
        }
    }
    None
}

/// Settle matching Codex async question indices from `<send_user_message_question_reply>`
/// envelopes; if ordinary user steering text remains outside reply tags, clear all pending.
fn settle_codex_async_user_text(text: &str, async_pending: &mut HashMap<String, HashSet<usize>>) {
    if async_pending.is_empty() || text.trim().is_empty() {
        return;
    }
    const OPEN: &str = "<send_user_message_question_reply>";
    const CLOSE: &str = "</send_user_message_question_reply>";
    let mut remainder = String::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = text[cursor..].find(OPEN) {
        let start = cursor + rel_start;
        remainder.push_str(&text[cursor..start]);
        let body_start = start + OPEN.len();
        let Some(rel_end) = text[body_start..].find(CLOSE) else {
            remainder.push_str(&text[start..]);
            cursor = text.len();
            break;
        };
        let body_end = body_start + rel_end;
        let body = text[body_start..body_end].trim();
        let mut parsed_ok = false;
        if let Ok(val) = serde_json::from_str::<Value>(body) {
            let items: Vec<&Value> = if let Some(arr) = val.as_array() {
                arr.iter().collect()
            } else if let Some(arr) = val
                .get("answers")
                .or_else(|| val.get("items"))
                .or_else(|| val.get("responses"))
                .and_then(Value::as_array)
            {
                arr.iter().collect()
            } else if val.is_object() {
                vec![&val]
            } else {
                Vec::new()
            };
            if !items.is_empty() {
                parsed_ok = true;
                for item in items {
                    if let Some(qid) = item
                        .get("questionItemId")
                        .or_else(|| item.get("question_item_id"))
                        .and_then(Value::as_str)
                    {
                        if let Some((call_id, idx)) = parse_codex_question_identity(qid) {
                            if let Some(rem) = async_pending.get_mut(&call_id) {
                                rem.remove(&idx);
                                if rem.is_empty() {
                                    async_pending.remove(&call_id);
                                }
                            }
                        } else if async_pending.contains_key(qid) {
                            async_pending.remove(qid);
                        }
                    } else if let Some(call_id) = item
                        .get("callId")
                        .or_else(|| item.get("call_id"))
                        .or_else(|| item.get("requestId"))
                        .and_then(Value::as_str)
                    {
                        if let Some(idx) = item
                            .get("index")
                            .or_else(|| item.get("questionIndex"))
                            .or_else(|| item.get("question_index"))
                            .and_then(Value::as_u64)
                        {
                            if let Some(rem) = async_pending.get_mut(call_id) {
                                rem.remove(&(idx as usize));
                                if rem.is_empty() {
                                    async_pending.remove(call_id);
                                }
                            }
                        } else {
                            async_pending.remove(call_id);
                        }
                    }
                }
            }
        }
        if !parsed_ok {
            remainder.push_str(&text[start..body_end + CLOSE.len()]);
        }
        cursor = body_end + CLOSE.len();
    }
    if cursor < text.len() {
        remainder.push_str(&text[cursor..]);
    }
    if !remainder.trim().is_empty() {
        async_pending.clear();
    }
}

#[derive(Default)]
struct CodexReaderState {
    offset: u64,
    mtime_ns: u128,
    size: u64,
    checkpoint: Vec<u8>,
    phase: String,
    pending_order: Vec<String>,
    pending_map: HashMap<String, String>,
    async_order: Vec<String>,
    async_pending: HashMap<String, HashSet<usize>>,
    async_questions: HashMap<String, Vec<Value>>,
    activity_token: Option<String>,
    observed_at: f64,
    initialized: bool,
}

/// Active Codex `request_user_input_async` prompt state for `session.prompts`.
#[derive(Clone, Debug)]
pub struct CodexAsyncQuestionState {
    pub request_id: String,
    pub questions: Vec<Value>,
    pub remaining: HashSet<usize>,
}

type CodexReaderCache = Mutex<(VecDeque<String>, HashMap<String, CodexReaderState>)>;

static CODEX_ATTENTION_READERS: OnceLock<CodexReaderCache> = OnceLock::new();

fn compact_codex_entry(entry: &Value) -> Option<Value> {
    let payload = entry.get("payload")?.as_object()?;
    if let Some(text) = codex_user_message_text(entry) {
        let kept = if text.contains("<send_user_message_question_reply>") {
            text
        } else {
            "steering".to_string()
        };
        return Some(serde_json::json!({
            "type": "event_msg",
            "timestamp": entry.get("timestamp"),
            "payload": {"type": "user_message", "message": kept}
        }));
    }
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "item_completed" {
        let item = payload.get("item").and_then(Value::as_object)?;
        if item.get("type").and_then(Value::as_str) != Some("AgentMessage")
            || item.get("delivery").and_then(Value::as_str) != Some("async")
            || item
                .get("questions")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            return None;
        }
    } else if !matches!(
        kind,
        "user_message"
            | "task_started"
            | "task_complete"
            | "turn_aborted"
            | "error"
            | "agent_message"
            | "function_call"
            | "custom_tool_call"
            | "function_call_output"
            | "custom_tool_call_output"
            | "message"
            | "reasoning"
    ) {
        return None;
    }
    let mut compact = serde_json::Map::new();
    for key in [
        "type",
        "turn_id",
        "call_id",
        "id",
        "completed_at",
        "started_at",
        "name",
        "role",
        "channel",
        "phase",
    ] {
        if let Some(v) = payload.get(key) {
            compact.insert(key.to_string(), v.clone());
        }
    }
    if kind == "item_completed" {
        if let Some(item) = payload.get("item").and_then(Value::as_object) {
            compact.insert(
                "item".to_string(),
                serde_json::json!({
                    "type": item.get("type"),
                    "id": item.get("id"),
                    "delivery": "async",
                    "questions": item.get("questions")
                }),
            );
        }
    } else if kind == "function_call"
        && payload.get("name").and_then(Value::as_str) == Some("request_user_input_async")
    {
        let args = payload.get("arguments").and_then(|v| {
            if let Some(s) = v.as_str() {
                serde_json::from_str::<Value>(s).ok()
            } else {
                Some(v.clone())
            }
        });
        let raw_questions = args
            .as_ref()
            .and_then(|a| a.get("questions"))
            .and_then(Value::as_array);
        let q_count = raw_questions.map(Vec::len).unwrap_or(1).max(1);
        compact.insert("question_count".to_string(), Value::from(q_count));
        if let Some(qs) = raw_questions {
            compact.insert("questions".to_string(), Value::Array(qs.clone()));
        }
    } else if matches!(kind, "function_call_output" | "custom_tool_call_output") {
        compact.insert(
            "output".to_string(),
            serde_json::json!({"accepted": is_codex_async_acceptance_receipt(payload.get("output"))}),
        );
    }
    Some(serde_json::json!({
        "type": entry.get("type"),
        "timestamp": entry.get("timestamp"),
        "payload": Value::Object(compact)
    }))
}

fn read_codex_attention_delta(path: &Path, state: &mut CodexReaderState) -> Option<Vec<Value>> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut file = File::open(path).ok()?;

    if state.initialized
        && (size < state.offset || (size == state.offset && mtime_ns != state.mtime_ns))
    {
        *state = CodexReaderState::default();
    }
    if state.initialized && !state.checkpoint.is_empty() {
        let start = state.offset.saturating_sub(64);
        let len = (state.offset - start) as usize;
        if file.seek(SeekFrom::Start(start)).is_ok() {
            let mut chk = vec![0u8; len];
            if file.read_exact(&mut chk).is_err() || chk != state.checkpoint {
                *state = CodexReaderState::default();
            }
        } else {
            *state = CodexReaderState::default();
        }
    }

    let mut entries: Vec<Value> = Vec::new();
    let mut offset = state.offset;
    if state.initialized {
        if file.seek(SeekFrom::Start(state.offset)).is_err() {
            return None;
        }
        let mut reader = BufReader::new(&file);
        let mut line = Vec::new();
        loop {
            let start_pos = offset;
            line.clear();
            let n = reader.read_until(b'\n', &mut line).ok()?;
            if n == 0 || !line.ends_with(b"\n") {
                offset = start_pos;
                break;
            }
            offset += n as u64;
            if let Ok(val) = serde_json::from_slice::<Value>(&line) {
                if let Some(c) = compact_codex_entry(&val) {
                    entries.push(c);
                }
            }
        }
    } else {
        // Cold open backward to the latest turn boundary so huge tool tails (>512KB) never
        // evict pending async questions or task_started.
        offset = size;
        let mut search_end = size;
        while search_end > 0 {
            let start = search_end.saturating_sub(JSONL_TAIL_BYTES);
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut buf = vec![0u8; (search_end - start) as usize];
            file.read_exact(&mut buf).ok()?;
            if let Some(nl) = buf.iter().rposition(|&b| b == b'\n') {
                offset = start + nl as u64 + 1;
                break;
            }
            offset = start;
            search_end = start;
        }
        let mut position = offset;
        let mut remainder: Vec<u8> = Vec::new();
        let mut stopped = false;
        while position > 0 && !stopped {
            let start = position.saturating_sub(JSONL_TAIL_BYTES);
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut chunk = vec![0u8; (position - start) as usize];
            file.read_exact(&mut chunk).ok()?;
            chunk.extend_from_slice(&remainder);
            let mut lines: Vec<&[u8]> = chunk.split(|&b| b == b'\n').collect();
            remainder = if start > 0 && !lines.is_empty() {
                lines.remove(0).to_vec()
            } else {
                Vec::new()
            };
            for raw in lines.into_iter().rev() {
                if raw.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_slice::<Value>(raw) {
                    if let Some(c) = compact_codex_entry(&val) {
                        let is_boundary = matches!(
                            c["payload"]["type"].as_str(),
                            Some("task_started" | "task_complete" | "turn_aborted")
                        );
                        entries.push(c);
                        if is_boundary {
                            stopped = true;
                            break;
                        }
                    }
                }
            }
            position = start;
        }
        entries.reverse();
    }

    let chk_start = offset.saturating_sub(64);
    let chk_len = (offset - chk_start) as usize;
    let mut checkpoint = vec![0u8; chk_len];
    if chk_len > 0 && file.seek(SeekFrom::Start(chk_start)).is_ok() {
        let _ = file.read_exact(&mut checkpoint);
    }
    state.offset = offset;
    state.mtime_ns = mtime_ns;
    state.size = size;
    state.checkpoint = checkpoint;
    Some(entries)
}

fn inspect_codex_entries(
    live: bool,
    fallback_observed_at: f64,
    entries: &[Value],
    state: &mut CodexReaderState,
) -> AttentionEvidence {
    let mut phase = if state.initialized && !state.phase.is_empty() {
        state.phase.clone()
    } else {
        "unknown".to_string()
    };
    let mut observed_at = if state.initialized && state.observed_at > 0.0 {
        state.observed_at
    } else {
        fallback_observed_at
    };
    let mut seen_any = state.initialized;

    for entry in entries {
        seen_any = true;
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let payload_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let native = event_native(
            &entry["payload"],
            &["turn_id", "call_id", "id", "completed_at", "started_at"],
        )
        .or_else(|| entry.get("timestamp").and_then(value_to_native_string));

        let mut relevant = false;
        if let Some(text) = codex_user_message_text(entry) {
            settle_codex_async_user_text(&text, &mut state.async_pending);
            state
                .async_questions
                .retain(|id, _| state.async_pending.contains_key(id));
            relevant = true;
        } else if payload_type == "task_started" {
            state.async_pending.clear();
            state.async_questions.clear();
            phase = "working".to_string();
            relevant = true;
        } else if payload_type == "task_complete" {
            state.async_pending.clear();
            state.async_questions.clear();
            state.pending_map.clear();
            phase = "idle".to_string();
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "complete", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if payload_type == "turn_aborted" {
            state.async_pending.clear();
            state.async_questions.clear();
            state.pending_map.clear();
            phase = "idle".to_string();
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "aborted", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if payload_type == "error" {
            state.async_pending.clear();
            state.async_questions.clear();
            phase = "idle".to_string();
            relevant = true;
        } else if payload_type == "item_completed" {
            if let Some(item) = payload.get("item").and_then(Value::as_object) {
                let raw_qs = item.get("questions").and_then(Value::as_array);
                let q_len = raw_qs.map(Vec::len).unwrap_or(0);
                let is_async_q = item.get("type").and_then(Value::as_str) == Some("AgentMessage")
                    && item.get("delivery").and_then(Value::as_str) == Some("async")
                    && q_len > 0;
                if is_async_q {
                    if let Some(id) = item.get("id").and_then(value_to_native_string) {
                        if !state.async_pending.contains_key(&id) {
                            state.async_order.push(id.clone());
                        }
                        if let Some(qs) = raw_qs {
                            state.async_questions.insert(id.clone(), qs.clone());
                        }
                        state
                            .async_pending
                            .insert(id, (0..q_len).collect::<HashSet<usize>>());
                        relevant = true;
                    }
                }
            }
        } else if payload_type == "function_call"
            && payload.get("name").and_then(Value::as_str) == Some("request_user_input_async")
        {
            if let Some(call_id) = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(value_to_native_string)
            {
                let parsed_questions: Option<Vec<Value>> = payload
                    .get("questions")
                    .and_then(Value::as_array)
                    .cloned()
                    .or_else(|| {
                        let args = payload.get("arguments").and_then(|v| {
                            if let Some(s) = v.as_str() {
                                serde_json::from_str::<Value>(s).ok()
                            } else {
                                Some(v.clone())
                            }
                        });
                        args.as_ref()
                            .and_then(|a| a.get("questions"))
                            .and_then(Value::as_array)
                            .cloned()
                    });
                let q_len = payload
                    .get("question_count")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .or_else(|| parsed_questions.as_ref().map(Vec::len))
                    .unwrap_or(1)
                    .max(1);
                if !state.async_pending.contains_key(&call_id) {
                    state.async_order.push(call_id.clone());
                }
                if let Some(qs) = parsed_questions {
                    state.async_questions.insert(call_id.clone(), qs);
                }
                state
                    .async_pending
                    .insert(call_id, (0..q_len).collect::<HashSet<usize>>());
                relevant = true;
            }
        } else if payload_type == "agent_message" {
            phase = "working".to_string();
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "assistant", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if payload_type == "function_call"
            && payload.get("name").and_then(Value::as_str) == Some("request_user_input")
        {
            if let Some(call_id) = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(value_to_native_string)
            {
                let tok =
                    make_token("codex", "question", &call_id).unwrap_or_else(|| call_id.clone());
                if !state.pending_map.contains_key(&call_id) {
                    state.pending_order.push(call_id.clone());
                }
                state.pending_map.insert(call_id, tok);
                relevant = true;
            }
        } else if entry_type == "response_item"
            && matches!(
                payload_type,
                "reasoning"
                    | "function_call"
                    | "custom_tool_call"
                    | "function_call_output"
                    | "custom_tool_call_output"
            )
        {
            if let Some(call_id) = payload.get("call_id").and_then(Value::as_str) {
                state.pending_map.remove(call_id);
                if matches!(
                    payload_type,
                    "function_call_output" | "custom_tool_call_output"
                ) && state.async_pending.contains_key(call_id)
                    && !is_codex_async_acceptance_receipt(payload.get("output"))
                {
                    state.async_pending.remove(call_id);
                    state.async_questions.remove(call_id);
                }
            }
            phase = "working".to_string();
            relevant = true;
        } else if entry_type == "response_item"
            && payload_type == "message"
            && payload.get("role").and_then(Value::as_str) == Some("assistant")
        {
            let is_final = payload.get("channel").and_then(Value::as_str) == Some("final")
                || payload.get("phase").and_then(Value::as_str) == Some("final_answer");
            phase = if is_final {
                "idle".to_string()
            } else {
                "working".to_string()
            };
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "assistant", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if matches!(
            payload_type,
            "function_call_output" | "custom_tool_call_output"
        ) {
            if let Some(call_id) = payload.get("call_id").and_then(Value::as_str) {
                if state.pending_map.remove(call_id).is_some() {
                    phase = "working".to_string();
                    relevant = true;
                }
            }
        }

        if relevant {
            observed_at = advance_observed(
                observed_at,
                &[
                    entry.get("timestamp"),
                    payload.get("completed_at"),
                    payload.get("started_at"),
                ],
            );
        }
    }

    if !seen_any {
        return AttentionEvidence::unknown(fallback_observed_at);
    }
    state.initialized = true;
    state.phase = phase.clone();
    state.observed_at = observed_at;

    if live {
        if let Some(call_id) = state
            .async_order
            .iter()
            .rev()
            .find(|id| state.async_pending.contains_key(*id))
        {
            return AttentionEvidence::history(
                "waiting",
                state.activity_token.clone(),
                make_token("codex", "question", call_id),
                observed_at,
            );
        }
        if let Some(qtok) = state
            .pending_order
            .iter()
            .rev()
            .find_map(|id| state.pending_map.get(id).cloned())
        {
            return AttentionEvidence::history(
                "waiting",
                state.activity_token.clone(),
                Some(qtok),
                observed_at,
            );
        }
    }
    let final_phase = finalize_history_phase(&phase, live);
    AttentionEvidence::history(final_phase, state.activity_token.clone(), None, observed_at)
}

pub fn inspect_codex(session: &SnapshotSession) -> AttentionEvidence {
    if session.path.trim().is_empty() {
        return AttentionEvidence::unknown(stable_observed_at(session));
    }
    let path = Path::new(&session.path);
    if !session.live {
        let entries = read_jsonl_tail(path);
        let mut ephemeral = CodexReaderState::default();
        return inspect_codex_entries(false, stable_observed_at(session), &entries, &mut ephemeral);
    }
    let cache =
        CODEX_ATTENTION_READERS.get_or_init(|| Mutex::new((VecDeque::new(), HashMap::new())));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let key = session.path.clone();
    if !guard.1.contains_key(&key) {
        // Keep `VecDeque` and `HashMap` strictly synchronized so evicted keys never
        // collide with a newly inserted key.
        guard.0.retain(|k| k != &key);
        guard.0.push_back(key.clone());
        guard.1.insert(key.clone(), CodexReaderState::default());
        while guard.0.len() > 32 {
            if let Some(old) = guard.0.pop_front() {
                if old != key {
                    guard.1.remove(&old);
                }
            }
        }
    }
    let entries = {
        let state = guard.1.entry(key.clone()).or_default();
        read_codex_attention_delta(path, state)
    };
    let Some(entries) = entries else {
        guard.1.remove(&key);
        guard.0.retain(|k| k != &key);
        return AttentionEvidence::unknown(stable_observed_at(session));
    };
    let state = guard.1.entry(key).or_default();
    inspect_codex_entries(true, stable_observed_at(session), &entries, state)
}

/// Returns the active pending Codex `request_user_input_async` prompt state
/// (request id, native question list, and remaining unanswered indices) for `path`.
pub fn codex_async_question_state(path_str: &str) -> Option<CodexAsyncQuestionState> {
    if path_str.trim().is_empty() {
        return None;
    }
    let path = Path::new(path_str);
    if !path.is_file() {
        return None;
    }
    let cache =
        CODEX_ATTENTION_READERS.get_or_init(|| Mutex::new((VecDeque::new(), HashMap::new())));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let key = path_str.to_string();
    if !guard.1.contains_key(&key) {
        guard.0.retain(|k| k != &key);
        guard.0.push_back(key.clone());
        guard.1.insert(key.clone(), CodexReaderState::default());
        while guard.0.len() > 32 {
            if let Some(old) = guard.0.pop_front() {
                if old != key {
                    guard.1.remove(&old);
                }
            }
        }
    }
    let entries = {
        let state = guard.1.entry(key.clone()).or_default();
        read_codex_attention_delta(path, state)
    };
    let Some(entries) = entries else {
        guard.1.remove(&key);
        guard.0.retain(|k| k != &key);
        return None;
    };
    let state = guard.1.entry(key).or_default();
    let _ = inspect_codex_entries(true, 0.0, &entries, state);
    let req_id = state
        .async_order
        .iter()
        .rev()
        .find(|id| {
            state
                .async_pending
                .get(*id)
                .is_some_and(|rem| !rem.is_empty())
        })?
        .clone();
    let remaining = state.async_pending.get(&req_id)?.clone();
    let questions = state.async_questions.get(&req_id)?.clone();
    if questions.is_empty() {
        return None;
    }
    Some(CodexAsyncQuestionState {
        request_id: req_id,
        questions,
        remaining,
    })
}

// ---------------------------------------------------------------------------
// 4. OpenCode Inspector (`_inspect_opencode` + `_inspect_opencode_v2_tail`)
// ---------------------------------------------------------------------------

struct OpenCodeV2Row {
    row_type: String,
    time_created: Option<f64>,
    time_updated: Option<f64>,
    id: String,
    data: Value,
}

fn inspect_opencode_v2_tail(
    tail: &[OpenCodeV2Row],
    live: bool,
    mut observed_at: f64,
) -> Option<AttentionEvidence> {
    let mut skipped_idle_failed = false;
    let mut newest_idx: Option<usize> = None;
    let mut relevant_times: Vec<f64> = Vec::new();

    for (idx, row) in tail.iter().enumerate() {
        match row.row_type.as_str() {
            "system" | "synthetic" | "compaction" | "agent-switched" | "model-switched" => {
                continue;
            }
            "idle" => {
                if row.data.get("outcome").and_then(Value::as_str) == Some("failed")
                    || row.data.get("reason").and_then(Value::as_str) == Some("failed")
                    || row.data.get("status").and_then(Value::as_str) == Some("failed")
                {
                    skipped_idle_failed = true;
                }
                continue;
            }
            "user" | "assistant" => {
                if let Some(t) = row.time_updated.or(row.time_created) {
                    relevant_times.push(t);
                }
                newest_idx = Some(idx);
                // Stop at the newest non-skipped row so older historical `idle(failed)` rows
                // never poison subsequent turns!
                break;
            }
            _ => continue,
        }
    }
    let newest = &tail[newest_idx?];
    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_map: HashMap<String, String> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut phase: &str;

    if newest.row_type == "user" {
        phase = "idle";
    } else if newest.row_type == "assistant" {
        let native = if !newest.id.is_empty() {
            newest.id.clone()
        } else {
            newest
                .time_updated
                .or(newest.time_created)
                .map(|t| format!("{t}"))
                .unwrap_or_default()
        };
        activity_token = make_token("opencode", "assistant", &native);
        let msg = &newest.data;
        if msg
            .get("error")
            .is_some_and(|e| !e.is_null() && e != &Value::Bool(false))
            || msg.get("finish").and_then(Value::as_str) == Some("stop")
        {
            phase = "idle";
        } else if msg.get("finish").and_then(Value::as_str) == Some("tool-calls") {
            phase = if live { "working" } else { "idle" };
        } else {
            let has_signal = msg
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                        (ty == "text"
                            && item
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty()))
                            || ty == "tool"
                    })
                });
            phase = if live && has_signal {
                "working"
            } else if !live {
                "idle"
            } else {
                "unknown"
            };
        }

        for row in tail {
            if row.row_type == "user" {
                break;
            }
            if row.row_type != "assistant" {
                continue;
            }
            if let Some(items) = row.data.get("content").and_then(Value::as_array) {
                for item in items {
                    if item.get("type").and_then(Value::as_str) != Some("tool") {
                        continue;
                    }
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    if !QUESTION_TOOLS.contains(&name) {
                        continue;
                    }
                    let state = item.get("state").and_then(Value::as_object);
                    let status = state
                        .and_then(|s| s.get("status"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let call_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&row.id);
                    if matches!(status, "pending" | "running") && !call_id.is_empty() {
                        let tok = make_token("opencode", "question", call_id)
                            .unwrap_or_else(|| call_id.to_string());
                        if !pending_map.contains_key(call_id) {
                            pending_order.push(call_id.to_string());
                        }
                        pending_map.insert(call_id.to_string(), tok);
                    } else if status == "completed" {
                        let has_answers = state
                            .and_then(|s| s.get("metadata"))
                            .and_then(Value::as_object)
                            .and_then(|m| m.get("answers"))
                            .is_some_and(|a| !a.is_null() && a != &Value::Array(vec![]));
                        if has_answers {
                            pending_map.remove(call_id);
                        } else if !call_id.is_empty() {
                            let tok = make_token("opencode", "question", call_id)
                                .unwrap_or_else(|| call_id.to_string());
                            if !pending_map.contains_key(call_id) {
                                pending_order.push(call_id.to_string());
                            }
                            pending_map.insert(call_id.to_string(), tok);
                        }
                    }
                }
            }
            if row.data.get("finish").and_then(Value::as_str) == Some("stop")
                || row
                    .data
                    .get("error")
                    .is_some_and(|e| !e.is_null() && e != &Value::Bool(false))
            {
                break;
            }
        }
    } else {
        phase = "unknown";
    }

    if skipped_idle_failed && phase == "working" {
        phase = "idle";
    }
    if let Some(max_t) = relevant_times.into_iter().reduce(f64::max) {
        observed_at = max_t;
    }
    if live {
        // `tail` is ordered `seq DESC`, so `pending_order.first()` is the newest pending question.
        if let Some(qtok) = pending_order
            .iter()
            .find_map(|id| pending_map.get(id).cloned())
        {
            return Some(AttentionEvidence::history(
                "waiting",
                activity_token,
                Some(qtok),
                observed_at,
            ));
        }
    }
    if !live {
        phase = "idle";
    }
    Some(AttentionEvidence::history(
        phase,
        activity_token,
        None,
        observed_at,
    ))
}

pub fn inspect_opencode(session: &SnapshotSession) -> AttentionEvidence {
    let mut observed_at = stable_observed_at(session);
    if session.path.is_empty() || session.id.is_empty() {
        return AttentionEvidence::unknown(observed_at);
    }
    let Some(conn) = open_sqlite_ro(Path::new(&session.path), false) else {
        return AttentionEvidence::unknown(observed_at);
    };
    let live = session.live;

    // Prefer v1 if session exists in v1 `session` table; otherwise try v2 `session_message`.
    let has_v1 = conn
        .query_row(
            "SELECT 1 FROM session WHERE id = ?1 LIMIT 1",
            [&session.id],
            |_| Ok(()),
        )
        .is_ok();
    if !has_v1 {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT type, time_created, time_updated, id, data FROM session_message \
             WHERE session_id = ?1 ORDER BY seq DESC, id DESC LIMIT ?2",
        ) {
            if let Ok(iter) = stmt.query_map(rusqlite::params![&session.id, DB_TAIL_ROWS], |r| {
                let tc = r.get::<_, Option<f64>>(1).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                let tu = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                Ok(OpenCodeV2Row {
                    row_type: r.get::<_, String>(0).unwrap_or_default(),
                    time_created: tc,
                    time_updated: tu,
                    id: r.get::<_, String>(3).unwrap_or_default(),
                    data: parse_json_str(r.get::<_, Option<String>>(4).ok().flatten()),
                })
            }) {
                let tail: Vec<OpenCodeV2Row> = iter.flatten().collect();
                if !tail.is_empty() {
                    if let Some(ev) = inspect_opencode_v2_tail(&tail, live, observed_at) {
                        return ev;
                    }
                }
            }
        }
    }

    // v1 tables (`message` + `part`)
    let messages: Vec<(String, Option<f64>, Option<f64>, Value)> = conn
        .prepare(
            "SELECT id, time_created, time_updated, data FROM message \
             WHERE session_id = ?1 ORDER BY time_created DESC, id DESC LIMIT ?2",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map(rusqlite::params![&session.id, DB_TAIL_ROWS], |r| {
                let tc = r.get::<_, Option<f64>>(1).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                let tu = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    tc,
                    tu,
                    parse_json_str(r.get::<_, Option<String>>(3).ok().flatten()),
                ))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    type OpenCodePartRow = (String, String, Option<f64>, Option<f64>, Value);
    let parts: Vec<OpenCodePartRow> = conn
        .prepare(
            "SELECT id, message_id, time_created, time_updated, data FROM part \
             WHERE session_id = ?1 ORDER BY time_created DESC, id DESC LIMIT ?2",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map(rusqlite::params![&session.id, DB_TAIL_ROWS], |r| {
                let tc = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                let tu = r.get::<_, Option<f64>>(3).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    tc,
                    tu,
                    parse_json_str(r.get::<_, Option<String>>(4).ok().flatten()),
                ))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    if messages.is_empty() && parts.is_empty() {
        return AttentionEvidence::unknown(observed_at);
    }

    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_map: HashMap<String, String> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut relevant_times: Vec<f64> = Vec::new();
    let newest_id = messages.first().map(|m| m.0.as_str()).unwrap_or("");
    let mut newest_has_parts = false;
    let mut newest_open_step = false;
    let mut running_tools = false;

    for (pid, mid, tc, tu, part) in parts.iter().rev() {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        if !newest_id.is_empty() && mid == newest_id {
            newest_has_parts = true;
            if ptype == "step-start" {
                newest_open_step = true;
            } else if ptype == "step-finish" {
                newest_open_step = false;
            }
        }
        if ptype != "tool" {
            continue;
        }
        if let Some(t) = tu.or(*tc) {
            relevant_times.push(t);
        }
        let call_id = part
            .get("callID")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(pid);
        let status = part
            .get("state")
            .and_then(Value::as_object)
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let tool_name = part.get("tool").and_then(Value::as_str).unwrap_or("");
        if QUESTION_TOOLS.contains(&tool_name) {
            if matches!(status, "pending" | "running") && !call_id.is_empty() {
                let tok = make_token("opencode", "question", call_id)
                    .unwrap_or_else(|| call_id.to_string());
                if !pending_map.contains_key(call_id) {
                    pending_order.push(call_id.to_string());
                }
                pending_map.insert(call_id.to_string(), tok);
            } else if !call_id.is_empty() {
                pending_map.remove(call_id);
            }
        } else if matches!(status, "pending" | "running")
            && (newest_id.is_empty() || mid == newest_id)
        {
            running_tools = true;
        }
    }

    let mut phase = "unknown";
    let mut newest_terminal = false;
    if let Some((mid, tc, tu, msg)) = messages.first() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if matches!(role, "assistant" | "user") {
            if let Some(t) = tu.or(*tc) {
                relevant_times.push(t);
            }
        }
        if role == "assistant" {
            let native = if !mid.is_empty() {
                mid.clone()
            } else {
                tu.or(*tc).map(|t| format!("{t}")).unwrap_or_default()
            };
            activity_token = make_token("opencode", "assistant", &native);
            let completed = msg
                .get("time")
                .and_then(Value::as_object)
                .and_then(|t| t.get("completed"))
                .is_some_and(|v| !v.is_null());
            let finish = msg.get("finish").and_then(Value::as_str).unwrap_or("");
            let has_err = msg
                .get("error")
                .is_some_and(|e| !e.is_null() && e != &Value::Bool(false));
            if has_err || finish == "stop" || completed {
                phase = "idle";
                newest_terminal = true;
            } else if live && (running_tools || newest_open_step || newest_has_parts) {
                phase = "working";
            } else {
                phase = "idle";
            }
        } else if role == "user" {
            phase = "idle";
        }
    }

    if live && !newest_terminal && (running_tools || newest_open_step) && phase != "waiting" {
        phase = "working";
    }
    if let Some(max_t) = relevant_times.into_iter().reduce(f64::max) {
        observed_at = max_t;
    }
    if live {
        if let Some(qtok) = pending_order
            .iter()
            .rev()
            .find_map(|id| pending_map.get(id).cloned())
        {
            return AttentionEvidence::history("waiting", activity_token, Some(qtok), observed_at);
        }
    }
    let final_phase = finalize_history_phase(phase, live);
    AttentionEvidence::history(final_phase, activity_token, None, observed_at)
}

// ---------------------------------------------------------------------------
// 5. Cursor Inspector (`_inspect_cursor` + minimal protobuf decoder)
// ---------------------------------------------------------------------------

fn cursor_store_path(path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_dir() {
        p.join("store.db")
    } else {
        p.to_path_buf()
    }
}

fn pb_read_varint(data: &[u8], mut index: usize) -> Option<(u64, usize)> {
    let mut shift = 0u32;
    let mut value = 0u64;
    while index < data.len() {
        let byte = data[index];
        index += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((value, index));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn pb_bytes_fields(data: &[u8]) -> HashMap<u64, Vec<&[u8]>> {
    let mut fields: HashMap<u64, Vec<&[u8]>> = HashMap::new();
    let mut index = 0usize;
    while index < data.len() {
        let Some((tag, next)) = pb_read_varint(data, index) else {
            break;
        };
        index = next;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                let Some((_, next)) = pb_read_varint(data, index) else {
                    break;
                };
                index = next;
            }
            2 => {
                let Some((len, next)) = pb_read_varint(data, index) else {
                    break;
                };
                index = next;
                let end = index.saturating_add(len as usize);
                if end > data.len() {
                    break;
                }
                fields.entry(field).or_default().push(&data[index..end]);
                index = end;
            }
            1 => {
                if index + 8 > data.len() {
                    break;
                }
                index += 8;
            }
            5 => {
                if index + 4 > data.len() {
                    break;
                }
                index += 4;
            }
            _ => break,
        }
    }
    fields
}

fn cursor_ask_question_id(data: &[u8]) -> Option<String> {
    if data.is_empty() || data[0] == b'{' {
        return None;
    }
    let from_fields = |fields: &HashMap<u64, Vec<&[u8]>>| -> Option<String> {
        let questions = fields.get(&23)?;
        let call_ids = fields.get(&57)?;
        if questions.is_empty() || call_ids.is_empty() {
            return None;
        }
        let raw = *call_ids.last()?;
        let s = String::from_utf8_lossy(raw).trim_matches('\0').to_string();
        (!s.is_empty()).then_some(s)
    };
    let fields = pb_bytes_fields(data);
    if let Some(found) = from_fields(&fields) {
        return Some(found);
    }
    if let Some(wrapped_list) = fields.get(&2) {
        for wrapped in wrapped_list {
            if let Some(found) = from_fields(&pb_bytes_fields(wrapped)) {
                return Some(found);
            }
        }
    }
    None
}

pub fn inspect_cursor(session: &SnapshotSession) -> AttentionEvidence {
    let store_path = cursor_store_path(&session.path);
    let wal_path = PathBuf::from(format!("{}-wal", store_path.display()));
    let observed_at = stable_observed_at(session)
        .max(path_mtime(&store_path))
        .max(path_mtime(&wal_path));
    if !store_path.is_file() {
        return AttentionEvidence::unknown(observed_at);
    }
    let has_wal = std::fs::metadata(&wal_path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false);
    let Some(conn) = open_sqlite_ro(&store_path, !session.live && !has_wal) else {
        return AttentionEvidence::unknown(observed_at);
    };

    let json_rows: Vec<(i64, Vec<u8>)> = conn
        .prepare(
            "SELECT rowid, data FROM blobs WHERE substr(data, 1, 1) = X'7B' \
             ORDER BY rowid DESC LIMIT ?1",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map([DB_TAIL_ROWS], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    let proto_rows: Vec<(i64, Vec<u8>)> = conn
        .prepare(
            "SELECT rowid, data FROM blobs WHERE substr(data, 1, 1) = X'12' \
             ORDER BY rowid DESC LIMIT ?1",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map([DB_TAIL_ROWS], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    let mut answered: HashSet<String> = HashSet::new();
    let mut tool_calls: HashSet<String> = HashSet::new();
    let mut question_order: Vec<String> = Vec::new();
    let mut questions: HashMap<String, String> = HashMap::new();
    let mut question_rowids: HashMap<String, i64> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut continuation_max = 0i64;
    let mut last_output_rowid = 0i64;
    let mut last_tool_activity_rowid = 0i64;
    let mut last_work_tool_rowid = 0i64;
    let min_json_rowid = json_rows.iter().map(|(r, _)| *r).min().unwrap_or(0);

    let mut note_question = |call_id: &str, rowid: i64| {
        if !questions.contains_key(call_id) {
            question_order.push(call_id.to_string());
        }
        let tok = make_token("cursor", "question", call_id).unwrap_or_else(|| call_id.to_string());
        questions.insert(call_id.to_string(), tok);
        let entry = question_rowids.entry(call_id.to_string()).or_insert(0);
        *entry = (*entry).max(rowid);
    };

    for (rowid, raw) in json_rows.iter().rev() {
        let Ok(msg) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg
            .get("content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut has_text = false;
        let mut has_ask_question = false;

        for part in content {
            let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
            let tool_name = part.get("toolName").and_then(Value::as_str).unwrap_or("");
            let call_id = part.get("toolCallId").and_then(Value::as_str).unwrap_or("");
            if ptype == "tool-result" && !call_id.is_empty() {
                answered.insert(call_id.to_string());
                last_tool_activity_rowid = last_tool_activity_rowid.max(*rowid);
                if tool_name != "AskQuestion" {
                    continuation_max = continuation_max.max(*rowid);
                    last_work_tool_rowid = last_work_tool_rowid.max(*rowid);
                }
            } else if ptype == "tool-call" && tool_name == "AskQuestion" && !call_id.is_empty() {
                has_ask_question = true;
                note_question(call_id, *rowid);
            } else if ptype == "tool-call" && !call_id.is_empty() {
                tool_calls.insert(call_id.to_string());
                last_tool_activity_rowid = last_tool_activity_rowid.max(*rowid);
                last_work_tool_rowid = last_work_tool_rowid.max(*rowid);
                continuation_max = continuation_max.max(*rowid);
                activity_token =
                    make_token("cursor", "tool", &rowid.to_string()).or(activity_token);
            } else if ptype == "text"
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                has_text = true;
            }
        }
        if has_text && !has_ask_question {
            continuation_max = continuation_max.max(*rowid);
            last_output_rowid = last_output_rowid.max(*rowid);
        }
        let terminal = msg
            .get("stopReason")
            .or_else(|| msg.get("finishReason"))
            .or_else(|| msg.get("stop_reason"))
            .or_else(|| msg.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_terminal = matches!(
            terminal,
            "stop" | "stopped" | "error" | "abort" | "aborted" | "cancelled"
        );
        let has_err = msg
            .get("error")
            .is_some_and(|e| !e.is_null() && e != &Value::Bool(false));
        if role == "assistant" && (has_text || has_err || is_terminal) {
            let kind = if has_err || is_terminal {
                "terminal"
            } else {
                "assistant"
            };
            activity_token = make_token("cursor", kind, &rowid.to_string());
            if has_err || is_terminal {
                last_output_rowid = last_output_rowid.max(*rowid);
            }
        }
    }

    for (rowid, raw) in proto_rows.iter().rev() {
        if let Some(call_id) = cursor_ask_question_id(raw) {
            note_question(&call_id, *rowid);
        } else {
            continuation_max = continuation_max.max(*rowid);
            last_tool_activity_rowid = last_tool_activity_rowid.max(*rowid);
            last_work_tool_rowid = last_work_tool_rowid.max(*rowid);
            activity_token = make_token("cursor", "tool", &rowid.to_string()).or(activity_token);
        }
    }

    if session.live {
        let mut pending: Vec<String> = Vec::new();
        for call_id in &question_order {
            if answered.contains(call_id) {
                continue;
            }
            let qrow = question_rowids.get(call_id).copied().unwrap_or(0);
            if !json_rows.is_empty() && qrow < min_json_rowid {
                continue;
            }
            if qrow < continuation_max {
                continue;
            }
            if let Some(tok) = questions.get(call_id) {
                pending.push(tok.clone());
            }
        }
        if let Some(last_q) = pending.pop() {
            return AttentionEvidence::history(
                "waiting",
                activity_token,
                Some(last_q),
                observed_at,
            );
        }
    }

    let has_open_tools = tool_calls.iter().any(|id| !answered.contains(id));
    let tools_newest = last_work_tool_rowid > 0 && last_work_tool_rowid >= last_output_rowid;
    if session.live && (has_open_tools || tools_newest) {
        let tok = activity_token
            .or_else(|| make_token("cursor", "tool", &last_work_tool_rowid.to_string()));
        return AttentionEvidence::history("working", tok, None, observed_at);
    }
    if last_output_rowid > last_tool_activity_rowid {
        return AttentionEvidence::history("idle", activity_token, None, observed_at);
    }
    AttentionEvidence::history("unknown", activity_token, None, observed_at)
}

// ---------------------------------------------------------------------------
// 6. Antigravity Inspector (`_inspect_antigravity`)
// ---------------------------------------------------------------------------

fn antigravity_root_from_path(path: &Path) -> Option<PathBuf> {
    // Support `<root>/conversations/<cid>.pb` or `.db` directly as well as
    // `<root>/brain/<cid>/.system_generated/logs/transcript.jsonl`.
    if let Some(parent) = path.parent() {
        if parent.file_name().is_some_and(|n| n == "conversations") {
            return parent.parent().map(Path::to_path_buf);
        }
    }
    let logs = path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "logs"))?;
    let sys = logs
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == ".system_generated"))?;
    let conv = sys.parent()?;
    let brain = conv
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "brain"))?;
    brain.parent().map(Path::to_path_buf)
}

#[derive(Clone, Debug)]
struct AntigravitySummaryRow {
    status: String,
    not_fully_idle: bool,
    killed: bool,
    last_modified_time: Option<Value>,
    step_count: Option<i64>,
}

type AntigravitySummaryCacheMap =
    HashMap<PathBuf, (SqliteFileSig, Arc<HashMap<String, AntigravitySummaryRow>>)>;

fn antigravity_summary_cache() -> &'static Mutex<AntigravitySummaryCacheMap> {
    static CACHE: OnceLock<Mutex<AntigravitySummaryCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_antigravity_summary_map(root: &Path) -> Arc<HashMap<String, AntigravitySummaryRow>> {
    let db = root.join("conversation_summaries.db");
    let Some(sig) = sqlite_file_sig(&db) else {
        return Arc::new(HashMap::new());
    };
    {
        let guard = antigravity_summary_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, cached_map)) = guard.get(&db) {
            if *cached_sig == sig {
                return Arc::clone(cached_map);
            }
        }
    }

    let mut map = HashMap::new();
    if let Some(conn) = open_sqlite_ro(&db, false) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, status, not_fully_idle, killed, last_modified_time, step_count \
             FROM conversation_summaries",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let cid: String = r.get(0)?;
                let lmt = r
                    .get::<_, Option<String>>(4)
                    .ok()
                    .flatten()
                    .map(Value::String)
                    .or_else(|| {
                        r.get::<_, Option<f64>>(4)
                            .ok()
                            .flatten()
                            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
                    });
                let step_count = r.get::<_, Option<i64>>(5).ok().flatten();
                Ok((
                    cid,
                    AntigravitySummaryRow {
                        status: r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .unwrap_or_default(),
                        not_fully_idle: r.get::<_, i64>(2).unwrap_or(0) != 0,
                        killed: r.get::<_, i64>(3).unwrap_or(0) != 0,
                        last_modified_time: lmt,
                        step_count,
                    },
                ))
            }) {
                for (cid, row) in rows.flatten() {
                    map.insert(cid, row);
                }
            }
        } else if let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, status, not_fully_idle, killed, last_modified_time \
             FROM conversation_summaries",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let cid: String = r.get(0)?;
                let lmt = r
                    .get::<_, Option<String>>(4)
                    .ok()
                    .flatten()
                    .map(Value::String)
                    .or_else(|| {
                        r.get::<_, Option<f64>>(4)
                            .ok()
                            .flatten()
                            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
                    });
                Ok((
                    cid,
                    AntigravitySummaryRow {
                        status: r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .unwrap_or_default(),
                        not_fully_idle: r.get::<_, i64>(2).unwrap_or(0) != 0,
                        killed: r.get::<_, i64>(3).unwrap_or(0) != 0,
                        last_modified_time: lmt,
                        step_count: None,
                    },
                ))
            }) {
                for (cid, row) in rows.flatten() {
                    map.insert(cid, row);
                }
            }
        }
    }

    let arc = Arc::new(map);
    {
        let mut guard = antigravity_summary_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 8 && !guard.contains_key(&db) {
            guard.clear();
        }
        guard.insert(db, (sig, Arc::clone(&arc)));
    }
    arc
}

fn read_antigravity_summary(cid: &str, path: &Path) -> Option<AntigravitySummaryRow> {
    let root = antigravity_root_from_path(path)?;
    load_antigravity_summary_map(&root).get(cid).cloned()
}

fn is_antigravity_compact_user_input(entry: &Value) -> bool {
    let Some(raw) = entry.get("content").and_then(Value::as_str) else {
        return false;
    };
    let body = if let Some(start) = raw.find("<USER_REQUEST>") {
        let rest = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = rest.find("</USER_REQUEST>") {
            rest[..end].trim()
        } else {
            rest.trim()
        }
    } else {
        raw.trim()
    };
    body == "/compact"
        || body
            .strip_prefix("/compact")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// Returns active non-synthetic Antigravity async tokens for control-plane diffing.
pub fn antigravity_pending_async(session: &SnapshotSession) -> HashSet<String> {
    if session.source != "antigravity" || session.path.is_empty() || session.path.ends_with(".db") {
        return HashSet::new();
    }
    let path = Path::new(&session.path);
    let raw_entries = read_jsonl_tail(path);
    let mut tracker = AntigravityTurnTracker::new();
    for (idx, entry) in merge_turn_errors(path, raw_entries.into_iter()).enumerate() {
        tracker.observe(&entry, idx + 1);
    }
    if let Some(proc_start) = effective_process_start_secs(session) {
        tracker.prune_async_before(proc_start - PROCESS_BIRTH_SLACK_SECS);
    }
    tracker.real_pending_async().into_iter().collect()
}

pub fn inspect_antigravity(session: &SnapshotSession) -> AttentionEvidence {
    let path = Path::new(&session.path);
    let cid = session.id.trim();
    let db_row = if !cid.is_empty() && !session.path.is_empty() {
        read_antigravity_summary(cid, path)
    } else {
        None
    };

    let raw_entries = if !session.path.is_empty() && !session.path.ends_with(".db") {
        read_jsonl_tail(path)
    } else {
        Vec::new()
    };
    let entries: Vec<Value> = if !session.path.is_empty() {
        merge_turn_errors(path, raw_entries.into_iter()).collect()
    } else {
        raw_entries
    };

    let mut phase = "unknown";
    let mut activity_token: Option<String> = None;
    let mut observed_at = stable_observed_at(session);
    let mut pending_question: Option<String> = None;
    let mut open_tools = 0usize;
    let proc_birth_cutoff =
        effective_process_start_secs(session).map(|ts| ts - PROCESS_BIRTH_SLACK_SECS);
    let mut tracker = AntigravityTurnTracker::new();
    let mut last_entry: Option<&Value> = None;
    let mut last_user_was_compact = false;
    let mut tail_compact_checkpoint = false;

    for (idx, entry) in entries.iter().enumerate() {
        last_entry = Some(entry);
        tracker.observe(entry, idx + 1);
        let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let step_str = entry.get("step_index").and_then(value_to_native_string);
        let created_at = entry.get("created_at").or_else(|| entry.get("timestamp"));
        let native = event_native(entry, &["step_index", "created_at", "timestamp"]);
        observed_at = advance_observed(observed_at, &[created_at]);

        if etype == "USER_INPUT" {
            pending_question = None;
            open_tools = 0;
            last_user_was_compact = is_antigravity_compact_user_input(entry);
            tail_compact_checkpoint = false;
            if matches!(status.as_str(), "ERROR" | "CANCELED" | "CANCELLED") {
                phase = "idle";
                last_user_was_compact = false;
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "error", n))
                {
                    activity_token = Some(tok);
                }
            } else {
                phase = "working";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "user", n))
                {
                    activity_token = Some(tok);
                }
            }
        } else if etype == "PLANNER_RESPONSE" {
            last_user_was_compact = false;
            tail_compact_checkpoint = false;
            let tool_calls = entry
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if !tool_calls.is_empty() {
                let has_question = tool_calls
                    .iter()
                    .any(|tc| tc.get("name").and_then(Value::as_str) == Some("ask_question"));
                pending_question = if has_question {
                    let qid = format!(
                        "{cid}:{}",
                        step_str.as_deref().or(native.as_deref()).unwrap_or("")
                    );
                    make_token("antigravity", "question", &qid)
                } else {
                    None
                };
                open_tools = tool_calls.len();
                phase = if has_question { "waiting" } else { "working" };
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "planner_tools", n))
                {
                    activity_token = Some(tok);
                }
            } else {
                pending_question = None;
                open_tools = 0;
                let has_real_async = tracker.has_real_pending_async_since(proc_birth_cutoff);
                if status == "RUNNING" {
                    phase = "working";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "planner_running", n))
                    {
                        activity_token = Some(tok);
                    }
                } else if has_real_async {
                    phase = "working";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "async_pending", n))
                    {
                        activity_token = Some(tok);
                    }
                } else if matches!(
                    status.as_str(),
                    "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
                ) {
                    phase = "idle";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "error", n))
                    {
                        activity_token = Some(tok);
                    }
                } else if status == "DONE" {
                    phase = "idle";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "done", n))
                    {
                        activity_token = Some(tok);
                    }
                }
            }
        } else if etype == "GENERIC" {
            last_user_was_compact = false;
            tail_compact_checkpoint = false;
            if status == "RUNNING" {
                phase = "working";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "generic_running", n))
                {
                    activity_token = Some(tok);
                }
            } else if matches!(status.as_str(), "DONE" | "ERROR" | "INVALID") {
                open_tools = open_tools.saturating_sub(1);
                if open_tools == 0 {
                    pending_question = None;
                }
                phase = "working";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "generic_done", n))
                {
                    activity_token = Some(tok);
                }
            }
        } else if etype == "ERROR_MESSAGE" {
            last_user_was_compact = false;
            tail_compact_checkpoint = false;
            pending_question = None;
            open_tools = 0;
            phase = "idle";
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("antigravity", "error", n))
            {
                activity_token = Some(tok);
            }
        } else if etype == "CHECKPOINT" {
            let terminal = matches!(
                status.as_str(),
                "DONE" | "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
            );
            if last_user_was_compact && terminal {
                pending_question = None;
                open_tools = 0;
                last_user_was_compact = false;
                tail_compact_checkpoint = true;
                if !tracker.has_real_pending_async_since(proc_birth_cutoff) {
                    phase = "idle";
                }
            } else {
                tail_compact_checkpoint = false;
            }
        } else {
            tail_compact_checkpoint = false;
        }
    }

    if last_entry.is_none() && db_row.is_none() {
        return AttentionEvidence::unknown(stable_observed_at(session));
    }
    let killed = db_row.as_ref().is_some_and(|r| r.killed);
    if let Some(qtok) = pending_question {
        if session.live && !killed {
            return AttentionEvidence::history("waiting", activity_token, Some(qtok), observed_at);
        }
    }

    if let Some(cutoff) = proc_birth_cutoff {
        tracker.prune_async_before(cutoff);
    }
    let has_pending_async = tracker.has_real_pending_async();
    let tail_ended = tail_compact_checkpoint
        || last_entry.is_some_and(|e| {
            let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
            let has_tools = e
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let st = e
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            (ty == "PLANNER_RESPONSE"
                && !has_tools
                && matches!(
                    st.as_str(),
                    "DONE" | "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
                ))
                || ty == "ERROR_MESSAGE"
        });
    let mut background_only = tail_ended && has_pending_async && phase == "working";

    if let Some(ref row) = db_row {
        let db_ts = parse_timestamp_value(row.last_modified_time.as_ref()).unwrap_or(0.0);
        if db_ts > observed_at {
            observed_at = db_ts;
        }
        let tail_ts = last_entry
            .and_then(|e| parse_timestamp_value(e.get("created_at").or_else(|| e.get("timestamp"))))
            .unwrap_or(0.0);
        let tail_step_index = last_entry.and_then(|e| e.get("step_index").and_then(Value::as_i64));
        let db_covers_tail = row
            .step_count
            .is_some_and(|cnt| tail_step_index.is_some_and(|si| cnt > si));
        let db_lagging = !db_covers_tail
            && (db_ts <= 0.0
                || (tail_ts > 0.0 && (tail_ts > db_ts || (!tail_ended && tail_ts + 1.0 > db_ts))));
        let stale_running_db = tail_ended
            && !has_pending_async
            && phase == "idle"
            && tail_ts > 0.0
            && (db_ts <= 0.0 || tail_ts + 1.0 > db_ts);
        let db_native = row
            .last_modified_time
            .as_ref()
            .and_then(value_to_native_string)
            .unwrap_or_else(|| cid.to_string());

        if row.killed {
            phase = "idle";
            background_only = false;
            if let Some(tok) = make_token("antigravity", "killed", &db_native) {
                activity_token = Some(tok);
            }
        } else if stale_running_db {
            // Keep newer idle transcript over lagging summary DB.
            background_only = false;
        } else if row.status == "CASCADE_RUN_STATUS_RUNNING" {
            phase = "working";
            background_only =
                tail_ended && has_pending_async && (db_ts <= 0.0 || tail_ts + 1.0 > db_ts);
            if activity_token.is_none() {
                activity_token = make_token("antigravity", "db_running", &db_native);
            }
        } else if row.status == "CASCADE_RUN_STATUS_IDLE" {
            if row.not_fully_idle {
                phase = "working";
                background_only = tail_ended;
                if activity_token.is_none() {
                    activity_token = make_token("antigravity", "db_not_idle", &db_native);
                }
            } else if has_pending_async
                && last_entry.and_then(|e| e.get("type").and_then(Value::as_str))
                    != Some("ERROR_MESSAGE")
            {
                // Active non-daemon background task/subagent keeps working even when
                // summaries DB flips to IDLE (`not_fully_idle = 0`).
                phase = "working";
                background_only = tail_ended;
                if activity_token.is_none() {
                    activity_token = make_token("antigravity", "async_pending", &db_native);
                }
            } else if db_lagging && matches!(phase, "working" | "waiting") {
                // Keep fresher transcript phase.
            } else {
                phase = "idle";
                background_only = false;
                if !tail_ended && activity_token.is_none() {
                    activity_token = make_token("antigravity", "db_idle", &db_native);
                }
            }
        } else if row.not_fully_idle {
            phase = "working";
            background_only = false;
            if activity_token.is_none() {
                activity_token = make_token("antigravity", "db_not_idle", &db_native);
            }
        }
    }

    let final_phase = finalize_history_phase(phase, session.live);
    if final_phase != "working" {
        background_only = false;
    }
    let ev = AttentionEvidence::history(final_phase, activity_token, None, observed_at)
        .with_background_only(background_only);
    apply_process_birth_guard(session, ev)
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-sig-{nanos}-{name}"));
        std::fs::write(&path, content).unwrap();
        path
    }

    fn stub_session(source: &str, id: &str, path: &Path, live: bool) -> SnapshotSession {
        SnapshotSession {
            source: source.into(),
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            keepalive_name: live.then(|| format!("corral-{source}-{id}")),
            path: path.to_string_lossy().to_string(),
            cwd: "/tmp".into(),
            cwd_display: "/tmp".into(),
            mtime: 1700000100.0,
            display_time: "just now".into(),
            time_source: "event".into(),
            event_time: Some(1700000100.0),
            file_mtime: 1700000100.0,
            size_bytes: 128,
            size_kb: 0.1,
            native_title: Some("Test".into()),
            fallback_title: "Test".into(),
            status_tag: String::new(),
            live,
            pid: None,
            pid_started_at: None,
            first_user_msg: "hi".into(),
            last_user_msg: "hi".into(),
            last_agent_msg: "ok".into(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(5),
            viewed_at: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        }
    }

    #[test]
    fn pi_tool_loop_stays_working_without_mutating_activity_token() {
        let jsonl = concat!(
            "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1700000010000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"round 1 done\"}]}}\n",
            "{\"type\":\"message\",\"id\":\"m2\",\"timestamp\":1700000020000,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"continue\"}]}}\n",
            "{\"type\":\"message\",\"id\":\"m3\",\"timestamp\":1700000030000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{\"type\":\"toolCall\",\"id\":\"tc1\",\"name\":\"bash\"}]}}\n",
        );
        let path = temp_file("pi.jsonl", jsonl);
        let s = stub_session("pi", "0866f01d", &path, true);
        let ev = inspect_pi(&s, &[]);
        assert_eq!(ev.phase, "working");
        // Activity token must still belong to round 1's `m1` stop, NOT `m3` toolUse!
        assert_eq!(ev.activity_token, make_token("pi", "assistant", "m1"));

        // Once round 2 finishes with `stop`, phase becomes idle and activity_token advances to m4.
        let jsonl2 = format!(
            "{jsonl}{{\"type\":\"message\",\"id\":\"m4\",\"timestamp\":1700000040000,\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"round 2 done\"}}]}}}}\n"
        );
        std::fs::write(&path, jsonl2).unwrap();
        let ev2 = inspect_pi(&s, &[]);
        assert_eq!(ev2.phase, "idle");
        assert_eq!(ev2.activity_token, make_token("pi", "assistant", "m4"));
        assert_ne!(ev2.activity_token, ev.activity_token);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn claude_ask_user_question_waiting_and_stop_idle() {
        let jsonl = "{\"type\":\"assistant\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-05T10:00:00Z\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"call_q1\",\"name\":\"AskUserQuestion\"}]}}\n";
        let path = temp_file("claude.jsonl", jsonl);
        let s = stub_session("claude", "c1", &path, true);
        let ev = inspect_claude(&s);
        assert_eq!(ev.phase, "waiting");
        assert_eq!(
            ev.question_token,
            make_token("claude", "question", "call_q1")
        );

        let jsonl2 = format!(
            "{jsonl}{{\"type\":\"user\",\"uuid\":\"u2\",\"timestamp\":\"2026-12-05T10:00:05Z\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"call_q1\"}}]}}}}\n{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"u3\",\"timestamp\":\"2026-12-05T10:00:10Z\"}}\n"
        );
        std::fs::write(&path, jsonl2).unwrap();
        let ev2 = inspect_claude(&s);
        assert_eq!(ev2.phase, "idle");
        assert_eq!(ev2.question_token, None);
        assert_eq!(ev2.activity_token, make_token("claude", "stop", "u3"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn codex_request_user_input_and_task_complete() {
        let jsonl = concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-05T10:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-12-05T10:00:02Z\",\"payload\":{\"type\":\"function_call\",\"name\":\"request_user_input\",\"call_id\":\"q99\"}}\n"
        );
        let path = temp_file("codex.jsonl", jsonl);
        let s = stub_session("codex", "x1", &path, true);
        let ev = inspect_codex(&s);
        assert_eq!(ev.phase, "waiting");
        assert_eq!(ev.question_token, make_token("codex", "question", "q99"));

        let jsonl2 = format!(
            "{jsonl}{{\"type\":\"event_msg\",\"timestamp\":\"2026-12-05T10:00:10Z\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t1\"}}}}\n"
        );
        std::fs::write(&path, jsonl2).unwrap();
        let ev2 = inspect_codex(&s);
        assert_eq!(ev2.phase, "idle");
        assert_eq!(ev2.question_token, None);
        assert_eq!(ev2.activity_token, make_token("codex", "complete", "t1"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn antigravity_ask_question_and_done() {
        let jsonl = concat!(
            "{\"type\":\"USER_INPUT\",\"step_index\":1,\"created_at\":\"2026-12-05T10:00:00Z\"}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-05T10:00:02Z\",\"tool_calls\":[{\"name\":\"ask_question\"}]}\n"
        );
        let path = temp_file("agy.jsonl", jsonl);
        let s = stub_session("antigravity", "cid-1", &path, true);
        let ev = inspect_antigravity(&s);
        assert_eq!(ev.phase, "waiting");
        assert_eq!(
            ev.question_token,
            make_token("antigravity", "question", "cid-1:2")
        );

        let jsonl2 = format!(
            "{jsonl}{{\"type\":\"PLANNER_RESPONSE\",\"step_index\":3,\"status\":\"DONE\",\"created_at\":\"2026-12-05T10:00:10Z\",\"tool_calls\":[]}}\n"
        );
        std::fs::write(&path, jsonl2).unwrap();
        let ev2 = inspect_antigravity(&s);
        assert_eq!(ev2.phase, "idle");
        assert_eq!(ev2.question_token, None);
        assert_eq!(ev2.activity_token, make_token("antigravity", "done", "3"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn antigravity_compact_checkpoint_and_summary_step_count_settle_idle_without_regressing_midturn_compaction(
    ) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-sig-agy-compact-{nanos}"));
        let logs = root
            .join("brain")
            .join("cid-compact")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let transcript = logs.join("transcript_full.jsonl");

        // 1) Manual /compact followed by CHECKPOINT (DONE), with NO summary DB yet:
        //    must settle idle without minting a brand-new unread activity token.
        let compact_jsonl = concat!(
            "{\"step_index\":1173,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T03:58:51Z\",\"content\":\"Done\"}\n",
            "{\"step_index\":1174,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:01Z\",\"content\":\"<USER_REQUEST>\\n/compact\\n</USER_REQUEST>\"}\n",
            "{\"step_index\":1175,\"source\":\"SYSTEM\",\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:05Z\",\"content\":\"# Resuming from a compaction\"}\n"
        );
        std::fs::write(&transcript, compact_jsonl).unwrap();
        let s = stub_session("antigravity", "cid-compact", &transcript, true);
        let ev_no_db = inspect_antigravity(&s);
        assert_eq!(ev_no_db.phase, "idle");
        assert_eq!(
            ev_no_db.activity_token,
            make_token("antigravity", "user", "1174")
        );

        // 2) With conversation_summaries.db updated to CASCADE_RUN_STATUS_IDLE and
        //    step_count=1176, even though last_modified_time stayed at USER_INPUT (04:00:01):
        let db_path = root.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                step_count INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL DEFAULT '',
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT ''
             );
             INSERT INTO conversation_summaries VALUES (
                'cid-compact', 1176, 'CASCADE_RUN_STATUS_IDLE', 0, 0, '2026-12-14 04:00:01.786427+00:00'
             );",
        )
        .unwrap();
        let ev_with_db = inspect_antigravity(&s);
        assert_eq!(ev_with_db.phase, "idle");

        // 3) Even if a non-/compact system step is appended without bumping last_modified_time,
        //    step_count covering the tail step lets CASCADE_RUN_STATUS_IDLE win;
        //    whereas if step_count is behind (1175 < 1176) on a new normal user prompt,
        //    db_lagging still protects the fresher working state.
        let normal_prompt_jsonl = concat!(
            "{\"step_index\":1173,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T03:58:51Z\",\"content\":\"Done\"}\n",
            "{\"step_index\":1174,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:01Z\",\"content\":\"<USER_REQUEST>\\n/compact\\n</USER_REQUEST>\"}\n",
            "{\"step_index\":1175,\"source\":\"SYSTEM\",\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:05Z\",\"content\":\"# Resuming from a compaction\"}\n",
            "{\"step_index\":1176,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:10Z\",\"content\":\"<USER_REQUEST>\\nnext task\\n</USER_REQUEST>\"}\n"
        );
        std::fs::write(&transcript, normal_prompt_jsonl).unwrap();
        let ev_next_prompt = inspect_antigravity(&s);
        assert_eq!(ev_next_prompt.phase, "working");

        // 4) Mid-turn automatic compaction (GENERIC DONE -> CHECKPOINT DONE while DB is RUNNING):
        //    must remain working.
        let midturn_jsonl = concat!(
            "{\"step_index\":564,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-13T13:21:50Z\",\"tool_calls\":[{\"name\":\"run_command\"}]}\n",
            "{\"step_index\":565,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-13T13:21:56Z\",\"content\":\"ok\"}\n",
            "{\"step_index\":566,\"source\":\"SYSTEM\",\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-12-13T13:21:59Z\",\"content\":\"# Resuming from a compaction\"}\n"
        );
        std::fs::write(&transcript, midturn_jsonl).unwrap();
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 567, status = 'CASCADE_RUN_STATUS_RUNNING', last_modified_time = '2026-12-13 13:21:56+00:00' WHERE conversation_id = 'cid-compact'",
            [],
        )
        .unwrap();
        let ev_midturn = inspect_antigravity(&s);
        assert_eq!(ev_midturn.phase, "working");

        drop(conn);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn opencode_v1_question_waiting_and_stop_idle() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("corral-sig-oc-{nanos}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY);
             CREATE TABLE message (id TEXT, session_id TEXT, time_created REAL, time_updated REAL, data TEXT);
             CREATE TABLE part (id TEXT, message_id TEXT, session_id TEXT, time_created REAL, time_updated REAL, data TEXT);
             INSERT INTO session VALUES ('ses_1');
             INSERT INTO message VALUES ('m1', 'ses_1', 1700000100000, 1700000100000, '{\"role\":\"assistant\"}');
             INSERT INTO part VALUES ('p1', 'm1', 'ses_1', 1700000100000, 1700000100000, '{\"type\":\"tool\",\"tool\":\"question\",\"callID\":\"q_oc1\",\"state\":{\"status\":\"running\"}}');",
        )
        .unwrap();
        let s = stub_session("opencode", "ses_1", &db_path, true);
        let ev = inspect_opencode(&s);
        assert_eq!(ev.phase, "waiting");
        assert_eq!(
            ev.question_token,
            make_token("opencode", "question", "q_oc1")
        );

        conn.execute(
            "UPDATE part SET data = '{\"type\":\"tool\",\"tool\":\"question\",\"callID\":\"q_oc1\",\"state\":{\"status\":\"completed\"}}' WHERE id = 'p1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE message SET data = '{\"role\":\"assistant\",\"finish\":\"stop\"}' WHERE id = 'm1'",
            [],
        )
        .unwrap();
        let ev2 = inspect_opencode(&s);
        assert_eq!(ev2.phase, "idle");
        assert_eq!(ev2.question_token, None);
        assert_eq!(
            ev2.activity_token,
            make_token("opencode", "assistant", "m1")
        );
        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn cursor_working_tool_and_idle_assistant_reply() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("corral-sig-cur-{nanos}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE blobs (data BLOB);
             INSERT INTO blobs VALUES (CAST('{\"role\":\"assistant\",\"content\":[{\"type\":\"tool-call\",\"toolName\":\"Shell\",\"toolCallId\":\"tc1\"}]}' AS BLOB));",
        )
        .unwrap();
        let s = stub_session("cursor", "cur_1", &db_path, true);
        let ev = inspect_cursor(&s);
        assert_eq!(ev.phase, "working");

        conn.execute(
            "INSERT INTO blobs VALUES (CAST('{\"role\":\"tool\",\"content\":[{\"type\":\"tool-result\",\"toolName\":\"Shell\",\"toolCallId\":\"tc1\"}]}' AS BLOB))",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blobs VALUES (CAST('{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"All done\"}]}' AS BLOB))",
            [],
        )
        .unwrap();
        let ev2 = inspect_cursor(&s);
        assert_eq!(ev2.phase, "idle");
        assert_eq!(ev2.activity_token, make_token("cursor", "terminal", "3"));
        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }
}
