//! Daemon-owned canonical conversation timeline, loop epoch registry, rollover
//! handoffs, and concurrent background sub-loop job queue for Coco.
//!
//! Source of truth: `<coco_workspace>/coco-timeline.sqlite3` (SQLite WAL +
//! `synchronous=NORMAL` + `busy_timeout=5000` + `BEGIN IMMEDIATE`). Every
//! user-content mutation writes an append-only row into `coco_audit_log` inside
//! the same transaction.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use chrono::{Local, TimeZone, Timelike};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::attention::AttentionRow;
use crate::coco_memory::{CocoMemoryStore, MemoryListFilter};
use crate::snapshot::SidebarSnapshot;

pub const DEFAULT_THREAD_ID: &str = "main";
pub const MAX_JOB_SUMMARY_BYTES: usize = 8192;
pub const DEFAULT_AUTO_ROTATE_TURNS: i64 = 60;

pub fn auto_rotate_turn_threshold() -> i64 {
    std::env::var("CORRAL_COCO_AUTO_ROTATE_TURNS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|v| v.max(2))
        .unwrap_or(DEFAULT_AUTO_ROTATE_TURNS)
}

/// Strips Corral's internal Coco turn-sync prefix (core memory, memory deltas,
/// background job results, rollover brief) from a runtime-persisted user prompt
/// so clients display only the user's raw message and reconcile into one bubble.
pub fn strip_turn_sync_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    const HEADERS: &[&str] = &[
        "[Coco Core Memory]",
        "[Coco Memory Updates ",
        "[Coco Background Task Results]",
        "[Coco Recent Proactive Messages You Sent]",
        "[Coco Loop Rollover Brief]",
    ];
    if !HEADERS.iter().any(|h| trimmed.starts_with(h)) {
        return text;
    }
    if let Some(pos) = trimmed.find("\n---\n") {
        return trimmed[pos + "\n---\n".len()..].trim_start_matches(['\r', '\n']);
    }
    text
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoThread {
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_loop_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    pub latest_seq: i64,
    pub generation: i64,
    pub read_seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolling_summary: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoEvent {
    pub seq: i64,
    pub thread_id: String,
    pub event_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
    pub kind: String,
    pub visibility: String,
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_loop_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_turn_id: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoLoop {
    pub loop_id: String,
    pub thread_id: String,
    pub role: String,
    pub runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub cwd: String,
    pub state: String,
    pub turn_count: i64,
    pub last_injected_memory_seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotated_from_loop_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retire_reason: Option<String>,
    pub started_at_ms: i64,
    pub last_active_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoJob {
    pub job_id: String,
    pub thread_id: String,
    pub title: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    pub cwd: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_pid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub announce_state: String,
    pub created_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoTraceRecord {
    pub trace_id: String,
    pub thread_id: String,
    pub user_event_seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant_event_seq: Option<i64>,
    pub model_requested: String,
    pub model_actual: String,
    pub status: String,
    pub rounds: i64,
    pub latency_ms: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub correction_triggered: bool,
    pub context_stats_json: String,
    pub steps_json: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewCocoTrace<'a> {
    pub thread_id: &'a str,
    pub user_event_seq: i64,
    pub assistant_event_seq: Option<i64>,
    pub model_requested: &'a str,
    pub model_actual: &'a str,
    pub status: &'a str,
    pub rounds: i64,
    pub latency_ms: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub correction_triggered: bool,
    pub context_stats_json: &'a str,
    pub steps_json: &'a str,
}

impl CocoJob {
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "running")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoHandoff {
    pub handoff_id: String,
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_loop_id: Option<String>,
    pub to_loop_id: String,
    pub memory_seq: i64,
    pub summary_md: String,
    pub completed_effects_json: String,
    pub open_jobs_json: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CocoTurnSync {
    pub prefix: String,
    pub memory_seq: i64,
    pub delivered_job_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoMatter {
    pub matter_id: String,
    pub thread_id: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_nudge_at_ms: Option<i64>,
    pub window_minutes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_session_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_cwd_contains: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewCocoMatter<'a> {
    pub thread_id: &'a str,
    pub kind: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub due_at_ms: Option<i64>,
    pub window_minutes: Option<i64>,
    pub watch_session_key: Option<&'a str>,
    pub watch_cwd_contains: Option<&'a str>,
    pub action_cwd: Option<&'a str>,
    pub action_runtime: Option<&'a str>,
    pub dedupe_key: Option<&'a str>,
    pub actor: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoMute {
    pub mute_id: String,
    pub thread_id: String,
    pub topic_pattern: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoOutreachRecord {
    pub outreach_id: String,
    pub thread_id: String,
    pub source_kind: String,
    pub source_id: String,
    pub dedupe_key: String,
    pub tier: i64,
    pub decision: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveCandidate {
    pub source_kind: String,
    pub source_id: String,
    pub dedupe_key: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub matter_ids: Vec<String>,
    pub tier: i64,
    pub decision: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoProactiveState {
    pub thread_id: String,
    pub last_eval_at_ms: i64,
    pub last_signal_fp: String,
    pub last_autonomous_sent_ms: i64,
    pub last_autonomous_event_seq: i64,
    pub last_consolidated_event_seq: i64,
    pub last_consolidated_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomousPolicyConfig {
    /// Quiet-hours window (`"HH:MM-HH:MM"` local time); `None` disables quiet-hour suppression.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<String>,
    /// Minimum interval between two autonomous unprompted outreaches.
    pub cooldown_ms: i64,
    /// Maximum autonomous unprompted outreaches allowed in any rolling 24h window.
    pub daily_cap: usize,
    /// Minimum interval between Tier-1 heartbeat LLM evaluations.
    pub eval_interval_ms: i64,
    /// Suppress autonomous outreach while user is actively chatting with Coco.
    pub active_chat_grace_ms: i64,
    /// Extended backoff when the user did not reply to the previous autonomous outreach.
    pub unanswered_backoff_ms: i64,
    /// Lookback window for unviewed coding-session signals.
    pub signal_lookback_ms: i64,
}

impl Default for AutonomousPolicyConfig {
    fn default() -> Self {
        Self {
            quiet_hours: Some("23:00-08:00".to_string()),
            cooldown_ms: 90 * 60 * 1_000,
            daily_cap: 3,
            eval_interval_ms: 15 * 60 * 1_000,
            active_chat_grace_ms: 3 * 60 * 1_000,
            unanswered_backoff_ms: 6 * 3_600 * 1_000,
            signal_lookback_ms: 60 * 60 * 1_000,
        }
    }
}

impl AutonomousPolicyConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("CORRAL_COCO_QUIET_HOURS") {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("none") {
                cfg.quiet_hours = None;
            } else if !trimmed.is_empty() {
                cfg.quiet_hours = Some(trimmed.to_string());
            }
        }
        if let Ok(raw) = std::env::var("CORRAL_COCO_AUTONOMOUS_COOLDOWN_SECS") {
            if let Ok(secs) = raw.trim().parse::<i64>() {
                cfg.cooldown_ms = secs.max(0) * 1_000;
            }
        }
        if let Ok(raw) = std::env::var("CORRAL_COCO_AUTONOMOUS_DAILY_CAP") {
            if let Ok(cap) = raw.trim().parse::<usize>() {
                cfg.daily_cap = cap;
            }
        }
        if let Ok(raw) = std::env::var("CORRAL_COCO_AUTONOMOUS_INTERVAL_SECS") {
            if let Ok(secs) = raw.trim().parse::<i64>() {
                cfg.eval_interval_ms = secs.max(0) * 1_000;
            }
        }
        if let Ok(raw) = std::env::var("CORRAL_COCO_ACTIVE_CHAT_GRACE_SECS") {
            if let Ok(secs) = raw.trim().parse::<i64>() {
                cfg.active_chat_grace_ms = secs.max(0) * 1_000;
            }
        }
        if let Ok(raw) = std::env::var("CORRAL_COCO_UNANSWERED_BACKOFF_SECS") {
            if let Ok(secs) = raw.trim().parse::<i64>() {
                cfg.unanswered_backoff_ms = secs.max(0) * 1_000;
            }
        }
        cfg
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomousSignal {
    pub kind: String,
    pub key: String,
    pub title: String,
    pub status: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub updated_at_ms: i64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomousGateStatus {
    pub should_invoke_tier1: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub signal_fp: String,
    pub signals: Vec<AutonomousSignal>,
    pub sent_24h: usize,
    pub daily_cap: usize,
    pub unanswered_waiting_reply: bool,
    pub cooldown_remaining_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepConsolidationConfig {
    /// Minimum idle duration after the latest Coco activity before running sleep consolidation.
    pub idle_grace_ms: i64,
    /// Minimum interval between consecutive sleep consolidation attempts (also serves as failure backoff).
    pub min_interval_ms: i64,
    /// Maximum number of user-visible events processed per consolidation batch.
    pub max_events_per_batch: usize,
}

impl Default for SleepConsolidationConfig {
    fn default() -> Self {
        Self {
            idle_grace_ms: 10 * 60 * 1_000,
            min_interval_ms: 30 * 60 * 1_000,
            max_events_per_batch: 30,
        }
    }
}

impl SleepConsolidationConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("CORRAL_COCO_SLEEP_IDLE_SECS") {
            if let Ok(secs) = raw.trim().parse::<i64>() {
                cfg.idle_grace_ms = secs.max(0) * 1_000;
            }
        }
        if let Ok(raw) = std::env::var("CORRAL_COCO_SLEEP_INTERVAL_SECS") {
            if let Ok(secs) = raw.trim().parse::<i64>() {
                cfg.min_interval_ms = secs.max(0) * 1_000;
            }
        }
        cfg
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepGateStatus {
    pub should_consolidate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub unconsolidated_count: usize,
    pub latest_event_seq: i64,
    pub last_consolidated_event_seq: i64,
    pub last_consolidated_at_ms: i64,
    pub idle_remaining_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewCocoEvent<'a> {
    pub thread_id: &'a str,
    pub command_id: Option<&'a str>,
    pub kind: &'a str,
    pub visibility: &'a str,
    pub role: &'a str,
    pub text: &'a str,
    pub payload_json: Option<&'a str>,
    pub source_loop_id: Option<&'a str>,
    pub source_job_id: Option<&'a str>,
    pub source_turn_id: Option<&'a str>,
    pub actor: &'a str,
}

pub struct CocoTimelineStore {
    workspace_dir: PathBuf,
    db_path: PathBuf,
    conn: Connection,
}

/// Parses an optional `CORRAL_COCO_NOW_MS` override (positive Unix epoch milliseconds).
pub(crate) fn parse_coco_now_ms_override(raw: Option<&str>) -> Option<i64> {
    raw.and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|ms| *ms > 0)
}

/// Returns current Unix timestamp in milliseconds, honoring optional
/// `CORRAL_COCO_NOW_MS` for deterministic time-warp simulation and evaluation.
pub fn now_unix_ms() -> i64 {
    if let Some(ms) = parse_coco_now_ms_override(crate::paths::corral_env("COCO_NOW_MS").as_deref())
    {
        return ms;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl CocoTimelineStore {
    pub fn open_default() -> Result<Self> {
        Self::open_in_dir(&crate::paths::coco_workspace_dir())
    }

    pub fn open_in_dir(workspace_dir: &Path) -> Result<Self> {
        fs::create_dir_all(workspace_dir).with_context(|| {
            format!(
                "failed to create coco workspace directory {}",
                workspace_dir.display()
            )
        })?;
        let db_path = workspace_dir.join("coco-timeline.sqlite3");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open coco timeline db {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        init_schema(&conn)?;
        Ok(Self {
            workspace_dir: workspace_dir.to_path_buf(),
            db_path,
            conn,
        })
    }

    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn ensure_thread(&mut self, thread_id: &str) -> Result<CocoThread> {
        let tid = normalize_thread_id(thread_id);
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now)?;
        let thread = read_thread_tx(&tx, &tid)?;
        tx.commit()?;
        Ok(thread)
    }

    pub fn get_thread(&self, thread_id: &str) -> Result<Option<CocoThread>> {
        let tid = normalize_thread_id(thread_id);
        self.conn
            .query_row(
                "SELECT thread_id, active_loop_id, preferred_runtime, preferred_model,
                        latest_seq, generation, read_seq, rolling_summary, updated_at_ms
                 FROM coco_threads WHERE thread_id = ?1",
                params![tid],
                row_to_thread,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Advances `read_seq` monotonically to `seq` (clamped at `latest_seq`).
    pub fn mark_thread_read(&mut self, thread_id: &str, seq: i64) -> Result<i64> {
        self.mark_thread_read_at(thread_id, seq, now_unix_ms())
    }

    pub fn mark_thread_read_at(&mut self, thread_id: &str, seq: i64, now_ms: i64) -> Result<i64> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        let (latest_seq, current_read): (i64, i64) = tx.query_row(
            "SELECT latest_seq, read_seq FROM coco_threads WHERE thread_id = ?1",
            params![tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let next_read = seq.min(latest_seq).max(current_read);
        if next_read > current_read {
            tx.execute(
                "UPDATE coco_threads SET read_seq = ?2, updated_at_ms = ?3 WHERE thread_id = ?1",
                params![tid, next_read, now_ms],
            )?;
            tx.commit()?;
        }
        Ok(next_read)
    }

    /// Appends an immutable canonical event idempotently on `command_id` or
    /// `(source_loop_id, source_turn_id)`. Writes `coco_audit_log` atomically.
    pub fn append_event(&mut self, req: NewCocoEvent<'_>) -> Result<CocoEvent> {
        self.append_event_at(req, now_unix_ms())
    }

    pub fn append_event_at(&mut self, req: NewCocoEvent<'_>, now_ms: i64) -> Result<CocoEvent> {
        let tid = normalize_thread_id(req.thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        let ev = insert_event_tx(&tx, &tid, &req, now_ms)?;
        tx.commit()?;
        Ok(ev)
    }

    pub fn list_events(
        &self,
        thread_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 500) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND seq > ?2
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![tid, after_seq, cap], row_to_event)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_recent_events(&self, thread_id: &str, limit: usize) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 500) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND visibility = 'user'
             ORDER BY seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], row_to_event)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.reverse();
        Ok(out)
    }

    /// Returns recent internal system/lifecycle events (never shown in UI bubbles or unread state)
    /// in chronological order for front-office situational awareness.
    pub fn list_recent_internal_events(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 50) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND visibility = 'internal'
             ORDER BY seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], row_to_event)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.reverse();
        Ok(out)
    }

    pub fn list_proactive_events(
        &self,
        thread_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND seq > ?2
               AND kind IN ('proactive_message', 'job_completed', 'job_failed')
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![tid, after_seq, cap], row_to_event)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Returns user-visible proactive messages and non-duplicated finished background
    /// job results suitable for chronological merging into Coco's single chat timeline.
    pub fn list_timeline_bubble_events(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 500) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND visibility = 'user'
               AND kind IN ('proactive_message', 'job_completed', 'job_failed')
             ORDER BY seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], row_to_event)?;
        let mut raw = Vec::new();
        for r in rows {
            raw.push(r?);
        }
        raw.reverse();

        let proactive_job_ids: std::collections::HashSet<String> = raw
            .iter()
            .filter(|e| e.kind == "proactive_message")
            .filter_map(|e| e.source_job_id.clone())
            .collect();
        let proactive_timestamps: Vec<(i64, String)> = raw
            .iter()
            .filter(|e| e.kind == "proactive_message")
            .map(|e| (e.created_at_ms, e.text.clone()))
            .collect();

        let mut out = Vec::with_capacity(raw.len());
        for ev in raw {
            if ev.text.trim().is_empty() {
                continue;
            }
            if matches!(ev.kind.as_str(), "job_completed" | "job_failed") {
                if ev
                    .source_job_id
                    .as_deref()
                    .is_some_and(|jid| proactive_job_ids.contains(jid))
                {
                    continue;
                }
                let trimmed_job = ev.text.trim();
                let dup_by_text = proactive_timestamps.iter().any(|(ts, ptxt)| {
                    (ts - ev.created_at_ms).abs() <= 15_000
                        && (ptxt.contains(trimmed_job)
                            || trimmed_job
                                .split_once("] ")
                                .is_some_and(|(_, body)| !body.is_empty() && ptxt.contains(body)))
                });
                if dup_by_text {
                    continue;
                }
            }
            out.push(ev);
        }
        Ok(out)
    }

    /// Returns the most recent user-visible proactive or finished-job bubble event.
    pub fn latest_proactive_event(&self, thread_id: &str) -> Result<Option<CocoEvent>> {
        let mut events = self.list_timeline_bubble_events(thread_id, 8)?;
        Ok(events.pop())
    }

    /// Returns `(started_at_ms, retired_at_ms, is_active_loop)` for `session_key` when
    /// registered in `coco_loops`, so transcript merging scopes proactive bubbles across
    /// rotated foreground loops without leaking future events into retired loops.
    pub fn loop_bounds_for_session(
        &self,
        thread_id: &str,
        session_key: &str,
    ) -> Result<Option<(i64, Option<i64>, bool)>> {
        let tid = normalize_thread_id(thread_id);
        let active_id = self.get_thread(&tid)?.and_then(|t| t.active_loop_id);
        let row: Option<(String, i64, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT loop_id, started_at_ms, retired_at_ms
                 FROM coco_loops
                 WHERE thread_id = ?1 AND session_key = ?2 AND role = 'foreground'
                 ORDER BY started_at_ms DESC LIMIT 1",
                params![tid, session_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.map(|(lid, started, retired)| {
            let is_active = retired.is_none() && active_id.as_deref().is_none_or(|aid| aid == lid);
            (started, retired, is_active)
        }))
    }

    /// Searches past Coco conversation events across rotated loops using CJK-bigram
    /// + English FTS5 ranking with substring fallback.
    pub fn search_events(
        &self,
        thread_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let q = query.trim().to_lowercase();
        let cap = limit.clamp(1, 100);
        if q.is_empty() {
            return self.list_recent_events(&tid, cap);
        }

        let mut fts_hits: HashMap<String, i64> = HashMap::new();
        if let Some(fq) = build_event_fts_query(&q) {
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT event_id FROM coco_events_fts
                 WHERE thread_id = ?1 AND coco_events_fts MATCH ?2
                 ORDER BY bm25(coco_events_fts) LIMIT 100",
            ) {
                if let Ok(rows) = stmt.query_map(params![tid, fq], |r| r.get::<_, String>(0)) {
                    for (rank, eid) in rows.flatten().enumerate() {
                        let boost = (100_i64 - rank as i64).max(1) * 5;
                        fts_hits.insert(eid, boost);
                    }
                }
            }
        }

        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND visibility = 'user'
             ORDER BY seq DESC
             LIMIT 1000",
        )?;
        let events: Vec<CocoEvent> = stmt
            .query_map(params![tid], row_to_event)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let tokens: Vec<&str> = q.split_whitespace().filter(|t| !t.is_empty()).collect();
        let mut scored: Vec<(i64, CocoEvent)> = Vec::new();
        for ev in events {
            let text_l = ev.text.to_lowercase();
            let mut score = fts_hits.get(&ev.event_id).copied().unwrap_or(0);
            if text_l.contains(&q) {
                score += 500;
            }
            if tokens.len() > 1 {
                let matched = tokens.iter().filter(|t| text_l.contains(**t)).count();
                if matched == tokens.len() {
                    score += 350;
                } else if matched > 0 {
                    score += (matched as i64) * 70;
                }
            } else if score == 0 {
                let chars: Vec<char> = q.chars().collect();
                if chars.len() >= 3 && chars.iter().any(|c| is_cjk(*c)) {
                    let hits = chars
                        .windows(2)
                        .filter(|w| {
                            let bg: String = w.iter().collect();
                            text_l.contains(&bg)
                        })
                        .count() as i64;
                    if hits > 0 {
                        score += hits * 45;
                    }
                }
            }
            if score > 0 {
                scored.push((score, ev));
            }
        }
        scored.sort_by(|(sa, a), (sb, b)| sb.cmp(sa).then_with(|| b.seq.cmp(&a.seq)));
        Ok(scored.into_iter().take(cap).map(|(_, e)| e).collect())
    }
    /// updates its active pointer on `coco_threads`.
    pub fn touch_foreground_loop(
        &mut self,
        thread_id: &str,
        session_key: &str,
        runtime: &str,
        cwd: &str,
    ) -> Result<CocoLoop> {
        self.touch_foreground_loop_at(thread_id, session_key, runtime, cwd, now_unix_ms())
    }

    pub fn touch_foreground_loop_at(
        &mut self,
        thread_id: &str,
        session_key: &str,
        runtime: &str,
        cwd: &str,
        now_ms: i64,
    ) -> Result<CocoLoop> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;

        let existing: Option<CocoLoop> = tx
            .query_row(
                "SELECT loop_id, thread_id, role, runtime, model, session_key, cwd, state,
                        turn_count, last_injected_memory_seq, rotated_from_loop_id,
                        retire_reason, started_at_ms, last_active_at_ms, retired_at_ms
                 FROM coco_loops
                 WHERE thread_id = ?1 AND session_key = ?2 AND role = 'foreground' AND retired_at_ms IS NULL
                 ORDER BY started_at_ms DESC LIMIT 1",
                params![tid, session_key],
                row_to_loop,
            )
            .optional()?;

        let pending_rotated: Option<CocoLoop> = if existing.is_none() {
            let thread = read_thread_tx(&tx, &tid)?;
            if let Some(ref aid) = thread.active_loop_id {
                tx.query_row(
                    "SELECT loop_id, thread_id, role, runtime, model, session_key, cwd, state,
                            turn_count, last_injected_memory_seq, rotated_from_loop_id,
                            retire_reason, started_at_ms, last_active_at_ms, retired_at_ms
                     FROM coco_loops
                     WHERE loop_id = ?1 AND role = 'foreground' AND session_key IS NULL AND retired_at_ms IS NULL",
                    params![aid],
                    row_to_loop,
                )
                .optional()?
            } else {
                None
            }
        } else {
            None
        };

        let lp = if let Some(mut cur) = existing {
            tx.execute(
                "UPDATE coco_loops SET state = 'working', turn_count = turn_count + 1,
                        last_active_at_ms = ?2, runtime = ?3, cwd = ?4
                 WHERE loop_id = ?1",
                params![cur.loop_id, now_ms, runtime, cwd],
            )?;
            cur.state = "working".to_string();
            cur.turn_count += 1;
            cur.last_active_at_ms = now_ms;
            cur.runtime = runtime.to_string();
            cur.cwd = cwd.to_string();
            cur
        } else if let Some(mut rot) = pending_rotated {
            tx.execute(
                "UPDATE coco_loops
                 SET session_key = ?2, runtime = ?3, cwd = ?4, state = 'working',
                     turn_count = turn_count + 1, last_active_at_ms = ?5
                 WHERE loop_id = ?1",
                params![rot.loop_id, session_key, runtime, cwd, now_ms],
            )?;
            rot.session_key = Some(session_key.to_string());
            rot.runtime = runtime.to_string();
            rot.cwd = cwd.to_string();
            rot.state = "working".to_string();
            rot.turn_count += 1;
            rot.last_active_at_ms = now_ms;
            rot
        } else {
            let loop_id = mint_id("loop", &format!("{tid}:{session_key}:{now_ms}"));
            tx.execute(
                "INSERT INTO coco_loops (
                    loop_id, thread_id, role, runtime, model, session_key, cwd, state,
                    turn_count, last_injected_memory_seq, rotated_from_loop_id, retire_reason,
                    started_at_ms, last_active_at_ms, retired_at_ms
                ) VALUES (?1, ?2, 'foreground', ?3, NULL, ?4, ?5, 'working', 1, 0, NULL, NULL, ?6, ?6, NULL)",
                params![loop_id, tid, runtime, session_key, cwd, now_ms],
            )?;
            tx.execute(
                "UPDATE coco_threads SET active_loop_id = ?2, updated_at_ms = ?3 WHERE thread_id = ?1",
                params![tid, loop_id, now_ms],
            )?;
            CocoLoop {
                loop_id,
                thread_id: tid.clone(),
                role: "foreground".to_string(),
                runtime: runtime.to_string(),
                model: None,
                session_key: Some(session_key.to_string()),
                cwd: cwd.to_string(),
                state: "working".to_string(),
                turn_count: 1,
                last_injected_memory_seq: 0,
                rotated_from_loop_id: None,
                retire_reason: None,
                started_at_ms: now_ms,
                last_active_at_ms: now_ms,
                retired_at_ms: None,
            }
        };

        tx.execute(
            "UPDATE coco_threads SET active_loop_id = ?2, updated_at_ms = ?3 WHERE thread_id = ?1",
            params![tid, lp.loop_id, now_ms],
        )?;
        tx.commit()?;
        Ok(lp)
    }

    pub fn active_loop(&self, thread_id: &str) -> Result<Option<CocoLoop>> {
        let tid = normalize_thread_id(thread_id);
        let Some(thread) = self.get_thread(&tid)? else {
            return Ok(None);
        };
        let Some(loop_id) = thread.active_loop_id else {
            return Ok(None);
        };
        self.conn
            .query_row(
                "SELECT loop_id, thread_id, role, runtime, model, session_key, cwd, state,
                        turn_count, last_injected_memory_seq, rotated_from_loop_id,
                        retire_reason, started_at_ms, last_active_at_ms, retired_at_ms
                 FROM coco_loops WHERE loop_id = ?1",
                params![loop_id],
                row_to_loop,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Rotates the active foreground loop atomically, recording a structured
    /// `coco_handoffs` artifact that separates completed side-effects from open
    /// background jobs so the new loop never repeats already-finished work.
    #[allow(clippy::too_many_arguments)]
    pub fn rotate_loop(
        &mut self,
        thread_id: &str,
        to_runtime: Option<&str>,
        to_model: Option<&str>,
        reason: &str,
        memory_seq: i64,
        completed_effects: &[String],
        actor: &str,
    ) -> Result<(CocoLoop, CocoHandoff, String)> {
        self.rotate_loop_at(
            thread_id,
            to_runtime,
            to_model,
            reason,
            memory_seq,
            completed_effects,
            actor,
            now_unix_ms(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rotate_loop_at(
        &mut self,
        thread_id: &str,
        to_runtime: Option<&str>,
        to_model: Option<&str>,
        reason: &str,
        memory_seq: i64,
        completed_effects: &[String],
        actor: &str,
        now_ms: i64,
    ) -> Result<(CocoLoop, CocoHandoff, String)> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        let thread = read_thread_tx(&tx, &tid)?;

        let old_loop: Option<CocoLoop> = if let Some(ref aid) = thread.active_loop_id {
            tx.query_row(
                "SELECT loop_id, thread_id, role, runtime, model, session_key, cwd, state,
                        turn_count, last_injected_memory_seq, rotated_from_loop_id,
                        retire_reason, started_at_ms, last_active_at_ms, retired_at_ms
                 FROM coco_loops WHERE loop_id = ?1",
                params![aid],
                row_to_loop,
            )
            .optional()?
        } else {
            None
        };

        let next_runtime = to_runtime
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| old_loop.as_ref().map(|l| l.runtime.clone()))
            .or(thread.preferred_runtime.clone())
            .unwrap_or_else(|| "pi".to_string());
        let next_model = to_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or(thread.preferred_model.clone());
        let cwd = old_loop
            .as_ref()
            .map(|l| l.cwd.clone())
            .unwrap_or_else(|| self.workspace_dir.display().to_string());

        // Gather open jobs + last 6 user-visible events for deterministic rollover brief.
        let mut open_jobs = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT job_id, title, status FROM coco_jobs
                 WHERE thread_id = ?1 AND status IN ('queued', 'running')
                 ORDER BY created_at_ms DESC LIMIT 20",
            )?;
            let rows = stmt.query_map(params![tid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                open_jobs.push(r?);
            }
        }
        let mut recent_events = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT role, text FROM coco_events
                 WHERE thread_id = ?1 AND visibility = 'user'
                 ORDER BY seq DESC LIMIT 6",
            )?;
            let rows = stmt.query_map(params![tid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in rows {
                recent_events.push(r?);
            }
            recent_events.reverse();
        }

        let completed_effects_json =
            serde_json::to_string(completed_effects).unwrap_or_else(|_| "[]".to_string());
        let open_jobs_json = serde_json::to_string(
            &open_jobs
                .iter()
                .map(|(id, title, status)| {
                    serde_json::json!({ "job_id": id, "title": title, "status": status })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".to_string());

        let mut brief = String::from("[Coco Loop Rollover Brief]\n");
        brief.push_str(&format!("Reason: {}\n", reason.trim()));
        if !completed_effects.is_empty() {
            brief.push_str("Completed actions (DO NOT repeat):\n");
            for eff in completed_effects {
                brief.push_str(&format!("- {eff}\n"));
            }
        }
        if !open_jobs.is_empty() {
            brief.push_str("Active background jobs:\n");
            for (id, title, status) in &open_jobs {
                brief.push_str(&format!("- `{id}` ({status}): {title}\n"));
            }
        }
        if !recent_events.is_empty() {
            brief.push_str("Recent conversation tail:\n");
            for (role, text) in &recent_events {
                let snippet = truncate_utf8(text.replace('\n', " ").trim(), 240);
                brief.push_str(&format!("- {role}: {snippet}\n"));
            }
        }

        if let Some(ref old) = old_loop {
            tx.execute(
                "UPDATE coco_loops SET state = 'retired', retire_reason = ?2, retired_at_ms = ?3
                 WHERE loop_id = ?1",
                params![old.loop_id, reason, now_ms],
            )?;
        }

        let new_loop_id = mint_id("loop", &format!("{tid}:{next_runtime}:{now_ms}"));
        let from_id = old_loop.as_ref().map(|l| l.loop_id.as_str());
        tx.execute(
            "INSERT INTO coco_loops (
                loop_id, thread_id, role, runtime, model, session_key, cwd, state,
                turn_count, last_injected_memory_seq, rotated_from_loop_id, retire_reason,
                started_at_ms, last_active_at_ms, retired_at_ms
            ) VALUES (?1, ?2, 'foreground', ?3, ?4, NULL, ?5, 'idle', 0, ?6, ?7, NULL, ?8, ?8, NULL)",
            params![
                new_loop_id,
                tid,
                next_runtime,
                next_model,
                cwd,
                memory_seq,
                from_id,
                now_ms
            ],
        )?;

        let handoff_id = mint_id("handoff", &format!("{tid}:{new_loop_id}:{now_ms}"));
        tx.execute(
            "INSERT INTO coco_handoffs (
                handoff_id, thread_id, from_loop_id, to_loop_id, memory_seq,
                summary_md, completed_effects_json, open_jobs_json, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                handoff_id,
                tid,
                from_id,
                new_loop_id,
                memory_seq,
                brief,
                completed_effects_json,
                open_jobs_json,
                now_ms
            ],
        )?;

        tx.execute(
            "UPDATE coco_threads
             SET active_loop_id = ?2, preferred_runtime = ?3, preferred_model = ?4,
                 rolling_summary = ?5, updated_at_ms = ?6
             WHERE thread_id = ?1",
            params![tid, new_loop_id, next_runtime, next_model, brief, now_ms],
        )?;

        let _ = insert_event_tx(
            &tx,
            &tid,
            &NewCocoEvent {
                thread_id: &tid,
                command_id: None,
                kind: "loop_rotated",
                visibility: "internal",
                role: "system",
                text: &format!("Rotated loop to {next_runtime}: {reason}"),
                payload_json: Some(&serde_json::json!({ "handoff_id": handoff_id }).to_string()),
                source_loop_id: Some(&new_loop_id),
                source_job_id: None,
                source_turn_id: None,
                actor,
            },
            now_ms,
        )?;
        write_audit_tx(
            &tx,
            actor,
            "rotate_loop",
            "coco_loops",
            &new_loop_id,
            Some(
                &serde_json::json!({ "from": from_id, "runtime": next_runtime, "reason": reason })
                    .to_string(),
            ),
            now_ms,
        )?;
        tx.commit()?;

        let new_loop = CocoLoop {
            loop_id: new_loop_id.clone(),
            thread_id: tid.clone(),
            role: "foreground".to_string(),
            runtime: next_runtime,
            model: next_model,
            session_key: None,
            cwd,
            state: "idle".to_string(),
            turn_count: 0,
            last_injected_memory_seq: memory_seq,
            rotated_from_loop_id: from_id.map(ToString::to_string),
            retire_reason: None,
            started_at_ms: now_ms,
            last_active_at_ms: now_ms,
            retired_at_ms: None,
        };
        let handoff = CocoHandoff {
            handoff_id,
            thread_id: tid,
            from_loop_id: from_id.map(ToString::to_string),
            to_loop_id: new_loop_id,
            memory_seq,
            summary_md: brief.clone(),
            completed_effects_json,
            open_jobs_json,
            created_at_ms: now_ms,
        };
        Ok((new_loop, handoff, brief))
    }

    pub fn latest_handoff(&self, thread_id: &str) -> Result<Option<CocoHandoff>> {
        let tid = normalize_thread_id(thread_id);
        self.conn
            .query_row(
                "SELECT handoff_id, thread_id, from_loop_id, to_loop_id, memory_seq,
                        summary_md, completed_effects_json, open_jobs_json, created_at_ms
                 FROM coco_handoffs
                 WHERE thread_id = ?1
                 ORDER BY created_at_ms DESC LIMIT 1",
                params![tid],
                row_to_handoff,
            )
            .optional()
            .map_err(Into::into)
    }

    // MARK: - Concurrent Background Sub-Loops (`coco_jobs`)

    pub fn create_job(
        &mut self,
        thread_id: &str,
        title: &str,
        prompt: &str,
        runtime: Option<&str>,
        cwd: &str,
        actor: &str,
    ) -> Result<CocoJob> {
        self.create_job_at(thread_id, title, prompt, runtime, cwd, actor, now_unix_ms())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_job_at(
        &mut self,
        thread_id: &str,
        title: &str,
        prompt: &str,
        runtime: Option<&str>,
        cwd: &str,
        actor: &str,
        now_ms: i64,
    ) -> Result<CocoJob> {
        let clean_title = title.trim();
        let clean_prompt = prompt.trim();
        if clean_title.is_empty() {
            bail!("job title cannot be empty");
        }
        if clean_prompt.is_empty() {
            bail!("job prompt cannot be empty");
        }
        let tid = normalize_thread_id(thread_id);
        let rt = runtime
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let job_id = mint_id("job", &format!("{tid}:{clean_title}:{now_ms}"));

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        tx.execute(
            "INSERT INTO coco_jobs (
                job_id, thread_id, title, prompt, runtime, cwd, status, worker_pid,
                progress_text, result_summary, announce_state, created_at_ms, started_at_ms, finished_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', NULL, NULL, NULL, 'none', ?7, NULL, NULL)",
            params![job_id, tid, clean_title, clean_prompt, rt, cwd, now_ms],
        )?;
        let _ = insert_event_tx(
            &tx,
            &tid,
            &NewCocoEvent {
                thread_id: &tid,
                command_id: None,
                kind: "job_spawned",
                visibility: "user",
                role: "system",
                text: clean_title,
                payload_json: Some(
                    &serde_json::json!({ "job_id": job_id, "runtime": rt, "cwd": cwd }).to_string(),
                ),
                source_loop_id: None,
                source_job_id: Some(&job_id),
                source_turn_id: None,
                actor,
            },
            now_ms,
        )?;
        write_audit_tx(
            &tx,
            actor,
            "create_job",
            "coco_jobs",
            &job_id,
            Some(&serde_json::json!({ "title": clean_title, "cwd": cwd }).to_string()),
            now_ms,
        )?;
        tx.commit()?;

        Ok(CocoJob {
            job_id,
            thread_id: tid,
            title: clean_title.to_string(),
            prompt: clean_prompt.to_string(),
            runtime: rt,
            cwd: cwd.to_string(),
            status: "queued".to_string(),
            worker_pid: None,
            progress_text: None,
            result_summary: None,
            announce_state: "none".to_string(),
            created_at_ms: now_ms,
            started_at_ms: None,
            finished_at_ms: None,
            log_path: None,
        })
    }

    pub fn set_job_log_path(&mut self, job_id: &str, log_path: &str) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE coco_jobs SET log_path = ?2 WHERE job_id = ?1",
            params![job_id, log_path.trim()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_job_running(
        &mut self,
        job_id: &str,
        pid: Option<i64>,
        progress: Option<&str>,
    ) -> Result<()> {
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE coco_jobs
             SET status = 'running',
                 worker_pid = COALESCE(?2, worker_pid),
                 progress_text = COALESCE(?3, progress_text),
                 started_at_ms = COALESCE(started_at_ms, ?4)
             WHERE job_id = ?1 AND status IN ('queued', 'running')",
            params![job_id, pid, progress, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_job_pid(&mut self, job_id: &str, pid: i64) -> Result<()> {
        self.set_job_running(job_id, Some(pid), None)
    }

    pub fn update_job_progress(&mut self, job_id: &str, progress_text: &str) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE coco_jobs SET progress_text = ?2 WHERE job_id = ?1 AND status IN ('queued', 'running')",
            params![job_id, progress_text.trim()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_job(
        &mut self,
        job_id: &str,
        status: &str,
        result_summary: &str,
        actor: &str,
    ) -> Result<Option<CocoJob>> {
        self.finish_job_at(job_id, status, result_summary, actor, now_unix_ms())
    }

    pub fn finish_job_at(
        &mut self,
        job_id: &str,
        status: &str,
        result_summary: &str,
        actor: &str,
        now_ms: i64,
    ) -> Result<Option<CocoJob>> {
        let norm_status = match status {
            "completed" | "failed" | "canceled" => status,
            other => bail!("invalid terminal job status '{other}'"),
        };
        let bounded = truncate_utf8(result_summary.trim(), MAX_JOB_SUMMARY_BYTES);
        let announce_state = if matches!(norm_status, "completed" | "failed") {
            "pending"
        } else {
            "suppressed"
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut job) = tx
            .query_row(
                "SELECT job_id, thread_id, title, prompt, runtime, cwd, status, worker_pid,
                        progress_text, result_summary, announce_state, created_at_ms,
                        started_at_ms, finished_at_ms, log_path
                 FROM coco_jobs WHERE job_id = ?1",
                params![job_id],
                row_to_job,
            )
            .optional()?
        else {
            return Ok(None);
        };

        if matches!(job.status.as_str(), "completed" | "failed" | "canceled") {
            return Ok(Some(job));
        }

        tx.execute(
            "UPDATE coco_jobs
             SET status = ?2, result_summary = ?3, announce_state = ?4, finished_at_ms = ?5
             WHERE job_id = ?1",
            params![job_id, norm_status, bounded, announce_state, now_ms],
        )?;

        let event_kind = match norm_status {
            "completed" => "job_completed",
            "failed" => "job_failed",
            _ => "job_canceled",
        };
        let _ = insert_event_tx(
            &tx,
            &job.thread_id,
            &NewCocoEvent {
                thread_id: &job.thread_id,
                command_id: None,
                kind: event_kind,
                visibility: "user",
                role: "assistant",
                text: &format!("[{}] {}", job.title, bounded),
                payload_json: Some(
                    &serde_json::json!({ "job_id": job.job_id, "status": norm_status }).to_string(),
                ),
                source_loop_id: None,
                source_job_id: Some(&job.job_id),
                source_turn_id: None,
                actor,
            },
            now_ms,
        )?;
        write_audit_tx(
            &tx,
            actor,
            event_kind,
            "coco_jobs",
            job_id,
            Some(&serde_json::json!({ "status": norm_status }).to_string()),
            now_ms,
        )?;
        tx.commit()?;

        job.status = norm_status.to_string();
        job.result_summary = Some(bounded);
        job.announce_state = announce_state.to_string();
        job.finished_at_ms = Some(now_ms);
        Ok(Some(job))
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<CocoJob>> {
        self.conn
            .query_row(
                "SELECT job_id, thread_id, title, prompt, runtime, cwd, status, worker_pid,
                        progress_text, result_summary, announce_state, created_at_ms,
                        started_at_ms, finished_at_ms, log_path
                 FROM coco_jobs WHERE job_id = ?1",
                params![job_id],
                row_to_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_jobs(
        &self,
        thread_id: &str,
        active_only: bool,
        limit: usize,
    ) -> Result<Vec<CocoJob>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 200) as i64;
        let sql = if active_only {
            "SELECT job_id, thread_id, title, prompt, runtime, cwd, status, worker_pid,
                    progress_text, result_summary, announce_state, created_at_ms,
                    started_at_ms, finished_at_ms, log_path
             FROM coco_jobs
             WHERE thread_id = ?1 AND status IN ('queued', 'running')
             ORDER BY created_at_ms DESC LIMIT ?2"
        } else {
            "SELECT job_id, thread_id, title, prompt, runtime, cwd, status, worker_pid,
                    progress_text, result_summary, announce_state, created_at_ms,
                    started_at_ms, finished_at_ms, log_path
             FROM coco_jobs
             WHERE thread_id = ?1
             ORDER BY created_at_ms DESC LIMIT ?2"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![tid, cap], row_to_job)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_unnotified_finished_jobs(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<Vec<CocoJob>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 100) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT job_id, thread_id, title, prompt, runtime, cwd, status, worker_pid,
                    progress_text, result_summary, announce_state, created_at_ms,
                    started_at_ms, finished_at_ms, log_path
             FROM coco_jobs
             WHERE thread_id = ?1 AND status IN ('completed', 'failed') AND notified_at_ms IS NULL
             ORDER BY finished_at_ms ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], row_to_job)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Reaps crashed or stuck `queued`/`running` jobs whose worker process is no
    /// longer alive (or failed to start within 120s), ensuring background jobs
    /// never remain permanently stuck after crashes or reboots.
    pub fn reap_stale_jobs_at(
        &mut self,
        thread_id: &str,
        now_ms: i64,
        actor: &str,
    ) -> Result<Vec<CocoJob>> {
        let active = self.list_jobs(thread_id, true, 50)?;
        let mut reaped = Vec::new();
        for job in active {
            if job.status == "running" {
                let started_ms = job.started_at_ms.unwrap_or(job.created_at_ms);
                if now_ms - started_ms < 5_000 {
                    continue;
                }
                if let Some(pid) = job.worker_pid {
                    if !is_pid_alive_i64(pid) {
                        if let Some(updated) = self.finish_job_at(
                            &job.job_id,
                            "failed",
                            &format!("后台任务进程异常退出（PID {pid} 已不存在）"),
                            actor,
                            now_ms,
                        )? {
                            reaped.push(updated);
                        }
                    }
                } else if now_ms - started_ms >= 120_000 {
                    if let Some(updated) = self.finish_job_at(
                        &job.job_id,
                        "failed",
                        "后台任务缺少进程信息且超过 120 秒无进展",
                        actor,
                        now_ms,
                    )? {
                        reaped.push(updated);
                    }
                }
            } else if job.status == "queued" && now_ms - job.created_at_ms >= 120_000 {
                if let Some(updated) = self.finish_job_at(
                    &job.job_id,
                    "failed",
                    "后台任务启动超时（120 秒内未进入运行态）",
                    actor,
                    now_ms,
                )? {
                    reaped.push(updated);
                }
            }
        }
        Ok(reaped)
    }

    // MARK: - Structured Front-Office Traces & Cross-Process Active-Turn Lease

    pub fn record_trace_at(
        &mut self,
        req: NewCocoTrace<'_>,
        now_ms: i64,
    ) -> Result<CocoTraceRecord> {
        let tid = normalize_thread_id(req.thread_id);
        let trace_id = mint_id(
            "trc",
            &format!("{tid}:{}:{}:{now_ms}", req.user_event_seq, req.model_actual),
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        tx.execute(
            "INSERT INTO coco_traces (
                trace_id, thread_id, user_event_seq, assistant_event_seq,
                model_requested, model_actual, status, rounds, latency_ms,
                prompt_tokens, completion_tokens, total_tokens,
                correction_triggered, context_stats_json, steps_json, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                trace_id,
                tid,
                req.user_event_seq,
                req.assistant_event_seq,
                req.model_requested,
                req.model_actual,
                req.status,
                req.rounds,
                req.latency_ms,
                req.prompt_tokens,
                req.completion_tokens,
                req.total_tokens,
                i64::from(req.correction_triggered),
                req.context_stats_json,
                req.steps_json,
                now_ms,
            ],
        )?;
        // Retain at most the newest 200 traces per thread to bound disk footprint.
        tx.execute(
            "DELETE FROM coco_traces
             WHERE thread_id = ?1
               AND trace_id NOT IN (
                   SELECT trace_id FROM coco_traces
                   WHERE thread_id = ?1
                   ORDER BY created_at_ms DESC, rowid DESC
                   LIMIT 200
               )",
            params![tid],
        )?;
        tx.commit()?;
        Ok(CocoTraceRecord {
            trace_id,
            thread_id: tid,
            user_event_seq: req.user_event_seq,
            assistant_event_seq: req.assistant_event_seq,
            model_requested: req.model_requested.to_string(),
            model_actual: req.model_actual.to_string(),
            status: req.status.to_string(),
            rounds: req.rounds,
            latency_ms: req.latency_ms,
            prompt_tokens: req.prompt_tokens,
            completion_tokens: req.completion_tokens,
            total_tokens: req.total_tokens,
            correction_triggered: req.correction_triggered,
            context_stats_json: req.context_stats_json.to_string(),
            steps_json: req.steps_json.to_string(),
            created_at_ms: now_ms,
        })
    }

    pub fn list_traces(&self, thread_id: &str, limit: usize) -> Result<Vec<CocoTraceRecord>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 100) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT trace_id, thread_id, user_event_seq, assistant_event_seq,
                    model_requested, model_actual, status, rounds, latency_ms,
                    prompt_tokens, completion_tokens, total_tokens,
                    correction_triggered, context_stats_json, steps_json, created_at_ms
             FROM coco_traces
             WHERE thread_id = ?1
             ORDER BY created_at_ms DESC, rowid DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], |r| {
            Ok(CocoTraceRecord {
                trace_id: r.get(0)?,
                thread_id: r.get(1)?,
                user_event_seq: r.get(2)?,
                assistant_event_seq: r.get(3)?,
                model_requested: r.get(4)?,
                model_actual: r.get(5)?,
                status: r.get(6)?,
                rounds: r.get(7)?,
                latency_ms: r.get(8)?,
                prompt_tokens: r.get(9)?,
                completion_tokens: r.get(10)?,
                total_tokens: r.get(11)?,
                correction_triggered: r.get::<_, i64>(12)? != 0,
                context_stats_json: r.get(13)?,
                steps_json: r.get(14)?,
                created_at_ms: r.get(15)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Updates the cross-process active foreground turn lease (`corral serve` + `corral-tui`).
    pub fn set_active_turn_lease(
        &mut self,
        thread_id: &str,
        pid: Option<i64>,
        now_ms: i64,
    ) -> Result<()> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        match pid {
            Some(p) => {
                tx.execute(
                    "UPDATE coco_threads
                     SET active_turn_pid = ?2, active_turn_started_at_ms = ?3
                     WHERE thread_id = ?1",
                    params![tid, p, now_ms],
                )?;
            }
            None => {
                tx.execute(
                    "UPDATE coco_threads
                     SET active_turn_pid = NULL, active_turn_started_at_ms = NULL
                     WHERE thread_id = ?1",
                    params![tid],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns true if another (or current) live process holds a fresh active-turn lease (< 120s).
    pub fn has_live_turn_lease(&self, thread_id: &str, now_ms: i64) -> bool {
        let tid = normalize_thread_id(thread_id);
        let row: Option<(Option<i64>, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT active_turn_pid, active_turn_started_at_ms
                 FROM coco_threads WHERE thread_id = ?1",
                params![tid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((Some(pid), Some(started_ms))) = row else {
            return false;
        };
        if now_ms < started_ms || now_ms - started_ms >= 120_000 {
            return false;
        }
        is_pid_alive_i64(pid)
    }

    pub fn mark_job_notified(&mut self, job_id: &str, now_ms: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE coco_jobs SET notified_at_ms = COALESCE(notified_at_ms, ?2) WHERE job_id = ?1",
            params![job_id, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn maybe_auto_rotate_if_budget_exceeded(
        &mut self,
        thread_id: &str,
        session_key: &str,
        memory_seq: i64,
        now_ms: i64,
    ) -> Result<Option<(CocoLoop, CocoHandoff, String)>> {
        let threshold = auto_rotate_turn_threshold();
        let tid = normalize_thread_id(thread_id);
        let active: Option<(String, i64, Option<String>)> = self
            .conn
            .query_row(
                "SELECT loop_id, turn_count, session_key FROM coco_loops
                 WHERE thread_id = ?1 AND session_key = ?2 AND role = 'foreground' AND retired_at_ms IS NULL
                 ORDER BY started_at_ms DESC LIMIT 1",
                params![tid, session_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((_loop_id, turn_count, _sk)) = active else {
            return Ok(None);
        };
        if turn_count < threshold {
            return Ok(None);
        }
        let rotated = self.rotate_loop_at(
            &tid,
            None,
            None,
            "context_budget",
            memory_seq,
            &[],
            "auto-rotate",
            now_ms,
        )?;
        Ok(Some(rotated))
    }

    /// Builds a compact live turn-boundary prefix containing:
    /// 1. Core memory pinned baseline (first turn of a loop) OR memory audit
    ///    deltas since `loop.last_injected_memory_seq`.
    /// 2. Any newly finished background sub-loop job summaries (`announce_state = 'pending'`).
    ///
    /// Advances `last_injected_memory_seq` and marks announces `'delivered'`.
    pub fn build_turn_sync_prefix(
        &mut self,
        thread_id: &str,
        session_key: &str,
        memory_store: &CocoMemoryStore,
    ) -> Result<Option<CocoTurnSync>> {
        let tid = normalize_thread_id(thread_id);
        let latest_mem_seq = memory_store.latest_audit_seq().unwrap_or(0);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((loop_id, prev_mem_seq, prev_proactive_seq, rotated_from, handoff_injected)) = tx
            .query_row(
                "SELECT loop_id, last_injected_memory_seq, last_injected_proactive_seq,
                        rotated_from_loop_id, handoff_injected
                 FROM coco_loops
                 WHERE thread_id = ?1 AND session_key = ?2 AND role = 'foreground' AND retired_at_ms IS NULL
                 ORDER BY started_at_ms DESC LIMIT 1",
                params![tid, session_key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };

        let mut sections = Vec::new();
        if rotated_from.is_some() && handoff_injected == 0 {
            if let Some(summary_md) = tx
                .query_row(
                    "SELECT summary_md FROM coco_handoffs
                     WHERE to_loop_id = ?1 ORDER BY created_at_ms DESC LIMIT 1",
                    params![loop_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                if !summary_md.trim().is_empty() {
                    sections.push(summary_md);
                }
            }
            tx.execute(
                "UPDATE coco_loops SET handoff_injected = 1 WHERE loop_id = ?1",
                params![loop_id],
            )?;
        }

        if prev_mem_seq == 0 {
            let pinned = memory_store
                .list(&MemoryListFilter {
                    pinned_only: true,
                    limit: Some(15),
                    ..Default::default()
                })
                .unwrap_or_default();
            if !pinned.is_empty() {
                let mut block = String::from("[Coco Core Memory]\n");
                for rec in &pinned {
                    block.push_str(&format!(
                        "- `{}` ({}): {}\n",
                        rec.id,
                        rec.kind.as_str(),
                        rec.content.replace('\n', " ")
                    ));
                }
                sections.push(block);
            }
        } else if latest_mem_seq > prev_mem_seq {
            let deltas = memory_store
                .audit_since(prev_mem_seq, 25)
                .unwrap_or_default();
            if !deltas.is_empty() {
                let mut block =
                    format!("[Coco Memory Updates rev {prev_mem_seq}->{latest_mem_seq}]\n");
                for d in &deltas {
                    match d.action.as_str() {
                        "delete" => block.push_str(&format!("- FORGOTTEN `{}`\n", d.memory_id)),
                        _ => {
                            if let Some(ref val) = d.new_content {
                                block.push_str(&format!(
                                    "- {} `{}`: {}\n",
                                    d.action.to_ascii_uppercase(),
                                    d.memory_id,
                                    val.replace('\n', " ")
                                ));
                            }
                        }
                    }
                }
                sections.push(block);
            }
        }

        let mut pending_jobs = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT job_id, title, status, COALESCE(result_summary, '')
                 FROM coco_jobs
                 WHERE thread_id = ?1 AND announce_state = 'pending'
                 ORDER BY finished_at_ms ASC LIMIT 10",
            )?;
            let rows = stmt.query_map(params![tid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for r in rows {
                pending_jobs.push(r?);
            }
        }

        let mut delivered_job_ids = Vec::new();
        if !pending_jobs.is_empty() {
            let mut block = String::from("[Coco Background Task Results]\n");
            for (job_id, title, status, summary) in &pending_jobs {
                let compact = truncate_utf8(summary.trim(), 1600);
                block.push_str(&format!("- `{job_id}` ({status}) {title}:\n  {compact}\n"));
                tx.execute(
                    "UPDATE coco_jobs SET announce_state = 'delivered' WHERE job_id = ?1",
                    params![job_id],
                )?;
                delivered_job_ids.push(job_id.clone());
            }
            sections.push(block);
        }

        let mut pending_proactive = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT seq, text, payload_json, created_at_ms
                 FROM coco_events
                 WHERE thread_id = ?1 AND kind = 'proactive_message'
                   AND visibility = 'user' AND seq > ?2
                 ORDER BY seq ASC LIMIT 10",
            )?;
            let rows = stmt.query_map(params![tid, prev_proactive_seq], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for r in rows {
                pending_proactive.push(r?);
            }
        }

        let mut max_proactive_seq = prev_proactive_seq;
        if !pending_proactive.is_empty() {
            let mut block = String::from("[Coco Recent Proactive Messages You Sent]\n");
            for (seq, text, payload_json, created_ms) in &pending_proactive {
                max_proactive_seq = max_proactive_seq.max(*seq);
                let time_label = Local
                    .timestamp_millis_opt(*created_ms)
                    .single()
                    .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| created_ms.to_string());
                let meta_hint = payload_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                    .map(|v| {
                        let mut parts = Vec::new();
                        if let Some(arr) = v.get("matter_ids").and_then(|m| m.as_array()) {
                            let ids: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
                            if !ids.is_empty() {
                                parts.push(format!("matters:{}", ids.join(",")));
                            }
                        }
                        if let Some(sk) = v
                            .get("session_key")
                            .and_then(|s| s.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            parts.push(format!("session:{sk}"));
                        }
                        if parts.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", parts.join(" "))
                        }
                    })
                    .unwrap_or_default();
                let compact = truncate_utf8(&text.replace('\n', " "), 600);
                block.push_str(&format!("- ({time_label}){meta_hint} {compact}\n"));
            }
            sections.push(block);
        }

        if latest_mem_seq > prev_mem_seq {
            tx.execute(
                "UPDATE coco_loops SET last_injected_memory_seq = ?2 WHERE loop_id = ?1",
                params![loop_id, latest_mem_seq],
            )?;
        }
        if max_proactive_seq > prev_proactive_seq {
            tx.execute(
                "UPDATE coco_loops SET last_injected_proactive_seq = ?2 WHERE loop_id = ?1",
                params![loop_id, max_proactive_seq],
            )?;
        }
        tx.commit()?;

        if sections.is_empty() {
            return Ok(None);
        }
        Ok(Some(CocoTurnSync {
            prefix: sections.join("\n"),
            memory_seq: latest_mem_seq,
            delivered_job_ids,
        }))
    }

    // MARK: - Proactive Matters, Mutes, Outreach Ledger & Tier-0 Evaluator (UC-16/17/18)

    pub fn add_matter(&mut self, req: NewCocoMatter<'_>) -> Result<CocoMatter> {
        self.add_matter_at(req, now_unix_ms())
    }

    pub fn add_matter_at(&mut self, req: NewCocoMatter<'_>, now_ms: i64) -> Result<CocoMatter> {
        let kind = req.kind.trim().to_ascii_lowercase();
        if !matches!(
            kind.as_str(),
            "reminder" | "commitment" | "session_watch" | "scheduled_job"
        ) {
            bail!(
                "invalid matter kind '{kind}' (expected reminder, commitment, session_watch, or scheduled_job)"
            );
        }
        let title = req.title.trim();
        if title.is_empty() {
            bail!("matter title cannot be empty");
        }
        let body = req.body.trim();
        let watch_key = req
            .watch_session_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let watch_cwd = req
            .watch_cwd_contains
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let action_cwd = req
            .action_cwd
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let action_runtime = req
            .action_runtime
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if kind == "session_watch" {
            if watch_key.is_none() && watch_cwd.is_none() {
                bail!("session_watch requires watch_session_key or watch_cwd_contains");
            }
            if let Some(ref cwd_pat) = watch_cwd {
                if crate::paths::is_coco_workspace_cwd(cwd_pat) {
                    bail!("refusing to watch Coco's own workspace session");
                }
            }
            if let Some(ref sk) = watch_key {
                if sk.to_ascii_lowercase().starts_with("coco:") {
                    bail!("refusing to watch Coco's own session");
                }
            }
        }
        if matches!(kind.as_str(), "reminder" | "commitment" | "scheduled_job")
            && req.due_at_ms.is_none()
        {
            bail!("{kind} requires due_at_ms");
        }
        if kind == "scheduled_job" && body.is_empty() {
            bail!("scheduled_job requires a non-empty prompt body");
        }
        let tid = normalize_thread_id(req.thread_id);
        let window_minutes = req.window_minutes.unwrap_or(30).clamp(1, 24 * 60);
        let matter_id = mint_id("mtr", &format!("{tid}:{kind}:{title}:{now_ms}"));
        let dedupe_key = req
            .dedupe_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        tx.execute(
            "INSERT INTO coco_matters (
                matter_id, thread_id, kind, title, body, status, due_at_ms, next_nudge_at_ms,
                window_minutes, watch_session_key, watch_cwd_contains, action_cwd, action_runtime,
                dedupe_key, created_at_ms, updated_at_ms, completed_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, NULL)",
            params![
                matter_id,
                tid,
                kind,
                title,
                body,
                req.due_at_ms,
                window_minutes,
                watch_key,
                watch_cwd,
                action_cwd,
                action_runtime,
                dedupe_key,
                now_ms,
            ],
        )?;
        write_audit_tx(
            &tx,
            req.actor,
            "add_matter",
            "coco_matters",
            &matter_id,
            Some(
                &serde_json::json!({ "kind": kind, "title": title, "due_at_ms": req.due_at_ms })
                    .to_string(),
            ),
            now_ms,
        )?;
        tx.commit()?;

        Ok(CocoMatter {
            matter_id,
            thread_id: tid,
            kind,
            title: title.to_string(),
            body: body.to_string(),
            status: "open".to_string(),
            due_at_ms: req.due_at_ms,
            next_nudge_at_ms: req.due_at_ms,
            window_minutes,
            watch_session_key: watch_key,
            watch_cwd_contains: watch_cwd,
            action_cwd,
            action_runtime,
            dedupe_key,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            completed_at_ms: None,
        })
    }

    pub fn get_matter(&self, matter_id: &str) -> Result<Option<CocoMatter>> {
        self.conn
            .query_row(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters WHERE matter_id = ?1",
                params![matter_id],
                row_to_matter,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_matters(
        &self,
        thread_id: &str,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CocoMatter>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 200) as i64;
        let mut out = Vec::new();
        if let Some(st) = status_filter.map(str::trim).filter(|s| !s.is_empty()) {
            let mut stmt = self.conn.prepare(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters
                 WHERE thread_id = ?1 AND status = ?2
                 ORDER BY COALESCE(next_nudge_at_ms, due_at_ms, created_at_ms) ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![tid, st, cap], row_to_matter)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters
                 WHERE thread_id = ?1
                 ORDER BY CASE WHEN status IN ('open', 'snoozed') THEN 0 ELSE 1 END,
                          COALESCE(next_nudge_at_ms, due_at_ms, created_at_ms) ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![tid, cap], row_to_matter)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Lists active (`open` and `snoozed`) matters ordered by next due/nudge time.
    pub fn list_active_matters(&self, thread_id: &str, limit: usize) -> Result<Vec<CocoMatter>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                    next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                    action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                    completed_at_ms
             FROM coco_matters
             WHERE thread_id = ?1 AND status IN ('open', 'snoozed')
             ORDER BY COALESCE(next_nudge_at_ms, due_at_ms, created_at_ms) ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], row_to_matter)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Snoozes a matter ("later") while keeping `due_at_ms` strictly immutable.
    pub fn snooze_matter(
        &mut self,
        matter_id: &str,
        next_nudge_at_ms: i64,
        actor: &str,
    ) -> Result<Option<CocoMatter>> {
        self.snooze_matter_at(matter_id, next_nudge_at_ms, actor, now_unix_ms())
    }

    pub fn snooze_matter_at(
        &mut self,
        matter_id: &str,
        next_nudge_at_ms: i64,
        actor: &str,
        now_ms: i64,
    ) -> Result<Option<CocoMatter>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut matter) = tx
            .query_row(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters WHERE matter_id = ?1",
                params![matter_id],
                row_to_matter,
            )
            .optional()?
        else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE coco_matters
             SET status = 'snoozed', next_nudge_at_ms = ?2, updated_at_ms = ?3
             WHERE matter_id = ?1",
            params![matter_id, next_nudge_at_ms, now_ms],
        )?;
        write_audit_tx(
            &tx,
            actor,
            "snooze_matter",
            "coco_matters",
            matter_id,
            Some(&serde_json::json!({ "next_nudge_at_ms": next_nudge_at_ms, "due_at_ms": matter.due_at_ms }).to_string()),
            now_ms,
        )?;
        tx.commit()?;
        matter.status = "snoozed".to_string();
        matter.next_nudge_at_ms = Some(next_nudge_at_ms);
        matter.updated_at_ms = now_ms;
        Ok(Some(matter))
    }

    pub fn update_matter(
        &mut self,
        matter_id: &str,
        title: Option<&str>,
        body: Option<&str>,
        due_at_ms: Option<i64>,
        actor: &str,
    ) -> Result<Option<CocoMatter>> {
        self.update_matter_at(matter_id, title, body, due_at_ms, actor, now_unix_ms())
    }

    pub fn update_matter_at(
        &mut self,
        matter_id: &str,
        title: Option<&str>,
        body: Option<&str>,
        due_at_ms: Option<i64>,
        actor: &str,
        now_ms: i64,
    ) -> Result<Option<CocoMatter>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut matter) = tx
            .query_row(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters WHERE matter_id = ?1",
                params![matter_id],
                row_to_matter,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if let Some(new_title) = title.map(str::trim).filter(|s| !s.is_empty()) {
            matter.title = new_title.to_string();
        }
        if let Some(new_body) = body.map(str::trim) {
            matter.body = new_body.to_string();
        }
        if let Some(new_due) = due_at_ms {
            matter.due_at_ms = Some(new_due);
            matter.next_nudge_at_ms = Some(new_due);
        }
        matter.updated_at_ms = now_ms;
        tx.execute(
            "UPDATE coco_matters
             SET title = ?2, body = ?3, due_at_ms = ?4, next_nudge_at_ms = ?5, updated_at_ms = ?6
             WHERE matter_id = ?1",
            params![
                matter_id,
                matter.title,
                matter.body,
                matter.due_at_ms,
                matter.next_nudge_at_ms,
                now_ms
            ],
        )?;
        write_audit_tx(
            &tx,
            actor,
            "update_matter",
            "coco_matters",
            matter_id,
            Some(
                &serde_json::json!({
                    "title": matter.title,
                    "due_at_ms": matter.due_at_ms,
                    "body_len": matter.body.len(),
                })
                .to_string(),
            ),
            now_ms,
        )?;
        tx.commit()?;
        Ok(Some(matter))
    }

    pub fn complete_matter(
        &mut self,
        matter_id: &str,
        status: &str,
        note: Option<&str>,
        actor: &str,
    ) -> Result<Option<CocoMatter>> {
        self.complete_matter_at(matter_id, status, note, actor, now_unix_ms())
    }

    pub fn complete_matter_at(
        &mut self,
        matter_id: &str,
        status: &str,
        note: Option<&str>,
        actor: &str,
        now_ms: i64,
    ) -> Result<Option<CocoMatter>> {
        let norm_status = match status {
            "done" | "dismissed" | "expired" => status,
            other => bail!("invalid matter completion status '{other}'"),
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut matter) = tx
            .query_row(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters WHERE matter_id = ?1",
                params![matter_id],
                row_to_matter,
            )
            .optional()?
        else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE coco_matters
             SET status = ?2, completed_at_ms = ?3, updated_at_ms = ?3
             WHERE matter_id = ?1",
            params![matter_id, norm_status, now_ms],
        )?;
        write_audit_tx(
            &tx,
            actor,
            match norm_status {
                "done" => "complete_matter",
                "expired" => "expire_matter",
                _ => "dismiss_matter",
            },
            "coco_matters",
            matter_id,
            Some(&serde_json::json!({ "status": norm_status, "note": note }).to_string()),
            now_ms,
        )?;
        tx.commit()?;
        matter.status = norm_status.to_string();
        matter.completed_at_ms = Some(now_ms);
        matter.updated_at_ms = now_ms;
        Ok(Some(matter))
    }

    pub fn add_mute(
        &mut self,
        thread_id: &str,
        topic_pattern: &str,
        reason: Option<&str>,
        expires_at_ms: Option<i64>,
        actor: &str,
    ) -> Result<CocoMute> {
        self.add_mute_at(
            thread_id,
            topic_pattern,
            reason,
            expires_at_ms,
            actor,
            now_unix_ms(),
        )
    }

    pub fn add_mute_at(
        &mut self,
        thread_id: &str,
        topic_pattern: &str,
        reason: Option<&str>,
        expires_at_ms: Option<i64>,
        actor: &str,
        now_ms: i64,
    ) -> Result<CocoMute> {
        let pattern = topic_pattern.trim();
        if pattern.is_empty() {
            bail!("mute topic_pattern cannot be empty");
        }
        let tid = normalize_thread_id(thread_id);
        let mute_id = mint_id("mute", &format!("{tid}:{pattern}:{now_ms}"));
        let clean_reason = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        tx.execute(
            "INSERT INTO coco_mutes (mute_id, thread_id, topic_pattern, reason, expires_at_ms, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![mute_id, tid, pattern, clean_reason, expires_at_ms, now_ms],
        )?;
        write_audit_tx(
            &tx,
            actor,
            "add_mute",
            "coco_mutes",
            &mute_id,
            Some(
                &serde_json::json!({ "topic_pattern": pattern, "reason": clean_reason })
                    .to_string(),
            ),
            now_ms,
        )?;
        tx.commit()?;
        Ok(CocoMute {
            mute_id,
            thread_id: tid,
            topic_pattern: pattern.to_string(),
            reason: clean_reason,
            expires_at_ms,
            created_at_ms: now_ms,
        })
    }

    pub fn list_mutes(&self, thread_id: &str) -> Result<Vec<CocoMute>> {
        let tid = normalize_thread_id(thread_id);
        let mut stmt = self.conn.prepare(
            "SELECT mute_id, thread_id, topic_pattern, reason, expires_at_ms, created_at_ms
             FROM coco_mutes
             WHERE thread_id = ?1
             ORDER BY created_at_ms DESC",
        )?;
        let rows = stmt.query_map(params![tid], row_to_mute)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Lists only currently active (unexpired) mutes at `now_ms`.
    pub fn list_active_mutes_at(&self, thread_id: &str, now_ms: i64) -> Result<Vec<CocoMute>> {
        let tid = normalize_thread_id(thread_id);
        let mut stmt = self.conn.prepare(
            "SELECT mute_id, thread_id, topic_pattern, reason, expires_at_ms, created_at_ms
             FROM coco_mutes
             WHERE thread_id = ?1 AND (expires_at_ms IS NULL OR expires_at_ms > ?2)
             ORDER BY created_at_ms DESC",
        )?;
        let rows = stmt.query_map(params![tid, now_ms], row_to_mute)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn remove_mute(&mut self, mute_id: &str, actor: &str) -> Result<bool> {
        let now_ms = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM coco_mutes WHERE mute_id = ?1",
            params![mute_id],
        )?;
        if removed > 0 {
            write_audit_tx(
                &tx,
                actor,
                "remove_mute",
                "coco_mutes",
                mute_id,
                None,
                now_ms,
            )?;
        }
        tx.commit()?;
        Ok(removed > 0)
    }

    pub fn is_muted(&self, thread_id: &str, haystack: &str, now_ms: i64) -> Result<bool> {
        let tid = normalize_thread_id(thread_id);
        let needle_space = haystack.to_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT topic_pattern FROM coco_mutes
             WHERE thread_id = ?1 AND (expires_at_ms IS NULL OR expires_at_ms > ?2)",
        )?;
        let rows = stmt.query_map(params![tid, now_ms], |r| r.get::<_, String>(0))?;
        for r in rows {
            let pat = r?.trim().to_lowercase();
            if !pat.is_empty() && needle_space.contains(&pat) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Persists an outreach decision idempotently on `dedupe_key`. When `decision == "sent"`,
    /// appends a `proactive_message` row into `coco_events` in the same transaction.
    pub fn record_outreach_and_event(
        &mut self,
        thread_id: &str,
        candidate: &ProactiveCandidate,
        now_ms: i64,
        actor: &str,
    ) -> Result<Option<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT outreach_id FROM coco_outreach_ledger WHERE dedupe_key = ?1",
                params![candidate.dedupe_key],
                |r| r.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Ok(None);
        }
        let outreach_id = mint_id("out", &format!("{tid}:{}", candidate.dedupe_key));
        tx.execute(
            "INSERT INTO coco_outreach_ledger (
                outreach_id, thread_id, source_kind, source_id, dedupe_key,
                tier, decision, title, body, session_key, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                outreach_id,
                tid,
                candidate.source_kind,
                candidate.source_id,
                candidate.dedupe_key,
                candidate.tier,
                candidate.decision,
                candidate.title,
                candidate.body,
                candidate.session_key,
                now_ms,
            ],
        )?;
        let event = if candidate.decision == "sent" {
            let mut payload = serde_json::Map::new();
            payload.insert(
                "source_kind".to_string(),
                serde_json::Value::String(candidate.source_kind.clone()),
            );
            payload.insert(
                "matter_ids".to_string(),
                serde_json::json!(candidate.matter_ids),
            );
            if let Some(ref sk) = candidate.session_key {
                if !sk.trim().is_empty() {
                    payload.insert(
                        "session_key".to_string(),
                        serde_json::Value::String(sk.clone()),
                    );
                }
            }
            let payload_str = serde_json::Value::Object(payload).to_string();
            Some(insert_event_tx(
                &tx,
                &tid,
                &NewCocoEvent {
                    thread_id: &tid,
                    command_id: Some(&candidate.dedupe_key),
                    kind: "proactive_message",
                    visibility: "user",
                    role: "assistant",
                    text: &candidate.body,
                    payload_json: Some(&payload_str),
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor,
                },
                now_ms,
            )?)
        } else {
            None
        };
        write_audit_tx(
            &tx,
            actor,
            &format!("outreach_{}", candidate.decision),
            "coco_outreach_ledger",
            &outreach_id,
            Some(&serde_json::json!({ "source_kind": candidate.source_kind, "dedupe_key": candidate.dedupe_key }).to_string()),
            now_ms,
        )?;
        tx.commit()?;
        Ok(event)
    }

    pub fn list_outreach(&self, thread_id: &str, limit: usize) -> Result<Vec<CocoOutreachRecord>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT outreach_id, thread_id, source_kind, source_id, dedupe_key,
                    tier, decision, title, body, session_key, created_at_ms
             FROM coco_outreach_ledger
             WHERE thread_id = ?1
             ORDER BY created_at_ms DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![tid, cap], row_to_outreach)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Silently expires overdue `reminder`, `commitment`, and `scheduled_job` matters whose
    /// `window_minutes` validity window has elapsed (`now_ms > due_ref + window_minutes * 60_000`).
    /// Prevents stale catch-up blasts after sleep or re-enabling Coco.
    pub fn expire_stale_matters_at(
        &mut self,
        thread_id: &str,
        now_ms: i64,
        actor: &str,
    ) -> Result<usize> {
        let tid = normalize_thread_id(thread_id);
        let stale: Vec<CocoMatter> = {
            let mut stmt = self.conn.prepare(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters
                 WHERE thread_id = ?1
                   AND kind IN ('reminder', 'commitment', 'scheduled_job')
                   AND status IN ('open', 'snoozed')
                   AND COALESCE(next_nudge_at_ms, due_at_ms) IS NOT NULL
                   AND (COALESCE(next_nudge_at_ms, due_at_ms) + window_minutes * 60000) < ?2
                 ORDER BY COALESCE(next_nudge_at_ms, due_at_ms) ASC
                 LIMIT 100",
            )?;
            let rows = stmt.query_map(params![tid, now_ms], row_to_matter)?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        if stale.is_empty() {
            return Ok(0);
        }
        let mut count = 0usize;
        for m in stale {
            let due_ref = m.next_nudge_at_ms.or(m.due_at_ms).unwrap_or(now_ms);
            let _ = self.complete_matter_at(
                &m.matter_id,
                "expired",
                Some("window_elapsed"),
                actor,
                now_ms,
            )?;
            let cand = ProactiveCandidate {
                source_kind: if m.kind == "scheduled_job" {
                    "scheduled_job".to_string()
                } else {
                    "matter_due".to_string()
                },
                source_id: m.matter_id.clone(),
                dedupe_key: format!("expired:{}:{}", m.matter_id, due_ref),
                title: m.title.clone(),
                body: m.body.clone(),
                session_key: None,
                matter_ids: vec![m.matter_id.clone()],
                tier: 0,
                decision: "suppressed_expired".to_string(),
            };
            let _ = self.record_outreach_and_event(&tid, &cand, now_ms, actor);
            let kind_label = match m.kind.as_str() {
                "scheduled_job" => "定时任务",
                "commitment" => "待办承诺",
                _ => "提醒",
            };
            let text = format!(
                "原定 {} 的{}「{}」已超过 {} 分钟有效窗口，已静默过期未补发。",
                format_local_hm(due_ref),
                kind_label,
                m.title,
                m.window_minutes
            );
            let _ = self.append_event_at(
                NewCocoEvent {
                    thread_id: &tid,
                    command_id: None,
                    kind: "matter_expired",
                    visibility: "internal",
                    role: "system",
                    text: &text,
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor,
                },
                now_ms,
            );
            count += 1;
        }
        Ok(count)
    }

    /// Evaluates due reminders and commitments (Tier-0 deterministic).
    /// Enforces `window_minutes` expiry, handles mutes, optional quiet hours (`"HH:MM-HH:MM"`
    /// local time), and sleep/catch-up coalescing (`>= 2` due matters → 1 `sleep_digest`).
    pub fn evaluate_due_matters_at(
        &mut self,
        thread_id: &str,
        now_ms: i64,
        quiet_hours: Option<&str>,
        actor: &str,
    ) -> Result<Vec<ProactiveCandidate>> {
        let tid = normalize_thread_id(thread_id);
        let _ = self.expire_stale_matters_at(&tid, now_ms, actor);
        let due_rows: Vec<CocoMatter> = {
            let mut stmt = self.conn.prepare(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters
                 WHERE thread_id = ?1
                   AND kind IN ('reminder', 'commitment')
                   AND status IN ('open', 'snoozed')
                   AND COALESCE(next_nudge_at_ms, due_at_ms) IS NOT NULL
                   AND COALESCE(next_nudge_at_ms, due_at_ms) <= ?2
                 ORDER BY COALESCE(next_nudge_at_ms, due_at_ms) ASC
                 LIMIT 50",
            )?;
            let rows = stmt.query_map(params![tid, now_ms], row_to_matter)?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        if due_rows.is_empty() {
            return Ok(Vec::new());
        }

        let in_quiet = quiet_hours.is_some_and(|spec| is_in_quiet_hours(now_ms, spec));
        let mut ready: Vec<CocoMatter> = Vec::new();
        for m in due_rows {
            let text_probe = format!("{} {}", m.title, m.body);
            if self.is_muted(&tid, &text_probe, now_ms)? {
                let suppressed = ProactiveCandidate {
                    source_kind: "matter_due".to_string(),
                    source_id: m.matter_id.clone(),
                    dedupe_key: format!("mute:{}:{}", m.matter_id, now_ms / 60_000),
                    title: m.title.clone(),
                    body: m.body.clone(),
                    session_key: None,
                    matter_ids: vec![m.matter_id.clone()],
                    tier: 0,
                    decision: "suppressed_mute".to_string(),
                };
                let _ = self.record_outreach_and_event(&tid, &suppressed, now_ms, actor);
                let _ = self.complete_matter_at(
                    &m.matter_id,
                    "dismissed",
                    Some("muted"),
                    actor,
                    now_ms,
                );
                continue;
            }
            if in_quiet && m.kind == "commitment" {
                let quiet = ProactiveCandidate {
                    source_kind: "matter_due".to_string(),
                    source_id: m.matter_id.clone(),
                    dedupe_key: format!("quiet:{}:{}", m.matter_id, now_ms / 3_600_000),
                    title: m.title.clone(),
                    body: m.body.clone(),
                    session_key: None,
                    matter_ids: vec![m.matter_id.clone()],
                    tier: 0,
                    decision: "suppressed_quiet".to_string(),
                };
                let _ = self.record_outreach_and_event(&tid, &quiet, now_ms, actor);
                continue;
            }
            ready.push(m);
        }

        if ready.is_empty() {
            return Ok(Vec::new());
        }

        let mut emitted = Vec::new();
        if ready.len() >= 2 {
            let matter_ids: Vec<String> = ready.iter().map(|m| m.matter_id.clone()).collect();
            let mut lines = vec![format!("你有 {} 项待办提醒已到时间：", ready.len())];
            for m in &ready {
                if m.body.is_empty() {
                    lines.push(format!("- {}", m.title));
                } else {
                    lines.push(format!("- {}：{}", m.title, m.body));
                }
            }
            let dedupe = format!("sleep_digest:{}:{}", matter_ids.join("+"), now_ms / 60_000);
            let digest = ProactiveCandidate {
                source_kind: "sleep_digest".to_string(),
                source_id: matter_ids.join(","),
                dedupe_key: dedupe,
                title: "Coco".to_string(),
                body: lines.join("\n"),
                session_key: None,
                matter_ids: matter_ids.clone(),
                tier: 0,
                decision: "sent".to_string(),
            };
            for mid in &matter_ids {
                let _ =
                    self.complete_matter_at(mid, "done", Some("coalesced_digest"), actor, now_ms);
            }
            emitted.push(digest);
        } else {
            let m = ready.remove(0);
            let body = format_reminder_text(&m.kind, &m.title, &m.body);
            let dedupe = m.dedupe_key.clone().unwrap_or_else(|| {
                format!(
                    "matter_due:{}:{}",
                    m.matter_id,
                    m.next_nudge_at_ms.unwrap_or(now_ms)
                )
            });
            let cand = ProactiveCandidate {
                source_kind: "matter_due".to_string(),
                source_id: m.matter_id.clone(),
                dedupe_key: dedupe,
                title: "Coco".to_string(),
                body,
                session_key: None,
                matter_ids: vec![m.matter_id.clone()],
                tier: 0,
                decision: "sent".to_string(),
            };
            let _ = self.complete_matter_at(&m.matter_id, "done", Some("notified"), actor, now_ms);
            emitted.push(cand);
        }
        Ok(emitted)
    }

    /// Atomically claims due `scheduled_job` matters, creates matching `coco_jobs` rows,
    /// and marks each matter `done` (`dispatched:<job_id>`) so it can never double-fire.
    pub fn claim_due_scheduled_jobs_at(
        &mut self,
        thread_id: &str,
        now_ms: i64,
        actor: &str,
    ) -> Result<Vec<(CocoMatter, CocoJob)>> {
        let tid = normalize_thread_id(thread_id);
        let _ = self.expire_stale_matters_at(&tid, now_ms, actor);
        let due_rows: Vec<CocoMatter> = {
            let mut stmt = self.conn.prepare(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters
                 WHERE thread_id = ?1
                   AND kind = 'scheduled_job'
                   AND status IN ('open', 'snoozed')
                   AND COALESCE(next_nudge_at_ms, due_at_ms) IS NOT NULL
                   AND COALESCE(next_nudge_at_ms, due_at_ms) <= ?2
                 ORDER BY COALESCE(next_nudge_at_ms, due_at_ms) ASC
                 LIMIT 20",
            )?;
            let rows = stmt.query_map(params![tid, now_ms], row_to_matter)?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        if due_rows.is_empty() {
            return Ok(Vec::new());
        }

        let default_cwd = crate::paths::coco_workspace_dir().display().to_string();
        let mut claimed = Vec::new();
        for m in due_rows {
            let text_probe = format!("{} {}", m.title, m.body);
            if self.is_muted(&tid, &text_probe, now_ms)? {
                let _ = self.complete_matter_at(
                    &m.matter_id,
                    "dismissed",
                    Some("muted"),
                    actor,
                    now_ms,
                );
                continue;
            }
            let cwd = m
                .action_cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&default_cwd);
            let runtime = m
                .action_runtime
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let job = self.create_job_at(&tid, &m.title, &m.body, runtime, cwd, actor, now_ms)?;
            let note = format!("dispatched:{}", job.job_id);
            let updated_matter = self
                .complete_matter_at(&m.matter_id, "done", Some(&note), actor, now_ms)?
                .unwrap_or(m);
            claimed.push((updated_matter, job));
        }
        Ok(claimed)
    }

    /// Evaluates open `session_watch` matters against the live sidebar snapshot.
    /// Strictly skips Coco's own sessions to prevent self-trigger feedback loops.
    pub fn evaluate_session_watches_at(
        &mut self,
        thread_id: &str,
        snapshot: &SidebarSnapshot,
        attention_map: &HashMap<String, AttentionRow>,
        now_ms: i64,
        actor: &str,
    ) -> Result<Vec<ProactiveCandidate>> {
        let tid = normalize_thread_id(thread_id);
        let watches: Vec<CocoMatter> = {
            let mut stmt = self.conn.prepare(
                "SELECT matter_id, thread_id, kind, title, body, status, due_at_ms,
                        next_nudge_at_ms, window_minutes, watch_session_key, watch_cwd_contains,
                        action_cwd, action_runtime, dedupe_key, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM coco_matters
                 WHERE thread_id = ?1 AND kind = 'session_watch' AND status = 'open'
                 ORDER BY created_at_ms ASC LIMIT 50",
            )?;
            let rows = stmt.query_map(params![tid], row_to_matter)?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        if watches.is_empty() {
            return Ok(Vec::new());
        }

        let mut emitted = Vec::new();
        for w in watches {
            let mut matched: Option<(String, String, String, bool)> = None;
            for sess in snapshot.sessions.values().flatten() {
                if crate::paths::is_coco_workspace_cwd(&sess.cwd) {
                    continue;
                }
                if sess.superseded_by.is_some() {
                    continue;
                }
                let key = sess.key();
                let key_hit = w
                    .watch_session_key
                    .as_deref()
                    .is_some_and(|wk| wk.eq_ignore_ascii_case(&key));
                let cwd_hit = w.watch_cwd_contains.as_deref().is_some_and(|pat| {
                    let p = pat.to_lowercase();
                    sess.cwd.to_lowercase().contains(&p)
                        || sess.cwd_display.to_lowercase().contains(&p)
                });
                if !key_hit && !cwd_hit {
                    continue;
                }
                let att_waiting = attention_map
                    .get(&key)
                    .is_some_and(|r| r.phase == "waiting");
                let status_label = if sess.status_tag == "✅已完成" {
                    Some("completed")
                } else if sess.status_tag == "⚠️已中断" {
                    Some("aborted")
                } else if att_waiting {
                    Some("waiting")
                } else {
                    None
                };
                let Some(st_label) = status_label else {
                    continue;
                };
                let fresh_for_cwd_watch =
                    sess.effective_mtime() * 1000.0 >= (w.created_at_ms - 5_000) as f64;
                if !key_hit && !fresh_for_cwd_watch {
                    continue;
                }
                let already_seen = sess
                    .viewed_at
                    .is_some_and(|v| v + 2.0 >= sess.effective_mtime());
                let sess_title = sess
                    .native_title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(&sess.fallback_title)
                    .to_string();
                matched = Some((key, sess_title, st_label.to_string(), already_seen));
                break;
            }

            let Some((sess_key, sess_title, st_label, already_seen)) = matched else {
                continue;
            };
            if already_seen {
                let suppressed = ProactiveCandidate {
                    source_kind: "session_watch".to_string(),
                    source_id: w.matter_id.clone(),
                    dedupe_key: format!("seen:watch:{}:{sess_key}:{st_label}", w.matter_id),
                    title: w.title.clone(),
                    body: sess_title,
                    session_key: Some(sess_key),
                    matter_ids: vec![w.matter_id.clone()],
                    tier: 0,
                    decision: "suppressed_already_seen".to_string(),
                };
                let _ = self.record_outreach_and_event(&tid, &suppressed, now_ms, actor);
                let _ = self.complete_matter_at(
                    &w.matter_id,
                    "done",
                    Some("already_seen"),
                    actor,
                    now_ms,
                );
                continue;
            }
            let probe = format!("{} {} {}", w.title, sess_title, sess_key);
            if self.is_muted(&tid, &probe, now_ms)? {
                let suppressed = ProactiveCandidate {
                    source_kind: "session_watch".to_string(),
                    source_id: w.matter_id.clone(),
                    dedupe_key: format!("mute:watch:{}:{sess_key}", w.matter_id),
                    title: w.title.clone(),
                    body: sess_title,
                    session_key: Some(sess_key),
                    matter_ids: vec![w.matter_id.clone()],
                    tier: 0,
                    decision: "suppressed_mute".to_string(),
                };
                let _ = self.record_outreach_and_event(&tid, &suppressed, now_ms, actor);
                let _ = self.complete_matter_at(
                    &w.matter_id,
                    "dismissed",
                    Some("muted"),
                    actor,
                    now_ms,
                );
                continue;
            }
            let status_zh = match st_label.as_str() {
                "completed" => "已完成",
                "aborted" => "已中断",
                _ => "正在等待你回复",
            };
            let body = if w.body.is_empty() {
                format!("「{}」{}（{}）", sess_title, status_zh, w.title)
            } else {
                format!("「{}」{}：{}", sess_title, status_zh, w.body)
            };
            let cand = ProactiveCandidate {
                source_kind: "session_watch".to_string(),
                source_id: w.matter_id.clone(),
                dedupe_key: format!("watch:{}:{sess_key}:{st_label}", w.matter_id),
                title: "Coco".to_string(),
                body,
                session_key: Some(sess_key),
                matter_ids: vec![w.matter_id.clone()],
                tier: 0,
                decision: "sent".to_string(),
            };
            let _ = self.complete_matter_at(&w.matter_id, "done", Some(&st_label), actor, now_ms);
            emitted.push(cand);
        }
        Ok(emitted)
    }

    // MARK: - Autonomous Proactive State & Tier-0 Cost-Benefit Gate

    pub fn get_proactive_state(&self, thread_id: &str) -> Result<CocoProactiveState> {
        let tid = normalize_thread_id(thread_id);
        let row = self
            .conn
            .query_row(
                "SELECT thread_id, last_eval_at_ms, last_signal_fp, last_autonomous_sent_ms,
                        last_autonomous_event_seq, last_consolidated_event_seq,
                        last_consolidated_at_ms, updated_at_ms
                 FROM coco_proactive_state WHERE thread_id = ?1",
                params![tid],
                |r| {
                    Ok(CocoProactiveState {
                        thread_id: r.get(0)?,
                        last_eval_at_ms: r.get(1)?,
                        last_signal_fp: r.get(2)?,
                        last_autonomous_sent_ms: r.get(3)?,
                        last_autonomous_event_seq: r.get(4)?,
                        last_consolidated_event_seq: r.get(5)?,
                        last_consolidated_at_ms: r.get(6)?,
                        updated_at_ms: r.get(7)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_else(|| CocoProactiveState {
            thread_id: tid,
            ..Default::default()
        }))
    }

    /// Lists user-visible events strictly after `after_seq` in ascending chronological order.
    pub fn list_events_after_seq(
        &self,
        thread_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<CocoEvent>> {
        let tid = normalize_thread_id(thread_id);
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                    payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
             FROM coco_events
             WHERE thread_id = ?1 AND visibility = 'user' AND seq > ?2
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![tid, after_seq, cap], row_to_event)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Returns `(seq, created_at_ms)` of the newest user-visible event, if any.
    pub fn latest_user_visible_event_meta(&self, thread_id: &str) -> Result<Option<(i64, i64)>> {
        let tid = normalize_thread_id(thread_id);
        self.conn
            .query_row(
                "SELECT seq, created_at_ms FROM coco_events
                 WHERE thread_id = ?1 AND visibility = 'user'
                 ORDER BY seq DESC LIMIT 1",
                params![tid],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Evaluates whether idle-window sleep-time consolidation should run right now.
    pub fn evaluate_sleep_consolidation_gate_at(
        &self,
        thread_id: &str,
        snapshot: &SidebarSnapshot,
        now_ms: i64,
        cfg: &SleepConsolidationConfig,
    ) -> Result<SleepGateStatus> {
        let tid = normalize_thread_id(thread_id);
        let state = self.get_proactive_state(&tid)?;
        let (latest_event_seq, latest_event_ms) =
            self.latest_user_visible_event_meta(&tid)?.unwrap_or((0, 0));
        let unconsolidated_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM coco_events
             WHERE thread_id = ?1 AND visibility = 'user' AND seq > ?2",
            params![tid, state.last_consolidated_event_seq],
            |r| r.get(0),
        )?;
        let unconsolidated_count = unconsolidated_count.max(0) as usize;

        let mut coco_session_working = false;
        let mut max_coco_mtime_ms: i64 = 0;
        for s in snapshot
            .sessions
            .values()
            .flatten()
            .filter(|s| crate::paths::is_coco_workspace_cwd(&s.cwd))
        {
            if s.live && s.status_tag != "✅已完成" && s.status_tag != "⚠️已中断" {
                coco_session_working = true;
            }
            let m_ms = (s.effective_mtime() * 1000.0) as i64;
            if m_ms > max_coco_mtime_ms && m_ms <= now_ms + 60_000 {
                max_coco_mtime_ms = m_ms;
            }
        }

        let valid_event_ms = if latest_event_ms <= now_ms + 60_000 {
            latest_event_ms
        } else {
            0
        };
        let latest_activity_ms = valid_event_ms.max(max_coco_mtime_ms);
        let idle_remaining_ms = if latest_activity_ms > 0 {
            (latest_activity_ms + cfg.idle_grace_ms - now_ms).max(0)
        } else {
            0
        };

        let blocked_reason = if coco_session_working {
            Some("active_chat_working".to_string())
        } else if unconsolidated_count == 0 {
            Some("no_new_events".to_string())
        } else if idle_remaining_ms > 0 {
            Some("idle_grace".to_string())
        } else if state.last_consolidated_at_ms > 0
            && now_ms >= state.last_consolidated_at_ms
            && (now_ms - state.last_consolidated_at_ms) < cfg.min_interval_ms
        {
            Some("min_interval".to_string())
        } else {
            None
        };

        Ok(SleepGateStatus {
            should_consolidate: blocked_reason.is_none(),
            blocked_reason,
            unconsolidated_count,
            latest_event_seq,
            last_consolidated_event_seq: state.last_consolidated_event_seq,
            last_consolidated_at_ms: state.last_consolidated_at_ms,
            idle_remaining_ms,
        })
    }

    /// Persists the sleep consolidation timestamp, optional high-water event cursor
    /// (pass `None` on transient LLM/parse failure to back off without dropping events),
    /// and optional updated `rolling_summary` with an append-only audit log entry.
    pub fn record_sleep_consolidation(
        &mut self,
        thread_id: &str,
        consolidated_seq: Option<i64>,
        rolling_summary: Option<&str>,
        now_ms: i64,
        actor: &str,
    ) -> Result<()> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        let seq_val = consolidated_seq.unwrap_or(0);
        tx.execute(
            "INSERT INTO coco_proactive_state (
                thread_id, last_eval_at_ms, last_signal_fp,
                last_autonomous_sent_ms, last_autonomous_event_seq,
                last_consolidated_event_seq, last_consolidated_at_ms, updated_at_ms
             ) VALUES (?1, 0, '', 0, 0, ?2, ?3, ?3)
             ON CONFLICT(thread_id) DO UPDATE SET
                last_consolidated_event_seq = CASE
                    WHEN ?2 > last_consolidated_event_seq THEN ?2
                    ELSE last_consolidated_event_seq
                END,
                last_consolidated_at_ms = excluded.last_consolidated_at_ms,
                updated_at_ms = excluded.updated_at_ms",
            params![tid, seq_val, now_ms],
        )?;
        let clean_summary = rolling_summary.map(str::trim).filter(|s| !s.is_empty());
        if let Some(summary) = clean_summary {
            tx.execute(
                "UPDATE coco_threads SET rolling_summary = ?2, updated_at_ms = ?3
                 WHERE thread_id = ?1",
                params![tid, summary, now_ms],
            )?;
        }
        write_audit_tx(
            &tx,
            actor,
            "sleep_consolidate",
            "coco_proactive_state",
            &tid,
            Some(
                &serde_json::json!({
                    "consolidated_seq": consolidated_seq,
                    "summary_updated": clean_summary.is_some(),
                })
                .to_string(),
            ),
            now_ms,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_proactive_eval(
        &mut self,
        thread_id: &str,
        now_ms: i64,
        signal_fp: &str,
    ) -> Result<()> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        tx.execute(
            "INSERT INTO coco_proactive_state (
                thread_id, last_eval_at_ms, last_signal_fp,
                last_autonomous_sent_ms, last_autonomous_event_seq, updated_at_ms
             ) VALUES (?1, ?2, ?3, 0, 0, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET
                last_eval_at_ms = excluded.last_eval_at_ms,
                last_signal_fp = excluded.last_signal_fp,
                updated_at_ms = excluded.updated_at_ms",
            params![tid, now_ms, signal_fp],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_autonomous_sent(
        &mut self,
        thread_id: &str,
        now_ms: i64,
        event_seq: i64,
    ) -> Result<()> {
        let tid = normalize_thread_id(thread_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_thread_tx(&tx, &tid, now_ms)?;
        tx.execute(
            "INSERT INTO coco_proactive_state (
                thread_id, last_eval_at_ms, last_signal_fp,
                last_autonomous_sent_ms, last_autonomous_event_seq, updated_at_ms
             ) VALUES (?1, ?2, '', ?2, ?3, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET
                last_autonomous_sent_ms = excluded.last_autonomous_sent_ms,
                last_autonomous_event_seq = excluded.last_autonomous_event_seq,
                updated_at_ms = excluded.updated_at_ms",
            params![tid, now_ms, event_seq],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn count_autonomous_sent_since(&self, thread_id: &str, since_ms: i64) -> Result<usize> {
        let tid = normalize_thread_id(thread_id);
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM coco_outreach_ledger
             WHERE thread_id = ?1
               AND source_kind = 'autonomous_heartbeat'
               AND decision = 'sent'
               AND created_at_ms >= ?2",
            params![tid, since_ms],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn has_user_message_after_seq(&self, thread_id: &str, after_seq: i64) -> Result<bool> {
        let tid = normalize_thread_id(thread_id);
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM coco_events
                 WHERE thread_id = ?1 AND kind = 'user_message' AND seq > ?2
                 LIMIT 1",
                params![tid, after_seq],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    pub fn latest_user_message_at_ms(&self, thread_id: &str) -> Result<Option<i64>> {
        let tid = normalize_thread_id(thread_id);
        self.conn
            .query_row(
                "SELECT MAX(created_at_ms) FROM coco_events
                 WHERE thread_id = ?1 AND kind = 'user_message'",
                params![tid],
                |r| r.get::<_, Option<i64>>(0),
            )
            .map_err(Into::into)
    }

    pub fn has_recent_outreach_topic(
        &self,
        thread_id: &str,
        topic_key: &str,
        since_ms: i64,
    ) -> Result<bool> {
        let clean = topic_key.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Ok(false);
        }
        let tid = normalize_thread_id(thread_id);
        let hit: Option<String> = self
            .conn
            .query_row(
                "SELECT outreach_id FROM coco_outreach_ledger
                 WHERE thread_id = ?1
                   AND decision = 'sent'
                   AND created_at_ms >= ?2
                   AND LOWER(source_id) = ?3
                 LIMIT 1",
                params![tid, since_ms, clean],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// Evaluates deterministic Tier-0 interruptibility guardrails and collects fresh
    /// unseen signals for autonomous Tier-1 silent heartbeat triage.
    pub fn evaluate_autonomous_gate_at(
        &self,
        thread_id: &str,
        snapshot: &SidebarSnapshot,
        attention_map: &HashMap<String, AttentionRow>,
        now_ms: i64,
        cfg: &AutonomousPolicyConfig,
    ) -> Result<AutonomousGateStatus> {
        let tid = normalize_thread_id(thread_id);
        let state = self.get_proactive_state(&tid)?;
        let sent_24h = self.count_autonomous_sent_since(&tid, now_ms - 86_400_000)?;
        let unanswered_waiting_reply = state.last_autonomous_event_seq > 0
            && !self.has_user_message_after_seq(&tid, state.last_autonomous_event_seq)?;
        let cooldown_remaining_ms = if state.last_autonomous_sent_ms > 0 {
            (state.last_autonomous_sent_ms + cfg.cooldown_ms - now_ms).max(0)
        } else {
            0
        };

        // Collect fresh unseen signals deterministically (0 tokens).
        let mut signals: Vec<AutonomousSignal> = Vec::new();
        for sess in snapshot.sessions.values().flatten() {
            if crate::paths::is_coco_workspace_cwd(&sess.cwd) {
                continue;
            }
            if sess.superseded_by.is_some() {
                continue;
            }
            let eff_mtime = sess.effective_mtime();
            if eff_mtime <= 0.0 {
                continue;
            }
            let sess_ms = (eff_mtime * 1000.0) as i64;
            if now_ms - sess_ms > cfg.signal_lookback_ms || sess_ms > now_ms + 60_000 {
                continue;
            }
            // Replannable withdrawal: if the user already opened/viewed this session
            // after its latest activity, they already know.
            if sess.viewed_at.is_some_and(|v| v + 2.0 >= eff_mtime) {
                continue;
            }
            let key = sess.key();
            let att_waiting = attention_map
                .get(&key)
                .is_some_and(|r| r.phase == "waiting");
            let status = if att_waiting {
                "waiting"
            } else if sess.status_tag == "⚠️已中断" {
                "aborted"
            } else if sess.status_tag == "✅已完成" {
                "completed"
            } else {
                continue;
            };
            let title = sess
                .native_title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(&sess.fallback_title)
                .to_string();
            let probe = format!("{title} {} {key}", sess.cwd_display);
            if self.is_muted(&tid, &probe, now_ms)? {
                continue;
            }
            let snippet = truncate_utf8(sess.last_agent_msg.replace('\n', " ").trim(), 180);
            let detail = if snippet.is_empty() {
                format!("project={} status={status}", sess.cwd_display)
            } else {
                format!(
                    "project={} status={status} last={snippet}",
                    sess.cwd_display
                )
            };
            let fp = format!(
                "sess:{key}:{status}:{}:{}",
                sess.completion_id,
                sess_ms / 1000
            );
            signals.push(AutonomousSignal {
                kind: "coding_session".to_string(),
                key: key.clone(),
                title,
                status: status.to_string(),
                detail,
                session_key: Some(key),
                updated_at_ms: sess_ms,
                fingerprint: fp,
            });
        }

        // Approaching reminders/commitments (within next 2h) and stale unscheduled commitments.
        for m in self.list_matters(&tid, None, 50)? {
            if !matches!(m.status.as_str(), "open" | "snoozed") {
                continue;
            }
            if !matches!(m.kind.as_str(), "reminder" | "commitment") {
                continue;
            }
            let probe = format!("{} {}", m.title, m.body);
            if self.is_muted(&tid, &probe, now_ms)? {
                continue;
            }
            if let Some(due) = m.next_nudge_at_ms.or(m.due_at_ms) {
                if due > now_ms && due <= now_ms + 2 * 3_600 * 1_000 {
                    let mins_left = ((due - now_ms) / 60_000).max(1);
                    signals.push(AutonomousSignal {
                        kind: "upcoming_matter".to_string(),
                        key: m.matter_id.clone(),
                        title: m.title.clone(),
                        status: format!("due_in_{mins_left}m"),
                        detail: truncate_utf8(&m.body, 180),
                        session_key: None,
                        updated_at_ms: m.updated_at_ms,
                        fingerprint: format!("up:{}:{}", m.matter_id, due / 300_000),
                    });
                }
            } else if m.kind == "commitment" && now_ms - m.created_at_ms >= 24 * 3_600 * 1_000 {
                signals.push(AutonomousSignal {
                    kind: "stale_commitment".to_string(),
                    key: m.matter_id.clone(),
                    title: m.title.clone(),
                    status: "open_24h+".to_string(),
                    detail: truncate_utf8(&m.body, 180),
                    session_key: None,
                    updated_at_ms: m.updated_at_ms,
                    fingerprint: format!("stale:{}:{}", m.matter_id, now_ms / 86_400_000),
                });
            }
        }

        signals.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.key.cmp(&b.key))
        });
        signals.truncate(8);

        let signal_fp = if signals.is_empty() {
            String::new()
        } else {
            let mut fps: Vec<&str> = signals.iter().map(|s| s.fingerprint.as_str()).collect();
            fps.sort_unstable();
            let mut hasher = Sha256::new();
            for item in fps {
                hasher.update(item.as_bytes());
                hasher.update(b"\n");
            }
            let hex = format!("{:x}", hasher.finalize());
            hex[..24].to_string()
        };

        // Check active Coco conversation (`skipWhenBusy`).
        let latest_user_ms = self.latest_user_message_at_ms(&tid)?.unwrap_or(0);
        let recent_user_turn = latest_user_ms > 0
            && now_ms >= latest_user_ms
            && (now_ms - latest_user_ms) < cfg.active_chat_grace_ms;
        let coco_session_busy = snapshot
            .sessions
            .values()
            .flatten()
            .filter(|s| crate::paths::is_coco_workspace_cwd(&s.cwd))
            .any(|s| {
                let working = s.live && s.status_tag != "✅已完成" && s.status_tag != "⚠️已中断";
                let recent_ms = (s.effective_mtime() * 1000.0) as i64;
                let recently_active = recent_ms > 0
                    && now_ms >= recent_ms
                    && (now_ms - recent_ms) < cfg.active_chat_grace_ms;
                working || recently_active
            });

        let blocked_reason = if cfg
            .quiet_hours
            .as_deref()
            .is_some_and(|spec| is_in_quiet_hours(now_ms, spec))
        {
            Some("quiet_hours".to_string())
        } else if recent_user_turn || coco_session_busy {
            Some("active_chat_busy".to_string())
        } else if cfg.daily_cap == 0 || sent_24h >= cfg.daily_cap {
            Some("daily_cap".to_string())
        } else if cooldown_remaining_ms > 0 {
            Some("cooldown".to_string())
        } else if unanswered_waiting_reply
            && state.last_autonomous_sent_ms > 0
            && (now_ms - state.last_autonomous_sent_ms) < cfg.unanswered_backoff_ms
        {
            Some("unanswered_backoff".to_string())
        } else if state.last_eval_at_ms > 0
            && now_ms >= state.last_eval_at_ms
            && (now_ms - state.last_eval_at_ms) < cfg.eval_interval_ms
        {
            Some("eval_interval".to_string())
        } else if signals.is_empty() {
            Some("no_signals".to_string())
        } else if !signal_fp.is_empty() && signal_fp == state.last_signal_fp {
            Some("unchanged_signals".to_string())
        } else {
            None
        };

        Ok(AutonomousGateStatus {
            should_invoke_tier1: blocked_reason.is_none(),
            blocked_reason,
            signal_fp,
            signals,
            sent_24h,
            daily_cap: cfg.daily_cap,
            unanswered_waiting_reply,
            cooldown_remaining_ms,
        })
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coco_threads (
            thread_id TEXT PRIMARY KEY,
            active_loop_id TEXT NULL,
            preferred_runtime TEXT NULL,
            preferred_model TEXT NULL,
            latest_seq INTEGER NOT NULL DEFAULT 0,
            generation INTEGER NOT NULL DEFAULT 1,
            read_seq INTEGER NOT NULL DEFAULT 0,
            rolling_summary TEXT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS coco_events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            thread_id TEXT NOT NULL,
            event_id TEXT NOT NULL UNIQUE,
            command_id TEXT NULL UNIQUE,
            kind TEXT NOT NULL,
            visibility TEXT NOT NULL,
            role TEXT NOT NULL,
            text TEXT NOT NULL,
            payload_json TEXT NULL,
            source_loop_id TEXT NULL,
            source_job_id TEXT NULL,
            source_turn_id TEXT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_coco_events_loop_turn
            ON coco_events (source_loop_id, source_turn_id)
            WHERE source_loop_id IS NOT NULL AND source_turn_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_coco_events_thread_seq
            ON coco_events (thread_id, seq);
        CREATE TABLE IF NOT EXISTS coco_loops (
            loop_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            role TEXT NOT NULL,
            runtime TEXT NOT NULL,
            model TEXT NULL,
            session_key TEXT NULL,
            cwd TEXT NOT NULL,
            state TEXT NOT NULL,
            turn_count INTEGER NOT NULL DEFAULT 0,
            last_injected_memory_seq INTEGER NOT NULL DEFAULT 0,
            rotated_from_loop_id TEXT NULL,
            retire_reason TEXT NULL,
            started_at_ms INTEGER NOT NULL,
            last_active_at_ms INTEGER NOT NULL,
            retired_at_ms INTEGER NULL
        );
        CREATE INDEX IF NOT EXISTS idx_coco_loops_session
            ON coco_loops (thread_id, session_key, retired_at_ms);
        CREATE TABLE IF NOT EXISTS coco_jobs (
            job_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            title TEXT NOT NULL,
            prompt TEXT NOT NULL,
            runtime TEXT NULL,
            cwd TEXT NOT NULL,
            status TEXT NOT NULL,
            worker_pid INTEGER NULL,
            progress_text TEXT NULL,
            result_summary TEXT NULL,
            announce_state TEXT NOT NULL DEFAULT 'none',
            created_at_ms INTEGER NOT NULL,
            started_at_ms INTEGER NULL,
            finished_at_ms INTEGER NULL
        );
        CREATE INDEX IF NOT EXISTS idx_coco_jobs_active
            ON coco_jobs (thread_id, status, created_at_ms DESC);
        CREATE TABLE IF NOT EXISTS coco_handoffs (
            handoff_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            from_loop_id TEXT NULL,
            to_loop_id TEXT NOT NULL,
            memory_seq INTEGER NOT NULL,
            summary_md TEXT NOT NULL,
            completed_effects_json TEXT NOT NULL,
            open_jobs_json TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS coco_audit_log (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            actor TEXT NOT NULL,
            action TEXT NOT NULL,
            target_table TEXT NOT NULL,
            target_id TEXT NOT NULL,
            detail_json TEXT NULL,
            timestamp_ms INTEGER NOT NULL
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS coco_events_fts USING fts5(
            event_id UNINDEXED,
            thread_id UNINDEXED,
            body
        );
        CREATE TABLE IF NOT EXISTS coco_matters (
            matter_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            status TEXT NOT NULL,
            due_at_ms INTEGER NULL,
            next_nudge_at_ms INTEGER NULL,
            window_minutes INTEGER NOT NULL DEFAULT 30,
            watch_session_key TEXT NULL,
            watch_cwd_contains TEXT NULL,
            action_cwd TEXT NULL,
            action_runtime TEXT NULL,
            dedupe_key TEXT NULL,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            completed_at_ms INTEGER NULL
        );
        CREATE INDEX IF NOT EXISTS idx_coco_matters_due
            ON coco_matters (thread_id, status, next_nudge_at_ms);
        CREATE TABLE IF NOT EXISTS coco_mutes (
            mute_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            topic_pattern TEXT NOT NULL,
            reason TEXT NULL,
            expires_at_ms INTEGER NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_coco_mutes_active
            ON coco_mutes (thread_id, expires_at_ms);
        CREATE TABLE IF NOT EXISTS coco_outreach_ledger (
            outreach_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            source_kind TEXT NOT NULL,
            source_id TEXT NOT NULL,
            dedupe_key TEXT NOT NULL UNIQUE,
            tier INTEGER NOT NULL,
            decision TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            session_key TEXT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS coco_proactive_state (
            thread_id TEXT PRIMARY KEY,
            last_eval_at_ms INTEGER NOT NULL DEFAULT 0,
            last_signal_fp TEXT NOT NULL DEFAULT '',
            last_autonomous_sent_ms INTEGER NOT NULL DEFAULT 0,
            last_autonomous_event_seq INTEGER NOT NULL DEFAULT 0,
            last_consolidated_event_seq INTEGER NOT NULL DEFAULT 0,
            last_consolidated_at_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS coco_traces (
            trace_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            user_event_seq INTEGER NOT NULL,
            assistant_event_seq INTEGER NULL,
            model_requested TEXT NOT NULL,
            model_actual TEXT NOT NULL,
            status TEXT NOT NULL,
            rounds INTEGER NOT NULL,
            latency_ms INTEGER NOT NULL,
            prompt_tokens INTEGER NOT NULL DEFAULT 0,
            completion_tokens INTEGER NOT NULL DEFAULT 0,
            total_tokens INTEGER NOT NULL DEFAULT 0,
            correction_triggered INTEGER NOT NULL DEFAULT 0,
            context_stats_json TEXT NOT NULL,
            steps_json TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_coco_traces_thread_created
            ON coco_traces (thread_id, created_at_ms DESC);",
    )?;

    ensure_column(conn, "coco_jobs", "notified_at_ms", "INTEGER NULL")?;
    ensure_column(conn, "coco_jobs", "log_path", "TEXT NULL")?;
    ensure_column(conn, "coco_threads", "active_turn_pid", "INTEGER NULL")?;
    ensure_column(
        conn,
        "coco_threads",
        "active_turn_started_at_ms",
        "INTEGER NULL",
    )?;
    ensure_column(conn, "coco_matters", "action_cwd", "TEXT NULL")?;
    ensure_column(conn, "coco_matters", "action_runtime", "TEXT NULL")?;
    ensure_column(
        conn,
        "coco_loops",
        "handoff_injected",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "coco_loops",
        "last_injected_proactive_seq",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "coco_proactive_state",
        "last_consolidated_event_seq",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "coco_proactive_state",
        "last_consolidated_at_ms",
        "INTEGER NOT NULL DEFAULT 0",
    )?;

    // One-time backfill for episode search FTS index on existing databases.
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM coco_events_fts", [], |r| r.get(0))
        .unwrap_or(0);
    let ev_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM coco_events", [], |r| r.get(0))
        .unwrap_or(0);
    if fts_count == 0 && ev_count > 0 {
        let mut stmt = conn.prepare("SELECT event_id, thread_id, text FROM coco_events")?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .flatten()
            .collect();
        drop(stmt);
        for (eid, tid, text) in rows {
            let body = build_event_fts_body(&text);
            conn.execute(
                "INSERT INTO coco_events_fts (event_id, thread_id, body) VALUES (?1, ?2, ?3)",
                params![eid, tid, body],
            )?;
        }
    }
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, sql_type: &str) -> Result<()> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .flatten()
        .any(|name| name == column);
    drop(stmt);
    if !exists {
        let alter = format!("ALTER TABLE {table} ADD COLUMN {column} {sql_type}");
        conn.execute_batch(&alter)?;
    }
    Ok(())
}

fn build_event_fts_body(text: &str) -> String {
    let mut out = text.to_lowercase();
    let mut cjk_run: Vec<char> = Vec::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if is_cjk(ch) {
            cjk_run.push(ch);
        } else {
            if cjk_run.len() >= 2 {
                for win in cjk_run.windows(2) {
                    out.push(' ');
                    out.extend(win.iter());
                }
            }
            cjk_run.clear();
        }
    }
    out
}

fn build_event_fts_query(raw: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    for token in raw.split_whitespace() {
        let cleaned: String = token
            .chars()
            .filter(|c| c.is_alphanumeric() || is_cjk(*c) || *c == '_' || *c == '-')
            .collect();
        if cleaned.is_empty() {
            continue;
        }
        let chars: Vec<char> = cleaned.chars().collect();
        if chars.len() >= 3 && chars.iter().any(|c| is_cjk(*c)) {
            let mut cjk_only: Vec<char> = Vec::new();
            for ch in chars.into_iter().chain(std::iter::once(' ')) {
                if is_cjk(ch) {
                    cjk_only.push(ch);
                } else {
                    if cjk_only.len() >= 2 {
                        for win in cjk_only.windows(2) {
                            let bg: String = win.iter().collect();
                            terms.push(format!("\"{bg}\""));
                        }
                    } else if cjk_only.len() == 1 {
                        terms.push(format!("\"{}\"", cjk_only[0]));
                    }
                    cjk_only.clear();
                }
            }
        } else {
            terms.push(format!("\"{cleaned}\""));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn is_in_quiet_hours(now_ms: i64, spec: &str) -> bool {
    let Some((start_s, end_s)) = spec.trim().split_once('-') else {
        return false;
    };
    let parse_hhmm = |s: &str| -> Option<u32> {
        let (h, m) = s.trim().split_once(':')?;
        let hh: u32 = h.parse().ok()?;
        let mm: u32 = m.parse().ok()?;
        if hh < 24 && mm < 60 {
            Some(hh * 60 + mm)
        } else {
            None
        }
    };
    let (Some(start), Some(end)) = (parse_hhmm(start_s), parse_hhmm(end_s)) else {
        return false;
    };
    let Some(dt) = Local.timestamp_millis_opt(now_ms).single() else {
        return false;
    };
    let cur = dt.hour() * 60 + dt.minute();
    if start == end {
        false
    } else if start < end {
        cur >= start && cur < end
    } else {
        cur >= start || cur < end
    }
}

fn ensure_thread_tx(tx: &rusqlite::Transaction<'_>, thread_id: &str, now_ms: i64) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO coco_threads (thread_id, updated_at_ms) VALUES (?1, ?2)",
        params![thread_id, now_ms],
    )?;
    Ok(())
}

fn read_thread_tx(tx: &rusqlite::Transaction<'_>, thread_id: &str) -> Result<CocoThread> {
    tx.query_row(
        "SELECT thread_id, active_loop_id, preferred_runtime, preferred_model,
                latest_seq, generation, read_seq, rolling_summary, updated_at_ms
         FROM coco_threads WHERE thread_id = ?1",
        params![thread_id],
        row_to_thread,
    )
    .map_err(Into::into)
}

fn insert_event_tx(
    tx: &rusqlite::Transaction<'_>,
    tid: &str,
    req: &NewCocoEvent<'_>,
    now_ms: i64,
) -> Result<CocoEvent> {
    if let Some(cmd_id) = req.command_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(existing) = tx
            .query_row(
                "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                        payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
                 FROM coco_events WHERE command_id = ?1",
                params![cmd_id],
                row_to_event,
            )
            .optional()?
        {
            return Ok(existing);
        }
    }
    if let (Some(lid), Some(turn_id)) = (
        req.source_loop_id.filter(|s| !s.is_empty()),
        req.source_turn_id.filter(|s| !s.is_empty()),
    ) {
        if let Some(existing) = tx
            .query_row(
                "SELECT seq, thread_id, event_id, command_id, kind, visibility, role, text,
                        payload_json, source_loop_id, source_job_id, source_turn_id, created_at_ms
                 FROM coco_events WHERE source_loop_id = ?1 AND source_turn_id = ?2",
                params![lid, turn_id],
                row_to_event,
            )
            .optional()?
        {
            return Ok(existing);
        }
    }

    let event_id = mint_id("ev", &format!("{tid}:{}:{}:{now_ms}", req.kind, req.text));
    let cmd_id = req.command_id.map(str::trim).filter(|s| !s.is_empty());
    tx.execute(
        "INSERT INTO coco_events (
            thread_id, event_id, command_id, kind, visibility, role, text, payload_json,
            source_loop_id, source_job_id, source_turn_id, created_at_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            tid,
            event_id,
            cmd_id,
            req.kind,
            req.visibility,
            req.role,
            req.text,
            req.payload_json,
            req.source_loop_id,
            req.source_job_id,
            req.source_turn_id,
            now_ms,
        ],
    )?;
    let seq = tx.last_insert_rowid();
    if req.visibility == "user" {
        let fts_body = build_event_fts_body(req.text);
        tx.execute(
            "INSERT INTO coco_events_fts (event_id, thread_id, body) VALUES (?1, ?2, ?3)",
            params![event_id, tid, fts_body],
        )?;
        tx.execute(
            "UPDATE coco_threads SET latest_seq = MAX(latest_seq, ?2), updated_at_ms = ?3 WHERE thread_id = ?1",
            params![tid, seq, now_ms],
        )?;
    }
    write_audit_tx(
        tx,
        req.actor,
        req.kind,
        "coco_events",
        &event_id,
        None,
        now_ms,
    )?;
    Ok(CocoEvent {
        seq,
        thread_id: tid.to_string(),
        event_id,
        command_id: cmd_id.map(ToString::to_string),
        kind: req.kind.to_string(),
        visibility: req.visibility.to_string(),
        role: req.role.to_string(),
        text: req.text.to_string(),
        payload_json: req.payload_json.map(ToString::to_string),
        source_loop_id: req.source_loop_id.map(ToString::to_string),
        source_job_id: req.source_job_id.map(ToString::to_string),
        source_turn_id: req.source_turn_id.map(ToString::to_string),
        created_at_ms: now_ms,
    })
}

fn write_audit_tx(
    tx: &rusqlite::Transaction<'_>,
    actor: &str,
    action: &str,
    target_table: &str,
    target_id: &str,
    detail_json: Option<&str>,
    timestamp_ms: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO coco_audit_log (actor, action, target_table, target_id, detail_json, timestamp_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![actor, action, target_table, target_id, detail_json, timestamp_ms],
    )?;
    Ok(())
}

fn normalize_thread_id(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        DEFAULT_THREAD_ID.to_string()
    } else {
        t.to_string()
    }
}

fn mint_id(prefix: &str, seed: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("{prefix}_{hex}")
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_string();
    out.push('…');
    out
}

fn row_to_thread(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoThread> {
    Ok(CocoThread {
        thread_id: r.get(0)?,
        active_loop_id: r.get(1)?,
        preferred_runtime: r.get(2)?,
        preferred_model: r.get(3)?,
        latest_seq: r.get(4)?,
        generation: r.get(5)?,
        read_seq: r.get(6)?,
        rolling_summary: r.get(7)?,
        updated_at_ms: r.get(8)?,
    })
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoEvent> {
    Ok(CocoEvent {
        seq: r.get(0)?,
        thread_id: r.get(1)?,
        event_id: r.get(2)?,
        command_id: r.get(3)?,
        kind: r.get(4)?,
        visibility: r.get(5)?,
        role: r.get(6)?,
        text: r.get(7)?,
        payload_json: r.get(8)?,
        source_loop_id: r.get(9)?,
        source_job_id: r.get(10)?,
        source_turn_id: r.get(11)?,
        created_at_ms: r.get(12)?,
    })
}

fn row_to_loop(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoLoop> {
    Ok(CocoLoop {
        loop_id: r.get(0)?,
        thread_id: r.get(1)?,
        role: r.get(2)?,
        runtime: r.get(3)?,
        model: r.get(4)?,
        session_key: r.get(5)?,
        cwd: r.get(6)?,
        state: r.get(7)?,
        turn_count: r.get(8)?,
        last_injected_memory_seq: r.get(9)?,
        rotated_from_loop_id: r.get(10)?,
        retire_reason: r.get(11)?,
        started_at_ms: r.get(12)?,
        last_active_at_ms: r.get(13)?,
        retired_at_ms: r.get(14)?,
    })
}

fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoJob> {
    Ok(CocoJob {
        job_id: r.get(0)?,
        thread_id: r.get(1)?,
        title: r.get(2)?,
        prompt: r.get(3)?,
        runtime: r.get(4)?,
        cwd: r.get(5)?,
        status: r.get(6)?,
        worker_pid: r.get(7)?,
        progress_text: r.get(8)?,
        result_summary: r.get(9)?,
        announce_state: r.get(10)?,
        created_at_ms: r.get(11)?,
        started_at_ms: r.get(12)?,
        finished_at_ms: r.get(13)?,
        log_path: r.get(14)?,
    })
}

#[cfg(unix)]
fn is_pid_alive_i64(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn is_pid_alive_i64(pid: i64) -> bool {
    pid > 0
}

fn row_to_handoff(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoHandoff> {
    Ok(CocoHandoff {
        handoff_id: r.get(0)?,
        thread_id: r.get(1)?,
        from_loop_id: r.get(2)?,
        to_loop_id: r.get(3)?,
        memory_seq: r.get(4)?,
        summary_md: r.get(5)?,
        completed_effects_json: r.get(6)?,
        open_jobs_json: r.get(7)?,
        created_at_ms: r.get(8)?,
    })
}

fn normalize_reminder_cmp(s: &str) -> String {
    s.trim()
        .trim_end_matches(['。', '.', '！', '!', '；', ';', '，', ','])
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

fn format_reminder_text(kind: &str, title: &str, body: &str) -> String {
    let t = title.trim();
    let lower = t.to_ascii_lowercase();
    let already_prefixed =
        t.starts_with("提醒") || t.starts_with("待办提醒") || lower.starts_with("reminder");
    let header = if already_prefixed {
        t.to_string()
    } else if kind == "commitment" {
        format!("待办提醒：{t}")
    } else {
        format!("提醒：{t}")
    };
    let b = body.trim();
    if b.is_empty() {
        return header;
    }
    let nt = normalize_reminder_cmp(t);
    let nb = normalize_reminder_cmp(b);
    let redundant_echo = !nt.is_empty()
        && (nb == nt || (nb.contains(&nt) && nb.chars().count() <= nt.chars().count() + 14));
    if redundant_echo {
        header
    } else {
        format!("{header}\n{b}")
    }
}

fn format_local_hm(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

fn row_to_matter(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoMatter> {
    Ok(CocoMatter {
        matter_id: r.get(0)?,
        thread_id: r.get(1)?,
        kind: r.get(2)?,
        title: r.get(3)?,
        body: r.get(4)?,
        status: r.get(5)?,
        due_at_ms: r.get(6)?,
        next_nudge_at_ms: r.get(7)?,
        window_minutes: r.get(8)?,
        watch_session_key: r.get(9)?,
        watch_cwd_contains: r.get(10)?,
        action_cwd: r.get(11)?,
        action_runtime: r.get(12)?,
        dedupe_key: r.get(13)?,
        created_at_ms: r.get(14)?,
        updated_at_ms: r.get(15)?,
        completed_at_ms: r.get(16)?,
    })
}

fn row_to_mute(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoMute> {
    Ok(CocoMute {
        mute_id: r.get(0)?,
        thread_id: r.get(1)?,
        topic_pattern: r.get(2)?,
        reason: r.get(3)?,
        expires_at_ms: r.get(4)?,
        created_at_ms: r.get(5)?,
    })
}

fn row_to_outreach(r: &rusqlite::Row<'_>) -> rusqlite::Result<CocoOutreachRecord> {
    Ok(CocoOutreachRecord {
        outreach_id: r.get(0)?,
        thread_id: r.get(1)?,
        source_kind: r.get(2)?,
        source_id: r.get(3)?,
        dedupe_key: r.get(4)?,
        tier: r.get(5)?,
        decision: r.get(6)?,
        title: r.get(7)?,
        body: r.get(8)?,
        session_key: r.get(9)?,
        created_at_ms: r.get(10)?,
    })
}

/// Lightweight read-only query returning all session keys ever registered in
/// `coco_loops` (plus lowercase aliases) so coding lists and Smart List relays
/// never leak Coco backend sessions even when snapshots omit full `cwd`.
pub fn list_all_coco_loop_session_keys(coco_dir: &Path) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let db_path = coco_dir.join("coco-timeline.sqlite3");
    if !db_path.is_file() {
        return out;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(&db_path, flags) else {
        return out;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    if let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT session_key FROM coco_loops WHERE session_key IS NOT NULL AND session_key != ''",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for k in rows.flatten() {
                let trimmed = k.trim();
                if !trimmed.is_empty() {
                    out.insert(trimmed.to_string());
                    out.insert(trimmed.to_ascii_lowercase());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coco_memory::{MemoryKind, MemoryUpsert};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "corral-coco-timeline-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn canonical_events_are_idempotent_by_command_id_and_turn() {
        let dir = temp_dir("events");
        let mut store = CocoTimelineStore::open_in_dir(&dir).unwrap();

        let e1 = store
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: Some("cmd-1"),
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "Hello Coco",
                    payload_json: None,
                    source_loop_id: Some("loop-a"),
                    source_job_id: None,
                    source_turn_id: Some("t-1"),
                    actor: "mac",
                },
                1000,
            )
            .unwrap();
        let e1_dup = store
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: Some("cmd-1"),
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "Hello Coco",
                    payload_json: None,
                    source_loop_id: Some("loop-a"),
                    source_job_id: None,
                    source_turn_id: Some("t-1"),
                    actor: "mac",
                },
                1001,
            )
            .unwrap();
        assert_eq!(e1.seq, e1_dup.seq);
        assert_eq!(e1.event_id, e1_dup.event_id);
        assert_eq!(
            store.list_events(DEFAULT_THREAD_ID, 0, 50).unwrap().len(),
            1
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_builds_rollover_brief_and_preserves_completed_effects() {
        let dir = temp_dir("rotate");
        let mut store = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let _lp = store
            .touch_foreground_loop_at(DEFAULT_THREAD_ID, "pi:abc", "pi", "/tmp", 1000)
            .unwrap();
        let _ev = store
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "Book Friday train and compare quotes",
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "user",
                },
                1100,
            )
            .unwrap();
        let _job = store
            .create_job_at(
                DEFAULT_THREAD_ID,
                "Compare 3 hotel quotes",
                "Compare A, B, C",
                Some("pi"),
                "/tmp",
                "coco",
                1200,
            )
            .unwrap();

        let (new_loop, handoff, brief) = store
            .rotate_loop_at(
                DEFAULT_THREAD_ID,
                Some("claude"),
                Some("opus"),
                "context_budget",
                7,
                &["Sent reminder #1".to_string()],
                "daemon",
                1500,
            )
            .unwrap();

        assert_eq!(new_loop.runtime, "claude");
        assert_eq!(new_loop.model.as_deref(), Some("opus"));
        assert!(handoff.from_loop_id.is_some());
        assert!(brief.contains("Sent reminder #1"));
        assert!(brief.contains("Compare 3 hotel quotes"));
        assert!(brief.contains("Book Friday train"));
        assert_eq!(
            store
                .active_loop(DEFAULT_THREAD_ID)
                .unwrap()
                .unwrap()
                .loop_id,
            new_loop.loop_id
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_sync_injects_memory_delta_and_finished_job_once() {
        let dir = temp_dir("sync");
        let mut mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
        mem.upsert_at(
            MemoryUpsert {
                id: Some("user.name".into()),
                kind: MemoryKind::Profile,
                pinned: Some(true),
                content: "User's name is Max".into(),
                tags: vec![],
                source: "user".into(),
                actor: "user".into(),
                expires_at: None,
                expected_revision: None,
            },
            1000,
        )
        .unwrap();

        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let _lp = tl
            .touch_foreground_loop_at(DEFAULT_THREAD_ID, "pi:coco1", "pi", "/tmp", 1000)
            .unwrap();

        let first = tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:coco1", &mem)
            .unwrap()
            .expect("first sync carries core memory");
        assert!(first.prefix.contains("User's name is Max"));
        assert!(tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:coco1", &mem)
            .unwrap()
            .is_none());

        // Memory update + finished job both appear on the next turn, exactly once.
        mem.upsert_at(
            MemoryUpsert {
                id: Some("pref.drink".into()),
                kind: MemoryKind::Preference,
                pinned: Some(false),
                content: "Iced americano".into(),
                tags: vec![],
                source: "user".into(),
                actor: "mac".into(),
                expires_at: None,
                expected_revision: None,
            },
            2000,
        )
        .unwrap();
        let job = tl
            .create_job_at(
                DEFAULT_THREAD_ID,
                "Audit docs",
                "Check links",
                Some("pi"),
                "/tmp",
                "coco",
                2100,
            )
            .unwrap();
        tl.finish_job_at(
            &job.job_id,
            "completed",
            "All 12 links valid.",
            "worker",
            2500,
        )
        .unwrap();

        let second = tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:coco1", &mem)
            .unwrap()
            .expect("second sync carries delta + job result");
        assert!(second.prefix.contains("Iced americano"));
        assert!(second.prefix.contains("All 12 links valid."));
        assert_eq!(second.delivered_job_ids, vec![job.job_id]);
        assert!(tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:coco1", &mem)
            .unwrap()
            .is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn episode_recall_searches_cjk_and_english_across_rotated_loops() {
        let dir = temp_dir("recall");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        tl.append_event_at(
            NewCocoEvent {
                thread_id: DEFAULT_THREAD_ID,
                command_id: None,
                kind: "user_message",
                visibility: "user",
                role: "user",
                text: "帮我对比东京新宿和涉谷的三家酒店报价",
                payload_json: None,
                source_loop_id: Some("loop-1"),
                source_job_id: None,
                source_turn_id: Some("t1"),
                actor: "user",
            },
            1000,
        )
        .unwrap();
        tl.rotate_loop_at(
            DEFAULT_THREAD_ID,
            Some("pi"),
            None,
            "context_budget",
            0,
            &[],
            "daemon",
            2000,
        )
        .unwrap();
        tl.append_event_at(
            NewCocoEvent {
                thread_id: DEFAULT_THREAD_ID,
                command_id: None,
                kind: "assistant_message",
                visibility: "user",
                role: "assistant",
                text: "Confirmed Shinkansen ticket booking for Friday morning",
                payload_json: None,
                source_loop_id: Some("loop-2"),
                source_job_id: None,
                source_turn_id: Some("t2"),
                actor: "assistant",
            },
            3000,
        )
        .unwrap();

        let zh = tl
            .search_events(DEFAULT_THREAD_ID, "新宿酒店报价", 10)
            .unwrap();
        assert_eq!(zh.len(), 1);
        assert!(zh[0].text.contains("新宿"));

        let en = tl
            .search_events(DEFAULT_THREAD_ID, "shinkansen", 10)
            .unwrap();
        assert_eq!(en.len(), 1);
        assert!(en[0].text.contains("Shinkansen"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotated_loop_binds_next_session_and_injects_handoff_once() {
        let dir = temp_dir("bind_handoff");
        let mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        tl.touch_foreground_loop_at(DEFAULT_THREAD_ID, "pi:old", "pi", "/tmp", 1000)
            .unwrap();
        let (rotated, _, _) = tl
            .rotate_loop_at(
                DEFAULT_THREAD_ID,
                Some("pi"),
                None,
                "context_budget",
                0,
                &["Paid utility bill".to_string()],
                "daemon",
                2000,
            )
            .unwrap();
        let bound = tl
            .touch_foreground_loop_at(DEFAULT_THREAD_ID, "pi:new", "pi", "/tmp", 2500)
            .unwrap();
        assert_eq!(bound.loop_id, rotated.loop_id);
        assert_eq!(bound.session_key.as_deref(), Some("pi:new"));

        let first = tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:new", &mem)
            .unwrap()
            .expect("rollover brief must inject on turn 1");
        assert!(first.prefix.contains("Paid utility bill"));
        assert!(tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:new", &mem)
            .unwrap()
            .is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snooze_preserves_due_at_mute_suppresses_and_sleep_coalesces() {
        let dir = temp_dir("proactive");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();

        let m1 = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "reminder",
                    title: "Submit quarterly invoice",
                    body: "Send PDF to finance",
                    due_at_ms: Some(10_000),
                    window_minutes: Some(30),
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                1000,
            )
            .unwrap();
        let snoozed = tl
            .snooze_matter_at(&m1.matter_id, 50_000, "user", 11_000)
            .unwrap()
            .unwrap();
        assert_eq!(snoozed.due_at_ms, Some(10_000));
        assert_eq!(snoozed.next_nudge_at_ms, Some(50_000));
        assert_eq!(snoozed.status, "snoozed");

        tl.add_mute_at(
            DEFAULT_THREAD_ID,
            "weekly digest",
            Some("noisy"),
            None,
            "user",
            2000,
        )
        .unwrap();
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "reminder",
                title: "Weekly digest check",
                body: "",
                due_at_ms: Some(40_000),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            2100,
        )
        .unwrap();
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "reminder",
                title: "Call dentist",
                body: "",
                due_at_ms: Some(45_000),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            2200,
        )
        .unwrap();
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "commitment",
                title: "Reply to Alex",
                body: "",
                due_at_ms: Some(48_000),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            2300,
        )
        .unwrap();

        let emitted = tl
            .evaluate_due_matters_at(DEFAULT_THREAD_ID, 60_000, None, "daemon")
            .unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].source_kind, "sleep_digest");
        assert!(emitted[0].body.contains("Submit quarterly invoice"));
        assert!(emitted[0].body.contains("Call dentist"));
        assert!(emitted[0].body.contains("Reply to Alex"));
        assert!(!emitted[0].body.contains("Weekly digest"));

        let ev = tl
            .record_outreach_and_event(DEFAULT_THREAD_ID, &emitted[0], 60_000, "daemon")
            .unwrap();
        assert!(ev.is_some());
        let dup = tl
            .record_outreach_and_event(DEFAULT_THREAD_ID, &emitted[0], 60_001, "daemon")
            .unwrap();
        assert!(dup.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_watch_skips_coco_and_emits_deep_link() {
        let dir = temp_dir("watch");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();

        let bad = tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "session_watch",
                title: "Self watch",
                body: "",
                due_at_ms: None,
                window_minutes: None,
                watch_session_key: Some("coco:main"),
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            1000,
        );
        assert!(bad.is_err());

        let _w = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "session_watch",
                    title: "Watch Corral build",
                    body: "Let me know when tests pass",
                    due_at_ms: None,
                    window_minutes: None,
                    watch_session_key: Some("codex:sess-1"),
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                1000,
            )
            .unwrap();

        let mut snap = SidebarSnapshot {
            version: 1,
            order: vec!["codex".to_string()],
            sessions: std::collections::BTreeMap::new(),
        };
        let coco_cwd = crate::paths::coco_workspace_dir().display().to_string();
        let mk = |id: &str, cwd: String, title: &str| crate::snapshot::SnapshotSession {
            source: "codex".to_string(),
            id: id.to_string(),
            short_id: id.to_string(),
            keepalive_name: None,
            path: format!("/tmp/{id}.jsonl"),
            cwd,
            cwd_display: "proj".to_string(),
            mtime: 20.0,
            display_time: "00:00".to_string(),
            time_source: "event".to_string(),
            event_time: Some(20.0),
            file_mtime: 20.0,
            size_bytes: 100,
            size_kb: 0.1,
            native_title: Some(title.to_string()),
            fallback_title: title.to_string(),
            status_tag: "✅已完成".to_string(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: "done".to_string(),
            last_msg_role: Some("assistant".to_string()),
            loop_count: None,
            viewed_at: None,
            completion_id: format!("cmp-{id}"),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        };
        snap.sessions.insert(
            "codex".to_string(),
            vec![
                mk("sess-coco", coco_cwd, "Coco self"),
                mk("sess-1", "/Users/dev/Codes/App".to_string(), "Fix login"),
            ],
        );

        let emitted = tl
            .evaluate_session_watches_at(
                DEFAULT_THREAD_ID,
                &snap,
                &HashMap::new(),
                25_000,
                "daemon",
            )
            .unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].session_key.as_deref(), Some("codex:sess-1"));
        assert!(emitted[0].body.contains("Fix login"));

        let ev = tl
            .record_outreach_and_event(DEFAULT_THREAD_ID, &emitted[0], 25_000, "daemon")
            .unwrap()
            .unwrap();
        assert!(ev.payload_json.unwrap_or_default().contains("codex:sess-1"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_turn_sync_prefix_removes_internal_blocks_only() {
        let multi = "[Coco Loop Rollover Brief]\nReason: context_budget\n\n[Coco Core Memory]\n- `user.name` (profile): User's name is Max\n---\n我现在叫什么名字？";
        assert_eq!(strip_turn_sync_prefix(multi), "我现在叫什么名字？");

        let jobs = "[Coco Background Task Results]\n- `job_1` (completed) sw_vers:\n  macOS 27.3\n---\n刚才后台查的版本是多少？";
        assert_eq!(strip_turn_sync_prefix(jobs), "刚才后台查的版本是多少？");

        let normal = "Intro line\n---\nSecond section";
        assert_eq!(strip_turn_sync_prefix(normal), normal);

        let proactive = "[Coco Recent Proactive Messages You Sent]\n- (2026-12-23 11:00) [session:codex:s1] Build finished\n---\n晚点再看";
        assert_eq!(strip_turn_sync_prefix(proactive), "晚点再看");
    }

    #[test]
    fn build_turn_sync_injects_recent_proactive_messages_once() {
        let dir = temp_dir("proactive-sync");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
        tl.touch_foreground_loop_at(DEFAULT_THREAD_ID, "pi:coco-main", "pi", "/tmp/coco", 1000)
            .unwrap();
        let cand = ProactiveCandidate {
            source_kind: "session_watch".to_string(),
            source_id: "mtr_1".to_string(),
            dedupe_key: "watch:1".to_string(),
            title: "Coco".to_string(),
            body: "「Release」已完成".to_string(),
            session_key: Some("codex:rel-1".to_string()),
            matter_ids: vec!["mtr_1".to_string()],
            tier: 0,
            decision: "sent".to_string(),
        };
        tl.record_outreach_and_event(DEFAULT_THREAD_ID, &cand, 2000, "daemon")
            .unwrap();

        let first = tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:coco-main", &mem)
            .unwrap()
            .expect("should inject proactive context");
        assert!(first
            .prefix
            .contains("[Coco Recent Proactive Messages You Sent]"));
        assert!(first.prefix.contains("「Release」已完成"));
        assert!(first.prefix.contains("session:codex:rel-1"));

        // Second turn with no new proactive messages produces no redundant prefix.
        let second = tl
            .build_turn_sync_prefix(DEFAULT_THREAD_ID, "pi:coco-main", &mem)
            .unwrap();
        assert!(second.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_watch_withdraws_when_user_already_viewed_session() {
        let dir = temp_dir("watch-seen");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "session_watch",
                title: "Watch build",
                body: "",
                due_at_ms: None,
                window_minutes: None,
                watch_session_key: Some("pi:build-seen"),
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            10_000,
        )
        .unwrap();

        let mut snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions: std::collections::BTreeMap::new(),
        };
        snap.sessions.insert(
            "pi".to_string(),
            vec![crate::snapshot::SnapshotSession {
                source: "pi".to_string(),
                id: "build-seen".to_string(),
                short_id: "build-se".to_string(),
                keepalive_name: None,
                path: "/tmp/build-seen.jsonl".to_string(),
                cwd: "/Users/dev/Codes/App".to_string(),
                cwd_display: "App".to_string(),
                mtime: 20.0,
                display_time: "00:00".to_string(),
                time_source: "event".to_string(),
                event_time: Some(20.0),
                file_mtime: 20.0,
                size_bytes: 100,
                size_kb: 0.1,
                native_title: Some("Build".to_string()),
                fallback_title: "Build".to_string(),
                status_tag: "✅已完成".to_string(),
                live: false,
                pid: None,
                pid_started_at: None,
                first_user_msg: String::new(),
                last_user_msg: String::new(),
                last_agent_msg: "done".to_string(),
                last_msg_role: Some("assistant".to_string()),
                loop_count: None,
                viewed_at: Some(21.0),
                completion_id: "cmp-seen".to_string(),
                terminal_error_kind: None,
                terminal_error_retryable: None,
                superseded_by: None,
            }],
        );

        let emitted = tl
            .evaluate_session_watches_at(
                DEFAULT_THREAD_ID,
                &snap,
                &HashMap::new(),
                25_000,
                "daemon",
            )
            .unwrap();
        assert!(
            emitted.is_empty(),
            "already-viewed session must be withdrawn"
        );
        let ledger = tl.list_outreach(DEFAULT_THREAD_ID, 5).unwrap();
        assert_eq!(ledger[0].decision, "suppressed_already_seen");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomous_gate_enforces_guardrails_backoff_and_signal_dedupe() {
        let dir = temp_dir("auto-gate");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let now_ms: i64 = 1_750_000_000_000;
        let now_s = now_ms as f64 / 1000.0;

        let mut cfg = AutonomousPolicyConfig {
            quiet_hours: None,
            cooldown_ms: 90 * 60 * 1_000,
            daily_cap: 2,
            eval_interval_ms: 15 * 60 * 1_000,
            active_chat_grace_ms: 3 * 60 * 1_000,
            unanswered_backoff_ms: 6 * 3_600 * 1_000,
            signal_lookback_ms: 60 * 60 * 1_000,
        };

        let mut snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions: std::collections::BTreeMap::new(),
        };
        snap.sessions.insert(
            "pi".to_string(),
            vec![crate::snapshot::SnapshotSession {
                source: "pi".to_string(),
                id: "work-1".to_string(),
                short_id: "work-1".to_string(),
                keepalive_name: None,
                path: "/tmp/work-1.jsonl".to_string(),
                cwd: "/Users/dev/Codes/App".to_string(),
                cwd_display: "App".to_string(),
                mtime: now_s - 600.0,
                display_time: "00:00".to_string(),
                time_source: "event".to_string(),
                event_time: Some(now_s - 600.0),
                file_mtime: now_s - 600.0,
                size_bytes: 100,
                size_kb: 0.1,
                native_title: Some("Deploy prod".to_string()),
                fallback_title: "Deploy prod".to_string(),
                status_tag: "⚠️已中断".to_string(),
                live: false,
                pid: None,
                pid_started_at: None,
                first_user_msg: String::new(),
                last_user_msg: String::new(),
                last_agent_msg: "Permission denied".to_string(),
                last_msg_role: Some("assistant".to_string()),
                loop_count: None,
                viewed_at: None,
                completion_id: "cmp-w1".to_string(),
                terminal_error_kind: None,
                terminal_error_retryable: None,
                superseded_by: None,
            }],
        );

        // 1. Fresh unseen signal passes Tier-0 gate.
        let g1 = tl
            .evaluate_autonomous_gate_at(DEFAULT_THREAD_ID, &snap, &HashMap::new(), now_ms, &cfg)
            .unwrap();
        assert!(g1.should_invoke_tier1, "gate={g1:?}");
        assert_eq!(g1.signals.len(), 1);

        // 2. Recording eval blocks identical snapshot even after eval_interval passes.
        tl.record_proactive_eval(DEFAULT_THREAD_ID, now_ms, &g1.signal_fp)
            .unwrap();
        let g_interval = tl
            .evaluate_autonomous_gate_at(
                DEFAULT_THREAD_ID,
                &snap,
                &HashMap::new(),
                now_ms + 60_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(g_interval.blocked_reason.as_deref(), Some("eval_interval"));

        let g_unchanged = tl
            .evaluate_autonomous_gate_at(
                DEFAULT_THREAD_ID,
                &snap,
                &HashMap::new(),
                now_ms + 20 * 60 * 1_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(
            g_unchanged.blocked_reason.as_deref(),
            Some("unchanged_signals")
        );

        // 3. Sending autonomous outreach enforces cooldown + unanswered backoff until user replies.
        let ev = tl
            .record_outreach_and_event(
                DEFAULT_THREAD_ID,
                &ProactiveCandidate {
                    source_kind: "autonomous_heartbeat".to_string(),
                    source_id: "session:pi:work-1".to_string(),
                    dedupe_key: "auto:1".to_string(),
                    title: "Coco".to_string(),
                    body: "Deploy prod 中断了".to_string(),
                    session_key: Some("pi:work-1".to_string()),
                    matter_ids: Vec::new(),
                    tier: 1,
                    decision: "sent".to_string(),
                },
                now_ms,
                "daemon",
            )
            .unwrap()
            .unwrap();
        tl.record_autonomous_sent(DEFAULT_THREAD_ID, now_ms, ev.seq)
            .unwrap();

        let later = now_ms + 2 * 3_600 * 1_000;
        let g_backoff = tl
            .evaluate_autonomous_gate_at(DEFAULT_THREAD_ID, &snap, &HashMap::new(), later, &cfg)
            .unwrap();
        assert_eq!(
            g_backoff.blocked_reason.as_deref(),
            Some("unanswered_backoff")
        );
        assert!(g_backoff.unanswered_waiting_reply);

        // User replies -> unanswered backoff clears, and active_chat_busy applies during grace window.
        tl.append_event_at(
            NewCocoEvent {
                thread_id: DEFAULT_THREAD_ID,
                command_id: None,
                kind: "user_message",
                visibility: "user",
                role: "user",
                text: "知道了",
                payload_json: None,
                source_loop_id: None,
                source_job_id: None,
                source_turn_id: None,
                actor: "user",
            },
            later,
        )
        .unwrap();
        let g_busy = tl
            .evaluate_autonomous_gate_at(
                DEFAULT_THREAD_ID,
                &snap,
                &HashMap::new(),
                later + 30_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(g_busy.blocked_reason.as_deref(), Some("active_chat_busy"));
        assert!(!g_busy.unanswered_waiting_reply);

        // Daily cap=0 blocks immediately.
        cfg.daily_cap = 0;
        let g_cap = tl
            .evaluate_autonomous_gate_at(
                DEFAULT_THREAD_ID,
                &snap,
                &HashMap::new(),
                later + 10 * 60 * 1_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(g_cap.blocked_reason.as_deref(), Some("daily_cap"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_consolidation_gate_enforces_idle_interval_and_cursor_progress() {
        let dir = temp_dir("sleep-gate");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let cfg = SleepConsolidationConfig {
            idle_grace_ms: 10 * 60 * 1_000,
            min_interval_ms: 30 * 60 * 1_000,
            max_events_per_batch: 30,
        };
        let empty_snap = SidebarSnapshot {
            version: 1,
            order: Vec::new(),
            sessions: std::collections::BTreeMap::new(),
        };
        let t0: i64 = 1_750_000_000_000;

        // 1. Empty timeline -> no_new_events
        let g0 = tl
            .evaluate_sleep_consolidation_gate_at(DEFAULT_THREAD_ID, &empty_snap, t0, &cfg)
            .unwrap();
        assert!(!g0.should_consolidate);
        assert_eq!(g0.blocked_reason.as_deref(), Some("no_new_events"));

        // 2. Fresh user event -> idle_grace
        let ev1 = tl
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "我以后更喜欢简短回答",
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "user",
                },
                t0,
            )
            .unwrap();
        let g_idle = tl
            .evaluate_sleep_consolidation_gate_at(
                DEFAULT_THREAD_ID,
                &empty_snap,
                t0 + 2 * 60 * 1_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(g_idle.blocked_reason.as_deref(), Some("idle_grace"));
        assert_eq!(g_idle.unconsolidated_count, 1);

        // 3. Actively working Coco session blocks even after idle grace
        let coco_cwd = crate::paths::coco_workspace_dir().display().to_string();
        let mut working_snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions: std::collections::BTreeMap::new(),
        };
        working_snap.sessions.insert(
            "pi".to_string(),
            vec![crate::snapshot::SnapshotSession {
                source: "pi".to_string(),
                id: "coco-live".to_string(),
                short_id: "coco-liv".to_string(),
                keepalive_name: None,
                path: "/tmp/coco-live.jsonl".to_string(),
                cwd: coco_cwd,
                cwd_display: "coco".to_string(),
                mtime: (t0 as f64) / 1000.0,
                display_time: "00:00".to_string(),
                time_source: "event".to_string(),
                event_time: Some((t0 as f64) / 1000.0),
                file_mtime: (t0 as f64) / 1000.0,
                size_bytes: 100,
                size_kb: 0.1,
                native_title: Some("Coco".to_string()),
                fallback_title: "Coco".to_string(),
                status_tag: "⏳执行中".to_string(),
                live: true,
                pid: None,
                pid_started_at: None,
                first_user_msg: String::new(),
                last_user_msg: String::new(),
                last_agent_msg: String::new(),
                last_msg_role: None,
                loop_count: None,
                viewed_at: None,
                completion_id: String::new(),
                terminal_error_kind: None,
                terminal_error_retryable: None,
                superseded_by: None,
            }],
        );
        let t_ready = t0 + 15 * 60 * 1_000;
        let g_working = tl
            .evaluate_sleep_consolidation_gate_at(DEFAULT_THREAD_ID, &working_snap, t_ready, &cfg)
            .unwrap();
        assert_eq!(
            g_working.blocked_reason.as_deref(),
            Some("active_chat_working")
        );

        // 4. Ready once idle grace elapsed and no Coco session is working
        let g_ready = tl
            .evaluate_sleep_consolidation_gate_at(DEFAULT_THREAD_ID, &empty_snap, t_ready, &cfg)
            .unwrap();
        assert!(g_ready.should_consolidate);
        assert_eq!(g_ready.latest_event_seq, ev1.seq);

        // 5. Failed attempt records backoff timestamp without advancing cursor
        tl.record_sleep_consolidation(DEFAULT_THREAD_ID, None, None, t_ready, "coco-sleep")
            .unwrap();
        let st_fail = tl.get_proactive_state(DEFAULT_THREAD_ID).unwrap();
        assert_eq!(st_fail.last_consolidated_event_seq, 0);
        assert_eq!(st_fail.last_consolidated_at_ms, t_ready);
        let g_backoff = tl
            .evaluate_sleep_consolidation_gate_at(
                DEFAULT_THREAD_ID,
                &empty_snap,
                t_ready + 5 * 60 * 1_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(g_backoff.blocked_reason.as_deref(), Some("min_interval"));

        // 6. Successful consolidation advances cursor and writes rolling_summary
        let t_retry = t_ready + 35 * 60 * 1_000;
        tl.record_sleep_consolidation(
            DEFAULT_THREAD_ID,
            Some(ev1.seq),
            Some("用户偏好简短直接的回复风格。"),
            t_retry,
            "coco-sleep",
        )
        .unwrap();
        let th = tl.get_thread(DEFAULT_THREAD_ID).unwrap().unwrap();
        assert_eq!(
            th.rolling_summary.as_deref(),
            Some("用户偏好简短直接的回复风格。")
        );
        let g_done = tl
            .evaluate_sleep_consolidation_gate_at(
                DEFAULT_THREAD_ID,
                &empty_snap,
                t_retry + 60 * 60 * 1_000,
                &cfg,
            )
            .unwrap();
        assert_eq!(g_done.blocked_reason.as_deref(), Some("no_new_events"));
        assert_eq!(g_done.last_consolidated_event_seq, ev1.seq);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scheduled_job_claims_atomically_and_never_leaks_into_reminders() {
        let dir = temp_dir("scheduled-job");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let m = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "scheduled_job",
                    title: "Send continue after reset",
                    body: "corral quotas --json && corral run submit pi:abc --prompt 继续",
                    due_at_ms: Some(100_000),
                    window_minutes: None,
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: Some("/tmp"),
                    action_runtime: Some("pi"),
                    dedupe_key: None,
                    actor: "coco",
                },
                50_000,
            )
            .unwrap();
        // Never leaks as raw text reminder.
        let due_reminders = tl
            .evaluate_due_matters_at(DEFAULT_THREAD_ID, 120_000, None, "daemon")
            .unwrap();
        assert!(due_reminders.is_empty());
        // Claiming creates a coco_jobs row and marks matter done (idempotent).
        let claimed = tl
            .claim_due_scheduled_jobs_at(DEFAULT_THREAD_ID, 120_000, "daemon")
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].0.matter_id, m.matter_id);
        assert_eq!(claimed[0].0.status, "done");
        assert_eq!(claimed[0].1.title, "Send continue after reset");
        assert_eq!(claimed[0].1.runtime.as_deref(), Some("pi"));
        assert_eq!(claimed[0].1.cwd, "/tmp");
        let claimed_again = tl
            .claim_due_scheduled_jobs_at(DEFAULT_THREAD_ID, 130_000, "daemon")
            .unwrap();
        assert!(claimed_again.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overdue_reminder_and_scheduled_job_expire_silently_past_window() {
        let dir = temp_dir("expire-stale");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let due_ms = 1_798_034_400_000_i64;
        let rem = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "reminder",
                    title: "去拍路由器照片",
                    body: "",
                    due_at_ms: Some(due_ms),
                    window_minutes: Some(30),
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                due_ms - 60_000,
            )
            .unwrap();
        let sched = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "scheduled_job",
                    title: "Old scheduled job",
                    body: "echo hi",
                    due_at_ms: Some(due_ms),
                    window_minutes: Some(30),
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                due_ms - 60_000,
            )
            .unwrap();

        let later_ms = due_ms + 3 * 3_600_000;
        let emitted = tl
            .evaluate_due_matters_at(DEFAULT_THREAD_ID, later_ms, None, "daemon")
            .unwrap();
        assert!(emitted.is_empty());
        let claimed = tl
            .claim_due_scheduled_jobs_at(DEFAULT_THREAD_ID, later_ms, "daemon")
            .unwrap();
        assert!(claimed.is_empty());

        assert_eq!(
            tl.get_matter(&rem.matter_id).unwrap().unwrap().status,
            "expired"
        );
        assert_eq!(
            tl.get_matter(&sched.matter_id).unwrap().unwrap().status,
            "expired"
        );
        let thread = tl.get_thread(DEFAULT_THREAD_ID).unwrap().unwrap();
        assert_eq!(
            thread.latest_seq, 0,
            "internal expiry events must not bump latest_seq or unread"
        );
        let internal = tl
            .list_recent_internal_events(DEFAULT_THREAD_ID, 10)
            .unwrap();
        assert_eq!(internal.len(), 2);
        assert!(internal.iter().all(|e| e.kind == "matter_expired"));
        let ledger = tl.list_outreach(DEFAULT_THREAD_ID, 10).unwrap();
        assert_eq!(ledger.len(), 2);
        assert!(ledger.iter().all(|o| o.decision == "suppressed_expired"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_reminder_uses_natural_prefix() {
        let dir = temp_dir("reminder-prefix");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let due_ms = 1_798_034_400_000_i64;
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "reminder",
                title: "去拍路由器照片",
                body: "",
                due_at_ms: Some(due_ms),
                window_minutes: Some(30),
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            due_ms - 60_000,
        )
        .unwrap();
        let emitted = tl
            .evaluate_due_matters_at(DEFAULT_THREAD_ID, due_ms + 5_000, None, "daemon")
            .unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].body, "提醒：去拍路由器照片");
        assert_eq!(
            format_reminder_text("reminder", "提醒：喝水", ""),
            "提醒：喝水"
        );
        assert_eq!(
            format_reminder_text("commitment", "回邮件", "给 Alex"),
            "待办提醒：回邮件\n给 Alex"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reap_stale_jobs_and_turn_lease_and_traces_work() {
        let dir = temp_dir("reap-lease-traces");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let now = now_unix_ms();

        // 1) Dead PID running job and stuck queued job get reaped.
        let j_dead = tl
            .create_job_at(
                DEFAULT_THREAD_ID,
                "Dead worker",
                "do work",
                Some("pi"),
                "/tmp",
                "test",
                now - 20_000,
            )
            .unwrap();
        tl.set_job_running(&j_dead.job_id, Some(999_999_991), Some("running"))
            .unwrap();
        let j_stuck = tl
            .create_job_at(
                DEFAULT_THREAD_ID,
                "Stuck queued",
                "do work",
                Some("pi"),
                "/tmp",
                "test",
                now - 200_000,
            )
            .unwrap();
        let reaped = tl
            .reap_stale_jobs_at(DEFAULT_THREAD_ID, now + 10_000, "daemon-reap")
            .unwrap();
        assert_eq!(reaped.len(), 2);
        assert_eq!(
            tl.get_job(&j_dead.job_id).unwrap().unwrap().status,
            "failed"
        );
        assert_eq!(
            tl.get_job(&j_stuck.job_id).unwrap().unwrap().status,
            "failed"
        );

        // 2) Cross-process active-turn lease respects live PID & clears cleanly.
        assert!(!tl.has_live_turn_lease(DEFAULT_THREAD_ID, now));
        tl.set_active_turn_lease(DEFAULT_THREAD_ID, Some(std::process::id() as i64), now)
            .unwrap();
        assert!(tl.has_live_turn_lease(DEFAULT_THREAD_ID, now + 1_000));
        assert!(!tl.has_live_turn_lease(DEFAULT_THREAD_ID, now + 130_000));
        tl.set_active_turn_lease(DEFAULT_THREAD_ID, None, now + 2_000)
            .unwrap();
        assert!(!tl.has_live_turn_lease(DEFAULT_THREAD_ID, now + 2_000));

        // 3) Structured traces round-trip cleanly.
        let tr = tl
            .record_trace_at(
                NewCocoTrace {
                    thread_id: DEFAULT_THREAD_ID,
                    user_event_seq: 1,
                    assistant_event_seq: Some(2),
                    model_requested: "chat-fast",
                    model_actual: "openrouter-auto",
                    status: "completed",
                    rounds: 2,
                    latency_ms: 1234,
                    prompt_tokens: 200,
                    completion_tokens: 50,
                    total_tokens: 250,
                    correction_triggered: false,
                    context_stats_json: r#"{"recalled_memories":2}"#,
                    steps_json: r#"[{"round":1}]"#,
                },
                now,
            )
            .unwrap();
        let listed = tl.list_traces(DEFAULT_THREAD_ID, 5).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].trace_id, tr.trace_id);
        assert_eq!(listed[0].total_tokens, 250);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn coco_now_ms_override_parses_positive_epoch_only() {
        assert_eq!(
            parse_coco_now_ms_override(Some("1798186800000")),
            Some(1_798_186_800_000)
        );
        assert_eq!(
            parse_coco_now_ms_override(Some("  1798186800000 \n")),
            Some(1_798_186_800_000)
        );
        assert_eq!(parse_coco_now_ms_override(Some("0")), None);
        assert_eq!(parse_coco_now_ms_override(Some("-42")), None);
        assert_eq!(parse_coco_now_ms_override(Some("not-a-number")), None);
        assert_eq!(parse_coco_now_ms_override(None), None);
    }

    #[test]
    fn reminder_text_suppresses_redundant_relative_date_body() {
        assert_eq!(
            format_reminder_text(
                "reminder",
                "给设计师发首页定稿",
                "明天上午10点给设计师发首页定稿。"
            ),
            "提醒：给设计师发首页定稿"
        );
        assert_eq!(
            format_reminder_text("reminder", "带爸妈去体检", "记得空腹，带上医保卡"),
            "提醒：带爸妈去体检\n记得空腹，带上医保卡"
        );
    }
}
