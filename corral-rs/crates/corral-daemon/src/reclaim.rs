//! Pure-Rust hosted tmux session orphan, dead-pane, and silent idle reclaimer.
//!
//! Aligned with Corral's hosted-session lifecycle contract:
//! - Default ON (`CORRAL_RECLAIM=0` / `SC_RECLAIM=0` disables), 5-minute daemon cadence.
//! - 60 min idle threshold (normal & under memory pressure, invariant floor 30 min).
//! - 30 min creation grace, 10 min resume grace (`retirement-state.json`), 30 min cooldown (`retired-sessions.jsonl`).
//! - Resident budget of 4 newest parked sessions normally (`RESIDENT_BUDGET = 4`), 0 under armed
//!   macOS memory pressure (`PRESSURE_RESIDENT_BUDGET = 0`, 2 samples >= 60s apart to arm, 600s false to disarm).
//! - Boundary tie-breaking by `phys_footprint` (macOS `footprint`, fallback to `ps` RSS).
//! - Strict protection: active viewers (`host-viewers.sqlite3`), leases (`host-leases.sqlite3`),
//!   non-control attached tmux clients (`client_control_mode != 1`), pinned sessions/groups,
//!   `working`/`waiting` attention, active A2A runs, shared OpenCode server, pane process-tree
//!   busycheck (fail-closed), S1 cumulative CPU delta (`reclaim-cpu.json`), Claude background
//!   `<task-notification>` transcript check, and SeshKit history `status_tag` + `active_at` gating.
//! - Durable fsynced audit log (`retired-sessions.jsonl`) required before every `kill-session`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use corral_core::attention::now_unix_f64;
use corral_core::control::load_active_runs_from;
use corral_core::paths::{
    cache_dir, control_root, corral_env, retired_sessions_log_path, sidebar_snapshot_path,
    KEEPALIVE_SOCKET, LEGACY_KEEPALIVE_SOCKET,
};
use corral_core::scanner::parse_hosted_session_name;
use corral_core::snapshot::{SidebarSnapshot, SnapshotSession};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

pub const DEFAULT_RECLAIM_INTERVAL_SECS: u64 = 300;
pub const DEFAULT_IDLE_MINUTES: f64 = 60.0;
pub const DEFAULT_PRESSURE_IDLE_MINUTES: f64 = 60.0;
pub const ABSOLUTE_IDLE_FLOOR_MINUTES: f64 = 30.0;
pub const GRACE_SECONDS: f64 = 30.0 * 60.0;
pub const RESUME_GRACE_SECONDS: f64 = 10.0 * 60.0;
pub const COOLDOWN_SECONDS: f64 = 30.0 * 60.0;

pub const RESIDENT_BUDGET: usize = 4;
pub const PRESSURE_RESIDENT_BUDGET: usize = 0;
pub const PRESSURE_SAMPLES: u32 = 2;
pub const PRESSURE_SAMPLE_GAP_SECS: f64 = 60.0;
pub const PRESSURE_DISARM_SECS: f64 = 600.0;

pub const CPU_WORK_TOLERANCE_SECONDS: f64 = 0.5;
/// Single-core idle duty-cycle ceiling (`0.7%` of one core = `2.1s` per 300s pass) so
/// runtimes with background LSP/TUI/token keepalives (such as `agy` at ~0.3-0.45% CPU)
/// are not permanently misclassified as `cpu_active`.
pub const CPU_IDLE_DUTY_TOLERANCE: f64 = 0.007;
const START_TIME_TOLERANCE_SECONDS: f64 = 5.0;
const ORPHAN_MIN_AGE_SECONDS: f64 = 10.0;

pub fn effective_cpu_tolerance_secs(window_secs: Option<f64>) -> f64 {
    match window_secs {
        Some(w) if w.is_finite() && w > 0.0 => {
            CPU_WORK_TOLERANCE_SECONDS.max(w * CPU_IDLE_DUTY_TOLERANCE)
        }
        _ => CPU_WORK_TOLERANCE_SECONDS,
    }
}

fn runtime_repaints_while_idle(rt: &str) -> bool {
    matches!(rt, "antigravity" | "codex")
}
const RECORD_TAIL_BYTES: u64 = 512 * 1024;

const STATUS_DONE: &str = "✅已完成";
const STATUS_ABORTED: &str = "⚠️已中断";
const STATUS_PENDING: &str = "⏳待回复";

#[derive(Clone, Debug)]
pub struct ReclaimConfig {
    pub control_root: PathBuf,
    pub host_viewers_db: PathBuf,
    pub layout_db: PathBuf,
    pub attention_db: PathBuf,
    pub snapshot_path: PathBuf,
    pub retirement_state_path: PathBuf,
    pub retired_log_path: PathBuf,
    pub cpu_state_path: PathBuf,
    /// Optional idle threshold in seconds for non-dead unviewed panes (`None` = dead panes only).
    pub max_idle_secs: Option<f64>,
    pub pressure_idle_secs: Option<f64>,
    pub floor_idle_secs: f64,
    pub grace_secs: f64,
    pub resume_grace_secs: f64,
    pub cooldown_secs: f64,
    pub resident_budget: usize,
    pub pressure_resident_budget: usize,
    pub pressure_samples: u32,
    pub pressure_disarm_secs: f64,
    pub dry_run: bool,
}

impl Default for ReclaimConfig {
    fn default() -> Self {
        let idle_mins = env_minutes("RECLAIM_IDLE_MINUTES", DEFAULT_IDLE_MINUTES)
            .max(ABSOLUTE_IDLE_FLOOR_MINUTES);
        let pressure_idle_mins = env_minutes(
            "RECLAIM_PRESSURE_IDLE_MINUTES",
            DEFAULT_PRESSURE_IDLE_MINUTES,
        )
        .max(ABSOLUTE_IDLE_FLOOR_MINUTES);
        let budget = corral_env("RECLAIM_BUDGET")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(RESIDENT_BUDGET);
        let pressure_samples = corral_env("RECLAIM_PRESSURE_SAMPLES")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map(|v| v.max(1))
            .unwrap_or(PRESSURE_SAMPLES);
        let pressure_disarm_secs = corral_env("RECLAIM_PRESSURE_DISARM_MINUTES")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|m| m * 60.0)
            .unwrap_or(PRESSURE_DISARM_SECS);
        let dry_run = env_flag("RECLAIM_DRY_RUN");

        Self {
            control_root: control_root(),
            host_viewers_db: cache_dir().join("host-viewers.sqlite3"),
            layout_db: cache_dir().join("sidebar-layout.sqlite3"),
            attention_db: corral_core::paths::attention_db_path(),
            snapshot_path: sidebar_snapshot_path(),
            retirement_state_path: cache_dir().join("retirement-state.json"),
            retired_log_path: retired_sessions_log_path(),
            cpu_state_path: cache_dir().join("reclaim-cpu.json"),
            max_idle_secs: reclaim_enabled_from_env().then_some(idle_mins * 60.0),
            pressure_idle_secs: Some(pressure_idle_mins * 60.0),
            floor_idle_secs: ABSOLUTE_IDLE_FLOOR_MINUTES * 60.0,
            grace_secs: GRACE_SECONDS,
            resume_grace_secs: RESUME_GRACE_SECONDS,
            cooldown_secs: COOLDOWN_SECONDS,
            resident_budget: budget,
            pressure_resident_budget: PRESSURE_RESIDENT_BUDGET,
            pressure_samples,
            pressure_disarm_secs,
            dry_run,
        }
    }
}

fn env_minutes(suffix: &str, default: f64) -> f64 {
    corral_env(suffix)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.max(1.0))
        .unwrap_or(default)
}

fn env_flag(suffix: &str) -> bool {
    corral_env(suffix)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Returns false when `CORRAL_RECLAIM=0` (or legacy `SC_RECLAIM=0`) disables silent reclaim.
pub fn reclaim_enabled_from_env() -> bool {
    let val = std::env::var("CORRAL_RECLAIM")
        .ok()
        .or_else(|| std::env::var("SC_RECLAIM").ok());
    !matches!(
        val.as_deref().map(str::trim),
        Some("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReclaimCandidate {
    pub socket: String,
    pub tmux_name: String,
    pub reason: String,
    pub killed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReclaimReport {
    pub inspected: usize,
    pub protected: usize,
    #[serde(default)]
    pub parked: usize,
    pub candidates: Vec<ReclaimCandidate>,
    #[serde(default)]
    pub blocked: BTreeMap<String, usize>,
    pub dry_run: bool,
}

fn tmux_bin() -> &'static str {
    if Path::new("/opt/homebrew/bin/tmux").exists() {
        "/opt/homebrew/bin/tmux"
    } else if Path::new("/usr/local/bin/tmux").exists() {
        "/usr/local/bin/tmux"
    } else {
        "tmux"
    }
}

fn pid_is_alive(pid: i64, cache: &mut HashMap<i64, bool>) -> bool {
    if pid <= 0 {
        return false;
    }
    *cache.entry(pid).or_insert_with(|| {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn load_active_viewer_sessions(db_path: &Path, now: f64) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return set;
    };
    let Ok(mut stmt) = conn.prepare("SELECT session_name, pid, used_at FROM host_viewers") else {
        return set;
    };
    let mut pid_cache = HashMap::new();
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1).unwrap_or(0),
            r.get::<_, f64>(2).unwrap_or(0.0),
        ))
    }) {
        for (name, pid, used_at) in rows.flatten() {
            let alive = if pid > 0 {
                pid_is_alive(pid, &mut pid_cache)
            } else {
                used_at <= 0.0 || (now - used_at) < 300.0
            };
            if alive {
                set.insert(name);
            }
        }
    }
    set
}

