//! Schema-compatible `session-attention.sqlite3` state machine and store.
//!
//! Direct Rust port of Python `src/corral/attention.py` + `src/corral/activity_board.py`.
//! Shares the exact SQLite tables (`attention_meta`, `session_attention`,
//! `session_views`, `attention_evidence_cache`) with `corral-tui-rs`, `corral-remote`,
//! and Apple clients, preserving `seen_token` across background syncs so read/unread
//! states never regress.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static DAEMON_WAKE_GEN: AtomicU64 = AtomicU64::new(0);
static DAEMON_LAST_TICK_SECS: AtomicU64 = AtomicU64::new(0);
static DAEMON_WAKE_SIGNAL: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

fn daemon_wake_signal() -> &'static (Mutex<u64>, Condvar) {
    DAEMON_WAKE_SIGNAL.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

/// Wakes any sleeping `corral-daemon` scan loop immediately after an interactive RPC mutation
/// or native runtime filesystem write.
pub fn notify_daemon_wake() {
    let next = DAEMON_WAKE_GEN
        .fetch_add(1, Ordering::Release)
        .wrapping_add(1);
    let (lock, cvar) = daemon_wake_signal();
    if let Ok(mut guard) = lock.lock() {
        *guard = next;
    }
    cvar.notify_all();
}

/// Returns the current wake counter observed by `corral-daemon` before sleeping.
pub fn daemon_wake_generation() -> u64 {
    DAEMON_WAKE_GEN.load(Ordering::Acquire)
}

/// Blocks the calling daemon thread until `daemon_wake_generation() != since_gen` or
/// `timeout` elapses, waking in sub-millisecond latency without polling sleeps.
pub fn wait_for_daemon_wake(since_gen: u64, timeout: Duration) -> bool {
    if DAEMON_WAKE_GEN.load(Ordering::Acquire) != since_gen {
        return true;
    }
    if timeout.is_zero() {
        return false;
    }
    let (lock, cvar) = daemon_wake_signal();
    let deadline = Instant::now() + timeout;
    let Ok(mut guard) = lock.lock() else {
        std::thread::sleep(timeout.min(Duration::from_millis(50)));
        return DAEMON_WAKE_GEN.load(Ordering::Acquire) != since_gen;
    };
    while DAEMON_WAKE_GEN.load(Ordering::Acquire) == since_gen {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let Ok((next_guard, wait_res)) = cvar.wait_timeout(guard, remaining) else {
            break;
        };
        guard = next_guard;
        if wait_res.timed_out() {
            break;
        }
    }
    DAEMON_WAKE_GEN.load(Ordering::Acquire) != since_gen
}

/// Records the wall-clock unix seconds of the most recent completed daemon tick.
pub fn record_daemon_tick(now_secs: u64) {
    DAEMON_LAST_TICK_SECS.store(now_secs, Ordering::Release);
}

/// Returns the unix timestamp (seconds) of the last completed daemon tick, or `0` if none.
pub fn last_daemon_tick_unix() -> u64 {
    DAEMON_LAST_TICK_SECS.load(Ordering::Acquire)
}

use anyhow::{Context, Result};
use rusqlite::{params, Connection};

use crate::attention_signals::{evidence_cache_sig, inspect_session, AttentionEvidence};
use crate::control::DelegatedRunInfo;
use crate::identity::{load_active_pi_claims, PiClaim};
use crate::snapshot::{SidebarSnapshot, SnapshotSession};

const ATTENTION_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS attention_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_attention (
    runtime_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    phase TEXT NOT NULL,
    activity_token TEXT,
    question_token TEXT,
    seen_token TEXT,
    observed_at REAL NOT NULL,
    source TEXT NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY(runtime_id, session_id)
);
CREATE INDEX IF NOT EXISTS session_attention_updated
    ON session_attention(updated_at);
CREATE TABLE IF NOT EXISTS session_views (
    runtime_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    viewed_at REAL NOT NULL,
    PRIMARY KEY(runtime_id, session_id)
);
CREATE INDEX IF NOT EXISTS session_views_viewed
    ON session_views(viewed_at);
CREATE TABLE IF NOT EXISTS attention_evidence_cache (
    runtime_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    sig TEXT NOT NULL,
    phase TEXT NOT NULL,
    activity_token TEXT,
    question_token TEXT,
    observed_at REAL NOT NULL,
    source TEXT NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY(runtime_id, session_id)
);
CREATE INDEX IF NOT EXISTS attention_evidence_cache_updated
    ON attention_evidence_cache(updated_at);
"#;

pub fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn clean_token(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Returns `true` for the temporary v1.0.18 Rust colon-delimited token format
/// (`<status_tag>:<unix_ts>:<loop_count>`) so upgrades to canonical 24-hex SHA-256
/// tokens can migrate already-read rows cleanly without flashing red.
pub fn is_legacy_rust_colon_token(tok: &str) -> bool {
    let mut parts = tok.rsplitn(3, ':');
    let (Some(loops), Some(ts), Some(_status)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !loops.is_empty()
        && loops.bytes().all(|b| b.is_ascii_digit())
        && !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
}

pub const SUBMIT_OBSERVER_GRACE_SECONDS: f64 = 15.0;

fn source_rank(source: &str) -> u8 {
    match source {
        "observer" | "observer:submit" | "corral-daemon-rs:a2a" => 2,
        _ => 1,
    }
}

fn normalize_source(source: &str) -> &'static str {
    if source == "observer:submit" {
        "observer:submit"
    } else if source == "observer" || source == "corral-daemon-rs:a2a" {
        "observer"
    } else {
        "history"
    }
}

fn is_observer_source(source: &str) -> bool {
    matches!(normalize_source(source), "observer" | "observer:submit")
}

fn normalize_phase(phase: &str) -> &'static str {
    match phase {
        "working" => "working",
        "waiting" => "waiting",
        "idle" => "idle",
        _ => "unknown",
    }
}

#[derive(Clone, Debug, PartialEq)]
struct StoredState {
    phase: String,
    activity_token: Option<String>,
    question_token: Option<String>,
    seen_token: Option<String>,
    observed_at: f64,
    source: String,
    updated_at: f64,
}

fn current_fact_time(ev_observed: f64, current: Option<&StoredState>, now: f64) -> f64 {
    let cur = current.map(|c| c.observed_at + 1e-6).unwrap_or(0.0);
    ev_observed.max(cur).max(now)
}

