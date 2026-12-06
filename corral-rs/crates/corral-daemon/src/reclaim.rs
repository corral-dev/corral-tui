//! Pure-Rust hosted tmux session orphan & dead-pane reclaimer.
//!
//! Safely cleans up dead (`pane_dead == 1`) or expired idle hosted panes on
//! `corral-keepalive` / `pickup-keepalive` while strictly protecting any pane
//! with an active viewer in `host-viewers.sqlite3` or an unsettled A2A run in
//! `runs.sqlite3`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use corral_core::attention::now_unix_f64;
use corral_core::control::load_active_runs_from;
use corral_core::paths::{cache_dir, control_root, KEEPALIVE_SOCKET, LEGACY_KEEPALIVE_SOCKET};
use corral_core::scanner::parse_hosted_session_name;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug)]
pub struct ReclaimConfig {
    pub control_root: PathBuf,
    pub host_viewers_db: PathBuf,
    pub layout_db: PathBuf,
    pub attention_db: PathBuf,
    /// Optional idle threshold in seconds for non-dead unviewed panes (`None` = dead panes only).
    pub max_idle_secs: Option<f64>,
    pub dry_run: bool,
}

impl Default for ReclaimConfig {
    fn default() -> Self {
        Self {
            control_root: control_root(),
            host_viewers_db: cache_dir().join("host-viewers.sqlite3"),
            layout_db: cache_dir().join("sidebar-layout.sqlite3"),
            attention_db: corral_core::paths::attention_db_path(),
            max_idle_secs: reclaim_enabled_from_env().then_some(3600.0),
            dry_run: false,
        }
    }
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
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReclaimReport {
    pub inspected: usize,
    pub protected: usize,
    pub candidates: Vec<ReclaimCandidate>,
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

fn pid_is_alive(pid: i64, cache: &mut std::collections::HashMap<i64, bool>) -> bool {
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
    let mut pid_cache = std::collections::HashMap::new();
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

pub const RESIDENT_BUDGET: usize = 8;
pub const PRESSURE_RESIDENT_BUDGET: usize = 0;
pub const PRESSURE_SAMPLES: u32 = 2;
pub const PRESSURE_SAMPLE_GAP_SECS: f64 = 60.0;
pub const PRESSURE_DISARM_SECS: f64 = 600.0;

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
}

pub fn advance_pressure_state(prev: &PressureState, raw: bool, now: f64) -> PressureState {
    let mut next = prev.clone();
    next.updated_at = now;
    if raw {
        next.false_since = None;
        if prev.armed {
            next.true_count = PRESSURE_SAMPLES;
            next.last_true_at = Some(now);
        } else {
            let count = prev.true_count.saturating_add(1);
            let first = prev.first_true_at.unwrap_or(now);
            next.first_true_at = Some(first);
            next.last_true_at = Some(now);
            next.true_count = count;
            if count >= PRESSURE_SAMPLES && (now - first) >= PRESSURE_SAMPLE_GAP_SECS {
                next.armed = true;
            }
        }
    } else if prev.armed {
        let false_since = prev.false_since.unwrap_or(now);
        next.false_since = Some(false_since);
        if (now - false_since) >= PRESSURE_DISARM_SECS {
            next.armed = false;
            next.true_count = 0;
            next.first_true_at = None;
            next.last_true_at = None;
            next.false_since = None;
        }
    } else {
        next.true_count = 0;
        next.first_true_at = None;
        next.last_true_at = None;
        next.false_since = None;
    }
    next
}

fn probe_raw_memory_pressure() -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
        {
            if let Ok(level) = String::from_utf8_lossy(&out.stdout).trim().parse::<u32>() {
                return level >= 2;
            }
        }
    }
    false
}

fn load_pressure_state(path: &Path) -> PressureState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("pressure_state").cloned())
        .and_then(|ps| serde_json::from_value::<PressureState>(ps).ok())
        .unwrap_or_default()
}

fn load_protected_session_keys(layout_db: &Path, attention_db: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    let layout = corral_core::layout::LayoutStore::new(layout_db.to_path_buf()).read_snapshot();
    for k in layout.pinned_sessions.keys() {
        keys.insert(k.clone());
    }
    for g in &layout.groups {
        let group_pinned = g.pinned_at.is_some()
            || g.members
                .iter()
                .any(|m| layout.pinned_sessions.contains_key(m));
        if group_pinned {
            for m in &g.members {
                keys.insert(m.clone());
            }
        }
    }
    for (k, row) in corral_core::attention::load_attention_map(attention_db) {
        if matches!(row.phase.as_str(), "working" | "waiting") {
            keys.insert(k);
        }
    }
    keys
}