/// Evaluates whether a hosted pane is reclaimable given protection sets and idle threshold.
pub fn classify_candidate(
    tmux_name: &str,
    pane_dead: bool,
    activity_ts: f64,
    now: f64,
    protected_names: &HashSet<String>,
    max_idle_secs: Option<f64>,
) -> Option<&'static str> {
    if protected_names.contains(tmux_name) {
        return None;
    }
    if pane_dead {
        return Some("pane_dead");
    }
    if let Some(limit) = max_idle_secs {
        if activity_ts > 0.0 && (now - activity_ts) >= limit {
            return Some("idle_expired");
        }
    }
    None
}

fn key_matches_hosted(session_key: &str, rt: &str, ident: &str, claimed_id: Option<&str>) -> bool {
    if ident.is_empty() {
        return false;
    }
    if session_key == format!("{rt}:{ident}") {
        return true;
    }
    if let Some(cid) = claimed_id {
        if !cid.is_empty() && session_key == format!("{rt}:{cid}") {
            return true;
        }
    }
    session_key
        .strip_prefix(&format!("{rt}:"))
        .is_some_and(|rid| !rid.is_empty() && (rid.starts_with(ident) || ident.starts_with(rid)))
}

struct HostedClaimLookup {
    pi_claims: Vec<corral_core::identity::PiClaim>,
}

impl HostedClaimLookup {
    fn load() -> Self {
        Self {
            pi_claims: corral_core::identity::load_active_pi_claims(None),
        }
    }

    fn resolve_session_id(&self, rt: &str, ident: &str) -> Option<String> {
        match rt {
            "pi" => self
                .pi_claims
                .iter()
                .find(|c| c.instance_id == ident && !c.session_id.is_empty())
                .map(|c| c.session_id.clone()),
            "codex" => corral_core::identity::read_codex_claim(ident).map(|c| c.thread_id),
            "opencode" => corral_core::identity::opencode_ses_id_for_ident(ident),
            _ => None,
        }
    }

    fn resolve_history_path(&self, rt: &str, ident: &str) -> Option<String> {
        match rt {
            "pi" => self
                .pi_claims
                .iter()
                .find(|c| c.instance_id == ident && !c.session_file.is_empty())
                .map(|c| c.session_file.clone()),
            "codex" => corral_core::identity::read_codex_claim(ident)
                .map(|c| c.rollout_path)
                .filter(|p| !p.is_empty()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PressureState {
    #[serde(default)]
    pub armed: bool,
    #[serde(default)]
    pub true_count: u32,
    #[serde(default)]
    pub first_true_at: Option<f64>,
    #[serde(default)]
    pub last_true_at: Option<f64>,
    #[serde(default)]
    pub false_since: Option<f64>,
    #[serde(default)]
    pub updated_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure_level: Option<u32>,
}

pub fn advance_pressure_state(prev: &PressureState, raw: bool, now: f64) -> PressureState {
    advance_pressure_state_with_knobs(
        prev,
        raw,
        now,
        PRESSURE_SAMPLES,
        PRESSURE_SAMPLE_GAP_SECS,
        PRESSURE_DISARM_SECS,
    )
}

pub fn advance_pressure_state_with_knobs(
    prev: &PressureState,
    raw: bool,
    now: f64,
    samples: u32,
    gap_secs: f64,
    disarm_secs: f64,
) -> PressureState {
    let samples = samples.max(1);
    let mut next = prev.clone();
    next.updated_at = now;
    if raw {
        if prev.armed && prev.false_since.is_some() {
            // A quiet read appeared while armed: restart the consecutive true run.
            next.true_count = 1;
            next.first_true_at = Some(now);
        } else if prev.true_count > 0 && prev.false_since.is_none() {
            next.true_count = prev.true_count.saturating_add(1);
            next.first_true_at = Some(prev.first_true_at.unwrap_or(now));
        } else {
            next.true_count = 1;
            next.first_true_at = Some(now);
        }
        next.last_true_at = Some(now);
        next.false_since = None;
        let first = next.first_true_at.unwrap_or(now);
        let required_gap = (gap_secs - 1.0).max(0.0);
        if prev.armed
            || (next.true_count >= samples && (samples == 1 || (now - first) >= required_gap))
        {
            next.armed = true;
        }
    } else if prev.armed {
        let false_since = prev.false_since.unwrap_or(now);
        next.false_since = Some(false_since);
        next.true_count = 0;
        next.first_true_at = None;
        if (now - false_since) >= disarm_secs.max(0.0) {
            next.armed = false;
            next.last_true_at = None;
            next.false_since = None;
        }
    } else {
        next.armed = false;
        next.true_count = 0;
        next.first_true_at = None;
        next.last_true_at = None;
        next.false_since = None;
    }
    next
}

fn probe_raw_memory_pressure_level() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
        {
            if let Ok(level) = String::from_utf8_lossy(&out.stdout).trim().parse::<u32>() {
                return Some(level);
            }
        }
    }
    None
}

fn load_pressure_state(path: &Path) -> PressureState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("pressure_state").cloned())
        .and_then(|ps| serde_json::from_value::<PressureState>(ps).ok())
        .unwrap_or_default()
}

fn load_protected_session_keys(
    layout_db: &Path,
    attention_db: &Path,
) -> (HashSet<String>, HashSet<String>) {
    let mut pinned = HashSet::new();
    let layout = corral_core::layout::LayoutStore::new(layout_db.to_path_buf()).read_snapshot();
    for k in layout.pinned_sessions.keys() {
        pinned.insert(k.clone());
    }
    for g in &layout.groups {
        let group_pinned = g.pinned_at.is_some()
            || g.members
                .iter()
                .any(|m| layout.pinned_sessions.contains_key(m));
        if group_pinned {
            for m in &g.members {
                pinned.insert(m.clone());
            }
        }
    }
    let mut busy_attention = HashSet::new();
    for (k, row) in corral_core::attention::load_attention_map(attention_db) {
        if matches!(row.phase.as_str(), "working" | "waiting") {
            busy_attention.insert(k);
        }
    }
    (pinned, busy_attention)
}

/// Loads `{"resumed": {key: unix_ts}}` from `retirement-state.json`.
pub fn load_resumed_at_map(path: &Path, now: f64, window_secs: f64) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return out;
    };
    let Some(map) = val.get("resumed").and_then(|v| v.as_object()) else {
        return out;
    };
    for (k, v) in map {
        if let Some(ts) = v.as_f64() {
            if ts > 0.0 && (now - ts) >= 0.0 && (now - ts) < window_secs {
                out.insert(k.clone(), ts);
            }
        }
    }
    out
}

/// Loads recent retirement timestamps (`tmux_name -> latest ts`) from tail of `retired-sessions.jsonl`.
pub fn load_retired_at_map(path: &Path, now: f64, window_secs: f64) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    let Ok(mut file) = std::fs::File::open(path) else {
        return out;
    };
    let Ok(meta) = file.metadata() else {
        return out;
    };
    let len = meta.len();
    if len > RECORD_TAIL_BYTES {
        let _ = file.seek(SeekFrom::Start(len.saturating_sub(RECORD_TAIL_BYTES)));
    }
    let mut buf = String::new();
    if file.read_to_string(&mut buf).is_err() {
        return out;
    }
    for line in buf.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(name) = v.get("tmux_name").and_then(|x| x.as_str()) else {
            continue;
        };
        let Some(ts) = v.get("ts").and_then(|x| x.as_f64()) else {
            continue;
        };
        if ts > 0.0 && (now - ts) >= 0.0 && (now - ts) < window_secs {
            let entry = out.entry(name.to_string()).or_insert(0.0);
            if ts > *entry {
                *entry = ts;
            }
        }
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CpuSample {
    pub pane_pid: u32,
    pub start_offset: f64,
    pub cpu_seconds: f64,
    pub sampled_at: f64,
}

impl CpuSample {
    fn start_at(&self) -> f64 {
        self.sampled_at - self.start_offset
    }
}

pub fn cpu_delta(previous: &CpuSample, current: &CpuSample) -> Option<f64> {
    if previous.pane_pid != current.pane_pid {
        return None;
    }
    if current.sampled_at <= previous.sampled_at {
        return None;
    }
    if (current.start_at() - previous.start_at()).abs() > START_TIME_TOLERANCE_SECONDS {
        return None;
    }
    let delta = current.cpu_seconds - previous.cpu_seconds;
    if delta < 0.0 {
        return None;
    }
    Some(delta)
}

/// Parses POSIX `ps` elapsed/CPU time strings (`[[dd-]hh:]mm:ss[.ff]` or `mm:ss.ff`).
pub fn parse_ps_duration_secs(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (days, rest) = if let Some((d, r)) = trimmed.split_once('-') {
        (d.trim().parse::<f64>().ok()?, r)
    } else {
        (0.0, trimmed)
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let secs = match parts.len() {
        1 => parts[0].parse::<f64>().ok()?,
        2 => parts[0].parse::<f64>().ok()? * 60.0 + parts[1].parse::<f64>().ok()?,
        3 => {
            parts[0].parse::<f64>().ok()? * 3600.0
                + parts[1].parse::<f64>().ok()? * 60.0
                + parts[2].parse::<f64>().ok()?
        }
        _ => return None,
    };
    Some(days * 86400.0 + secs)
}

fn load_cpu_samples(path: &Path) -> HashMap<String, CpuSample> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<HashMap<String, CpuSample>>(&raw).ok())
        .unwrap_or_default()
}