fn is_newer(ev: &AttentionEvidence, current: &StoredState) -> bool {
    // Allow seamless migration from v1.0.18 colon-format tokens back to canonical 24-hex tokens.
    if current
        .activity_token
        .as_deref()
        .is_some_and(is_legacy_rust_colon_token)
        && ev
            .activity_token
            .as_deref()
            .is_some_and(|t| !is_legacy_rust_colon_token(t))
    {
        return true;
    }
    if ev.observed_at > current.observed_at {
        return true;
    }
    if ev.observed_at < current.observed_at {
        return false;
    }
    let inc_rank = source_rank(&ev.source);
    let cur_rank = source_rank(&current.source);
    if inc_rank != cur_rank {
        return inc_rank > cur_rank;
    }
    let ev_act = clean_token(ev.activity_token.as_deref());
    let ev_q = clean_token(ev.question_token.as_deref());
    (ev.phase != "unknown" && ev.phase != current.phase)
        || (ev_act.is_some() && ev_act != current.activity_token)
        || (ev_q.is_some() && ev_q != current.question_token)
}

fn observer_event_name<'a>(source: &'a str, activity_token: Option<&'a str>) -> &'a str {
    if !is_observer_source(source) {
        return "";
    }
    let Some(tok) = activity_token else {
        return "";
    };
    tok.rsplit_once(':').map(|(_, ev)| ev).unwrap_or("")
}

fn apply_evidence(
    current: Option<&StoredState>,
    ev: &AttentionEvidence,
    baseline_new_activity: bool,
    now: f64,
    suppress_synthetic_terminal: bool,
) -> StoredState {
    let mut activity_token = clean_token(ev.activity_token.as_deref());
    let mut question_token = clean_token(ev.question_token.as_deref());
    let observed_at = if ev.observed_at > 0.0 && ev.observed_at.is_finite() {
        ev.observed_at
    } else {
        now
    };

    // Match Python `attention.py::_apply_evidence` observer guards.
    let mut coerced_current = current.cloned();
    if let Some(ref mut cur) = coerced_current {
        if cur.phase == "working"
            && observer_event_name(&cur.source, cur.activity_token.as_deref())
                == "afterAgentResponse"
        {
            // Legacy versions recorded afterAgentResponse as working; coerce to idle.
            cur.phase = "idle".to_string();
        }
        if cur.phase == "waiting"
            && cur.question_token.is_some()
            && is_observer_source(&ev.source)
            && !matches!(
                observer_event_name(&ev.source, ev.activity_token.as_deref()),
                "beforeSubmitPrompt" | "sessionEnd" | ""
            )
        {
            // `stop` / `afterAgentResponse` does not answer a pending structured question.
            return cur.clone();
        }
        if cur.phase == "working"
            && observer_event_name(&cur.source, cur.activity_token.as_deref())
                == "beforeSubmitPrompt"
            && !is_observer_source(&ev.source)
            && ev.phase == "idle"
        {
            // Intermediate assistant text must not extinguish a Cursor `beforeSubmitPrompt` turn.
            return cur.clone();
        }
    }
    let current = coerced_current.as_ref();

    if let Some(cur) = current {
        let mut ev_with_ts = ev.clone();
        ev_with_ts.observed_at = observed_at;
        if !is_newer(&ev_with_ts, cur) {
            return cur.clone();
        }
    }

    let previous_phase = current.map(|c| c.phase.as_str()).unwrap_or("unknown");
    let mut phase = normalize_phase(&ev.phase);
    if phase == "unknown" {
        if let Some(cur) = current {
            phase = normalize_phase(&cur.phase);
        }
    }
    if phase == "waiting" && question_token.is_none() {
        if let Some(cur) = current {
            phase = normalize_phase(&cur.phase);
            question_token = cur.question_token.clone();
        } else {
            phase = "unknown";
            question_token = None;
        }
    } else if matches!(phase, "working" | "idle") {
        question_token = None;
    } else if phase == "unknown" {
        if let Some(cur) = current {
            question_token = cur.question_token.clone();
        }
    }

    if activity_token.is_none() {
        if let Some(cur) = current {
            activity_token = cur.activity_token.clone();
        }
    }

    if let Some(cur) = current {
        if !suppress_synthetic_terminal
            && matches!(previous_phase, "working" | "waiting")
            && phase == "idle"
            && activity_token == cur.activity_token
        {
            // Synthesize a terminal token so task completion is visible even if the runtime
            // wrote no separate final assistant message.
            activity_token = Some(format!("terminal:{observed_at:.6}"));
        }
    }

    let seen_token = match current {
        None => {
            if baseline_new_activity {
                activity_token.clone()
            } else {
                None
            }
        }
        Some(cur) => {
            // Migrate already-read v1.0.18 colon-format rows cleanly to canonical 24-hex tokens.
            let was_read_legacy_rust = cur
                .activity_token
                .as_deref()
                .is_some_and(is_legacy_rust_colon_token)
                && cur.seen_token == cur.activity_token
                && activity_token
                    .as_deref()
                    .is_some_and(|t| !is_legacy_rust_colon_token(t));
            if was_read_legacy_rust {
                activity_token.clone()
            } else {
                cur.seen_token.clone()
            }
        }
    };

    StoredState {
        phase: phase.to_string(),
        activity_token,
        question_token,
        seen_token,
        observed_at,
        source: normalize_source(&ev.source).to_string(),
        updated_at: now,
    }
}

struct CachedAttentionConn {
    path: PathBuf,
    conn: Connection,
}

static ATTENTION_CONN: OnceLock<Mutex<Option<CachedAttentionConn>>> = OnceLock::new();

fn open_rw(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed creating dir {}", parent.display()))?;
    }
    let conn = Connection::open(db_path)
        .with_context(|| format!("failed opening attention db {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_millis(1500))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA wal_autocheckpoint=200;",
    )?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    conn.execute_batch(ATTENTION_SCHEMA_SQL)?;
    conn.execute(
        "INSERT OR IGNORE INTO attention_meta(key, value) VALUES('schema_version', '1')",
        [],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO attention_meta(key, value) VALUES('created_at', ?1)",
        params![format!("{:.6}", now_unix_f64())],
    )?;
    Ok(conn)
}

fn with_attention_conn<T>(db_path: &Path, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let mutex = ATTENTION_CONN.get_or_init(|| Mutex::new(None));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    let needs_open = match guard.as_ref() {
        Some(cached) => cached.path != db_path || !db_path.exists(),
        None => true,
    };
    if needs_open {
        *guard = Some(CachedAttentionConn {
            path: db_path.to_path_buf(),
            conn: open_rw(db_path)?,
        });
    }
    let Some(cached) = guard.as_ref() else {
        anyhow::bail!("attention connection missing");
    };
    let res = f(&cached.conn);
    if res.is_err() {
        *guard = None;
    }
    invalidate_attention_map_cache(db_path);
    res
}

