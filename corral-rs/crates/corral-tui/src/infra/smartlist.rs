//! On-demand stdio JSON-RPC bridge for the official `smartlist` external plugin.
//!
//! Strictly respects plugin decoupling: `corral-tui` only probes whether an enabled plugin
//! provides the `smartlist.` namespace via `corral_core::plugins`, spawns `<entrypoint> --rpc-stdio`
//! lazily when Smart mode is activated, and tears the child down cleanly on deactivation or drop.

use crate::app::action::Action;
use crate::infra::data::{AttentionDot, SessionItem};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListMember {
    pub key: String,
    #[serde(rename = "ref", default, deserialize_with = "null_as_default")]
    pub ref_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub runtime: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub mtime: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub effective_active_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub live: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub attention_kind: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub project: String,
}

impl SmartListMember {
    /// Synthesizes a lightweight fallback `SessionItem` when a smart-group member lies outside
    /// the local TUI session window (same contract as Apple `SmartListMember.fallbackSessionSummary`).
    pub fn to_fallback_session_item(&self) -> SessionItem {
        let (rt_from_key, id_from_key) = self
            .key
            .split_once(':')
            .map(|(r, id)| (r.to_string(), id.to_string()))
            .unwrap_or_else(|| (self.runtime.clone(), self.key.clone()));
        let runtime = if self.runtime.is_empty() {
            rt_from_key
        } else {
            self.runtime.clone()
        };
        let dot = match self.attention_kind.as_str() {
            "waiting" => AttentionDot::Waiting,
            "working" => AttentionDot::Working,
            "unread" => AttentionDot::Unread,
            _ => AttentionDot::None,
        };
        let mtime = if self.effective_active_at > 0.0 {
            self.effective_active_at
        } else {
            self.mtime
        };
        let project_label = if self.project.is_empty() {
            "~".to_string()
        } else {
            self.project.clone()
        };
        SessionItem {
            key: self.key.clone(),
            runtime,
            id: id_from_key,
            path: String::new(),
            cwd: self.project.clone(),
            project_label,
            title: if self.title.is_empty() {
                self.key.clone()
            } else {
                self.title.clone()
            },
            mtime,
            live: self.live,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            dot,
            needs_attention: matches!(
                dot,
                AttentionDot::Waiting | AttentionDot::Working | AttentionDot::Unread
            ),
            delegated_run: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListGroup {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub desc: String,
    #[serde(default)]
    pub parent_domain_id: Option<String>,
    #[serde(default)]
    pub parent_domain_name: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub locked_name: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub last_active_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub session_count: usize,
    #[serde(default, deserialize_with = "null_as_default")]
    pub sessions: Vec<SmartListMember>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListFailureState {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub failed_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub cooldown_until: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub consecutive_failures: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListSnapshot {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub revision: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub generated_at: f64,
    #[serde(default = "default_ttl_seconds")]
    pub session_ttl_seconds: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub staging_new: Vec<SmartListMember>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub groups: Vec<SmartListGroup>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub fallback_recent: Vec<SmartListMember>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub pinned_active: Vec<SmartListMember>,
    #[serde(default)]
    pub failure_state: Option<SmartListFailureState>,
}

fn default_schema_version() -> u32 {
    1
}

fn default_ttl_seconds() -> f64 {
    129600.0
}

/// Checks whether an enabled plugin provides the `smartlist.` RPC namespace.
pub fn is_smartlist_available() -> bool {
    corral_core::plugins::resolve_remote_namespace_plugin("smartlist.").is_some()
}

fn cached_snapshot_path() -> PathBuf {
    corral_core::paths::cache_dir().join("smartlist-tui-snapshot.json")
}

/// Loads the last persisted `SmartListSnapshot` for instant frame-0 SWR hydration.
pub fn load_cached_snapshot() -> Option<SmartListSnapshot> {
    let bytes = std::fs::read(cached_snapshot_path()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically persists the latest `SmartListSnapshot` for frame-0 hydration on next launch.
pub fn save_cached_snapshot(snapshot: &SmartListSnapshot) {
    let path = cached_snapshot_path();
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(snapshot) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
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
    "corral".to_string()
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
    session: Mutex<Option<Arc<RunningSession>>>,
}

impl Default for SmartListClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartListClient {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
        }
    }

    /// Starts (or reuses) the plugin stdio RPC process and subscribes to `smartlist.watch`.
    pub fn activate(&self, tx: UnboundedSender<Action>) -> Result<(), String> {
        let session = self.ensure_session(tx)?;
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
        let session = self.ensure_session(tx)?;
        session.send_request(
            "smartlist.refresh",
            serde_json::json!({ "force": force, "async": true }),
            readonly,
        )?;
        Ok(())
    }

    /// Unwatches and terminates any running smartlist plugin process.
    pub fn deactivate(&self) {
        let taken = self.session.lock().ok().and_then(|mut g| g.take());
        if let Some(sess) = taken {
            sess.stop();
        }
    }

    fn ensure_session(&self, tx: UnboundedSender<Action>) -> Result<Arc<RunningSession>, String> {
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

        let mut cmd = Command::new(&entrypoint);
        if entry.rpc_args.is_empty() {
            cmd.arg("--rpc-stdio");
        } else {
            cmd.args(&entry.rpc_args);
        }
        corral_core::shell_env::apply_to_command(&mut cmd);
        cmd.env("CORRAL_BIN", resolve_corral_bin())
            .env("CORRAL_PLUGIN_NAME", &plugin_name)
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
                        if tx.send(action).is_err() {
                            break;
                        }
                    }
                }
                if !stopping_bg.load(Ordering::SeqCst) {
                    let _ = tx.send(Action::SmartListError(
                        "smartlist plugin exited unexpectedly".to_string(),
                    ));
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
}