fn save_cpu_samples(path: &Path, samples: &HashMap<String, CpuSample>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec(samples) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn query_foreign_clients(socket: &str) -> Option<HashMap<String, usize>> {
    let out = Command::new(tmux_bin())
        .args([
            "-L",
            socket,
            "list-clients",
            "-F",
            "#{client_session}\t#{client_control_mode}",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.splitn(2, '\t');
        let sess = parts.next().unwrap_or("").trim();
        let ctrl = parts.next().unwrap_or("").trim();
        if !sess.is_empty() && ctrl != "1" {
            *counts.entry(sess.to_string()).or_insert(0) += 1;
        }
    }
    Some(counts)
}

#[derive(Clone, Debug)]
pub struct HistoryFact {
    pub status_tag: String,
    pub provisional: bool,
    pub active_at: Option<f64>,
    pub history_path: Option<String>,
}

fn match_snapshot_history(
    snap: &SidebarSnapshot,
    tmux_name: &str,
    rt: &str,
    ident: &str,
    claimed_id: Option<&str>,
) -> Vec<HistoryFact> {
    let mut facts = Vec::new();
    let collect_session = |s: &SnapshotSession, out: &mut Vec<HistoryFact>| {
        let by_name = s.keepalive_name.as_deref() == Some(tmux_name);
        let by_key = key_matches_hosted(&s.key(), rt, ident, claimed_id);
        if by_name || by_key {
            let provisional = s.path.trim().is_empty()
                && s.size_bytes == 0
                && (s.time_source == "provisional" || s.event_time.is_none());
            let active_at = {
                let m = s.effective_mtime();
                (m > 0.0).then_some(m)
            };
            out.push(HistoryFact {
                status_tag: s.status_tag.clone(),
                provisional,
                active_at,
                history_path: (!s.path.trim().is_empty()).then(|| s.path.clone()),
            });
        }
    };
    if let Some(rows) = snap.sessions.get(rt) {
        for s in rows {
            collect_session(s, &mut facts);
        }
    }
    if facts.is_empty() {
        for rows in snap.sessions.values() {
            for s in rows {
                if s.keepalive_name.as_deref() == Some(tmux_name) {
                    collect_session(s, &mut facts);
                }
            }
        }
    }
    facts
}

#[derive(Clone, Debug)]
pub struct HostedEvalInput {
    pub socket: String,
    pub tmux_name: String,
    pub runtime_id: String,
    pub ident: String,
    pub claimed_id: Option<String>,
    pub all_dead: bool,
    pub created_at: f64,
    pub session_activity: f64,
    pub window_activity: f64,
    pub foreign_clients: usize,
    pub pane_pids: Vec<u32>,
    pub is_viewed: bool,
    pub is_leased: bool,
    pub is_pinned: bool,
    pub has_active_run: bool,
    pub has_busy_attention: bool,
    pub resumed_at: Option<f64>,
    pub retired_at: Option<f64>,
    pub shared_opencode_server: bool,
    pub tree_busy: bool,
    pub transcript_busy: bool,
    pub cpu_delta_secs: Option<f64>,
    pub cpu_window_secs: Option<f64>,
    /// `None` = snapshot not provided (legacy fallback mode); `Some(vec)` = matched snapshot entries.
    pub history: Option<Vec<HistoryFact>>,
}

#[derive(Clone, Debug)]
pub struct EvalVerdict {
    pub reclaim: bool,
    pub reason: &'static str,
    pub parked: bool,
    pub provisional_only: bool,
    pub idle_secs: f64,
    pub status_tag: String,
    pub history_active_at: Option<f64>,
}

/// Pure decision function aligned with Corral's legacy `reclaim.py::evaluate`.
pub fn evaluate_hosted_session(
    input: &HostedEvalInput,
    now: f64,
    effective_idle_secs: Option<f64>,
    floor_idle_secs: f64,
    grace_secs: f64,
    resume_grace_secs: f64,
    cooldown_secs: f64,
) -> EvalVerdict {
    let mut status_tag = String::new();
    let mut history_active_at = None;
    let mut provisional_only = false;
    if let Some(entries) = &input.history {
        let real: Vec<&HistoryFact> = entries.iter().filter(|e| !e.provisional).collect();
        if let Some(best) = real.first().copied().or_else(|| entries.first()) {
            status_tag = best.status_tag.clone();
        }
        if !real.is_empty() {
            history_active_at = real.iter().filter_map(|e| e.active_at).reduce(f64::max);
        } else if !entries.is_empty() {
            provisional_only = true;
        }
    }

    let held = |reason: &'static str, parked: bool, idle_secs: f64| EvalVerdict {
        reclaim: false,
        reason,
        parked,
        provisional_only,
        idle_secs,
        status_tag: status_tag.clone(),
        history_active_at,
    };

    // Hard protections apply to both dead and live panes.
    if input.is_viewed {
        return held("viewed", false, 0.0);
    }
    if input.is_leased {
        return held("leased", false, 0.0);
    }
    if input.foreign_clients > 0 {
        return held("attached_client", false, 0.0);
    }
    if input.has_active_run {
        return held("active_run", false, 0.0);
    }

    if input.all_dead {
        return EvalVerdict {
            reclaim: true,
            reason: "pane_dead",
            parked: false,
            provisional_only,
            idle_secs: (now - input.session_activity).max(0.0),
            status_tag,
            history_active_at,
        };
    }

    let Some(idle_limit) = effective_idle_secs else {
        return held("idle_disabled", false, 0.0);
    };

    if input.is_pinned {
        return held("pinned", false, 0.0);
    }
    if input.has_busy_attention {
        return held("busy", false, 0.0);
    }
    if input.created_at <= 0.0 || (now - input.created_at) < grace_secs {
        return held("grace", false, 0.0);
    }
    if let Some(resumed) = input.resumed_at {
        if (now - resumed) >= 0.0 && (now - resumed) < resume_grace_secs {
            return held("resume_grace", false, 0.0);
        }
    }
    if let Some(retired) = input.retired_at {
        if (now - retired) >= 0.0 && (now - retired) < cooldown_secs {
            return held("cooldown", false, 0.0);
        }
    }
    if input.runtime_id == "opencode" && input.shared_opencode_server {
        return held("opencode_shared_server", false, 0.0);
    }
    if input.tree_busy {
        return held("background_busy", false, 0.0);
    }

    // History status_tag & timestamp gating when snapshot is available.
    let mut window_gates = false;
    if let Some(entries) = &input.history {
        if entries.is_empty() {
            return held("history_unknown", false, 0.0);
        }
        let real: Vec<&HistoryFact> = entries.iter().filter(|e| !e.provisional).collect();
        if !real.is_empty() {
            for e in &real {
                if e.status_tag == STATUS_PENDING {
                    return held("history_pending", false, 0.0);
                }
                if (e.status_tag != STATUS_DONE && e.status_tag != STATUS_ABORTED)
                    || e.active_at.is_none()
                {
                    return held("history_unknown", false, 0.0);
                }
            }
        } else {
            // Provisional / placeholder session with no real history: gate on window_activity
            // only for runtimes whose idle TUI does not repaint continuously (§3.3).
            window_gates = !runtime_repaints_while_idle(&input.runtime_id);
        }
    }

    if input.session_activity <= 0.0 || (window_gates && input.window_activity <= 0.0) {
        return held("tmux_unknown", false, 0.0);
    }

    let mut idle_secs = (now - input.session_activity).max(0.0);
    if let Some(h_ts) = history_active_at {
        idle_secs = idle_secs.min((now - h_ts).max(0.0));
    }
    if window_gates {
        idle_secs = idle_secs.min((now - input.window_activity).max(0.0));
    }

    let effective_floor = floor_idle_secs.min(idle_limit);
    if idle_secs < effective_floor {
        return held("floor", true, idle_secs);
    }
    if idle_secs < idle_limit {
        return held("recent_activity", true, idle_secs);
    }

    // S1 cumulative CPU delta check (scaled by sampling window for idle runtime keepalives).
    let cpu_tol = effective_cpu_tolerance_secs(input.cpu_window_secs);
    if let Some(delta) = input.cpu_delta_secs {
        if delta > cpu_tol {
            return held("cpu_active", false, idle_secs);
        }
    }

    if input.transcript_busy {
        return held("background_busy", false, idle_secs);
    }

    EvalVerdict {
        reclaim: true,
        reason: "idle_expired",
        parked: !provisional_only,
        provisional_only,
        idle_secs,
        status_tag,
        history_active_at,
    }
}

#[derive(Clone, Debug)]
struct ParkedIdleCandidate {
    socket: String,
    tmux_name: String,
    runtime_id: String,
    idle_secs: f64,
    pane_pids: Vec<u32>,
    status_tag: String,
    created_at: f64,
    session_activity: f64,
    history_active_at: Option<f64>,
}

/// Applies the resident budget (`parked_count - budget`) and breaks ties at the truncation
/// boundary by largest memory footprint (`phys_footprint` / RSS).
fn select_idle_candidates<F>(
    mut idle_candidates: Vec<ParkedIdleCandidate>,
    parked_count: usize,
    resident_budget: usize,
    mut footprint_fn: F,
) -> Vec<ParkedIdleCandidate>
where
    F: FnMut(&ParkedIdleCandidate) -> u64,
{
    if idle_candidates.is_empty() {
        return Vec::new();
    }
    idle_candidates.sort_by(|a, b| {
        b.idle_secs
            .total_cmp(&a.idle_secs)
            .then_with(|| a.tmux_name.cmp(&b.tmux_name))
    });
    if resident_budget == 0 {
        return idle_candidates;
    }
    let excess = parked_count.saturating_sub(resident_budget);
    if excess == 0 {
        return Vec::new();
    }
    if idle_candidates.len() > excess {
        let boundary = idle_candidates[excess - 1].idle_secs;
        let is_tied = |c: &ParkedIdleCandidate| (c.idle_secs - boundary).abs() < 1.0;
        let has_tied_out = idle_candidates[excess..].iter().any(is_tied);
        if has_tied_out {
            let mut head = Vec::new();
            let mut tied = Vec::new();
            let mut tail = Vec::new();
            for (idx, c) in idle_candidates.into_iter().enumerate() {
                if is_tied(&c) {
                    tied.push(c);
                } else if idx < excess {
                    head.push(c);
                } else {
                    tail.push(c);
                }
            }
            let mut measured: Vec<(u64, ParkedIdleCandidate)> = tied
                .into_iter()
                .map(|c| {
                    let bytes = footprint_fn(&c);
                    (bytes, c)
                })
                .collect();
            measured.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.tmux_name.cmp(&b.1.tmux_name))
            });
            head.extend(measured.into_iter().map(|(_, c)| c));
            head.extend(tail);
            idle_candidates = head;
        }
    }
    idle_candidates.truncate(excess);
    idle_candidates
}

