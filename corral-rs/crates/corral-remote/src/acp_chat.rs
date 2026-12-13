//! Persistent warm ACP chat-mode fast path for unhosted sessions.
//!
//! When a Mac/iPhone client submits plain chat text (`input.text`, `submit: true`)
//! to a session that is **not** currently hosted in tmux and whose runtime has an
//! enabled, installed, silent-resume-capable ACP server (`agy acp`, `opencode acp`,
//! `codex-acp`, `claude-agent-acp`, etc.), this manager runs the turn directly over
//! ACP JSON-RPC stdio instead of booting a full tmux PTY + TUI banner settle wait:
//!
//! - Eliminates screen scraping / keystroke pacing / banner settle timeouts;
//! - Streams live `agent_message_chunk` deltas straight into `LiveStreamBroker`;
//! - Delivers deterministic `session/cancel` on `session.interrupt`;
//! - Keeps a warm per-session `AcpClientProcess` for follow-up turns (evicted on idle);
//! - Releases cleanly via `release_for_handover` whenever the user switches to
//!   Terminal mode (`terminal.attach`) or invokes `session.stop`/`restart`/`delete`.
//!
//! Live tmux sessions are never touched or migrated. Disable via `CORRAL_CHAT_ACP=0`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;
use seshctl_core::{
    acp_command_for_runtime_with_options, acp_runtime_available, acp_runtime_spec, AcpClientProcess,
};

use crate::live_stream::{global_live_stream_broker, LiveStreamBroker};

const INIT_TIMEOUT: Duration = Duration::from_secs(12);
const RESUME_TIMEOUT: Duration = Duration::from_secs(15);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(1800);
const DEFAULT_IDLE_EVICT: Duration = Duration::from_secs(600);
const HANDOVER_JOIN_WAIT: Duration = Duration::from_secs(3);

/// Outcome returned immediately once an ACP turn is accepted for execution.
#[derive(Debug, Clone)]
pub struct AcpSubmitResult {
    pub reused_warm: bool,
    pub turn_id: String,
}

enum WorkerCommand {
    Prompt { turn_id: String, text: String },
    Shutdown,
}

struct WorkerHandle {
    tx: Sender<WorkerCommand>,
    active_turn: Arc<AtomicBool>,
    queued_turns: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    shutdown_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

/// Callback invoked after every ACP turn finishes (success, cancel, or error).
pub type TurnFinishedCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Manages persistent warm ACP workers keyed by canonical session key (`runtime:id`).
pub struct AcpChatManager {
    broker: Arc<LiveStreamBroker>,
    on_turn_finished: TurnFinishedCallback,
    idle_evict: Duration,
    workers: Arc<Mutex<HashMap<String, WorkerHandle>>>,
    turn_counter: AtomicU64,
}

static GLOBAL_ACP_CHAT: OnceLock<Arc<AcpChatManager>> = OnceLock::new();

pub fn global_acp_chat_manager() -> &'static Arc<AcpChatManager> {
    GLOBAL_ACP_CHAT.get_or_init(|| {
        AcpChatManager::new(
            Arc::clone(global_live_stream_broker()),
            Arc::new(|canonical_key| {
                crate::push::notify_global_session_activity(canonical_key);
                crate::push::notify_global_sessions_changed();
                corral_core::attention::notify_daemon_wake();
            }),
            DEFAULT_IDLE_EVICT,
        )
    })
}