fn load_evidence_cache_map(conn: &Connection) -> HashMap<String, (String, AttentionEvidence)> {
    let mut map = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT runtime_id, session_id, sig, phase, activity_token, question_token,
                observed_at, source
         FROM attention_evidence_cache",
    ) else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            format!("{}:{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?),
            r.get::<_, String>(2)?,
            AttentionEvidence {
                phase: r.get::<_, String>(3)?,
                activity_token: r.get::<_, Option<String>>(4)?,
                question_token: r.get::<_, Option<String>>(5)?,
                observed_at: r.get::<_, f64>(6).unwrap_or(0.0),
                source: r.get::<_, String>(7)?,
                background_only: false,
                stale_pre_birth: false,
            },
        ))
    }) {
        for (key, sig, ev) in rows.flatten() {
            map.insert(key, (sig, ev));
        }
    }
    map
}

fn load_all_stored_states(conn: &Connection) -> HashMap<String, StoredState> {
    let mut map = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT runtime_id, session_id, phase, activity_token, question_token,
                seen_token, observed_at, source, updated_at
         FROM session_attention",
    ) else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            format!("{}:{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?),
            StoredState {
                phase: r.get::<_, String>(2)?,
                activity_token: clean_token(r.get::<_, Option<String>>(3)?.as_deref()),
                question_token: clean_token(r.get::<_, Option<String>>(4)?.as_deref()),
                seen_token: clean_token(r.get::<_, Option<String>>(5)?.as_deref()),
                observed_at: r.get::<_, f64>(6).unwrap_or(0.0),
                source: r.get::<_, String>(7)?,
                updated_at: r.get::<_, f64>(8).unwrap_or(0.0),
            },
        ))
    }) {
        for (key, st) in rows.flatten() {
            map.insert(key, st);
        }
    }
    map
}

fn inspect_session_safe(session: &SnapshotSession, pi_claims: &[PiClaim]) -> AttentionEvidence {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        inspect_session(session, pi_claims)
    })) {
        Ok(ev) => ev,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            eprintln!(
                "[corral-attention] inspect_session panicked for {}: {msg}",
                session.key()
            );
            AttentionEvidence::unknown(session.effective_mtime())
        }
    }
}

/// Reconciles structured per-runtime attention evidence into `session-attention.sqlite3`
/// inside a single transaction while preserving `seen_token` and caching cold histories.
pub fn sync_from_snapshot(
    db_path: &Path,
    snapshot: &SidebarSnapshot,
    active_runs: &HashMap<String, DelegatedRunInfo>,
    now: f64,
) -> Result<usize> {
    let pi_claims = load_active_pi_claims(None);
    sync_from_snapshot_with_pi_claims(db_path, snapshot, active_runs, &pi_claims, now)
}