fn measure_phys_footprint_bytes(pane_pids: &[u32], ps_table: Option<&PsSnapshot>) -> u64 {
    #[cfg(target_os = "macos")]
    {
        if let Some(&pid) = pane_pids.first() {
            if let Ok(out) = Command::new("/usr/bin/footprint")
                .args(["-p", &pid.to_string(), "-f", "bytes"])
                .output()
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    if let Some(bytes) = parse_footprint_bytes(&text) {
                        return bytes;
                    }
                }
            }
        }
    }
    // Fallback: sum RSS bytes across pane process tree from `ps`.
    if let Some(ps) = ps_table {
        return pane_pids.iter().map(|&p| ps.tree_rss_bytes(p)).sum();
    }
    0
}

#[cfg(target_os = "macos")]
fn parse_footprint_bytes(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(idx) = line.find("phys_footprint:") {
            let rest = &line[idx + "phys_footprint:".len()..];
            let digits: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .filter(|c| c.is_ascii_digit())
                .collect();
            if let Ok(val) = digits.parse::<u64>() {
                return Some(val);
            }
        }
    }
    None
}

pub fn reclaim_hosted_sessions(cfg: &ReclaimConfig) -> Result<ReclaimReport> {
    reclaim_hosted_sessions_with_snapshot_and_pressure(cfg, None, None)
}

pub fn reclaim_hosted_sessions_with_pressure(
    cfg: &ReclaimConfig,
    pass_state_path: Option<&Path>,
) -> Result<ReclaimReport> {
    reclaim_hosted_sessions_with_snapshot_and_pressure(cfg, None, pass_state_path)
}

