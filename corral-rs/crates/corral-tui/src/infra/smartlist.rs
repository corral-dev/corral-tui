//! On-demand stdio JSON-RPC bridge for the official `smartlist` external plugin.
//!
//! Domain types, SWR disk cache, and pure sidebar projection live in `corral_core::smartlist`.
//! This module retains only the TUI's `SessionItem` fallback adapter and lazy stdio RPC client.

use crate::app::action::Action;
use crate::infra::data::{AttentionDot, SessionItem};
pub use corral_core::smartlist::{
    is_smartlist_available, load_cached_snapshot, save_cached_snapshot, SmartListFailureState,
    SmartListGroup, SmartListMember, SmartListSection, SmartListSnapshot,
};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// Synthesizes a lightweight fallback `SessionItem` when a smart-group member lies outside
/// the local TUI session window (same contract as Apple `SmartListMember.fallbackSessionSummary`).
pub fn fallback_session_item(member: &SmartListMember) -> SessionItem {
    let (rt_from_key, id_from_key) = member
        .key
        .split_once(':')
        .map(|(r, id)| (r.to_string(), id.to_string()))
        .unwrap_or_else(|| (member.runtime.clone(), member.key.clone()));
    let runtime = if member.runtime.is_empty() {
        rt_from_key
    } else {
        member.runtime.clone()
    };
    let dot = match member.attention_kind.as_str() {
        "waiting" => AttentionDot::Waiting,
        "working" => AttentionDot::Working,
        "unread" => AttentionDot::Unread,
        _ => AttentionDot::None,
    };
    let mtime = if member.effective_active_at > 0.0 {
        member.effective_active_at
    } else {
        member.mtime
    };
    let project_label = if member.project.is_empty() {
        "~".to_string()
    } else {
        member.project.clone()
    };
    SessionItem {
        key: member.key.clone(),
        runtime,
        id: id_from_key,
        path: String::new(),
        cwd: member.project.clone(),
        project_label,
        title: if member.title.is_empty() {
            member.key.clone()
        } else {
            member.title.clone()
        },
        mtime,
        live: member.live,
        hosted_tmux_name: None,
        loop_count: None,
        first_user_msg: String::new(),
        last_user_msg: String::new(),
        last_agent_msg: String::new(),
        status_tag: String::new(),
        completion_id: String::new(),
        terminal_error_retryable: None,
        event_time: None,
        question_token: None,
        dot,
        needs_attention: matches!(
            dot,
            AttentionDot::Waiting | AttentionDot::Working | AttentionDot::Unread
        ),
        delegated_run: None,
    }
}

fn resolve_corral_bin() -> String {
    if let Ok(explicit) = std::env::var("CORRAL_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(if cfg!(windows) {
                "corral.exe"
            } else {
                "corral"
            });
            if sibling.is_file() {
                return sibling.to_string_lossy().to_string();
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(found) = corral_core::shell_env::which("corral.exe") {
            return found.to_string_lossy().to_string();
        }
        String::new()
    }
    #[cfg(not(windows))]
    {
        "corral".to_string()
    }
}

struct RunningSession {
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    stopping: Arc<AtomicBool>,
    next_id: AtomicU64,
}