/// Returns `true` when `CORRAL_CHAT_ACP` is not explicitly disabled and `runtime`
/// has an enabled, installed, silent-resume-capable ACP backend on this host.
pub fn is_eligible_for_chat_acp(runtime: &str) -> bool {
    if let Ok(raw) = std::env::var("CORRAL_CHAT_ACP") {
        let lower = raw.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    let Some(spec) = acp_runtime_spec(runtime) else {
        return false;
    };
    spec.enabled && spec.supports_silent_resume && acp_runtime_available(runtime)
}

impl AcpChatManager {
    pub fn new(
        broker: Arc<LiveStreamBroker>,
        on_turn_finished: TurnFinishedCallback,
        idle_evict: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            broker,
            on_turn_finished,
            idle_evict: idle_evict.max(Duration::from_millis(200)),
            workers: Arc::new(Mutex::new(HashMap::new())),
            turn_counter: AtomicU64::new(1),
        })
    }

    pub fn has_warm_session(&self, canonical_key: &str) -> bool {
        let guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains_key(canonical_key)
    }

    pub fn has_active_turn(&self, canonical_key: &str) -> bool {
        let guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(canonical_key).is_some_and(|w| {
            w.active_turn.load(Ordering::Acquire) || w.queued_turns.load(Ordering::Acquire) > 0
        })
    }

    /// Submits `text` to `canonical_key` over ACP.
    ///
    /// If no warm connection exists yet, spawns + initializes + runs exact
    /// `session/resume` synchronously so any unsupported/unresumable session
    /// returns `Err(...)` before dispatch and callers can fall back to tmux.
    pub fn submit_turn(
        self: &Arc<Self>,
        canonical_key: &str,
        runtime: &str,
        native_id: &str,
        cwd: &str,
        text: &str,
    ) -> Result<AcpSubmitResult, String> {
        let seq = self.turn_counter.fetch_add(1, Ordering::AcqRel);
        let turn_id = format!("acp-{}-{seq}", std::process::id());

        // Fast path: reuse an existing warm worker if still alive.
        {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = guard.get(canonical_key) {
                if !handle.shutdown_flag.load(Ordering::Acquire) {
                    handle.queued_turns.fetch_add(1, Ordering::AcqRel);
                    if handle
                        .tx
                        .send(WorkerCommand::Prompt {
                            turn_id: turn_id.clone(),
                            text: text.to_string(),
                        })
                        .is_ok()
                    {
                        return Ok(AcpSubmitResult {
                            reused_warm: true,
                            turn_id,
                        });
                    }
                    handle.queued_turns.fetch_sub(1, Ordering::AcqRel);
                }
                guard.remove(canonical_key);
            }
        }

        // Cold path: synchronously verify spawn + initialize + exact resume.
        let effective_cwd = if Path::new(cwd).is_dir() {
            cwd.to_string()
        } else {
            corral_core::paths::home_dir().display().to_string()
        };
        let proc = connect_and_resume(runtime, native_id, &effective_cwd)?;

        let (tx, rx) = mpsc::channel::<WorkerCommand>();
        let active_turn = Arc::new(AtomicBool::new(false));
        let queued_turns = Arc::new(AtomicU64::new(1));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        tx.send(WorkerCommand::Prompt {
            turn_id: turn_id.clone(),
            text: text.to_string(),
        })
        .map_err(|_| "ACP worker channel closed immediately".to_string())?;

        let worker_key = canonical_key.to_string();
        let worker_rt = runtime.to_string();
        let worker_sid = native_id.to_string();
        let worker_cwd = effective_cwd;
        let broker = Arc::clone(&self.broker);
        let on_turn_finished = Arc::clone(&self.on_turn_finished);
        let workers_map = Arc::clone(&self.workers);
        let idle_evict = self.idle_evict;
        let w_active = Arc::clone(&active_turn);
        let w_queued = Arc::clone(&queued_turns);
        let w_cancel = Arc::clone(&cancel_flag);
        let w_shutdown = Arc::clone(&shutdown_flag);

        let join = thread::Builder::new()
            .name(format!("corral-acp-{runtime}"))
            .spawn(move || {
                run_worker_loop(
                    proc,
                    worker_key,
                    worker_rt,
                    worker_sid,
                    worker_cwd,
                    rx,
                    broker,
                    on_turn_finished,
                    workers_map,
                    idle_evict,
                    w_active,
                    w_queued,
                    w_cancel,
                    w_shutdown,
                );
            })
            .map_err(|e| format!("failed spawning ACP worker thread: {e}"))?;

        let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            canonical_key.to_string(),
            WorkerHandle {
                tx,
                active_turn,
                queued_turns,
                cancel_flag,
                shutdown_flag,
                join: Some(join),
            },
        );

        Ok(AcpSubmitResult {
            reused_warm: false,
            turn_id,
        })
    }

    /// Sends deterministic ACP `session/cancel` for an active turn on `canonical_key`.
    /// Returns `true` if an ACP session handled the interrupt.
    pub fn interrupt(&self, canonical_key: &str) -> bool {
        let guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(handle) = guard.get(canonical_key) else {
            return false;
        };
        if !handle.active_turn.load(Ordering::Acquire)
            && handle.queued_turns.load(Ordering::Acquire) == 0
        {
            return false;
        }
        handle.cancel_flag.store(true, Ordering::Release);
        true
    }

    /// Shuts down any warm ACP worker for `canonical_key` so tmux handover
    /// (`terminal.attach`, `session.resume`, `session.stop`, `session.delete`)
    /// never contends with the ACP subprocess. Returns `true` if a warm worker existed.
    pub fn release_for_handover(&self, canonical_key: &str) -> bool {
        let handle = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(canonical_key)
        };
        let Some(mut handle) = handle else {
            return false;
        };
        handle.shutdown_flag.store(true, Ordering::Release);
        handle.cancel_flag.store(true, Ordering::Release);
        let _ = handle.tx.send(WorkerCommand::Shutdown);
        if let Some(join) = handle.join.take() {
            if join.thread().id() != thread::current().id() {
                // Bounded wait: ACP cancel + Drop kill completes well within 3s.
                let (done_tx, done_rx) = mpsc::channel();
                let _ = thread::Builder::new()
                    .name("corral-acp-join".to_string())
                    .spawn(move || {
                        let _ = join.join();
                        let _ = done_tx.send(());
                    });
                let _ = done_rx.recv_timeout(HANDOVER_JOIN_WAIT);
            }
        }
        true
    }
}