pub fn reclaim_hosted_sessions_with_snapshot_and_pressure(
    cfg: &ReclaimConfig,
    snapshot_override: Option<&SidebarSnapshot>,
    pass_state_path: Option<&Path>,
) -> Result<ReclaimReport> {
    if !reclaim_enabled_from_env() || env_flag("ISOLATE_MANAGED_HOSTS") {
        return Ok(ReclaimReport {
            inspected: 0,
            protected: 0,
            parked: 0,
            candidates: Vec::new(),
            blocked: BTreeMap::new(),
            dry_run: cfg.dry_run,
        });
    }

    let now = now_unix_f64();
    let owned_snapshot = if snapshot_override.is_none() {
        SidebarSnapshot::read_from(&cfg.snapshot_path).ok()
    } else {
        None
    };
    let snapshot = snapshot_override.or(owned_snapshot.as_ref());

    let _ = corral_core::control::reap_orphaned_runs_in(
        &cfg.control_root,
        corral_core::control::UNSUPERVISED_RUN_GRACE_SECS,
        cfg.dry_run,
    );
    let active_runs = load_active_runs_from(&cfg.control_root);
    let active_viewers = load_active_viewer_sessions(&cfg.host_viewers_db, now);
    let leased_names = load_leased_tmux_names();
    let (pinned_keys, busy_attention_keys) =
        load_protected_session_keys(&cfg.layout_db, &cfg.attention_db);
    let resumed_at_map =
        load_resumed_at_map(&cfg.retirement_state_path, now, cfg.resume_grace_secs);
    let retired_at_map = load_retired_at_map(&cfg.retired_log_path, now, cfg.cooldown_secs);
    let claim_lookup = HostedClaimLookup::load();
    let ps_table = PsSnapshot::capture();
    let shared_opencode_server = ps_table
        .as_ref()
        .is_none_or(|ps| ps.has_shared_opencode_server());

    let prev_pressure = pass_state_path.map(load_pressure_state).unwrap_or_default();
    let raw_level = probe_raw_memory_pressure_level();
    let raw_pressure = raw_level.is_some_and(|l| l >= 2);
    let mut next_pressure = advance_pressure_state_with_knobs(
        &prev_pressure,
        raw_pressure,
        now,
        cfg.pressure_samples,
        PRESSURE_SAMPLE_GAP_SECS,
        cfg.pressure_disarm_secs,
    );
    next_pressure.pressure_level = raw_level;

    let resident_budget = if next_pressure.armed {
        cfg.pressure_resident_budget
    } else {
        cfg.resident_budget
    };

    let effective_idle_secs = cfg.max_idle_secs.map(|normal| {
        let base = if next_pressure.armed {
            cfg.pressure_idle_secs.map_or(normal, |p| normal.min(p))
        } else {
            normal
        };
        if normal < cfg.floor_idle_secs {
            base
        } else {
            base.max(cfg.floor_idle_secs)
        }
    });

    let prev_cpu_samples = load_cpu_samples(&cfg.cpu_state_path);
    let mut next_cpu_samples: HashMap<String, CpuSample> = HashMap::new();

    let sockets = match corral_env("TMUX_SOCKET") {
        Some(explicit) => vec![explicit],
        None => vec![
            KEEPALIVE_SOCKET.to_string(),
            LEGACY_KEEPALIVE_SOCKET.to_string(),
        ],
    };

    let mut inspected = 0usize;
    let mut protected = 0usize;
    let mut parked_count = 0usize;
    let mut blocked: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidates = Vec::new();
    let mut parked_idle_candidates: Vec<ParkedIdleCandidate> = Vec::new();

    for socket in sockets {
        let Ok(out) = Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{pane_dead}\t#{session_created}\t#{session_activity}\t#{window_activity}\t#{pane_pid}",
            ])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Some(foreign_clients_map) = query_foreign_clients(&socket) else {
            *blocked
                .entry("clients_unavailable".to_string())
                .or_insert(0) += 1;
            continue;
        };

        let mut by_session: BTreeMap<String, (bool, f64, f64, f64, Vec<u32>)> = BTreeMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.splitn(6, '\t');
            let name = parts.next().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let pane_dead = parts.next().unwrap_or("0").trim() == "1";
            let created_at = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            let session_activity = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            let window_activity = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            let pane_pid = parts
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|&p| p > 0);
            let entry = by_session.entry(name.to_string()).or_insert((
                true,
                created_at,
                session_activity,
                window_activity,
                Vec::new(),
            ));
            entry.0 &= pane_dead;
            if created_at > 0.0 && (entry.1 <= 0.0 || created_at < entry.1) {
                entry.1 = created_at;
            }
            if session_activity > entry.2 {
                entry.2 = session_activity;
            }
            if window_activity > entry.3 {
                entry.3 = window_activity;
            }
            if let Some(p) = pane_pid {
                entry.4.push(p);
            }
        }

        let socket_live_pane_pids: HashSet<u32> = by_session
            .values()
            .flat_map(|(_, _, _, _, pids)| pids.iter().copied())
            .collect();

        for (name, (all_dead, created_at, session_activity, window_activity, pane_pids)) in
            by_session
        {
            let Some((rt, ident)) = parse_hosted_session_name(&name) else {
                continue;
            };
            inspected += 1;

            let claimed_id = claim_lookup.resolve_session_id(&rt, &ident);
            let has_active_run = active_runs.iter().any(|(rkey, run)| {
                run.is_actively_executing()
                    && key_matches_hosted(rkey, &rt, &ident, claimed_id.as_deref())
            });
            let is_pinned = pinned_keys
                .iter()
                .any(|pkey| key_matches_hosted(pkey, &rt, &ident, claimed_id.as_deref()));
            let has_busy_attention = busy_attention_keys
                .iter()
                .any(|akey| key_matches_hosted(akey, &rt, &ident, claimed_id.as_deref()));

            let resumed_at = [
                Some(name.clone()),
                Some(format!("{rt}:{ident}")),
                claimed_id.as_ref().map(|cid| format!("{rt}:{cid}")),
            ]
            .into_iter()
            .flatten()
            .filter_map(|k| resumed_at_map.get(&k).copied())
            .reduce(f64::max);

            let retired_at = retired_at_map.get(&name).copied();

            let mut cpu_delta_secs = None;
            let mut cpu_window_secs = None;
            if !all_dead {
                if let (Some(ps), Some(&root_pid)) = (ps_table.as_ref(), pane_pids.first()) {
                    if let Some((cpu_total, start_offset)) = ps.tree_cpu_sample(root_pid) {
                        let sampled_at = if ps.captured_at > 0.0 {
                            ps.captured_at
                        } else {
                            now
                        };
                        let sample = CpuSample {
                            pane_pid: root_pid,
                            start_offset,
                            cpu_seconds: cpu_total,
                            sampled_at,
                        };
                        if let Some(prev) = prev_cpu_samples.get(&name) {
                            cpu_delta_secs = cpu_delta(prev, &sample);
                            if cpu_delta_secs.is_some() {
                                cpu_window_secs =
                                    Some((sample.sampled_at - prev.sampled_at).max(0.0));
                            }
                        }
                        next_cpu_samples.insert(name.clone(), sample);
                    }
                }
            }

            let tree_busy = if all_dead {
                false
            } else {
                match ps_table.as_ref() {
                    None => true,
                    Some(ps) => pane_pids.iter().any(|&p| ps.pane_has_busy_descendant(p)),
                }
            };

            let history = snapshot
                .map(|s| match_snapshot_history(s, &name, &rt, &ident, claimed_id.as_deref()));

            let transcript_busy = if all_dead || rt != "claude" {
                false
            } else {
                history
                    .as_ref()
                    .and_then(|h| h.iter().find_map(|f| f.history_path.clone()))
                    .or_else(|| claim_lookup.resolve_history_path(&rt, &ident))
                    .or_else(|| find_claude_history_by_prefix(&ident))
                    .is_some_and(|hp| claude_transcript_has_pending_task(Path::new(&hp)))
            };

            let eval_input = HostedEvalInput {
                socket: socket.clone(),
                tmux_name: name.clone(),
                runtime_id: rt.clone(),
                ident,
                claimed_id,
                all_dead,
                created_at,
                session_activity,
                window_activity,
                foreign_clients: foreign_clients_map.get(&name).copied().unwrap_or(0),
                pane_pids: pane_pids.clone(),
                is_viewed: active_viewers.contains(&name),
                is_leased: leased_names.contains(&name),
                is_pinned,
                has_active_run,
                has_busy_attention,
                resumed_at,
                retired_at,
                shared_opencode_server,
                tree_busy,
                transcript_busy,
                cpu_delta_secs,
                cpu_window_secs,
                history,
            };

            let verdict = evaluate_hosted_session(
                &eval_input,
                now,
                effective_idle_secs,
                cfg.floor_idle_secs,
                cfg.grace_secs,
                cfg.resume_grace_secs,
                cfg.cooldown_secs,
            );

            if verdict.parked {
                parked_count += 1;
            }

            if !verdict.reclaim {
                protected += 1;
                *blocked.entry(verdict.reason.to_string()).or_insert(0) += 1;
                continue;
            }

            // Dead panes and expired zero-history provisional ("新会话") panes retire directly
            // without consuming the 8-session resident budget reserved for real conversations.
            if verdict.reason == "pane_dead" || verdict.provisional_only {
                let expected = if verdict.reason == "pane_dead" {
                    &[][..]
                } else {
                    pane_pids.as_slice()
                };
                let killed = perform_retired_kill(
                    &cfg.retired_log_path,
                    &RetiredAuditRecord {
                        ts: now,
                        socket: &socket,
                        tmux_name: &name,
                        runtime: &rt,
                        reason: verdict.reason,
                        idle_secs: verdict.idle_secs,
                        pressure: next_pressure.armed,
                        status_tag: &verdict.status_tag,
                        created_at,
                        session_activity,
                        history_active_at: verdict.history_active_at,
                    },
                    expected,
                    cfg.dry_run,
                );
                candidates.push(ReclaimCandidate {
                    socket: socket.clone(),
                    tmux_name: name,
                    reason: verdict.reason.to_string(),
                    killed,
                    idle_secs: Some(verdict.idle_secs),
                });
            } else {
                parked_idle_candidates.push(ParkedIdleCandidate {
                    socket: socket.clone(),
                    tmux_name: name,
                    runtime_id: rt,
                    idle_secs: verdict.idle_secs,
                    pane_pids,
                    status_tag: verdict.status_tag,
                    created_at,
                    session_activity,
                    history_active_at: verdict.history_active_at,
                });
            }
        }

        // Self-healing sweep for detached orphan children of the managed tmux server
        // (e.g. an `agy` process that ignored `SIGHUP` when its tmux session closed).
        if let (Some(ps), Some(server_pid)) = (ps_table.as_ref(), query_tmux_server_pid(&socket)) {
            if let Some(children) = ps.children_by_ppid.get(&server_pid) {
                let suspects: Vec<&PsProc> = children
                    .iter()
                    .filter(|c| {
                        c.pid > 1
                            && !socket_live_pane_pids.contains(&c.pid)
                            && c.etime_secs.unwrap_or(0.0) >= ORPHAN_MIN_AGE_SECONDS
                    })
                    .collect();
                if !suspects.is_empty() {
                    if let Some(confirmed_live) = query_all_socket_pane_pids(&socket) {
                        for orphan in suspects {
                            if confirmed_live.contains(&orphan.pid) {
                                continue;
                            }
                            inspected += 1;
                            let orphan_name = format!("orphan-pid-{}", orphan.pid);
                            let orphan_rt = infer_orphan_runtime(orphan);
                            let age_secs = orphan.etime_secs.unwrap_or(0.0);
                            let base_ts = if ps.captured_at > 0.0 {
                                ps.captured_at
                            } else {
                                now
                            };
                            let created_at = (base_ts - age_secs).max(0.0);
                            let killed = perform_orphan_reap(
                                &cfg.retired_log_path,
                                &RetiredAuditRecord {
                                    ts: now,
                                    socket: &socket,
                                    tmux_name: &orphan_name,
                                    runtime: orphan_rt,
                                    reason: "orphan_detached_pane",
                                    idle_secs: age_secs,
                                    pressure: next_pressure.armed,
                                    status_tag: "",
                                    created_at,
                                    session_activity: created_at,
                                    history_active_at: None,
                                },
                                orphan.pid,
                                cfg.dry_run,
                            );
                            candidates.push(ReclaimCandidate {
                                socket: socket.clone(),
                                tmux_name: orphan_name,
                                reason: "orphan_detached_pane".to_string(),
                                killed,
                                idle_secs: Some(age_secs),
                            });
                        }
                    }
                }
            }
        }
    }

    if !cfg.dry_run {
        save_cpu_samples(&cfg.cpu_state_path, &next_cpu_samples);
    }

    let selected_idle =
        select_idle_candidates(parked_idle_candidates, parked_count, resident_budget, |c| {
            measure_phys_footprint_bytes(&c.pane_pids, ps_table.as_ref())
        });

    for item in selected_idle {
        let killed = perform_retired_kill(
            &cfg.retired_log_path,
            &RetiredAuditRecord {
                ts: now,
                socket: &item.socket,
                tmux_name: &item.tmux_name,
                runtime: &item.runtime_id,
                reason: "idle_expired",
                idle_secs: item.idle_secs,
                pressure: next_pressure.armed,
                status_tag: &item.status_tag,
                created_at: item.created_at,
                session_activity: item.session_activity,
                history_active_at: item.history_active_at,
            },
            &item.pane_pids,
            cfg.dry_run,
        );
        candidates.push(ReclaimCandidate {
            socket: item.socket,
            tmux_name: item.tmux_name,
            reason: "idle_expired".to_string(),
            killed,
            idle_secs: Some(item.idle_secs),
        });
    }

    let report = ReclaimReport {
        inspected,
        protected,
        parked: parked_count,
        candidates,
        blocked,
        dry_run: cfg.dry_run,
    };
    if let Some(path) = pass_state_path {
        let _ = write_reclaim_pass_state_with_pressure(path, &report, Some(&next_pressure));
    }
    Ok(report)
}

struct RetiredAuditRecord<'a> {
    ts: f64,
    socket: &'a str,
    tmux_name: &'a str,
    runtime: &'a str,
    reason: &'a str,
    idle_secs: f64,
    pressure: bool,
    status_tag: &'a str,
    created_at: f64,
    session_activity: f64,
    history_active_at: Option<f64>,
}

fn perform_retired_kill(
    log_path: &Path,
    rec: &RetiredAuditRecord<'_>,
    expected_pids: &[u32],
    dry_run: bool,
) -> bool {
    if dry_run {
        return false;
    }
    // INV-6: Re-verify pane PID identity right before killing so a newly replaced pane is untouched.
    if !expected_pids.is_empty() {
        let current_pids =
            corral_core::scanner::query_tmux_session_pane_pids(rec.socket, rec.tmux_name);
        if !current_pids.is_empty() && current_pids != expected_pids {
            return false;
        }
    }
    if append_retired_audit_log_to(log_path, rec).is_ok() {
        corral_core::scanner::kill_tmux_session_and_reap(rec.socket, rec.tmux_name)
    } else {
        false
    }
}

fn perform_orphan_reap(
    log_path: &Path,
    rec: &RetiredAuditRecord<'_>,
    orphan_pid: u32,
    dry_run: bool,
) -> bool {
    if dry_run || orphan_pid <= 1 {
        return false;
    }
    if append_retired_audit_log_to(log_path, rec).is_ok() {
        corral_core::scanner::terminate_process_trees(&[orphan_pid]);
        true
    } else {
        false
    }
}