impl RunningSession {
    fn send_request(
        &self,
        method: &str,
        params: serde_json::Value,
        readonly: bool,
    ) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
            "readonly": readonly,
        });
        let mut line =
            serde_json::to_string(&frame).map_err(|e| format!("serialize smartlist req: {e}"))?;
        line.push('\n');
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| "smartlist stdin lock poisoned".to_string())?;
        let Some(stdin) = guard.as_mut() else {
            return Err("smartlist plugin stdin closed".to_string());
        };
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("write smartlist req: {e}"))?;
        Ok(id)
    }

    fn is_alive(&self) -> bool {
        let Ok(mut child) = self.child.lock() else {
            return false;
        };
        matches!(child.try_wait(), Ok(None))
    }

    fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.send_request("smartlist.unwatch", serde_json::json!({}), true);
        if let Ok(mut guard) = self.stdin.lock() {
            let _ = guard.take();
        }
        if let Ok(mut child) = self.child.lock() {
            // Give the plugin a brief moment to exit cleanly on EOF before killing.
            for _ in 0..8 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Manages the lifecycle of a lazy `corral-smartlist --rpc-stdio` child process for TUI.
pub struct SmartListClient {
    inner: Arc<SmartListClientInner>,
}

struct SmartListClientInner {
    session: Mutex<Option<Arc<RunningSession>>>,
    wanted_active: AtomicBool,
    generation: AtomicU64,
    unexpected_exits: AtomicU64,
}

impl Default for SmartListClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartListClient {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SmartListClientInner {
                session: Mutex::new(None),
                wanted_active: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                unexpected_exits: AtomicU64::new(0),
            }),
        }
    }

    /// Starts (or reuses) the plugin stdio RPC process and subscribes to `smartlist.watch`.
    pub fn activate(&self, tx: UnboundedSender<Action>) -> Result<(), String> {
        self.inner.wanted_active.store(true, Ordering::SeqCst);
        self.inner.unexpected_exits.store(0, Ordering::SeqCst);
        let gen = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let session = self.inner.ensure_session(tx, gen)?;
        session.send_request("smartlist.watch", serde_json::json!({}), true)?;
        Ok(())
    }

    /// Triggers an asynchronous `smartlist.refresh` pass (spawning the plugin if needed).
    pub fn refresh(
        &self,
        tx: UnboundedSender<Action>,
        force: bool,
        readonly: bool,
    ) -> Result<(), String> {
        let gen = self.inner.generation.load(Ordering::SeqCst);
        let session = self.inner.ensure_session(tx, gen)?;
        session.send_request(
            "smartlist.refresh",
            serde_json::json!({ "force": force, "async": true }),
            readonly,
        )?;
        Ok(())
    }

    /// Unwatches and terminates any running smartlist plugin process.
    pub fn deactivate(&self) {
        self.inner.wanted_active.store(false, Ordering::SeqCst);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let taken = self.inner.session.lock().ok().and_then(|mut g| g.take());
        if let Some(sess) = taken {
            sess.stop();
        }
    }
}

impl SmartListClientInner {
    fn ensure_session(
        self: &Arc<Self>,
        tx: UnboundedSender<Action>,
        gen: u64,
    ) -> Result<Arc<RunningSession>, String> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| "smartlist client lock poisoned".to_string())?;
        if let Some(existing) = guard.as_ref() {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
            existing.stop();
            *guard = None;
        }

        let Some((plugin_name, entry)) =
            corral_core::plugins::resolve_remote_namespace_plugin("smartlist.")
        else {
            return Err("smartlist plugin is not installed or enabled".to_string());
        };
        let entrypoint = PathBuf::from(&entry.entrypoint);
        if !entrypoint.is_file() {
            return Err(format!(
                "smartlist entrypoint missing: {}",
                entrypoint.display()
            ));
        }

        let mut cmd = corral_core::plugins::build_plugin_command(&entry)
            .map_err(|e| format!("failed to prepare smartlist plugin: {e}"))?;
        if entry.rpc_args.is_empty() {
            cmd.arg("--rpc-stdio");
        } else {
            cmd.args(&entry.rpc_args);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        corral_core::shell_env::apply_to_command(&mut cmd);
        let corral_bin = resolve_corral_bin();
        if !corral_bin.is_empty() {
            cmd.env("CORRAL_BIN", corral_bin);
        }
        cmd.env("CORRAL_PLUGIN_NAME", &plugin_name)
            .env("CORRAL_PLUGIN_DIR", &entry.plugin_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to start smartlist plugin: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "smartlist plugin stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "smartlist plugin stdout unavailable".to_string())?;

        let stopping = Arc::new(AtomicBool::new(false));
        let stopping_bg = stopping.clone();
        let inner_bg = Arc::clone(self);
        std::thread::Builder::new()
            .name("corral-tui-smartlist-rpc".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line_res in reader.lines() {
                    let Ok(line) = line_res else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(action) = parse_rpc_frame(trimmed) {
                        if matches!(action, Action::SmartListSnapshot { .. }) {
                            inner_bg.unexpected_exits.store(0, Ordering::SeqCst);
                        }
                        if tx.send(action).is_err() {
                            break;
                        }
                    }
                }
                if !stopping_bg.load(Ordering::SeqCst) {
                    let _ = tx.send(Action::SmartListError(
                        "smartlist plugin exited unexpectedly".to_string(),
                    ));
                    if inner_bg.wanted_active.load(Ordering::SeqCst)
                        && inner_bg.generation.load(Ordering::SeqCst) == gen
                    {
                        let attempt = inner_bg.unexpected_exits.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt <= 3 {
                            let delay = match attempt {
                                1 => std::time::Duration::from_millis(500),
                                2 => std::time::Duration::from_secs(2),
                                _ => std::time::Duration::from_secs(5),
                            };
                            let inner_retry = Arc::clone(&inner_bg);
                            let _ = std::thread::Builder::new()
                                .name("corral-tui-smartlist-rewatch".to_string())
                                .spawn(move || {
                                    std::thread::sleep(delay);
                                    if !inner_retry.wanted_active.load(Ordering::SeqCst)
                                        || inner_retry.generation.load(Ordering::SeqCst) != gen
                                    {
                                        return;
                                    }
                                    if let Ok(sess) = inner_retry.ensure_session(tx, gen) {
                                        let _ = sess.send_request(
                                            "smartlist.watch",
                                            serde_json::json!({}),
                                            true,
                                        );
                                    }
                                });
                        }
                    }
                }
            })
            .map_err(|e| format!("failed spawning smartlist reader thread: {e}"))?;

        let sess = Arc::new(RunningSession {
            child: Mutex::new(child),
            stdin: Mutex::new(Some(stdin)),
            stopping,
            next_id: AtomicU64::new(1),
        });
        *guard = Some(sess.clone());
        Ok(sess)
    }
}