pub fn sync_from_snapshot_with_pi_claims(
    db_path: &Path,
    snapshot: &SidebarSnapshot,
    active_runs: &HashMap<String, DelegatedRunInfo>,
    pi_claims: &[PiClaim],
    now: f64,
) -> Result<usize> {
    // 1. Read existing cache signatures so cold non-live sessions skip disk tail reads.
    let cached_evidence: HashMap<String, (String, AttentionEvidence)> =
        with_attention_conn(db_path, |conn| Ok(load_evidence_cache_map(conn)))?;

    let mut evidences: Vec<(&SnapshotSession, AttentionEvidence)> = Vec::new();
    let mut cache_updates: Vec<(String, String, String, AttentionEvidence)> = Vec::new();

    for list in snapshot.sessions.values() {
        for s in list {
            let key = s.key();
            let short_key = if !s.short_id.is_empty() {
                format!("{}:{}", s.source, s.short_id)
            } else {
                let p: String = s.id.chars().take(8).collect();
                format!("{}:{p}", s.source)
            };
            let active_run = active_runs
                .get(&key)
                .or_else(|| active_runs.get(&short_key));

            let mut ev = if !s.live {
                if let Some(sig) = evidence_cache_sig(s) {
                    if let Some((cached_sig, cached_ev)) = cached_evidence.get(&key) {
                        if cached_sig == &sig {
                            cached_ev.clone()
                        } else {
                            let fresh = inspect_session_safe(s, pi_claims);
                            if fresh.is_meaningful() {
                                cache_updates.push((
                                    s.source.clone(),
                                    s.id.clone(),
                                    sig,
                                    fresh.clone(),
                                ));
                            }
                            fresh
                        }
                    } else {
                        let fresh = inspect_session_safe(s, pi_claims);
                        if fresh.is_meaningful() {
                            cache_updates.push((
                                s.source.clone(),
                                s.id.clone(),
                                sig,
                                fresh.clone(),
                            ));
                        }
                        fresh
                    }
                } else {
                    inspect_session_safe(s, pi_claims)
                }
            } else {
                inspect_session_safe(s, pi_claims)
            };

            // Overlay only genuinely executing A2A delegated runs on live sessions (never
            // `queued` or dead/abandoned runs) without fabricating synthetic unread tokens.
            if s.live {
                if let Some(run) = active_run.filter(|r| r.is_actively_executing()) {
                    if run.has_questions || run.execution == "waiting_input" {
                        ev.phase = "waiting".to_string();
                        ev.question_token = Some(format!("a2a:{}", run.run_id));
                        ev.source = "observer".to_string();
                        ev.observed_at = ev.observed_at.max(now);
                    } else if ev.phase != "waiting" {
                        ev.phase = "working".to_string();
                        ev.question_token = None;
                        ev.source = "observer".to_string();
                        ev.observed_at = ev.observed_at.max(now);
                    }
                }
            }

            evidences.push((s, ev));
        }
    }

    // 2. Reconcile into SQLite in a single transaction.
    with_attention_conn(db_path, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut updated = 0usize;
        let run_res: Result<()> = (|| {
            let first_baseline = conn
                .query_row(
                    "SELECT value FROM attention_meta WHERE key='baseline_complete'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .map(|v| v != "1")
                .unwrap_or(true);
            let store_created_at: f64 = conn
                .query_row(
                    "SELECT value FROM attention_meta WHERE key='created_at'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);

            let existing = load_all_stored_states(conn);
            let mut save_stmt = conn.prepare_cached(
                "INSERT INTO session_attention(
                     runtime_id, session_id, phase, activity_token, question_token,
                     seen_token, observed_at, source, updated_at
                 )
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(runtime_id, session_id) DO UPDATE SET
                     phase = excluded.phase,
                     activity_token = excluded.activity_token,
                     question_token = excluded.question_token,
                     seen_token = excluded.seen_token,
                     observed_at = excluded.observed_at,
                     source = excluded.source,
                     updated_at = excluded.updated_at",
            )?;

            let mut live_keys_in_snapshot: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (s, mut ev) in evidences {
                let key = s.key();
                if s.live {
                    live_keys_in_snapshot.insert(key.clone());
                }
                let current = existing.get(&key);

                // Match Python `reconcile` liveness & waiting-recovery rules.
                let mut suppress_synthetic_terminal = ev.stale_pre_birth;
                if !s.live
                    && (matches!(ev.phase.as_str(), "working" | "waiting")
                        || current
                            .is_some_and(|c| matches!(c.phase.as_str(), "working" | "waiting")))
                {
                    ev.phase = "idle".to_string();
                    ev.question_token = None;
                    ev.source = "history".to_string();
                    ev.observed_at = current_fact_time(ev.observed_at, current, now);
                } else if s.live
                    && ev.phase == "waiting"
                    && clean_token(ev.question_token.as_deref()).is_some()
                {
                    ev.observed_at = current_fact_time(ev.observed_at, current, now);
                } else if s.live
                    && current.is_some_and(|c| {
                        c.question_token
                            .as_deref()
                            .is_some_and(|t| t.starts_with("a2a:"))
                    })
                    && ev.question_token.is_none()
                {
                    // A2A delegated run has settled; allow fresh history phase to supersede
                    // the previous A2A observer timestamp.
                    ev.observed_at = current_fact_time(ev.observed_at, current, now);
                } else if s.live
                    && current
                        .is_some_and(|c| c.phase == "working" && c.source == "observer:submit")
                    && ev.source == "history"
                {
                    let cur_ts = current.map(|c| c.observed_at).unwrap_or(0.0);
                    let raw_ev_ts = ev.observed_at;
                    let history_predates_submit = raw_ev_ts < cur_ts - 1.0;
                    let within_grace = (now - cur_ts) < SUBMIT_OBSERVER_GRACE_SECONDS;
                    if history_predates_submit && within_grace {
                        // Keep `working` during the post-`input.text` grace window while
                        // waiting for the runtime to flush its new turn onto disk.
                    } else if ev.phase == "idle" || (ev.phase == "unknown" && !within_grace) {
                        ev.phase = "idle".to_string();
                        ev.observed_at = current_fact_time(ev.observed_at, current, now);
                        if history_predates_submit {
                            suppress_synthetic_terminal = true;
                        }
                    } else if ev.phase == "working" {
                        // History confirms an active working turn (e.g. tool loop):
                        // let history/working supersede `observer:submit` cleanly.
                        ev.observed_at = current_fact_time(ev.observed_at, current, now);
                    }
                } else if s.live
                    && current.is_some_and(|c| {
                        c.phase == "working"
                            && is_observer_source(&c.source)
                            && observer_event_name(&c.source, c.activity_token.as_deref())
                                != "beforeSubmitPrompt"
                    })
                    && ev.source == "history"
                    && (ev.phase == "idle"
                        || (ev.phase == "unknown"
                            && matches!(s.status_tag.as_str(), "✅已完成" | "⚠️已中断")))
                {
                    // Prior A2A `working` / Pi claim observer state has no active run or claim
                    // backing it anymore; let fresh history `idle` (or terminal `status_tag`
                    // when history is unavailable) supersede its wall-clock timestamp so the
                    // green dot never stays permanently stuck.
                    ev.phase = "idle".to_string();
                    ev.observed_at = current_fact_time(ev.observed_at, current, now);
                } else if s.live
                    && current.is_some_and(|c| {
                        matches!(c.phase.as_str(), "working" | "waiting") && c.source == "history"
                    })
                    && ev.source == "history"
                    && ev.phase == "idle"
                {
                    // Fresh live history inspection proved the session is idle (e.g. step
                    // `created_at` slightly precedes `file_mtime` stored in `current.observed_at`,
                    // or a pre-birth orphaned turn was pruned). Never let an older `history`
                    // `working`/`waiting` row block a fresh `history` `idle` verdict.
                    let cur_ts = current.map(|c| c.observed_at).unwrap_or(0.0);
                    if ev.observed_at < cur_ts {
                        ev.observed_at = cur_ts;
                        suppress_synthetic_terminal = true;
                    }
                } else if s.live
                    && current.is_some_and(|c| c.phase == "waiting" && c.question_token.is_some())
                    && clean_token(ev.question_token.as_deref()).is_none()
                    && ev.phase != "idle"
                {
                    ev.phase = "working".to_string();
                    ev.question_token = None;
                    ev.observed_at = current_fact_time(ev.observed_at, current, now);
                }

                if current.is_none() && !ev.is_meaningful() {
                    continue;
                }

                let baseline_new = current.is_none()
                    && ev.source == "history"
                    && (first_baseline
                        || (ev.observed_at >= 1_000_000_000.0
                            && ev.observed_at <= store_created_at));

                let next =
                    apply_evidence(current, &ev, baseline_new, now, suppress_synthetic_terminal);
                let changed = match current {
                    None => true,
                    Some(cur) => {
                        cur.phase != next.phase
                            || cur.activity_token != next.activity_token
                            || cur.question_token != next.question_token
                            || cur.seen_token != next.seen_token
                            || (cur.observed_at - next.observed_at).abs() > 1e-6
                            || cur.source != next.source
                    }
                };
                if changed {
                    save_stmt.execute(params![
                        s.source,
                        s.id,
                        next.phase,
                        next.activity_token,
                        next.question_token,
                        next.seen_token,
                        next.observed_at,
                        next.source,
                        next.updated_at,
                    ])?;
                    updated += 1;
                }
            }

            // Clear stale `working`/`waiting` rows for sessions belonging to scanned runtimes
            // that are no longer live in the current snapshot (e.g. aged out / deleted sessions),
            // preserving existing `activity_token`/`seen_token` so dead history never flashes red.
            let scanned_runtimes: std::collections::HashSet<&str> =
                snapshot.sessions.keys().map(String::as_str).collect();
            for (key, cur) in &existing {
                if !matches!(cur.phase.as_str(), "working" | "waiting") {
                    continue;
                }
                if live_keys_in_snapshot.contains(key) {
                    continue;
                }
                let Some((rt, sid)) = key.split_once(':') else {
                    continue;
                };
                if !scanned_runtimes.contains(rt) {
                    continue;
                }
                save_stmt.execute(params![
                    rt,
                    sid,
                    "idle",
                    cur.activity_token,
                    Option::<String>::None,
                    cur.seen_token,
                    cur.observed_at,
                    "history",
                    now,
                ])?;
                updated += 1;
            }

            if !cache_updates.is_empty() {
                let mut cache_stmt = conn.prepare_cached(
                    "INSERT INTO attention_evidence_cache(
                         runtime_id, session_id, sig, phase, activity_token,
                         question_token, observed_at, source, updated_at
                     )
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(runtime_id, session_id) DO UPDATE SET
                         sig = excluded.sig,
                         phase = excluded.phase,
                         activity_token = excluded.activity_token,
                         question_token = excluded.question_token,
                         observed_at = excluded.observed_at,
                         source = excluded.source,
                         updated_at = excluded.updated_at",
                )?;
                for (rt, sid, sig, ev) in cache_updates {
                    cache_stmt.execute(params![
                        rt,
                        sid,
                        sig,
                        ev.phase,
                        ev.activity_token,
                        ev.question_token,
                        ev.observed_at,
                        ev.source,
                        now,
                    ])?;
                }
            }

            if first_baseline && snapshot.sessions.values().any(|v| !v.is_empty()) {
                conn.execute(
                    "INSERT INTO attention_meta(key, value) VALUES('baseline_complete', '1')
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [],
                )?;
            }
            if updated > 0 {
                let mut meta_stmt = conn.prepare_cached(
                    "INSERT INTO attention_meta(key, value) VALUES('last_rust_sync_at', ?1)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                )?;
                meta_stmt.execute(params![format!("{now:.3}")])?;
            }
            Ok(())
        })();
        match run_res {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                Ok(updated)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    })
}

/// Marks a session as read in `session-attention.sqlite3`.
pub fn mark_session_read(
    db_path: &Path,
    runtime_id: &str,
    session_id: &str,
    now: f64,
) -> Result<()> {
    let res = with_attention_conn(db_path, |conn| {
        conn.prepare_cached(
            "INSERT INTO session_views(runtime_id, session_id, viewed_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(runtime_id, session_id) DO UPDATE SET viewed_at=excluded.viewed_at",
        )?
        .execute(params![runtime_id, session_id, now])?;
        conn.prepare_cached(
            "UPDATE session_attention SET seen_token = activity_token, updated_at = ?3
             WHERE runtime_id = ?1 AND session_id = ?2 AND activity_token IS NOT NULL",
        )?
        .execute(params![runtime_id, session_id, now])?;
        Ok(())
    });
    if res.is_ok() {
        invalidate_attention_map_cache(db_path);
    }
    res
}

/// Records an immediate `working` observer turn submission (e.g. from `input.text`)
/// without fabricating a synthetic unread token.
pub fn mark_turn_submitted(
    db_path: &Path,
    runtime_id: &str,
    session_id: &str,
    now: f64,
) -> Result<()> {
    if runtime_id.trim().is_empty() || session_id.trim().is_empty() {
        return Ok(());
    }
    with_attention_conn(db_path, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let res: Result<()> = (|| {
            let existing = load_all_stored_states(conn);
            let key = format!("{runtime_id}:{session_id}");
            let current = existing.get(&key);
            let ev = AttentionEvidence {
                phase: "working".to_string(),
                activity_token: None,
                question_token: None,
                observed_at: current_fact_time(now, current, now),
                source: "observer:submit".to_string(),
                background_only: false,
                stale_pre_birth: false,
            };
            let next = apply_evidence(current, &ev, false, now, false);
            conn.prepare_cached(
                "INSERT INTO session_attention(
                     runtime_id, session_id, phase, activity_token, question_token,
                     seen_token, observed_at, source, updated_at
                 )
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(runtime_id, session_id) DO UPDATE SET
                     phase = excluded.phase,
                     activity_token = excluded.activity_token,
                     question_token = excluded.question_token,
                     seen_token = excluded.seen_token,
                     observed_at = excluded.observed_at,
                     source = excluded.source,
                     updated_at = excluded.updated_at",
            )?
            .execute(params![
                runtime_id,
                session_id,
                next.phase,
                next.activity_token,
                next.question_token,
                next.seen_token,
                next.observed_at,
                next.source,
                next.updated_at,
            ])?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    })
}

/// Migrates `session_attention` and `session_views` rows when a provisional session
/// promotes to its canonical runtime ID so `seen_token` and `viewed_at` are never lost.
pub fn migrate_session(
    db_path: &Path,
    runtime_id: &str,
    old_session_id: &str,
    new_session_id: &str,
) -> Result<()> {
    if old_session_id.is_empty() || new_session_id.is_empty() || old_session_id == new_session_id {
        return Ok(());
    }
    with_attention_conn(db_path, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let res: Result<()> = (|| {
            let existing = load_all_stored_states(conn);
            let old_key = format!("{runtime_id}:{old_session_id}");
            let new_key = format!("{runtime_id}:{new_session_id}");
            if let Some(old) = existing.get(&old_key) {
                let chosen = match existing.get(&new_key) {
                    None => old.clone(),
                    Some(new) => {
                        let new_is_newer = new.observed_at > old.observed_at
                            || (new.observed_at == old.observed_at
                                && source_rank(&new.source) >= source_rank(&old.source));
                        let mut base = if new_is_newer {
                            new.clone()
                        } else {
                            old.clone()
                        };
                        // Preserve `seen_token` if the user already marked the provisional row read
                        // and the canonical row hasn't been marked read yet.
                        if base.seen_token.is_none() && old.seen_token.is_some() {
                            base.seen_token = old.seen_token.clone();
                        }
                        base
                    }
                };
                conn.prepare_cached(
                    "INSERT INTO session_attention(
                         runtime_id, session_id, phase, activity_token, question_token,
                         seen_token, observed_at, source, updated_at
                     )
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(runtime_id, session_id) DO UPDATE SET
                         phase = excluded.phase,
                         activity_token = excluded.activity_token,
                         question_token = excluded.question_token,
                         seen_token = excluded.seen_token,
                         observed_at = excluded.observed_at,
                         source = excluded.source,
                         updated_at = excluded.updated_at",
                )?
                .execute(params![
                    runtime_id,
                    new_session_id,
                    chosen.phase,
                    chosen.activity_token,
                    chosen.question_token,
                    chosen.seen_token,
                    chosen.observed_at,
                    chosen.source,
                    chosen.updated_at,
                ])?;
                conn.execute(
                    "DELETE FROM session_attention WHERE runtime_id = ?1 AND session_id = ?2",
                    params![runtime_id, old_session_id],
                )?;
            }
            if let Ok(old_viewed) = conn.query_row(
                "SELECT viewed_at FROM session_views WHERE runtime_id = ?1 AND session_id = ?2",
                params![runtime_id, old_session_id],
                |r| r.get::<_, f64>(0),
            ) {
                conn.execute(
                    "INSERT INTO session_views(runtime_id, session_id, viewed_at) VALUES(?1, ?2, ?3)
                     ON CONFLICT(runtime_id, session_id) DO UPDATE SET viewed_at = MAX(session_views.viewed_at, excluded.viewed_at)",
                    params![runtime_id, new_session_id, old_viewed],
                )?;
                conn.execute(
                    "DELETE FROM session_views WHERE runtime_id = ?1 AND session_id = ?2",
                    params![runtime_id, old_session_id],
                )?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    })
}

pub const RECENT_ACTIVE_SECONDS: f64 = 180.0;
pub const ATTENTION_RECENT_SECONDS: f64 = 30.0 * 60.0;
pub const ATTENTION_UNREAD_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttentionRow {
    pub phase: String,
    pub activity_token: Option<String>,
    pub question_token: Option<String>,
    pub seen_token: Option<String>,
    pub observed_at: f64,
    pub updated_at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedSessionAttention {
    pub attention: &'static str,
    pub marker: &'static str,
    pub needs_attention: bool,
}

/// Reads all rows from `session_attention` strictly read-only.
type AttentionFileSig = (u128, u64, u64);
type AttentionWalSig = (AttentionFileSig, Option<AttentionFileSig>);

type AttentionMapCacheEntry = (AttentionWalSig, HashMap<String, AttentionRow>);

static ATTENTION_MAP_CACHE: OnceLock<Mutex<HashMap<PathBuf, AttentionMapCacheEntry>>> =
    OnceLock::new();

fn attention_file_sig(path: &Path) -> Option<AttentionFileSig> {
    let m = std::fs::metadata(path).ok()?;
    let mtime_nanos = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        m.ino()
    };
    #[cfg(not(unix))]
    let ino = 0;
    Some((mtime_nanos, m.len(), ino))
}

fn attention_wal_sig(db_path: &Path) -> Option<AttentionWalSig> {
    let db_sig = attention_file_sig(db_path)?;
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    Some((db_sig, attention_file_sig(Path::new(&wal_os))))
}

type ViewsMapCacheEntry = (AttentionWalSig, HashMap<String, f64>);

static VIEWS_MAP_CACHE: OnceLock<Mutex<HashMap<PathBuf, ViewsMapCacheEntry>>> = OnceLock::new();

fn invalidate_attention_map_cache(db_path: &Path) {
    if let Some(cache) = ATTENTION_MAP_CACHE.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(db_path);
    }
    if let Some(cache) = VIEWS_MAP_CACHE.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(db_path);
    }
}