fn query_tmux_server_pid(socket: &str) -> Option<u32> {
    let out = Command::new(tmux_bin())
        .args(["-L", socket, "display-message", "-p", "#{pid}"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&p| p > 1)
}

fn query_all_socket_pane_pids(socket: &str) -> Option<HashSet<u32>> {
    let out = Command::new(tmux_bin())
        .args(["-L", socket, "list-panes", "-a", "-F", "#{pane_pid}"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .filter(|&p| p > 1)
            .collect(),
    )
}

fn infer_orphan_runtime(proc: &PsProc) -> &'static str {
    match proc.comm().as_str() {
        "agy" => "antigravity",
        "claude" => "claude",
        "codex" => "codex",
        "opencode" => "opencode",
        "cursor-agent" => "cursor",
        "pi" => "pi",
        _ => {
            let low = proc.command.to_ascii_lowercase();
            if low.contains("antigravity") || low.contains("/agy") {
                "antigravity"
            } else if low.contains("/claude") || low.contains("claude-code") {
                "claude"
            } else if low.contains("codex") {
                "codex"
            } else if low.contains("opencode") {
                "opencode"
            } else if low.contains("cursor-agent") {
                "cursor"
            } else if low.contains("/pi") {
                "pi"
            } else {
                "unknown"
            }
        }
    }
}

/// Atomically persists the latest reclaim pass summary to `reclaim-pass.json`.
pub fn write_reclaim_pass_state(path: &Path, report: &ReclaimReport) -> Result<()> {
    write_reclaim_pass_state_with_pressure(path, report, None)
}

pub fn write_reclaim_pass_state_with_pressure(
    path: &Path,
    report: &ReclaimReport,
    pressure: Option<&PressureState>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut payload = serde_json::json!({
        "updated_at": now_unix_f64(),
        "inspected": report.inspected,
        "protected": report.protected,
        "parked": report.parked,
        "reclaimed_count": report.candidates.iter().filter(|c| c.killed).count(),
        "dry_run": report.dry_run,
        "blocked": report.blocked,
        "candidates": report.candidates,
    });
    if let Some(ps) = pressure {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("pressure_state".to_string(), serde_json::to_value(ps)?);
        }
    }
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&payload)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_leased_tmux_names_from(db_path: &Path, now: f64) -> HashSet<String> {
    let mut names = HashSet::new();
    if !db_path.is_file() {
        return names;
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return names;
    };
    if let Ok(mut stmt) = conn.prepare(
        "SELECT keepalive_name FROM host_leases WHERE expires_at IS NULL OR expires_at > ?1",
    ) {
        if let Ok(rows) = stmt.query_map([now], |row| row.get::<_, String>(0)) {
            for r in rows.flatten() {
                if !r.trim().is_empty() {
                    names.insert(r);
                }
            }
        }
    }
    names
}

fn load_leased_tmux_names() -> HashSet<String> {
    load_leased_tmux_names_from(&corral_core::paths::host_leases_db_path(), now_unix_f64())
}

const AGENT_COMMS: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "pi",
    "cursor-agent",
    "agent",
    "agy",
    "kimi",
    "gemini",
    "node",
    "bun",
    "deno",
    "python",
    "python3",
];
const AGENT_ARGS: &[&str] = &[
    "corral.codex_proxy",
    "codex-proxy",
    "app-server",
    "/claude",
    "claude-code",
    "opencode",
    "/pi",
    "cursor-agent",
    "/agy",
    "antigravity",
    "kimi",
    "codex",
];
const HELPER_ARGS: &[&str] = &[
    "mcp",
    "modelcontextprotocol",
    "server-memory",
    "codebase-memory",
    "node_repl",
    "language-server",
    "language_server",
    "pygls",
    "typescript-language",
    "tsserver",
    "gopls",
    "rust-analyzer",
    "clangd",
    "pylsp",
    "basedpyright",
    "pyright",
    "opencode serve",
    "cua-driver serve",
];

#[derive(Clone, Debug)]
struct PsProc {
    pid: u32,
    cpu_secs: Option<f64>,
    etime_secs: Option<f64>,
    rss_kb: u64,
    command: String,
}

impl PsProc {
    fn comm(&self) -> String {
        let first = self.command.split_whitespace().next().unwrap_or_default();
        Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first)
            .to_ascii_lowercase()
    }

    fn is_agent_foreground(&self) -> bool {
        let comm = self.comm();
        if !AGENT_COMMS.contains(&comm.as_str()) {
            return false;
        }
        if matches!(
            comm.as_str(),
            "node" | "bun" | "deno" | "python" | "python3"
        ) {
            let low = self.command.to_ascii_lowercase();
            return AGENT_ARGS.iter().any(|pat| low.contains(pat));
        }
        true
    }

    fn is_long_lived_helper(&self) -> bool {
        let low = self.command.to_ascii_lowercase();
        HELPER_ARGS.iter().any(|pat| low.contains(pat))
    }
}

struct PsSnapshot {
    captured_at: f64,
    by_pid: HashMap<u32, PsProc>,
    children_by_ppid: HashMap<u32, Vec<PsProc>>,
}

impl PsSnapshot {
    fn capture() -> Option<Self> {
        let out = Command::new("/bin/ps")
            .args(["-eo", "pid=,ppid=,time=,etime=,rss=,command="])
            .output()
            .ok()?;
        let captured_at = now_unix_f64();
        if !out.status.success() {
            return None;
        }
        let mut snap = Self::from_extended_ps_output(&String::from_utf8_lossy(&out.stdout));
        snap.captured_at = captured_at;
        Some(snap)
    }

    #[cfg(test)]
    fn from_ps_output(text: &str) -> Self {
        let mut by_pid: HashMap<u32, PsProc> = HashMap::new();
        let mut children_by_ppid: HashMap<u32, Vec<PsProc>> = HashMap::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            let mut it = trimmed.splitn(3, char::is_whitespace);
            let Some(pid_s) = it.next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let rest = trimmed[pid_s.len()..].trim_start();
            let Some((ppid_s, cmd)) = rest.split_once(char::is_whitespace) else {
                continue;
            };
            let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.trim().parse::<u32>()) else {
                continue;
            };
            let proc = PsProc {
                pid,
                cpu_secs: None,
                etime_secs: None,
                rss_kb: 0,
                command: cmd.trim().to_string(),
            };
            by_pid.insert(pid, proc.clone());
            children_by_ppid.entry(ppid).or_default().push(proc);
        }
        Self {
            captured_at: 0.0,
            by_pid,
            children_by_ppid,
        }
    }

    fn from_extended_ps_output(text: &str) -> Self {
        let mut by_pid: HashMap<u32, PsProc> = HashMap::new();
        let mut children_by_ppid: HashMap<u32, Vec<PsProc>> = HashMap::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            let mut rest = trimmed;
            let mut fields: [&str; 5] = [""; 5];
            let mut ok = true;
            for slot in &mut fields {
                let Some((tok, tail)) = rest.split_once(char::is_whitespace) else {
                    ok = false;
                    break;
                };
                *slot = tok;
                rest = tail.trim_start();
            }
            if !ok || rest.is_empty() {
                continue;
            }
            let (Ok(pid), Ok(ppid)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>()) else {
                continue;
            };
            let cpu_secs = parse_ps_duration_secs(fields[2]);
            let etime_secs = parse_ps_duration_secs(fields[3]);
            let rss_kb = fields[4].parse::<u64>().unwrap_or(0);
            let proc = PsProc {
                pid,
                cpu_secs,
                etime_secs,
                rss_kb,
                command: rest.trim().to_string(),
            };
            by_pid.insert(pid, proc.clone());
            children_by_ppid.entry(ppid).or_default().push(proc);
        }
        Self {
            captured_at: 0.0,
            by_pid,
            children_by_ppid,
        }
    }

    fn has_shared_opencode_server(&self) -> bool {
        self.by_pid.values().any(|p| {
            let low = p.command.to_ascii_lowercase();
            low.contains("opencode") && low.contains("serve")
        })
    }

    fn tree_cpu_sample(&self, pane_pid: u32) -> Option<(f64, f64)> {
        let root = self.by_pid.get(&pane_pid)?;
        let start_offset = root.etime_secs?;
        let mut stack = vec![pane_pid];
        let mut visited = HashSet::new();
        let mut total_cpu = 0.0;
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if let Some(p) = self.by_pid.get(&cur) {
                total_cpu += p.cpu_secs.unwrap_or(0.0);
            }
            if let Some(kids) = self.children_by_ppid.get(&cur) {
                for child in kids {
                    stack.push(child.pid);
                }
            }
        }
        Some((total_cpu, start_offset))
    }

    fn tree_rss_bytes(&self, pane_pid: u32) -> u64 {
        let mut stack = vec![pane_pid];
        let mut visited = HashSet::new();
        let mut total_kb = 0u64;
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if let Some(p) = self.by_pid.get(&cur) {
                total_kb = total_kb.saturating_add(p.rss_kb);
            }
            if let Some(kids) = self.children_by_ppid.get(&cur) {
                for child in kids {
                    stack.push(child.pid);
                }
            }
        }
        total_kb.saturating_mul(1024)
    }

    fn pane_has_busy_descendant(&self, pane_pid: u32) -> bool {
        let mut stack = vec![pane_pid];
        let mut visited = HashSet::new();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            let Some(kids) = self.children_by_ppid.get(&cur) else {
                continue;
            };
            for child in kids {
                let is_direct_shell = cur == pane_pid
                    && matches!(
                        child.comm().as_str(),
                        "sh" | "zsh" | "bash" | "fish" | "dash"
                    );
                if child.is_agent_foreground() || is_direct_shell {
                    stack.push(child.pid);
                    continue;
                }
                if child.is_long_lived_helper() {
                    continue;
                }
                return true;
            }
        }
        false
    }
}