impl Drop for SmartListClient {
    fn drop(&mut self) {
        self.deactivate();
    }
}

/// Parses a single JSONL frame from `corral-smartlist --rpc-stdio`.
pub fn parse_rpc_frame(line: &str) -> Option<Action> {
    let val: serde_json::Value = serde_json::from_str(line).ok()?;
    let obj = val.as_object()?;

    // Push event: {"event": true, "channel": "smartlist", "data": <snapshot>}
    if obj.get("event").and_then(|v| v.as_bool()) == Some(true) {
        if obj.get("channel").and_then(|v| v.as_str()) == Some("smartlist") {
            if let Some(data) = obj.get("data") {
                if let Ok(snapshot) = serde_json::from_value::<SmartListSnapshot>(data.clone()) {
                    let refreshing = data
                        .get("refreshing")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    return Some(Action::SmartListSnapshot {
                        snapshot,
                        refreshing,
                    });
                }
            }
        }
        return None;
    }

    // Response frame: {"id": ..., "ok": bool, "data" | "error": ...}
    if obj.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let msg = obj
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("smartlist RPC failed")
            .to_string();
        return Some(Action::SmartListError(msg));
    }

    if obj.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        let data = obj.get("data")?;
        // Refresh response: {"revision": ..., "snapshot": {...}, "accepted": true, "running": true}
        if let Some(snap_val) = data.get("snapshot") {
            if let Ok(snapshot) = serde_json::from_value::<SmartListSnapshot>(snap_val.clone()) {
                let running = data
                    .get("running")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                return Some(Action::SmartListSnapshot {
                    snapshot,
                    refreshing: running,
                });
            }
        }
        // Snapshot / watch response: {"schema_version": 1, "groups": [...], ...}
        if data.get("groups").is_some() {
            if let Ok(snapshot) = serde_json::from_value::<SmartListSnapshot>(data.clone()) {
                let refreshing = data
                    .get("refreshing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                return Some(Action::SmartListSnapshot {
                    snapshot,
                    refreshing,
                });
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_watch_event_and_refresh_frames() {
        let snap_json = serde_json::json!({
            "schema_version": 1,
            "revision": 7,
            "generated_at": 1796784733.0,
            "session_ttl_seconds": 129600.0,
            "staging_new": [],
            "groups": [{
                "id": "grp_1",
                "name": "Corral Smart",
                "desc": "Smart list integration",
                "last_active_at": 1796784700.0,
                "session_count": 1,
                "sessions": [{
                    "key": "codex:abc",
                    "ref": "codex:12345678",
                    "title": "Wire TUI smart list",
                    "runtime": "codex",
                    "mtime": 1796784700.0,
                    "effective_active_at": 1796784700.0,
                    "live": true,
                    "attention_kind": "working",
                    "project": "Corral"
                }]
            }],
            "fallback_recent": [],
            "pinned_active": []
        });

        let watch_resp = serde_json::json!({"id": 1, "ok": true, "data": snap_json}).to_string();
        match parse_rpc_frame(&watch_resp) {
            Some(Action::SmartListSnapshot {
                snapshot,
                refreshing,
            }) => {
                assert_eq!(snapshot.revision, 7);
                assert_eq!(snapshot.groups.len(), 1);
                assert!(!refreshing);
            }
            other => panic!("unexpected watch parse: {other:?}"),
        }

        let refresh_resp = serde_json::json!({
            "id": 2,
            "ok": true,
            "data": {"revision": 7, "snapshot": snap_json, "accepted": true, "running": true}
        })
        .to_string();
        match parse_rpc_frame(&refresh_resp) {
            Some(Action::SmartListSnapshot {
                snapshot,
                refreshing,
            }) => {
                assert_eq!(snapshot.revision, 7);
                assert!(refreshing);
            }
            other => panic!("unexpected refresh parse: {other:?}"),
        }

        let push_ev = serde_json::json!({
            "event": true,
            "channel": "smartlist",
            "data": snap_json
        })
        .to_string();
        assert!(matches!(
            parse_rpc_frame(&push_ev),
            Some(Action::SmartListSnapshot {
                refreshing: false,
                ..
            })
        ));

        let err_resp = serde_json::json!({
            "id": 3,
            "ok": false,
            "error": {"code": "internal_error", "message": "gateway offline"}
        })
        .to_string();
        match parse_rpc_frame(&err_resp) {
            Some(Action::SmartListError(msg)) => assert_eq!(msg, "gateway offline"),
            other => panic!("unexpected error parse: {other:?}"),
        }
    }

    #[test]
    fn parses_ordered_sections_and_refresh_completion_snapshot() {
        let ev = serde_json::json!({
            "event": true,
            "channel": "smartlist",
            "data": {
                "schema_version": 1,
                "revision": 9,
                "refreshing": false,
                "sections": [
                    {
                        "id": "grp_1",
                        "name": "Corral",
                        "kind": "topic",
                        "last_active_at": 100.0,
                        "sessions": [
                            {"key": "codex:b", "ref": "codex:b", "mtime": 100.0},
                            {"key": "codex:a", "ref": "codex:a", "mtime": 90.0}
                        ]
                    },
                    {
                        "id": "other",
                        "name": "Other",
                        "kind": "other",
                        "last_active_at": 80.0,
                        "sessions": [{"key": "codex:o", "ref": "codex:o", "mtime": 80.0}]
                    }
                ]
            }
        })
        .to_string();
        match parse_rpc_frame(&ev) {
            Some(Action::SmartListSnapshot {
                snapshot,
                refreshing,
            }) => {
                assert!(!refreshing);
                let sections = snapshot.sections.as_ref().expect("sections parsed");
                assert_eq!(sections.len(), 2);
                assert_eq!(sections[0].normalized_id(), "smart.group.grp_1");
                assert_eq!(
                    sections[0]
                        .sessions
                        .iter()
                        .map(|m| m.key.as_str())
                        .collect::<Vec<_>>(),
                    vec!["codex:b", "codex:a"]
                );
                assert_eq!(sections[1].normalized_id(), "smart.fallback");
                assert!(sections[1].is_other());
            }
            other => panic!("unexpected sections event parse: {other:?}"),
        }

        let completion = serde_json::json!({
            "event": true,
            "channel": "smartlist",
            "data": {
                "schema_version": 1,
                "revision": 9,
                "refreshing": false,
                "sections": []
            }
        })
        .to_string();
        match parse_rpc_frame(&completion) {
            Some(Action::SmartListSnapshot {
                snapshot,
                refreshing,
            }) => {
                assert!(!refreshing);
                assert_eq!(snapshot.sections.as_deref().map(|s| s.len()), Some(0));
            }
            other => panic!("unexpected completion parse: {other:?}"),
        }
    }
}
