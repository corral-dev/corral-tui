//! Control-plane integration over `seshctl-core`:
//! - Strictly read-only observation of unsettled delegated runs in Corral's `runs.sqlite3`.
//! - Host-bound `ServerBinding` `TmuxBackend` sharing Corral's cross-process pane lock.
//! - Single-source-of-truth runtime discovery and launch/resume argv planning.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::paths::{control_root, pane_lock_path, socket_for_session_name};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedRunInfo {
    pub run_id: String,
    pub session_ref: String,
    pub execution: String,
    pub delivery: String,
    pub has_questions: bool,
    pub actor: String,
    #[serde(default)]
    pub supervisor_alive: bool,
}

impl DelegatedRunInfo {
    /// Returns `true` only when this delegated run is genuinely active on the target
    /// session (running / starting / waiting_input / has_questions) and NOT merely queued.
    pub fn is_actively_executing(&self) -> bool {
        if self.execution == "queued" {
            return false;
        }
        self.has_questions
            || matches!(
                self.execution.as_str(),
                "running" | "starting" | "waiting_input"
            )
    }

    pub fn badge_label(&self) -> &'static str {
        if self.has_questions || self.execution == "waiting_input" {
            "A2A waiting"
        } else if self.execution == "queued" {
            "A2A queued"
        } else {
            "A2A running"
        }
    }

    fn priority(&self) -> u8 {
        if self.has_questions || self.execution == "waiting_input" {
            3
        } else if self.execution == "running" || self.execution == "starting" {
            2
        } else {
            1
        }
    }
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` checks existence without delivering a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Maximum age (seconds) an unsupervised unsettled run is still considered fresh
/// before being ignored as orphaned/abandoned so stale rows in `runs.sqlite3` never
/// permanently poison session status dots or reclaim protection.
const UNSUPERVISED_RUN_GRACE_SECS: f64 = 120.0;

fn runs_db_fingerprint_for(dir: &Path) -> (u128, u64, u128, u64) {
    let meta_pair = |name: &str| -> (u128, u64) {
        let Ok(m) = std::fs::metadata(dir.join(name)) else {
            return (0, 0);
        };
        let nanos = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        (nanos, m.len())
    };
    let (db_m, db_l) = meta_pair("runs.sqlite3");
    let (wal_m, wal_l) = meta_pair("runs.sqlite3-wal");
    (db_m, db_l, wal_m, wal_l)
}

/// Fast metadata fingerprint for `runs.sqlite3` (+ WAL).
pub fn runs_db_fingerprint() -> u64 {
    let (db_m, db_l, wal_m, wal_l) = runs_db_fingerprint_for(&control_root());
    (db_m as u64)
        ^ db_l.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (wal_m as u64).rotate_left(17)
        ^ wal_l.wrapping_mul(0xbf58_476d_1ce4_e5b9)
}

#[derive(Clone, Debug)]
struct CachedUnsettledRun {
    run_id: String,
    session_ref: String,
    execution: String,
    delivery: String,
    has_questions: bool,
    actor: String,
    updated_at: f64,
}

#[derive(Clone, Debug)]
struct CachedRunsSnapshot {
    sig: (u128, u64, u128, u64),
    runs: Vec<CachedUnsettledRun>,
    supervisor_pids: HashMap<String, u32>,
}

static RUNS_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedRunsSnapshot>>> = OnceLock::new();

fn load_raw_supervisor_pids(root: &Path) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    let db_path = root.join("runs.sqlite3");
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return map;
    };
    let Ok(mut stmt) = conn.prepare("SELECT run_id, pid FROM supervisors") else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
        for (run_id, pid) in rows.flatten() {
            if pid > 0 {
                map.insert(run_id, pid as u32);
            }
        }
    }
    map
}

/// Loads unsettled delegated runs indexed by `session_ref` (`runtime:id`).
/// Never creates or mutates `runs.sqlite3`.
pub fn load_active_runs() -> HashMap<String, DelegatedRunInfo> {
    load_active_runs_from(&control_root())
}

pub fn load_active_runs_from(root: &Path) -> HashMap<String, DelegatedRunInfo> {
    let mut map: HashMap<String, DelegatedRunInfo> = HashMap::new();
    let db_path = root.join("runs.sqlite3");
    if !db_path.is_file() {
        return map;
    }
    let sig = runs_db_fingerprint_for(root);
    let cache = RUNS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(root).filter(|c| c.sig == sig).cloned()
    };

    let snapshot = match cached {
        Some(hit) => hit,
        None => {
            let Ok(store) = seshctl_core::store::RunStore::new(
                Some(root.to_path_buf()),
                Some("default"),
                Some("corral-supervisor"),
            ) else {
                return map;
            };
            if !store.exists() {
                return map;
            }
            let Ok(runs) = store.unsettled() else {
                return map;
            };
            let mut parsed = Vec::with_capacity(runs.len());
            for run in runs {
                let Some(session_ref) = run
                    .get("session_ref")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };
                let run_id = run
                    .get("run_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let updated_at = run
                    .get("updated_at")
                    .or_else(|| run.get("created_at"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                parsed.push(CachedUnsettledRun {
                    run_id,
                    session_ref: session_ref.to_string(),
                    execution: run
                        .get("execution")
                        .and_then(|v| v.as_str())
                        .unwrap_or("running")
                        .to_string(),
                    delivery: run
                        .get("delivery")
                        .and_then(|v| v.as_str())
                        .unwrap_or("accepted")
                        .to_string(),
                    has_questions: run
                        .get("questions")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| !arr.is_empty()),
                    actor: run
                        .get("actor")
                        .and_then(|v| v.as_str())
                        .unwrap_or("local-user")
                        .to_string(),
                    updated_at,
                });
            }
            let supervisor_pids = load_raw_supervisor_pids(root);
            let fresh = CachedRunsSnapshot {
                sig,
                runs: parsed,
                supervisor_pids,
            };
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= 8 && !guard.contains_key(root) {
                guard.clear();
            }
            guard.insert(root.to_path_buf(), fresh.clone());
            fresh
        }
    };

    let now = crate::attention::now_unix_f64();
    for run in &snapshot.runs {
        let supervisor_alive = snapshot
            .supervisor_pids
            .get(&run.run_id)
            .is_some_and(|&pid| pid_is_alive(pid));
        // Drop orphaned/abandoned runs that have no live supervisor and are past the grace window.
        if !supervisor_alive
            && (run.updated_at <= 0.0 || (now - run.updated_at) > UNSUPERVISED_RUN_GRACE_SECS)
        {
            continue;
        }
        let info = DelegatedRunInfo {
            run_id: run.run_id.clone(),
            session_ref: run.session_ref.clone(),
            execution: run.execution.clone(),
            delivery: run.delivery.clone(),
            has_questions: run.has_questions,
            actor: run.actor.clone(),
            supervisor_alive,
        };
        let replace = map
            .get(&run.session_ref)
            .is_none_or(|prev| info.priority() >= prev.priority());
        if replace {
            map.insert(run.session_ref.clone(), info);
        }
    }
    map
}

/// Host-bound `seshctl_core::terminal::TmuxBackend` targeting Corral's existing keepalive
/// server without adopting or mutating unowned panes.
pub fn bound_asc_backend(tmux_name: &str) -> seshctl_core::terminal::TmuxBackend {
    let socket = socket_for_session_name(tmux_name);
    let mut binding = seshctl_core::terminal::ServerBinding::new(socket);
    binding.call_timeout_secs = 1.5;
    binding.lock_path = Some(Arc::new(pane_lock_path));
    seshctl_core::terminal::TmuxBackend::new(control_root(), "corral", Some(binding))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDescriptor {
    pub id: String,
    pub name: String,
    pub available: bool,
}

fn runtime_display_name(id: &str) -> &'static str {
    match id {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "antigravity" => "Antigravity",
        "kimi" => "Kimi",
        _ => "Agent",
    }
}

fn find_in_path(bin: &str) -> bool {
    crate::shell_env::which(bin).is_some()
}

fn runtime_binary_available(id: &str) -> bool {
    match id {
        "claude" => find_in_path("claude"),
        "codex" => find_in_path("codex"),
        "cursor" => find_in_path("cursor-agent") || find_in_path("agent"),
        "opencode" => find_in_path("opencode"),
        "pi" => find_in_path("pi"),
        "antigravity" => find_in_path("agy") || find_in_path("antigravity"),
        _ => find_in_path(id),
    }
}

/// Returns the ordered list of agent runtimes with display names and live availability,
/// matching the wire schema expected by `Corral.app` (`hello.runtimes` and `runtimes.list`).
pub fn list_runtime_descriptors() -> Vec<RuntimeDescriptor> {
    let mut by_id: HashMap<String, bool> = seshctl_core::runtime::describe_runtimes()
        .into_iter()
        .map(|rt| {
            let avail = rt.available || runtime_binary_available(&rt.id);
            (rt.id, avail)
        })
        .collect();
    // Kimi is dormant per product boundary: never expose in user-facing descriptor lists.
    by_id.remove("kimi");

    let preferred_order = ["claude", "codex", "cursor", "opencode", "pi", "antigravity"];
    let mut out = Vec::new();
    for id in preferred_order {
        if let Some(avail) = by_id.remove(id) {
            out.push(RuntimeDescriptor {
                id: id.to_string(),
                name: runtime_display_name(id).to_string(),
                available: avail,
            });
        }
    }
    let mut extras: Vec<_> = by_id.into_iter().collect();
    extras.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, avail) in extras {
        let name = id.clone();
        out.push(RuntimeDescriptor {
            id,
            name,
            available: avail,
        });
    }
    out
}

pub fn detect_installed_runtimes() -> HashMap<String, bool> {
    list_runtime_descriptors()
        .into_iter()
        .map(|rt| (rt.id, rt.available))
        .collect()
}

const CLAUDE_ASK_USER_HOOK_SETTINGS: &str = r#"{"hooks":{"PreToolUse":[{"matcher":"AskUserQuestion","hooks":[{"type":"command","command":"true"}]}]}}"#;

fn enrich_runtime_argv(runtime: &str, mut argv: Vec<String>) -> Vec<String> {
    if argv.is_empty() {
        return argv;
    }
    match runtime {
        "codex" if !argv.iter().any(|a| a == "--no-daemon") => {
            let insert_at = if argv
                .get(1)
                .is_some_and(|a| matches!(a.as_str(), "resume" | "fork"))
            {
                2
            } else {
                1
            };
            argv.insert(insert_at.min(argv.len()), "--no-daemon".to_string());
        }
        "claude"
            if !argv
                .iter()
                .any(|a| a == "--settings" || a.starts_with("--settings=")) =>
        {
            argv.push("--settings".to_string());
            argv.push(CLAUDE_ASK_USER_HOOK_SETTINGS.to_string());
        }
        _ => {}
    }
    argv
}

/// Follows a `superseded_by` continuation chain to the latest session ID in `sessions`
/// (with cycle detection so malformed chains fall back safely to `session_id`).
pub fn resolve_continuation_id(
    session_id: &str,
    sessions: &[crate::snapshot::SnapshotSession],
) -> String {
    let mut current = session_id.to_string();
    let mut seen = std::collections::HashSet::new();
    seen.insert(current.clone());
    while let Some(next) = sessions
        .iter()
        .find(|s| s.id == current)
        .and_then(|s| s.superseded_by.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !seen.insert(next.to_string()) {
            break;
        }
        if !sessions.iter().any(|s| s.id == next) {
            break;
        }
        current = next.to_string();
    }
    current
}

pub fn build_create_argv(runtime: &str, cwd: &str) -> Option<Vec<String>> {
    if runtime == "kimi" {
        return find_in_path("kimi").then(|| vec!["kimi".to_string()]);
    }
    let abs_cwd = Path::new(cwd).is_absolute().then_some(cwd);
    seshctl_core::runtime::build_create_plan(
        runtime,
        abs_cwd,
        &seshctl_core::runtime::CreatePlanOptions {
            auto_approve: true,
            ..Default::default()
        },
    )
    .ok()
    .map(|p| enrich_runtime_argv(runtime, p.argv))
}

pub fn build_resume_argv(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
) -> Option<Vec<String>> {
    if runtime == "kimi" {
        if !find_in_path("kimi") {
            return None;
        }
        return Some(if !session_id.is_empty() {
            vec![
                "kimi".to_string(),
                "--auto".to_string(),
                "-S".to_string(),
                session_id.to_string(),
            ]
        } else {
            vec!["kimi".to_string(), "--auto".to_string()]
        });
    }
    let abs_cwd = Path::new(cwd).is_absolute().then_some(cwd);
    seshctl_core::runtime::build_resume_plan(
        runtime,
        &seshctl_core::runtime::ResumeSessionMapping {
            id: (!session_id.is_empty()).then_some(session_id),
            path: (!session_path.is_empty()).then_some(session_path),
            cwd: abs_cwd,
        },
        &seshctl_core::runtime::ResumePlanOptions {
            auto_approve: true,
            ..Default::default()
        },
    )
    .ok()
    .map(|p| enrich_runtime_argv(runtime, p.argv))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map, Value};
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("corral-core-ctrl-{tag}-{nanos}"))
    }

    #[test]
    fn missing_store_is_read_only_and_empty() {
        let root = temp_dir("missing");
        assert!(load_active_runs_from(&root).is_empty());
        assert!(!root.exists());
    }

    #[test]
    fn reads_unsettled_runs_and_skips_settled() {
        let root = temp_dir("active");
        let store = seshctl_core::store::RunStore::new(
            Some(root.clone()),
            Some("default"),
            Some("corral-supervisor"),
        )
        .unwrap();
        let mut init = Map::new();
        init.insert("session_ref".into(), Value::String("codex:s1".into()));
        init.insert("delivery".into(), Value::String("delivered".into()));
        init.insert("execution".into(), Value::String("running".into()));
        init.insert("questions".into(), json!([{"request_id": "q1"}]));
        let (rec, _) = store
            .create("alice", "k1", &json!({"prompt": "hi"}), &init)
            .unwrap();
        let rid = rec["run_id"].as_str().unwrap().to_string();

        let active = load_active_runs_from(&root);
        assert_eq!(active["codex:s1"].badge_label(), "A2A waiting");

        let mut done = Map::new();
        done.insert("execution".into(), Value::String("completed".into()));
        store.update(&rid, &done, None, None, false, None).unwrap();
        assert!(load_active_runs_from(&root).is_empty());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn list_runtime_descriptors_excludes_dormant_kimi() {
        let rts = list_runtime_descriptors();
        assert!(!rts.iter().any(|r| r.id == "kimi"));
        assert_eq!(rts.len(), 6);
    }

    #[test]
    fn enrich_runtime_argv_injects_codex_no_daemon_and_claude_settings() {
        let codex_create = enrich_runtime_argv("codex", vec!["codex".into(), "--yolo".into()]);
        assert_eq!(codex_create, vec!["codex", "--no-daemon", "--yolo"]);

        let codex_resume = enrich_runtime_argv(
            "codex",
            vec!["codex".into(), "resume".into(), "sess-1".into()],
        );
        assert_eq!(
            codex_resume,
            vec!["codex", "resume", "--no-daemon", "sess-1"]
        );

        let claude_create = enrich_runtime_argv("claude", vec!["claude".into()]);
        assert!(claude_create.contains(&"--settings".to_string()));
        assert!(claude_create.iter().any(|a| a.contains("AskUserQuestion")));

        let custom = vec!["claude".into(), "--settings".into(), "{}".into()];
        assert_eq!(enrich_runtime_argv("claude", custom.clone()), custom);
    }

    #[test]
    fn runtime_descriptors_hide_dormant_kimi() {
        let list = list_runtime_descriptors();
        assert!(!list.iter().any(|r| r.id == "kimi"));
        for active in ["claude", "codex", "cursor", "opencode", "pi", "antigravity"] {
            assert!(
                list.iter().any(|r| r.id == active),
                "missing active runtime {active}"
            );
        }
    }

    #[test]
    fn enrich_runtime_argv_injects_codex_no_daemon_and_claude_hook() {
        let codex = enrich_runtime_argv("codex", vec!["codex".into(), "--full-auto".into()]);
        assert_eq!(codex, vec!["codex", "--no-daemon", "--full-auto"]);

        let claude = enrich_runtime_argv("claude", vec!["claude".into()]);
        assert!(claude.contains(&"--settings".to_string()));
        assert!(claude.iter().any(|a| a.contains("AskUserQuestion")));

        let custom = enrich_runtime_argv(
            "claude",
            vec!["claude".into(), "--settings".into(), "{}".into()],
        );
        assert_eq!(custom.len(), 3);
    }
}