pub fn load_attention_map(db_path: &Path) -> HashMap<String, AttentionRow> {
    let Some(sig) = attention_wal_sig(db_path) else {
        return HashMap::new();
    };
    let cache = ATTENTION_MAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, map)) = guard.get(db_path) {
            if *cached_sig == sig {
                return map.clone();
            }
        }
    }
    let mut map = HashMap::new();
    let Ok(conn) = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return map;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT runtime_id, session_id, phase, activity_token, question_token,
                seen_token, observed_at, updated_at
         FROM session_attention",
    ) else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            AttentionRow {
                phase: r.get::<_, String>(2)?,
                activity_token: r.get::<_, Option<String>>(3)?,
                question_token: r.get::<_, Option<String>>(4)?,
                seen_token: r.get::<_, Option<String>>(5)?,
                observed_at: r.get::<_, f64>(6).unwrap_or(0.0),
                updated_at: r.get::<_, f64>(7).unwrap_or(0.0),
            },
        ))
    }) {
        for (rt, sid, row) in rows.flatten() {
            map.insert(format!("{rt}:{sid}"), row);
        }
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 8 && !guard.contains_key(db_path) {
        guard.clear();
    }
    guard.insert(db_path.to_path_buf(), (sig, map.clone()));
    map
}

/// Reads all rows from `session_views` strictly read-only.
pub fn load_views_map(db_path: &Path) -> HashMap<String, f64> {
    let Some(sig) = attention_wal_sig(db_path) else {
        return HashMap::new();
    };
    let cache = VIEWS_MAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, map)) = guard.get(db_path) {
            if *cached_sig == sig {
                return map.clone();
            }
        }
    }
    let mut map = HashMap::new();
    let Ok(conn) = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return map;
    };
    let Ok(mut stmt) = conn.prepare("SELECT runtime_id, session_id, viewed_at FROM session_views")
    else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, f64>(2).unwrap_or(0.0),
        ))
    }) {
        for (rt, sid, viewed_at) in rows.flatten() {
            if viewed_at > 0.0 && viewed_at.is_finite() {
                map.insert(format!("{rt}:{sid}"), viewed_at);
            }
        }
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 8 && !guard.contains_key(db_path) {
        guard.clear();
    }
    guard.insert(db_path.to_path_buf(), (sig, map.clone()));
    map
}