pub fn reclaim_hosted_sessions(cfg: &ReclaimConfig) -> Result<ReclaimReport> {
    reclaim_hosted_sessions_with_pressure(cfg, None)
}

pub fn reclaim_hosted_sessions_with_pressure(
    cfg: &ReclaimConfig,
    pass_state_path: Option<&Path>,
) -> Result<ReclaimReport> {
    if !reclaim_enabled_from_env() {
        return Ok(ReclaimReport {
            inspected: 0,
            protected: 0,
            candidates: Vec::new(),
            dry_run: cfg.dry_run,
        });
    }
    let active_runs = load_active_runs_from(&cfg.control_root);
    let now = now_unix_f64();
    let mut protected_names = load_active_viewer_sessions(&cfg.host_viewers_db, now);
    protected_names.extend(load_leased_tmux_names());
    let protected_keys = load_protected_session_keys(&cfg.layout_db, &cfg.attention_db);
    let claim_lookup = HostedClaimLookup::load();
    let ps_table = PsSnapshot::capture();

    let prev_pressure = pass_state_path.map(load_pressure_state).unwrap_or_default();
    let next_pressure = advance_pressure_state(&prev_pressure, probe_raw_memory_pressure(), now);
    let resident_budget = if next_pressure.armed {
        PRESSURE_RESIDENT_BUDGET
    } else if pass_state_path.is_some() {
        RESIDENT_BUDGET
    } else {
        0
    };

    let sockets = match corral_core::paths::corral_env("TMUX_SOCKET") {
        Some(explicit) => vec![explicit],
        None => vec![
            KEEPALIVE_SOCKET.to_string(),
            LEGACY_KEEPALIVE_SOCKET.to_string(),
        ],
    };

    let mut inspected = 0usize;
    let mut protected = 0usize;
    let mut candidates = Vec::new();
    let mut parked_idle_candidates: Vec<(String, String, f64)> = Vec::new();

    for socket in sockets {
        let Ok(out) = Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{pane_dead}\t#{session_activity}\t#{session_attached}\t#{pane_pid}",
            ])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        // Aggregate per session: `(all_dead, latest_activity, attached, pane_pids)`.
        let mut by_session: std::collections::BTreeMap<String, (bool, f64, bool, Vec<u32>)> =
            Default::default();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.splitn(5, '\t');
            let name = parts.next().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let pane_dead = parts.next().unwrap_or("0").trim() == "1";
            let activity_ts = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            let attached = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
                > 0;
            let pane_pid = parts
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|&p| p > 0);
            let entry = by_session.entry(name.to_string()).or_insert((
                true,
                activity_ts,
                false,
                Vec::new(),
            ));
            entry.0 &= pane_dead;
            if activity_ts > entry.1 {
                entry.1 = activity_ts;
            }
            entry.2 |= attached;
            if let Some(p) = pane_pid {
                entry.3.push(p);
            }
        }

        for (name, (all_dead, activity_ts, attached, pane_pids)) in by_session {
            let Some((rt, ident)) = parse_hosted_session_name(&name) else {
                continue;
            };
            inspected += 1;

            let claimed_id = claim_lookup.resolve_session_id(&rt, &ident);
            let has_active_run = active_runs.iter().any(|(rkey, run)| {
                run.is_actively_executing()
                    && key_matches_hosted(rkey, &rt, &ident, claimed_id.as_deref())
            });
            let has_protected_state = protected_keys
                .iter()
                .any(|pkey| key_matches_hosted(pkey, &rt, &ident, claimed_id.as_deref()));
            if attached || has_active_run || has_protected_state {
                protected_names.insert(name.clone());
            }

            if protected_names.contains(&name) {
                protected += 1;
                continue;
            }

            if !all_dead {
                // Busycheck signal 1: fail-closed if `ps` unavailable or non-helper descendants exist.
                let tree_busy = match ps_table.as_ref() {
                    None => true,
                    Some(ps) => pane_pids.iter().any(|&p| ps.pane_has_busy_descendant(p)),
                };
                // Busycheck signal 2: Claude pending `<task-notification>` / background task in transcript.
                let transcript_busy = rt == "claude"
                    && claim_lookup
                        .resolve_history_path(&rt, &ident)
                        .or_else(|| find_claude_history_by_prefix(&ident))
                        .is_some_and(|hp| claude_transcript_has_pending_task(Path::new(&hp)));
                if tree_busy || transcript_busy {
                    protected_names.insert(name.clone());
                    protected += 1;
                    continue;
                }
            }

            if let Some(reason) = classify_candidate(
                &name,
                all_dead,
                activity_ts,
                now,
                &protected_names,
                cfg.max_idle_secs,
            ) {
                if reason == "idle_expired" && resident_budget > 0 {
                    parked_idle_candidates.push((socket.clone(), name, activity_ts));
                } else {
                    let killed = perform_retired_kill(&socket, &name, reason, now, cfg.dry_run);
                    candidates.push(ReclaimCandidate {
                        socket: socket.clone(),
                        tmux_name: name,
                        reason: reason.to_string(),
                        killed,
                    });
                }
            }
        }
    }

    // Apply resident holdback budget: keep the `resident_budget` newest parked idle sessions.
    if parked_idle_candidates.len() > resident_budget {
        parked_idle_candidates.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        for (socket, name, _act) in parked_idle_candidates.into_iter().skip(resident_budget) {
            let killed = perform_retired_kill(&socket, &name, "idle_expired", now, cfg.dry_run);
            candidates.push(ReclaimCandidate {
                socket,
                tmux_name: name,
                reason: "idle_expired".to_string(),
                killed,
            });
        }
    }

    let report = ReclaimReport {
        inspected,
        protected,
        candidates,
        dry_run: cfg.dry_run,
    };
    if let Some(path) = pass_state_path {
        let _ = write_reclaim_pass_state_with_pressure(path, &report, Some(&next_pressure));
    }
    Ok(report)
}