fn connect_and_resume(
    runtime: &str,
    native_id: &str,
    cwd: &str,
) -> Result<AcpClientProcess, String> {
    let argv = acp_command_for_runtime_with_options(runtime, true).map_err(|e| e.message)?;
    let mut proc = AcpClientProcess::spawn(runtime, &argv, cwd).map_err(|e| e.message)?;
    let init_result = proc.initialize(INIT_TIMEOUT).map_err(|e| e.message)?;
    proc.session_resume_exact(native_id, cwd, &[], &init_result, RESUME_TIMEOUT)
        .map_err(|e| e.message)?;
    Ok(proc)
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    initial_proc: AcpClientProcess,
    canonical_key: String,
    runtime: String,
    native_id: String,
    cwd: String,
    rx: mpsc::Receiver<WorkerCommand>,
    broker: Arc<LiveStreamBroker>,
    on_turn_finished: TurnFinishedCallback,
    workers_map: Arc<Mutex<HashMap<String, WorkerHandle>>>,
    idle_evict: Duration,
    active_turn: Arc<AtomicBool>,
    queued_turns: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    shutdown_flag: Arc<AtomicBool>,
) {
    let mut proc_slot: Option<AcpClientProcess> = Some(initial_proc);

    while !shutdown_flag.load(Ordering::Acquire) {
        let cmd = match rx.recv_timeout(idle_evict) {
            Ok(c) => c,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        };
        match cmd {
            WorkerCommand::Shutdown => break,
            WorkerCommand::Prompt { turn_id, text } => {
                queued_turns.fetch_sub(1, Ordering::AcqRel);
                if shutdown_flag.load(Ordering::Acquire) {
                    break;
                }
                cancel_flag.store(false, Ordering::Release);
                active_turn.store(true, Ordering::Release);

                // Reconnect transparently if the warm ACP process died between turns.
                let needs_reconnect = proc_slot.as_mut().is_none_or(|p| !p.is_alive());
                if needs_reconnect {
                    proc_slot = None;
                    match connect_and_resume(&runtime, &native_id, &cwd) {
                        Ok(new_proc) => proc_slot = Some(new_proc),
                        Err(msg) => {
                            broker.ingest_acp_complete(
                                &runtime,
                                &native_id,
                                &turn_id,
                                "error",
                                Some(&msg),
                            );
                            active_turn.store(false, Ordering::Release);
                            on_turn_finished(&canonical_key);
                            break;
                        }
                    }
                }

                let prompt_blocks = vec![json!({ "type": "text", "text": text })];
                let broker_ref = Arc::clone(&broker);
                let rt_ref = runtime.clone();
                let sid_ref = native_id.clone();
                let tid_ref = turn_id.clone();
                let c_flag = Arc::clone(&cancel_flag);
                let s_flag = Arc::clone(&shutdown_flag);

                let result = proc_slot.as_mut().unwrap().session_prompt(
                    &native_id,
                    &prompt_blocks,
                    true,
                    move |chunk| {
                        broker_ref.ingest_acp_chunk(&rt_ref, &sid_ref, &tid_ref, chunk);
                    },
                    move || c_flag.load(Ordering::Acquire) || s_flag.load(Ordering::Acquire),
                    PROMPT_TIMEOUT,
                );

                match result {
                    Ok(outcome) => {
                        broker.ingest_acp_complete(
                            &runtime,
                            &native_id,
                            &turn_id,
                            &outcome.stop_reason,
                            None,
                        );
                    }
                    Err(err) => {
                        broker.ingest_acp_complete(
                            &runtime,
                            &native_id,
                            &turn_id,
                            "error",
                            Some(&err.message),
                        );
                        // Drop broken process so next turn reconnects fresh.
                        proc_slot = None;
                    }
                }

                active_turn.store(false, Ordering::Release);
                cancel_flag.store(false, Ordering::Release);
                on_turn_finished(&canonical_key);
            }
        }
    }

    // Explicitly terminate the ACP child before clearing registry.
    drop(proc_slot);
    shutdown_flag.store(true, Ordering::Release);
    if let Ok(mut guard) = workers_map.lock() {
        let should_remove = guard
            .get(&canonical_key)
            .is_some_and(|h| Arc::ptr_eq(&h.shutdown_flag, &shutdown_flag));
        if should_remove {
            guard.remove(&canonical_key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_stream::{
        LiveStreamBrokerConfig, COMPLETE_GRACE, IDLE_DRAFT_TIMEOUT, MAX_DRAFT_BYTES,
    };
    use serde_json::Value;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let mut rand = [0u8; 4];
            let _ = getrandom::getrandom(&mut rand);
            let p = std::env::temp_dir().join(format!(
                "corral-acp-test-{label}-{}-{:08x}",
                std::process::id(),
                u32::from_be_bytes(rand),
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fake_acp_script(dir: &Path, name: &str, mode: &str) -> String {
        let script_path = dir.join(name);
        let pid_file = dir.join(format!("{name}.pids"));
        let body = format!(
            r#"#!/usr/bin/env python3
import json, os, sys, time

MODE = {mode:?}
PID_FILE = {pid_file:?}
with open(PID_FILE, "a") as f:
    f.write(f"{{os.getpid()}}\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {{}}
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": mid,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{
                    "loadSession": True,
                    "sessionCapabilities": {{"resume": {{}}}}
                }}
            }}
        }})
    elif method in ("session/resume", "session/load"):
        if MODE == "fail_resume":
            send({{"jsonrpc": "2.0", "id": mid, "error": {{"code": -32002, "message": "session not found"}}}})
        else:
            send({{"jsonrpc": "2.0", "id": mid, "result": {{}}}})
    elif method == "session/prompt":
        sid = params.get("sessionId", "")
        text = ""
        for b in params.get("prompt") or []:
            if isinstance(b, dict) and b.get("type") == "text":
                text += b.get("text", "")
        if MODE == "slow_cancel":
            send({{
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {{
                    "sessionId": sid,
                    "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "thinking..."}}}}
                }}
            }})
            # Wait for session/cancel notification on stdin
            for inner in sys.stdin:
                inner = inner.strip()
                if not inner:
                    continue
                im = json.loads(inner)
                if im.get("method") == "session/cancel":
                    send({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "cancelled"}}}})
                    break
        else:
            for chunk in ["echo:", text]:
                send({{
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {{
                        "sessionId": sid,
                        "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": chunk}}}}
                    }}
                }})
                time.sleep(0.03)
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "end_turn"}}}})
"#,
            mode = mode,
            pid_file = pid_file.to_string_lossy(),
        );
        fs::write(&script_path, body).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        script_path.to_string_lossy().into_owned()
    }

    fn make_test_broker(events: Arc<Mutex<Vec<(String, Value)>>>) -> Arc<LiveStreamBroker> {
        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |k, p| {
                events.lock().unwrap().push((k.to_string(), p));
            }),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: Duration::from_millis(20),
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: MAX_DRAFT_BYTES,
        });
        broker.start();
        broker
    }

    #[test]
    fn warm_reuse_streams_live_chunks_and_handover_releases_cleanly() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("warm");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_ok.py", "ok");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &script);

        let events = Arc::new(Mutex::new(Vec::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let finished_cb = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| finished_cb.lock().unwrap().push(k.to_string())),
            Duration::from_secs(30),
        );

        let r1 = mgr
            .submit_turn(
                "antigravity:s1",
                "antigravity",
                "s1",
                &tmp.path().to_string_lossy(),
                "first",
            )
            .expect("first turn accepted");
        assert!(!r1.reused_warm);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && finished.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 1);

        let r2 = mgr
            .submit_turn(
                "antigravity:s1",
                "antigravity",
                "s1",
                &tmp.path().to_string_lossy(),
                "second",
            )
            .expect("second turn reuses warm process");
        assert!(r2.reused_warm);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && finished.lock().unwrap().len() < 2 {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 2);

        // Exactly one subprocess PID should have been spawned for both turns!
        let pids = fs::read_to_string(tmp.path().join("fake_acp_ok.py.pids")).unwrap();
        assert_eq!(
            pids.lines().count(),
            1,
            "expected warm reuse, got pids: {pids}"
        );

        // Live chunks were streamed into the broker.
        let ev = events.lock().unwrap();
        assert!(ev
            .iter()
            .any(|(k, p)| k == "antigravity:s1" && p["op"] == "replace"));
        assert!(ev.iter().any(|(_, p)| p["complete"] == true));
        drop(ev);

        assert!(mgr.release_for_handover("antigravity:s1"));
        assert!(!mgr.has_warm_session("antigravity:s1"));

        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_ANTIGRAVITY");
    }

    #[test]
    fn interrupt_sends_acp_session_cancel_mid_turn() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("warm");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_cancel.py", "slow_cancel");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &script);

        let events = Arc::new(Mutex::new(Vec::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let finished_cb = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| finished_cb.lock().unwrap().push(k.to_string())),
            Duration::from_secs(30),
        );

        mgr.submit_turn(
            "antigravity:s2",
            "antigravity",
            "s2",
            &tmp.path().to_string_lossy(),
            "long task",
        )
        .expect("submit slow turn");

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && events.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(mgr.interrupt("antigravity:s2"));

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && finished.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 1);
        assert!(mgr.release_for_handover("antigravity:s2"));

        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_ANTIGRAVITY");
    }

    #[test]
    fn resume_failure_returns_err_for_transparent_tmux_fallback() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("warm");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_fail.py", "fail_resume");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &script);

        let events = Arc::new(Mutex::new(Vec::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(|_| {}),
            Duration::from_secs(30),
        );

        let err = mgr
            .submit_turn(
                "antigravity:missing",
                "antigravity",
                "missing",
                &tmp.path().to_string_lossy(),
                "hello",
            )
            .expect_err("failed resume should error so caller falls back to tmux");
        assert!(err.contains("not found") || !err.is_empty());
        assert!(!mgr.has_warm_session("antigravity:missing"));

        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_ANTIGRAVITY");
    }
}