fn within_window(stamp: f64, now: f64, window_secs: f64) -> bool {
    stamp > 0.0 && stamp.is_finite() && (now - stamp) <= window_secs
}

/// Returns `true` when an attention row represents a genuine unread update within
/// `ATTENTION_UNREAD_SECONDS`, matching Python `_state_kind` while guarding against
/// any transient v1.0.18 colon-format token mismatch.
pub fn is_unread_row(row: &AttentionRow, mtime: f64, now: f64) -> bool {
    let Some(act) = row
        .activity_token
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return false;
    };
    if !within_window(mtime, now, ATTENTION_UNREAD_SECONDS) {
        return false;
    }
    match row.seen_token.as_deref().filter(|s| !s.trim().is_empty()) {
        None => true,
        Some(seen) => {
            // Avoid mass-unreading if one side still holds a temporary v1.0.18 colon token.
            is_legacy_rust_colon_token(seen) == is_legacy_rust_colon_token(act) && seen != act
        }
    }
}

/// Looks up a session's `AttentionRow` by canonical key, falling back to its provisional
/// hosted identity (`<runtime>:<ident>`) before daemon `migrate_session` catches up.
pub fn lookup_attention_row<'a>(
    map: &'a HashMap<String, AttentionRow>,
    session: &SnapshotSession,
) -> Option<&'a AttentionRow> {
    if let Some(row) = map.get(&session.key()) {
        return Some(row);
    }
    if let Some(ref kname) = session.keepalive_name {
        if let Some((rt, ident)) = crate::scanner::parse_hosted_session_name(kname) {
            if rt == session.source && ident != session.id {
                let prov_key = format!("{}:{ident}", session.source);
                if let Some(row) = map.get(&prov_key) {
                    return Some(row);
                }
            }
        }
    }
    None
}