fn find_claude_history_by_prefix(ident: &str) -> Option<String> {
    if ident.len() < 6 {
        return None;
    }
    let projects_dir = corral_core::paths::home_dir().join(".claude/projects");
    let entries = std::fs::read_dir(&projects_dir).ok()?;
    for proj in entries.flatten() {
        let p = proj.path();
        if !p.is_dir() {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(&p) {
            for f in files.flatten() {
                let name = f.file_name();
                let s = name.to_string_lossy();
                if s.starts_with(ident) && s.ends_with(".jsonl") {
                    return Some(f.path().display().to_string());
                }
            }
        }
    }
    None
}

/// Checks Claude Code's JSONL transcript for uncompleted `<task-notification>` enqueues
/// or `moved to the background (ID: ...)` tool results without a later completion.
pub fn claude_transcript_has_pending_task(history_path: &Path) -> bool {
    const MAX_FULL: u64 = 8 * 1024 * 1024;
    const TAIL_BYTES: u64 = 256 * 1024;
    let Ok(mut file) = std::fs::File::open(history_path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let len = meta.len();
    if len > MAX_FULL {
        let _ = file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)));
    }
    let mut buf = String::new();
    if file.read_to_string(&mut buf).is_err() {
        return false;
    }
    let mut active_tasks: HashSet<String> = HashSet::new();
    for line in buf.lines() {
        if let Some(idx) = line.find("<task-id>") {
            let rest = &line[idx + "<task-id>".len()..];
            if let Some(end) = rest.find("</task-id>") {
                let tid = rest[..end].trim().to_string();
                if !tid.is_empty() {
                    if line.contains("\"operation\":\"enqueue\"")
                        || line.contains("\"operation\": \"enqueue\"")
                    {
                        active_tasks.insert(tid);
                        continue;
                    } else if line.contains("\"operation\":\"remove\"")
                        || line.contains("\"operation\": \"remove\"")
                    {
                        active_tasks.remove(&tid);
                        continue;
                    }
                }
            }
        }
        if let Some(idx) = line.find("moved to the background (ID: ") {
            let rest = &line[idx + "moved to the background (ID: ".len()..];
            if let Some(end) = rest.find(')') {
                let tid = rest[..end].trim().to_string();
                if !tid.is_empty() {
                    active_tasks.insert(tid);
                }
            }
        }
    }
    !active_tasks.is_empty()
}