fn perform_retired_kill(socket: &str, name: &str, reason: &str, now: f64, dry_run: bool) -> bool {
    if dry_run {
        return false;
    }
    if append_retired_audit_log(socket, name, reason, now).is_ok() {
        Command::new(tmux_bin())
            .args(["-L", socket, "kill-session", "-t", name])
            .status()
            .is_ok_and(|s| s.success())
    } else {
        false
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
        "reclaimed_count": report.candidates.iter().filter(|c| c.killed).count(),
        "dry_run": report.dry_run,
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
];

#[derive(Clone, Debug)]
struct PsProc {
    pid: u32,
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
    children_by_ppid: std::collections::HashMap<u32, Vec<PsProc>>,
}

impl PsSnapshot {
    fn capture() -> Option<Self> {
        let out = Command::new("/bin/ps")
            .args(["-eo", "pid=,ppid=,command="])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(Self::from_ps_output(&String::from_utf8_lossy(&out.stdout)))
    }

    fn from_ps_output(text: &str) -> Self {
        let mut children_by_ppid: std::collections::HashMap<u32, Vec<PsProc>> = Default::default();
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
            children_by_ppid.entry(ppid).or_default().push(PsProc {
                pid,
                command: cmd.trim().to_string(),
            });
        }
        Self { children_by_ppid }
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
    use std::io::{Read, Seek, SeekFrom};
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

fn append_retired_audit_log(socket: &str, tmux_name: &str, reason: &str, ts: f64) -> Result<()> {
    use std::io::Write;
    let path = corral_core::paths::retired_sessions_log_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let line = serde_json::json!({
        "ts": ts,
        "socket": socket,
        "tmux_name": tmux_name,
        "reason": reason,
    })
    .to_string();
    writeln!(f, "{line}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

        // Populate working & waiting rows in attention DB using canonical schema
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

        let keys = load_protected_session_keys(&layout_db, &attention_db);
        assert!(keys
            .iter()
            .any(|k| key_matches_hosted(k, "claude", "pin11111", None)));
        assert!(keys
            .iter()
            .any(|k| key_matches_hosted(k, "codex", "grp11111", None)));
        assert!(keys
            .iter()
            .any(|k| key_matches_hosted(k, "pi", "grp22222", None)));
        assert!(keys
            .iter()
            .any(|k| key_matches_hosted(k, "antigravity", "work1234", None)));
        assert!(keys
            .iter()
            .any(|k| key_matches_hosted(k, "cursor", "wait5678", None)));
        assert!(!keys
            .iter()
            .any(|k| key_matches_hosted(k, "codex", "idle9999", None)));

        // Claim-backed random 8-hex tmux ident matches full canonical UUID key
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

        // 1. host_leases uses keepalive_name column (not session_key)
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

        // 2. busycheck distinguishes long-lived MCP helpers from active background tasks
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

        // 3. Claude pending <task-notification> detection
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

        // 4. Pressure hysteresis: 2 consecutive true samples >= 60s apart arm, 600s false disarms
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
}