/// Computes `attention`, `marker`, and `needs_attention` matching legacy
/// `activity_board.py::resolve_active_marker` and `needs_attention`.
pub fn resolve_session_attention(
    session: &SnapshotSession,
    db_row: Option<&AttentionRow>,
    active_run: Option<&DelegatedRunInfo>,
    now: f64,
) -> ResolvedSessionAttention {
    let mtime = session.effective_mtime();
    let hosted = session.keepalive_name.is_some();

    let is_live = session.live || hosted;
    let live_run = is_live
        .then(|| active_run.filter(|r| r.is_actively_executing()))
        .flatten();
    let attention: &'static str = if let Some(run) = live_run {
        if run.has_questions || run.execution == "waiting_input" {
            "waiting"
        } else {
            "working"
        }
    } else if is_live
        && db_row.is_some_and(|r| {
            r.phase == "waiting"
                && r.question_token
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty())
        })
    {
        "waiting"
    } else if is_live && db_row.is_some_and(|r| r.phase == "working") {
        "working"
    } else if db_row.is_some_and(|r| is_unread_row(r, mtime, now)) {
        "unread"
    } else {
        "none"
    };

    let natively_terminal = session.status_tag == "⚠️已中断"
        || (session.status_tag == "✅已完成"
            && (session.source != "cursor" || !session.completion_id.is_empty()));
    let explicitly_idle = db_row.is_some_and(|r| r.phase == "idle");
    let marker: &'static str = if matches!(attention, "waiting" | "working" | "unread") {
        attention
    } else if natively_terminal || explicitly_idle {
        ""
    } else if hosted && within_window(mtime, now, RECENT_ACTIVE_SECONDS) {
        "recent"
    } else {
        ""
    };

    let anchor = mtime.max(session.viewed_at.unwrap_or(0.0));
    let needs_attention = matches!(marker, "waiting" | "working" | "recent")
        || (marker == "unread" && within_window(mtime, now, ATTENTION_UNREAD_SECONDS))
        || within_window(anchor, now, ATTENTION_RECENT_SECONDS);

    ResolvedSessionAttention {
        attention,
        marker,
        needs_attention,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention_signals::make_token;
    use crate::snapshot::SNAPSHOT_SCHEMA_VERSION;
    use std::collections::BTreeMap;

    fn sample_session_at(
        source: &str,
        id: &str,
        path: &Path,
        live: bool,
        status_tag: &str,
        mtime: f64,
    ) -> SnapshotSession {
        SnapshotSession {
            source: source.into(),
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            keepalive_name: live.then(|| format!("corral-{source}-{id}")),
            path: path.to_string_lossy().to_string(),
            cwd: "/tmp".into(),
            cwd_display: "/tmp".into(),
            mtime,
            display_time: "just now".into(),
            time_source: "event".into(),
            event_time: Some(mtime),
            file_mtime: mtime,
            size_bytes: 128,
            size_kb: 0.1,
            native_title: Some("Test".into()),
            fallback_title: "Test".into(),
            status_tag: status_tag.into(),
            live,
            pid: None,
            pid_started_at: None,
            first_user_msg: "hi".into(),
            last_user_msg: "hi".into(),
            last_agent_msg: "ok".into(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(3),
            viewed_at: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        }
    }

    #[test]
    fn pi_read_then_continue_running_tools_never_reverts_to_red_until_final_stop() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-core-pi-flow-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("session-attention.sqlite3");
        let pi_path = dir.join("0866f01d.jsonl");

        // Round 1 completed.
        let r1 = "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1700000100000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"round 1\"}]}}\n";
        std::fs::write(&pi_path, r1).unwrap();

        let make_snap = |mtime: f64, loops: u64, status: &str, live: bool| {
            let mut s = sample_session_at("pi", "0866f01d", &pi_path, live, status, mtime);
            s.loop_count = Some(loops);
            let mut sessions = BTreeMap::new();
            sessions.insert("pi".into(), vec![s]);
            SidebarSnapshot {
                version: SNAPSHOT_SCHEMA_VERSION,
                order: vec!["pi:0866f01d".into()],
                sessions,
            }
        };

        // Baseline sync -> read.
        sync_from_snapshot_with_pi_claims(
            &db_path,
            &make_snap(1700000100.0, 10, "✅已完成", true),
            &HashMap::new(),
            &[],
            1700000105.0,
        )
        .unwrap();
        mark_session_read(&db_path, "pi", "0866f01d", 1700000106.0).unwrap();

        // User sends "继续" and Pi runs multiple tool calls (status_tag="", loop_count grows).
        let r2_tools = format!(
            "{r1}{{\"type\":\"message\",\"id\":\"m2\",\"timestamp\":1700000200000,\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"继续\"}}]}}}}\n\
             {{\"type\":\"message\",\"id\":\"m3\",\"timestamp\":1700000210000,\"message\":{{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"tc1\",\"name\":\"bash\"}}]}}}}\n"
        );
        std::fs::write(&pi_path, &r2_tools).unwrap();

        let snap_working = make_snap(1700000210.0, 15, "", true);
        sync_from_snapshot_with_pi_claims(
            &db_path,
            &snap_working,
            &HashMap::new(),
            &[],
            1700000215.0,
        )
        .unwrap();

        let map = load_attention_map(&db_path);
        let row = &map["pi:0866f01d"];
        assert_eq!(row.phase, "working");
        assert_eq!(row.activity_token, make_token("pi", "assistant", "m1"));
        assert_eq!(row.seen_token, make_token("pi", "assistant", "m1"));
        assert!(!is_unread_row(row, 1700000210.0, 1700000215.0));

        let resolved = resolve_session_attention(
            &snap_working.sessions["pi"][0],
            Some(row),
            None,
            1700000215.0,
        );
        assert_eq!(resolved.attention, "working");
        assert_eq!(resolved.marker, "working");

        // Round 2 finally finishes with stopReason="stop" -> now unread (red dot)!
        let r2_done = format!(
            "{r2_tools}{{\"type\":\"message\",\"id\":\"m4\",\"timestamp\":1700000300000,\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"round 2 done\"}}]}}}}\n"
        );
        std::fs::write(&pi_path, &r2_done).unwrap();
        let snap_done = make_snap(1700000300.0, 16, "✅已完成", true);
        sync_from_snapshot_with_pi_claims(&db_path, &snap_done, &HashMap::new(), &[], 1700000305.0)
            .unwrap();

        let map2 = load_attention_map(&db_path);
        let row2 = &map2["pi:0866f01d"];
        assert_eq!(row2.phase, "idle");
        assert_eq!(row2.activity_token, make_token("pi", "assistant", "m4"));
        assert_eq!(row2.seen_token, make_token("pi", "assistant", "m1"));
        assert!(is_unread_row(row2, 1700000300.0, 1700000305.0));

        let resolved2 =
            resolve_session_attention(&snap_done.sessions["pi"][0], Some(row2), None, 1700000305.0);
        assert_eq!(resolved2.attention, "unread");
        assert_eq!(resolved2.marker, "unread");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sync_migrates_v18_colon_read_row_to_canonical_sha256_without_false_unread() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-core-att-mig2-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("session-attention.sqlite3");
        let pi_path = dir.join("s1.jsonl");
        std::fs::write(
            &pi_path,
            "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1700000100000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
        )
        .unwrap();

        let conn = open_rw(&db_path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO attention_meta(key, value) VALUES('baseline_complete', '1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_attention(runtime_id, session_id, phase, activity_token, question_token, seen_token, observed_at, source, updated_at)
             VALUES('pi', 's1', 'idle', '✅已完成:1700000100:3', NULL, '✅已完成:1700000100:3', 1700000100.0, 'corral-daemon-rs:scan', 1700000150.0)",
            [],
        )
        .unwrap();
        drop(conn);

        let mut sessions = BTreeMap::new();
        sessions.insert(
            "pi".into(),
            vec![sample_session_at(
                "pi",
                "s1",
                &pi_path,
                false,
                "✅已完成",
                1700000100.0,
            )],
        );
        let snap = SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: vec!["pi:s1".into()],
            sessions,
        };
        sync_from_snapshot_with_pi_claims(&db_path, &snap, &HashMap::new(), &[], 1700000200.0)
            .unwrap();

        let map = load_attention_map(&db_path);
        let row = &map["pi:s1"];
        let expected = make_token("pi", "assistant", "m1");
        assert_eq!(row.activity_token, expected);
        assert_eq!(row.seen_token, expected);
        assert!(!is_unread_row(row, 1700000100.0, 1700000200.0));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn completed_live_hosted_session_never_shows_recent_or_working() {
        let s = sample_session_at(
            "codex",
            "done1",
            Path::new("/tmp/missing.jsonl"),
            true,
            "✅已完成",
            1700000100.0,
        );
        let res = resolve_session_attention(&s, None, None, s.effective_mtime() + 5.0);
        assert_eq!(res.attention, "none");
        assert_eq!(res.marker, "");
        let old = resolve_session_attention(&s, None, None, s.effective_mtime() + 10_800.0);
        assert_eq!(old.attention, "none");
        assert_eq!(old.marker, "");
        assert!(!old.needs_attention);

        let fresh = sample_session_at(
            "codex",
            "new1",
            Path::new("/tmp/missing.jsonl"),
            true,
            "",
            1700000100.0,
        );
        let res_fresh =
            resolve_session_attention(&fresh, None, None, fresh.effective_mtime() + 30.0);
        assert_eq!(res_fresh.attention, "none");
        assert_eq!(res_fresh.marker, "recent");
        assert!(res_fresh.needs_attention);

        let res_stale =
            resolve_session_attention(&fresh, None, None, fresh.effective_mtime() + 300.0);
        assert_eq!(res_stale.marker, "");
    }

    #[test]
    fn pi_claim_working_then_agent_settled_clears_green_and_non_live_gates_stale_working() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-core-pi-claim-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("session-attention.sqlite3");
        let pi_path = dir.join("claim1.jsonl");
        std::fs::write(
            &pi_path,
            "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1700000100000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
        )
        .unwrap();

        let make_snap = |live: bool| {
            let mut sessions = BTreeMap::new();
            sessions.insert(
                "pi".into(),
                vec![sample_session_at(
                    "pi",
                    "claim1",
                    &pi_path,
                    live,
                    "",
                    1700000100.0,
                )],
            );
            SidebarSnapshot {
                version: SNAPSHOT_SCHEMA_VERSION,
                order: vec!["pi:claim1".into()],
                sessions,
            }
        };

        sync_from_snapshot_with_pi_claims(
            &db_path,
            &make_snap(true),
            &HashMap::new(),
            &[],
            1700000105.0,
        )
        .unwrap();

        let working_claim = PiClaim {
            instance_id: "inst1".into(),
            session_id: "claim1".into(),
            session_file: pi_path.to_string_lossy().to_string(),
            cwd: "/tmp".into(),
            state: Some("active".into()),
            agent_phase: Some("working".into()),
            agent_phase_event: Some("agent_start".into()),
            agent_phase_at: Some(serde_json::json!(1700000200.0)),
            updated_at: Some(serde_json::json!(1700000200.0)),
            pid: Some(1234),
        };
        sync_from_snapshot_with_pi_claims(
            &db_path,
            &make_snap(true),
            &HashMap::new(),
            std::slice::from_ref(&working_claim),
            1700000205.0,
        )
        .unwrap();
        assert_eq!(load_attention_map(&db_path)["pi:claim1"].phase, "working");

        let settled_claim = PiClaim {
            agent_phase: Some("idle".into()),
            agent_phase_event: Some("agent_settled".into()),
            agent_phase_at: Some(serde_json::json!(1700000220.0)),
            updated_at: Some(serde_json::json!(1700000220.0)),
            ..working_claim
        };
        sync_from_snapshot_with_pi_claims(
            &db_path,
            &make_snap(true),
            &HashMap::new(),
            &[settled_claim],
            1700000225.0,
        )
        .unwrap();
        assert_eq!(load_attention_map(&db_path)["pi:claim1"].phase, "idle");

        let non_live = sample_session_at(
            "claude",
            "dead1",
            Path::new("/tmp/x.jsonl"),
            false,
            "",
            1700000100.0,
        );
        let stale_row = AttentionRow {
            phase: "working".into(),
            activity_token: Some("aaaaaaaaaaaaaaaaaaaaaaaa".into()),
            question_token: None,
            seen_token: Some("aaaaaaaaaaaaaaaaaaaaaaaa".into()),
            observed_at: 1700000100.0,
            updated_at: 1700000100.0,
        };
        assert_eq!(
            resolve_session_attention(&non_live, Some(&stale_row), None, 1700000500.0).attention,
            "none"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a2a_waiting_releases_cleanly_once_run_settles() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-core-a2a-rel-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("session-attention.sqlite3");
        let pi_path = dir.join("a2a1.jsonl");
        std::fs::write(
            &pi_path,
            "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1700000100000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
        )
        .unwrap();

        let mut sessions = BTreeMap::new();
        sessions.insert(
            "pi".into(),
            vec![sample_session_at(
                "pi",
                "a2a1",
                &pi_path,
                true,
                "✅已完成",
                1700000100.0,
            )],
        );
        let snap = SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: vec!["pi:a2a1".into()],
            sessions,
        };
        let mut runs = HashMap::new();
        runs.insert(
            "pi:a2a1".into(),
            DelegatedRunInfo {
                run_id: "run_42".into(),
                session_ref: "pi:a2a1".into(),
                execution: "waiting_input".into(),
                delivery: "delivered".into(),
                has_questions: true,
                actor: "bob".into(),
                supervisor_alive: true,
            },
        );
        sync_from_snapshot_with_pi_claims(&db_path, &snap, &runs, &[], 1700000200.0).unwrap();
        assert_eq!(load_attention_map(&db_path)["pi:a2a1"].phase, "waiting");

        sync_from_snapshot_with_pi_claims(&db_path, &snap, &HashMap::new(), &[], 1700000210.0)
            .unwrap();
        let row = &load_attention_map(&db_path)["pi:a2a1"];
        assert_eq!(row.phase, "idle");
        assert_eq!(row.question_token, None);

        let _ = std::fs::remove_dir_all(dir);
    }
}