fn append_retired_audit_log_to(path: &Path, rec: &RetiredAuditRecord<'_>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let line = serde_json::json!({
        "ts": rec.ts,
        "socket": rec.socket,
        "tmux_name": rec.tmux_name,
        "runtime": rec.runtime,
        "reason": rec.reason,
        "idle_secs": rec.idle_secs.round(),
        "pressure": rec.pressure,
        "status_tag": rec.status_tag,
        "created_at": rec.created_at,
        "session_activity": rec.session_activity,
        "history_active_at": rec.history_active_at,
    })
    .to_string();
    writeln!(f, "{line}")?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input(now: f64) -> HostedEvalInput {
        HostedEvalInput {
            socket: "corral-keepalive".to_string(),
            tmux_name: "corral-pi-11112222".to_string(),
            runtime_id: "pi".to_string(),
            ident: "11112222".to_string(),
            claimed_id: None,
            all_dead: false,
            created_at: now - 7200.0,
            session_activity: now - 5400.0,
            window_activity: now - 10.0,
            foreign_clients: 0,
            pane_pids: vec![100],
            is_viewed: false,
            is_leased: false,
            is_pinned: false,
            has_active_run: false,
            has_busy_attention: false,
            resumed_at: None,
            retired_at: None,
            shared_opencode_server: false,
            tree_busy: false,
            transcript_busy: false,
            cpu_delta_secs: None,
            cpu_window_secs: None,
            history: Some(vec![HistoryFact {
                status_tag: STATUS_DONE.to_string(),
                provisional: false,
                active_at: Some(now - 5400.0),
                history_path: Some("/tmp/hist.jsonl".to_string()),
            }]),
        }
    }

    #[test]
    fn evaluate_enforces_grace_resume_cooldown_status_tag_cpu_and_window_gating() {
        let now = 100_000.0;
        let idle = Some(3600.0);
        let floor = 1800.0;

        let ok_in = base_input(now);
        let v = evaluate_hosted_session(
            &ok_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(v.reclaim);
        assert_eq!(v.reason, "idle_expired");
        assert!(v.parked);

        let mut grace_in = base_input(now);
        grace_in.created_at = now - 600.0;
        let v = evaluate_hosted_session(
            &grace_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "grace");

        let mut resume_in = base_input(now);
        resume_in.resumed_at = Some(now - 300.0);
        let v = evaluate_hosted_session(
            &resume_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "resume_grace");

        let mut cool_in = base_input(now);
        cool_in.retired_at = Some(now - 900.0);
        let v = evaluate_hosted_session(
            &cool_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "cooldown");

        let mut pend_in = base_input(now);
        pend_in.history = Some(vec![HistoryFact {
            status_tag: STATUS_PENDING.to_string(),
            provisional: false,
            active_at: Some(now - 5400.0),
            history_path: None,
        }]);
        let v = evaluate_hosted_session(
            &pend_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "history_pending");

        let mut unk_in = base_input(now);
        unk_in.history = Some(vec![HistoryFact {
            status_tag: String::new(),
            provisional: false,
            active_at: Some(now - 5400.0),
            history_path: None,
        }]);
        let v = evaluate_hosted_session(
            &unk_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "history_unknown");

        let mut fresh_hist = base_input(now);
        fresh_hist.history = Some(vec![HistoryFact {
            status_tag: STATUS_DONE.to_string(),
            provisional: false,
            active_at: Some(now - 2400.0),
            history_path: None,
        }]);
        let v = evaluate_hosted_session(
            &fresh_hist,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "recent_activity");
        assert!(v.parked);

        let mut prov_in = base_input(now);
        prov_in.history = Some(vec![HistoryFact {
            status_tag: String::new(),
            provisional: true,
            active_at: None,
            history_path: None,
        }]);
        prov_in.window_activity = now - 60.0;
        let v = evaluate_hosted_session(
            &prov_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "floor");
        assert!(v.parked);

        let mut cpu_in = base_input(now);
        cpu_in.cpu_delta_secs = Some(2.5);
        let v = evaluate_hosted_session(
            &cpu_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "cpu_active");
        assert!(!v.parked);

        let mut oc_in = base_input(now);
        oc_in.runtime_id = "opencode".to_string();
        oc_in.shared_opencode_server = true;
        let v = evaluate_hosted_session(
            &oc_in,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v.reclaim);
        assert_eq!(v.reason, "opencode_shared_server");
    }

    #[test]
    fn resident_budget_counts_all_parked_and_breaks_ties_by_footprint() {
        let mk = |name: &str, idle_secs: f64| ParkedIdleCandidate {
            socket: "corral-keepalive".to_string(),
            tmux_name: name.to_string(),
            runtime_id: "pi".to_string(),
            idle_secs,
            pane_pids: vec![],
            status_tag: STATUS_DONE.to_string(),
            created_at: 1.0,
            session_activity: 1.0,
            history_active_at: Some(1.0),
        };

        let cands = vec![
            mk("s-oldest", 9000.0),
            mk("s-tie-small", 5000.0),
            mk("s-tie-huge", 5000.0),
            mk("s-newest-idle", 4000.0),
        ];
        let picked = select_idle_candidates(cands.clone(), 10, 8, |c| match c.tmux_name.as_str() {
            "s-tie-huge" => 900_000_000,
            "s-tie-small" => 10_000_000,
            _ => 50_000_000,
        });
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].tmux_name, "s-oldest");
        assert_eq!(picked[1].tmux_name, "s-tie-huge");

        let all = select_idle_candidates(cands, 10, 0, |_| 0);
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn ps_duration_and_cpu_delta_work() {
        assert_eq!(parse_ps_duration_secs("01:23.50"), Some(83.5));
        assert_eq!(parse_ps_duration_secs("02:01:05"), Some(7265.0));
        assert_eq!(parse_ps_duration_secs("1-00:00:10"), Some(86410.0));

        let prev = CpuSample {
            pane_pid: 42,
            start_offset: 100.0,
            cpu_seconds: 10.0,
            sampled_at: 1000.0,
        };
        let cur = CpuSample {
            pane_pid: 42,
            start_offset: 400.0,
            cpu_seconds: 12.5,
            sampled_at: 1300.0,
        };
        assert_eq!(cpu_delta(&prev, &cur), Some(2.5));

        let respawned = CpuSample {
            pane_pid: 42,
            start_offset: 50.0,
            cpu_seconds: 12.5,
            sampled_at: 1300.0,
        };
        assert_eq!(cpu_delta(&prev, &respawned), None);
    }

    #[test]
    fn protected_keys_include_pinned_sessions_groups_and_working_waiting_attention() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-reclaim-prot-{nanos}"));
        let layout_db = dir.join("sidebar-layout.sqlite3");
        let attention_db = dir.join("session-attention.sqlite3");

        let store = corral_core::layout::LayoutStore::new(layout_db.clone());
        store.toggle_pin_session("claude:pin11111-aaaa").unwrap();
        let s = store
            .set_split_group(
                "/tmp",
                &["codex:grp11111".into(), "pi:grp22222".into()],
                Some("codex:grp11111"),
            )
            .unwrap();
        store.toggle_pin_group(&s.groups[0].group_id).unwrap();

        let conn = Connection::open(&attention_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_attention (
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
            INSERT INTO session_attention VALUES('antigravity','work1234-uuid','working',NULL,NULL,NULL,100,'history',100);
            INSERT INTO session_attention VALUES('cursor','wait5678-uuid','waiting',NULL,'tok',NULL,100,'history',100);
            INSERT INTO session_attention VALUES('codex','idle9999-uuid','idle',NULL,NULL,NULL,100,'history',100);",
        )
        .unwrap();
        drop(conn);

        let (pinned, busy) = load_protected_session_keys(&layout_db, &attention_db);
        assert!(pinned
            .iter()
            .any(|k| key_matches_hosted(k, "claude", "pin11111", None)));
        assert!(pinned
            .iter()
            .any(|k| key_matches_hosted(k, "codex", "grp11111", None)));
        assert!(pinned
            .iter()
            .any(|k| key_matches_hosted(k, "pi", "grp22222", None)));
        assert!(busy
            .iter()
            .any(|k| key_matches_hosted(k, "antigravity", "work1234", None)));
        assert!(busy
            .iter()
            .any(|k| key_matches_hosted(k, "cursor", "wait5678", None)));
        assert!(!busy
            .iter()
            .any(|k| key_matches_hosted(k, "codex", "idle9999", None)));

        assert!(key_matches_hosted(
            "pi:01a2470f-0de3-7720-9ea6-709500b523ab",
            "pi",
            "e1851c2e",
            Some("01a2470f-0de3-7720-9ea6-709500b523ab")
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_leases_busycheck_claude_transcript_and_pressure_hysteresis_work() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-reclaim-ext-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let leases_db = dir.join("host-leases.sqlite3");
        let conn = Connection::open(&leases_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE host_leases (
                owner TEXT NOT NULL,
                lease_id TEXT NOT NULL,
                keepalive_name TEXT NOT NULL,
                pid INTEGER NOT NULL,
                acquired_at REAL NOT NULL,
                expires_at REAL NOT NULL,
                PRIMARY KEY (owner, lease_id)
            );
            INSERT INTO host_leases VALUES('workflow','l1','corral-claude-active1',123,100.0,9999999999.0);
            INSERT INTO host_leases VALUES('workflow','l2','corral-claude-expired',123,100.0,50.0);",
        )
        .unwrap();
        drop(conn);
        let leased = load_leased_tmux_names_from(&leases_db, 1000.0);
        assert!(leased.contains("corral-claude-active1"));
        assert!(!leased.contains("corral-claude-expired"));

        let ps_idle_with_mcp = PsSnapshot::from_ps_output(
            "100 1 claude --dangerously-skip-permissions\n\
             101 100 node /usr/local/bin/mcp-server-memory\n",
        );
        assert!(!ps_idle_with_mcp.pane_has_busy_descendant(100));

        let ps_busy_build = PsSnapshot::from_ps_output(
            "100 1 claude --dangerously-skip-permissions\n\
             101 100 node /usr/local/bin/mcp-server-memory\n\
             102 100 cargo test --workspace\n",
        );
        assert!(ps_busy_build.pane_has_busy_descendant(100));

        let hist = dir.join("claude.jsonl");
        std::fs::write(
            &hist,
            "{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"<task-id>t1</task-id>\"}\n",
        )
        .unwrap();
        assert!(claude_transcript_has_pending_task(&hist));
        std::fs::write(
            &hist,
            "{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"<task-id>t1</task-id>\"}\n\
             {\"type\":\"queue-operation\",\"operation\":\"remove\",\"content\":\"<task-id>t1</task-id>\"}\n",
        )
        .unwrap();
        assert!(!claude_transcript_has_pending_task(&hist));

        let s0 = PressureState::default();
        let s1 = advance_pressure_state(&s0, true, 1000.0);
        assert!(!s1.armed);
        let s2 = advance_pressure_state(&s1, true, 1065.0);
        assert!(s2.armed);
        let s3 = advance_pressure_state(&s2, false, 1100.0);
        assert!(s3.armed);
        let s4 = advance_pressure_state(&s3, false, 1710.0);
        assert!(!s4.armed);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn classify_protects_active_viewers_and_flags_dead_or_expired() {
        let mut protected = HashSet::new();
        protected.insert("corral-codex-busy".to_string());

        assert_eq!(
            classify_candidate(
                "corral-codex-busy",
                true,
                100.0,
                9999.0,
                &protected,
                Some(60.0)
            ),
            None
        );
        assert_eq!(
            classify_candidate("corral-codex-dead", true, 9990.0, 9999.0, &protected, None),
            Some("pane_dead")
        );
        assert_eq!(
            classify_candidate(
                "corral-codex-old",
                false,
                100.0,
                9999.0,
                &protected,
                Some(600.0)
            ),
            Some("idle_expired")
        );
        assert_eq!(
            classify_candidate(
                "corral-codex-fresh",
                false,
                9900.0,
                9999.0,
                &protected,
                Some(600.0)
            ),
            None
        );
    }

    #[test]
    fn antigravity_idle_cpu_keepalive_and_provisional_empty_sessions_reclaim_cleanly() {
        let now = 200_000.0;
        let idle = Some(3600.0);
        let floor = 1800.0;

        // 1. Idle `agy` burns ~1.1s CPU per 300s pass from embedded LSP + 6-min quota refresh.
        // Over a 300s window (`effective_cpu_tolerance_secs = 2.1s`), it must NOT trip `cpu_active`.
        let mut agy_idle = base_input(now);
        agy_idle.runtime_id = "antigravity".to_string();
        agy_idle.tmux_name = "corral-antigravity-ddb0fce7".to_string();
        agy_idle.cpu_delta_secs = Some(1.15);
        agy_idle.cpu_window_secs = Some(300.0);
        let v = evaluate_hosted_session(
            &agy_idle,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(v.reclaim, "idle agy background CPU should be reclaimable");
        assert_eq!(v.reason, "idle_expired");
        assert!(v.parked);

        // Genuinely active CPU work (> 2.1s over 300s) MUST still be protected as `cpu_active`.
        let mut agy_busy = agy_idle.clone();
        agy_busy.cpu_delta_secs = Some(2.6);
        let v_busy = evaluate_hosted_session(
            &agy_busy,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(!v_busy.reclaim);
        assert_eq!(v_busy.reason, "cpu_active");

        // 2. Real scanner provisional card (`time_source == "provisional"`, `event_time: Some(...)`,
        // `status_tag == "⏳待回复"`, `path == ""`, `size_bytes == 0`) on a continuously-repainting
        // runtime (`antigravity`, `window_activity == now - 1.0`) must be recognized as `provisional`
        // and retire once idle >= 60m without being blocked by `history_pending` or `window_activity`.
        let mut snap = SidebarSnapshot {
            version: 1,
            order: vec!["antigravity:f4513904".to_string()],
            sessions: BTreeMap::new(),
        };
        let prov_sess = SnapshotSession {
            source: "antigravity".to_string(),
            id: "f4513904".to_string(),
            short_id: "f4513904".to_string(),
            keepalive_name: Some("corral-antigravity-f4513904".to_string()),
            path: String::new(),
            cwd: "/tmp".to_string(),
            cwd_display: "/tmp".to_string(),
            mtime: now - 5400.0,
            display_time: "just now".to_string(),
            time_source: "provisional".to_string(),
            event_time: Some(now - 5400.0),
            file_mtime: now - 5400.0,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title: "Antigravity · 新会话".to_string(),
            status_tag: STATUS_PENDING.to_string(),
            live: true,
            pid: Some(21420),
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
        };
        snap.sessions
            .insert("antigravity".to_string(), vec![prov_sess]);

        let matched = match_snapshot_history(
            &snap,
            "corral-antigravity-f4513904",
            "antigravity",
            "f4513904",
            None,
        );
        assert_eq!(matched.len(), 1);
        assert!(
            matched[0].provisional,
            "scanner provisional card must be flagged provisional"
        );

        let mut prov_agy = base_input(now);
        prov_agy.runtime_id = "antigravity".to_string();
        prov_agy.tmux_name = "corral-antigravity-f4513904".to_string();
        prov_agy.ident = "f4513904".to_string();
        prov_agy.window_activity = now - 1.0; // continuously repainting TUI
        prov_agy.history = Some(matched);
        let vp = evaluate_hosted_session(
            &prov_agy,
            now,
            idle,
            floor,
            GRACE_SECONDS,
            RESUME_GRACE_SECONDS,
            COOLDOWN_SECONDS,
        );
        assert!(
            vp.reclaim,
            "expired empty provisional agy pane must reclaim"
        );
        assert!(vp.provisional_only);
        assert!(
            !vp.parked,
            "expired empty provisional pane must not consume resident budget"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_tmux_session_and_reap_terminates_sighup_ignoring_pane_processes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket = format!("corral-test-reap-{}-{nanos}", std::process::id());
        let sess = "corral-antigravity-sighup01";

        let spawned = Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "new-session",
                "-d",
                "-s",
                sess,
                "/bin/sh",
                "-c",
                "trap '' HUP; sleep 60",
            ])
            .status()
            .is_ok_and(|st| st.success());
        if !spawned {
            return;
        }

        let pids = corral_core::scanner::query_tmux_session_pane_pids(&socket, sess);
        assert_eq!(pids.len(), 1);
        let stubborn_pid = pids[0];

        assert!(corral_core::scanner::kill_tmux_session_and_reap(
            &socket, sess
        ));
        let still_alive = pid_is_alive(stubborn_pid as i64, &mut HashMap::new());
        let _ = Command::new(tmux_bin())
            .args(["-L", &socket, "kill-server"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        assert!(
            !still_alive,
            "SIGHUP-ignoring pane process {stubborn_pid} must be reaped when tmux session closes"
        );
    }
}
