//! Independent persistent ACP keepalive broker (`corral acp-broker`) and its
//! thin Unix-domain-socket client (`AcpBrokerClient`).
//!
//! Architecture (mirrors `tmux -L corral-keepalive`):
//! - `corral acp-broker` runs as a separate persistent process (macOS LaunchAgent
//!   `com.x0c.corral.keepalive.acp` with `ProcessType=Interactive`, or detached
//!   `process_group(0)` daemon on Linux / isolated test sockets) listening on
//!   `<cache_dir>/acp-broker.sock` (`0o600`).
//! - It owns the single `AcpChatManager`, all warm multiplexed ACP subprocesses
//!   (`agy acp`, `opencode acp`, `claude-agent-acp`, `codex-acp`), FIFO follow-up
//!   queues, staged uploads, and `<cache_dir>/acp-active/` cross-process leases.
//! - `corral serve` connects via `AcpBrokerClient`, maintaining an O(1) in-memory
//!   cache of warm sessions & `state_gen` fed by a persistent event subscription.
//! - On `corral serve` shutdown or restart (`SIGTERM` / `corral remote on --force`),
//!   `AcpBrokerClient::disconnect` ONLY closes its local socket: in-flight ACP
//!   turns keep executing uninterrupted with the exact same ACP child PID and zero
//!   `session/cancel` calls, and the restarted `corral serve` automatically
//!   re-hydrates state and active stream drafts on reconnect.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acp_chat::{
    AcpBrokerEvent, AcpChatManager, AcpCreateResult, AcpRuntimeProcessStatus, AcpSubmitFailure,
    AcpSubmitResult, AcpWarmSessionMeta, StagedAttachment, TurnFinishedCallback,
};
use crate::live_stream::{LiveStreamBroker, LiveStreamBrokerConfig};

pub const ACP_BROKER_LAUNCHD_LABEL: &str = "com.x0c.corral.keepalive.acp";
const MAX_ACTIVE_DRAFT_BYTES: usize = 256 * 1024;
const RECENT_FINISH_TTL: Duration = Duration::from_secs(20);
const MAX_RECENT_FINISHES: usize = 64;
const RPC_SHORT_TIMEOUT: Duration = Duration::from_secs(15);
const RPC_SESSION_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireAttachment {
    path: String,
    is_image: bool,
    #[serde(default)]
    age_ms: u64,
}

impl From<&StagedAttachment> for WireAttachment {
    fn from(att: &StagedAttachment) -> Self {
        Self {
            path: att.path.clone(),
            is_image: att.is_image,
            age_ms: att.staged_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
        }
    }
}

impl From<WireAttachment> for StagedAttachment {
    fn from(wire: WireAttachment) -> Self {
        let now = Instant::now();
        let staged_at = now
            .checked_sub(Duration::from_millis(wire.age_ms))
            .unwrap_or(now);
        Self {
            path: wire.path,
            is_image: wire.is_image,
            staged_at,
        }
    }
}

/// Diagnostic snapshot returned by `corral acp-broker status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokerStatus {
    pub running: bool,
    pub broker_pid: Option<u32>,
    pub version: Option<String>,
    pub socket_path: String,
    pub state_gen: u64,
    pub warm_sessions: Vec<AcpWarmSessionMeta>,
    pub active_keys: Vec<String>,
    pub runtimes: Vec<AcpRuntimeProcessStatus>,
}

/// Returns whether the independent persistent ACP broker is enabled (default ON).
/// Escape hatch: `CORRAL_ACP_BROKER=0|false|off|no` reverts to in-process mode.
pub fn broker_enabled() -> bool {
    let raw = std::env::var("CORRAL_ACP_BROKER").unwrap_or_default();
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// Resolves the Unix domain socket path for `corral acp-broker`.
pub fn broker_socket_path() -> PathBuf {
    if let Ok(raw) = std::env::var("CORRAL_ACP_BROKER_SOCKET") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    corral_core::paths::cache_dir().join("acp-broker.sock")
}

/// Returns true only when `socket_path` belongs to the user's primary macOS
/// host (not isolated tests, custom cache dirs, or explicit socket overrides).
pub fn uses_default_launchd_scope(socket_path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if std::env::var("CORRAL_ACP_BROKER_SOCKET")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return false;
        }
        if std::env::var("CORRAL_CACHE_DIR")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return false;
        }
        if std::env::var("CORRAL_ISOLATE_MANAGED_HOSTS").as_deref() == Ok("1") {
            return false;
        }
        if corral_core::paths::corral_env_disabled("ACP_BROKER_LAUNCHD") {
            return false;
        }
        socket_path == corral_core::paths::cache_dir().join("acp-broker.sock")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = socket_path;
        false
    }
}

fn rpc_roundtrip(socket_path: &Path, req: &Value, timeout: Duration) -> Result<Value, String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        format!(
            "failed to connect to ACP broker {}: {e}",
            socket_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut line = serde_json::to_string(req).map_err(|e| format!("serialize error: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("ACP broker write error: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    let n = reader
        .read_line(&mut resp)
        .map_err(|e| format!("ACP broker read error: {e}"))?;
    if n == 0 {
        return Err("ACP broker closed connection unexpectedly".to_string());
    }
    serde_json::from_str(resp.trim()).map_err(|e| format!("invalid ACP broker response: {e}"))
}

/// Queries the broker at `socket_path` without starting it.
pub fn query_broker_status(socket_path: &Path) -> BrokerStatus {
    let fallback = BrokerStatus {
        running: false,
        broker_pid: None,
        version: None,
        socket_path: socket_path.display().to_string(),
        state_gen: 0,
        warm_sessions: Vec::new(),
        active_keys: Vec::new(),
        runtimes: Vec::new(),
    };
    let Ok(val) = rpc_roundtrip(
        socket_path,
        &json!({"op": "status"}),
        Duration::from_secs(2),
    ) else {
        return fallback;
    };
    if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return fallback;
    }
    BrokerStatus {
        running: true,
        broker_pid: val
            .get("broker_pid")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        version: val
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string),
        socket_path: socket_path.display().to_string(),
        state_gen: val.get("state_gen").and_then(Value::as_u64).unwrap_or(0),
        warm_sessions: val
            .get("sessions")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default(),
        active_keys: val
            .get("active_keys")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default(),
        runtimes: val
            .get("runtimes")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default(),
    }
}

/// Requests a clean broker shutdown. When `force == false`, the broker refuses
/// with active session keys if any ACP turn is still executing.
pub fn request_broker_shutdown(
    socket_path: &Path,
    force: bool,
) -> Result<(), (String, Vec<String>)> {
    let val = rpc_roundtrip(
        socket_path,
        &json!({"op": "shutdown", "force": force}),
        Duration::from_secs(5),
    )
    .map_err(|e| (e, Vec::new()))?;
    if val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let msg = val
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("ACP broker refused shutdown")
        .to_string();
    let keys = val
        .get("active_keys")
        .cloned()
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .unwrap_or_default();
    Err((msg, keys))
}

fn ping_broker_pid(socket_path: &Path) -> Option<u32> {
    let val = rpc_roundtrip(
        socket_path,
        &json!({"op": "ping"}),
        Duration::from_millis(800),
    )
    .ok()?;
    if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    val.get("broker_pid")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
}

fn resolve_broker_executable(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("CORRAL_ACP_BROKER_BIN") {
        let p = PathBuf::from(raw.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        let name = cur.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if (name == "corral" || name == "corral-rs") && cur.is_file() {
            return Some(cur);
        }
    }
    corral_core::shell_env::which("corral")
}

#[cfg(target_os = "macos")]
fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(target_os = "macos")]
fn render_broker_launchd_plist(exe: &Path, socket_path: &Path, log_dir: &Path) -> String {
    let exe_str = exe.display().to_string();
    let sock_str = socket_path.display().to_string();
    let out_log = log_dir.join("acp-broker.out.log").display().to_string();
    let err_log = log_dir.join("acp-broker.err.log").display().to_string();
    let home = corral_core::paths::home_dir().display().to_string();
    let path_env = corral_core::shell_env::resolved_path();
    let assoc_block = if exe_str.contains("CorralHost.app/Contents/MacOS/") {
        "\t<key>AssociatedBundleIdentifiers</key>\n\t<array>\n\t\t<string>com.caozc.corral.host</string>\n\t</array>\n"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
{assoc_block}	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>acp-broker</string>
		<string>serve</string>
		<string>--socket</string>
		<string>{sock}</string>
	</array>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>3</integer>
	<key>SoftResourceLimits</key>
	<dict>
		<key>NumberOfFiles</key>
		<integer>4096</integer>
	</dict>
	<key>EnvironmentVariables</key>
	<dict>
		<key>HOME</key>
		<string>{home}</string>
		<key>LANG</key>
		<string>C.UTF-8</string>
		<key>PATH</key>
		<string>{path_env}</string>
	</dict>
	<key>WorkingDirectory</key>
	<string>{home}</string>
	<key>StandardOutPath</key>
	<string>{out_log}</string>
	<key>StandardErrorPath</key>
	<string>{err_log}</string>
</dict>
</plist>
"#,
        assoc_block = assoc_block,
        label = ACP_BROKER_LAUNCHD_LABEL,
        exe = xml_escape(&exe_str),
        sock = xml_escape(&sock_str),
        home = xml_escape(&home),
        path_env = xml_escape(path_env),
        out_log = xml_escape(&out_log),
        err_log = xml_escape(&err_log),
    )
}

#[cfg(target_os = "macos")]
fn try_start_via_launchd(exe: &Path, socket_path: &Path) -> bool {
    let Some(launchctl) = corral_core::shell_env::which("launchctl") else {
        return false;
    };
    let cache = corral_core::paths::cache_dir();
    let launchd_dir = cache.join("launchd");
    if fs::create_dir_all(&launchd_dir).is_err() {
        return false;
    }
    let plist_path = launchd_dir.join(format!("{ACP_BROKER_LAUNCHD_LABEL}.plist"));
    let plist_xml = render_broker_launchd_plist(exe, socket_path, &launchd_dir);
    let tmp = plist_path.with_extension("plist.tmp");
    if fs::write(&tmp, plist_xml).is_err() || fs::rename(&tmp, &plist_path).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    let uid = corral_core::paths::effective_uid();
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{ACP_BROKER_LAUNCHD_LABEL}");
    let _ = Command::new(&launchctl)
        .args(["bootout", &target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Command::new(&launchctl)
        .args(["bootstrap", &domain, &plist_path.display().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Ensures an independent persistent `corral acp-broker` process is listening on
/// `socket_path` and returns its live PID.
pub fn ensure_broker_running(socket_path: &Path, broker_exe: Option<&Path>) -> Result<u32, String> {
    if let Some(pid) = ping_broker_pid(socket_path) {
        return Ok(pid);
    }
    let Some(exe) = resolve_broker_executable(broker_exe) else {
        return Err(
            "cannot locate `corral` executable to start independent ACP broker".to_string(),
        );
    };
    if let Some(parent) = socket_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    #[cfg(target_os = "macos")]
    let started =
        uses_default_launchd_scope(socket_path) && try_start_via_launchd(&exe, socket_path);
    #[cfg(not(target_os = "macos"))]
    let started = false;

    if !started {
        let mut cmd = Command::new(&exe);
        cmd.args([
            "acp-broker",
            "serve",
            "--socket",
            &socket_path.display().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        // Detach into its own process group so signals or `launchctl kickstart -k`
        // targeting `corral serve` can never kill the broker or its ACP children.
        cmd.process_group(0);
        cmd.spawn()
            .map_err(|e| format!("failed to spawn `{} acp-broker`: {e}", exe.display()))?;
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Some(pid) = ping_broker_pid(socket_path) {
            return Ok(pid);
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err(format!(
        "timed out waiting for ACP broker at {}",
        socket_path.display()
    ))
}

struct BrokerServerHub {
    subscribers: Mutex<Vec<mpsc::Sender<String>>>,
    active_drafts: Mutex<HashMap<String, (String, String, String, String)>>,
    recent_finished: Mutex<VecDeque<(Instant, String)>>,
}

impl BrokerServerHub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            subscribers: Mutex::new(Vec::new()),
            active_drafts: Mutex::new(HashMap::new()),
            recent_finished: Mutex::new(VecDeque::new()),
        })
    }

    fn publish(&self, event: AcpBrokerEvent) {
        match &event {
            AcpBrokerEvent::Chunk {
                runtime,
                native_id,
                turn_id,
                text,
            } => {
                let key = format!("{runtime}:{native_id}");
                let mut drafts = self.active_drafts.lock().unwrap_or_else(|e| e.into_inner());
                let entry = drafts.entry(key).or_insert_with(|| {
                    (
                        runtime.clone(),
                        native_id.clone(),
                        turn_id.clone(),
                        String::new(),
                    )
                });
                if entry.2 != *turn_id {
                    entry.2 = turn_id.clone();
                    entry.3.clear();
                }
                if entry.3.len() + text.len() <= MAX_ACTIVE_DRAFT_BYTES {
                    entry.3.push_str(text);
                }
            }
            AcpBrokerEvent::Complete {
                runtime, native_id, ..
            } => {
                let key = format!("{runtime}:{native_id}");
                self.active_drafts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
            }
            AcpBrokerEvent::TurnFinished { canonical_key } => {
                let mut recent = self
                    .recent_finished
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                while recent
                    .front()
                    .is_some_and(|(ts, _)| now.duration_since(*ts) > RECENT_FINISH_TTL)
                {
                    recent.pop_front();
                }
                if recent.len() >= MAX_RECENT_FINISHES {
                    recent.pop_front();
                }
                recent.push_back((now, canonical_key.clone()));
            }
            AcpBrokerEvent::State { .. } => {}
        }

        let Ok(mut line) = serde_json::to_string(&event) else {
            return;
        };
        line.push('\n');
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|tx| tx.send(line.clone()).is_ok());
    }

    fn replay_events(&self, mgr: &AcpChatManager) -> Vec<AcpBrokerEvent> {
        let mut out = vec![AcpBrokerEvent::State {
            broker_pid: std::process::id(),
            state_gen: mgr.state_generation(),
            sessions: mgr.list_warm_sessions(),
        }];
        {
            let drafts = self.active_drafts.lock().unwrap_or_else(|e| e.into_inner());
            for (runtime, native_id, turn_id, text) in drafts.values() {
                if !text.is_empty() {
                    out.push(AcpBrokerEvent::Chunk {
                        runtime: runtime.clone(),
                        native_id: native_id.clone(),
                        turn_id: turn_id.clone(),
                        text: text.clone(),
                    });
                }
            }
        }
        {
            let now = Instant::now();
            let mut recent = self
                .recent_finished
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while recent
                .front()
                .is_some_and(|(ts, _)| now.duration_since(*ts) > RECENT_FINISH_TTL)
            {
                recent.pop_front();
            }
            for (_, key) in recent.iter() {
                out.push(AcpBrokerEvent::TurnFinished {
                    canonical_key: key.clone(),
                });
            }
        }
        out
    }

    fn subscribe(&self) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    fn close_all_subscribers(&self) {
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Runs the independent persistent `corral acp-broker` Unix-socket server until
/// `stop_flag` becomes true (via `SIGTERM`/`SIGINT` or explicit `shutdown` RPC).
pub fn run_broker_server(
    socket_path: &Path,
    warm_default: bool,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    if let Some(existing_pid) = ping_broker_pid(socket_path) {
        eprintln!(
            "[corral-acp-broker] already running on {} (pid={existing_pid})",
            socket_path.display()
        );
        return Ok(());
    }
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating broker dir {}: {e}", parent.display()))?;
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path).map_err(|e| {
        format!(
            "failed binding ACP broker socket {}: {e}",
            socket_path.display()
        )
    })?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed setting nonblocking broker listener: {e}"))?;

    let hub = BrokerServerHub::new();
    let dummy_stream = LiveStreamBroker::new(LiveStreamBrokerConfig {
        emit_event: Arc::new(|_, _| {}),
        on_turn_activity: None,
        after_seq_provider: None,
        opencode_resolver: None,
        socket_path: None,
        enable_socket: false,
        enable_opencode_sse: false,
        flush_interval: crate::live_stream::FLUSH_INTERVAL,
        complete_grace: crate::live_stream::COMPLETE_GRACE,
        idle_draft: crate::live_stream::IDLE_DRAFT_TIMEOUT,
        max_draft_bytes: crate::live_stream::MAX_DRAFT_BYTES,
    });
    let hub_obs = Arc::clone(&hub);
    let mgr = AcpChatManager::new_with_event_observer(
        dummy_stream,
        Arc::new(|_canonical_key| {
            // Wake the local daemon even if `corral serve` is momentarily restarting.
            corral_core::attention::notify_daemon_wake();
        }),
        Arc::new(move |ev| hub_obs.publish(ev)),
        Duration::from_secs(600),
    );

    if warm_default {
        mgr.warm_default_runtimes_in_background();
    }

    while !stop_flag.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let mgr_c = Arc::clone(&mgr);
                let hub_c = Arc::clone(&hub);
                let stop_c = Arc::clone(&stop_flag);
                let _ = thread::Builder::new()
                    .name("corral-acp-broker-conn".to_string())
                    .spawn(move || {
                        handle_broker_connection(stream, &mgr_c, &hub_c, &stop_c);
                    });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    hub.close_all_subscribers();
    mgr.shutdown_all();
    let _ = fs::remove_file(socket_path);
    Ok(())
}

fn write_json_line(stream: &mut UnixStream, payload: &Value) {
    if let Ok(mut line) = serde_json::to_string(payload) {
        line.push('\n');
        let _ = stream.write_all(line.as_bytes());
        let _ = stream.flush();
    }
}

fn state_fields(mgr: &AcpChatManager) -> (u32, u64, Vec<AcpWarmSessionMeta>) {
    (
        std::process::id(),
        mgr.state_generation(),
        mgr.list_warm_sessions(),
    )
}

fn handle_broker_connection(
    mut stream: UnixStream,
    mgr: &Arc<AcpChatManager>,
    hub: &Arc<BrokerServerHub>,
    stop_flag: &Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
    }
    let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
        write_json_line(&mut stream, &json!({"ok": false, "error": "invalid JSON"}));
        return;
    };
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");

    if op == "subscribe" {
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let rx = hub.subscribe();
        for ev in hub.replay_events(mgr) {
            if let Ok(mut s) = serde_json::to_string(&ev) {
                s.push('\n');
                if stream.write_all(s.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
        }
        while !stop_flag.load(Ordering::Acquire) {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(msg) => {
                    if stream.write_all(msg.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        return;
    }

    let resp = match op {
        "ping" => json!({
            "ok": true,
            "broker_pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
        }),
        "status" => {
            let (pid, gen, sessions) = state_fields(mgr);
            json!({
                "ok": true,
                "broker_pid": pid,
                "version": env!("CARGO_PKG_VERSION"),
                "state_gen": gen,
                "sessions": sessions,
                "active_keys": mgr.active_turn_keys(),
                "runtimes": mgr.runtime_statuses(),
            })
        }
        "warm_defaults" => {
            mgr.warm_default_runtimes_in_background();
            json!({"ok": true, "broker_pid": std::process::id()})
        }
        "stage_attachment" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let is_image = req
                .get("is_image")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            mgr.stage_attachment(key, path.to_string(), is_image);
            json!({"ok": true})
        }
        "take_staged_attachments" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let items: Vec<WireAttachment> = mgr
                .take_staged_attachments(key)
                .iter()
                .map(WireAttachment::from)
                .collect();
            json!({"ok": true, "attachments": items})
        }
        "create_session" => {
            let runtime = req.get("runtime").and_then(Value::as_str).unwrap_or("");
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            let model = req.get("model").and_then(Value::as_str);
            let effort = req.get("effort").and_then(Value::as_str);
            let initial_prompt = req.get("initial_prompt").and_then(Value::as_str);
            match mgr.create_session(runtime, cwd, model, effort, initial_prompt) {
                Ok(result) => {
                    let (pid, gen, sessions) = state_fields(mgr);
                    json!({
                        "ok": true,
                        "broker_pid": pid,
                        "state_gen": gen,
                        "sessions": sessions,
                        "result": result,
                    })
                }
                Err(err) => json!({"ok": false, "error": err}),
            }
        }
        "submit_turn" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let runtime = req.get("runtime").and_then(Value::as_str).unwrap_or("");
            let native_id = req.get("native_id").and_then(Value::as_str).unwrap_or("");
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let attachments_opt: Option<Vec<WireAttachment>> = req
                .get("attachments")
                .and_then(|v| (!v.is_null()).then(|| serde_json::from_value(v.clone()).ok()))
                .flatten();
            let outcome = match attachments_opt {
                Some(wire_atts) => {
                    let atts: Vec<StagedAttachment> =
                        wire_atts.into_iter().map(StagedAttachment::from).collect();
                    mgr.submit_turn_with_attachments(key, runtime, native_id, cwd, text, atts)
                }
                None => mgr
                    .submit_turn(key, runtime, native_id, cwd, text)
                    .map_err(AcpSubmitFailure::PreDispatch),
            };
            match outcome {
                Ok(result) => {
                    let (pid, gen, sessions) = state_fields(mgr);
                    json!({
                        "ok": true,
                        "broker_pid": pid,
                        "state_gen": gen,
                        "sessions": sessions,
                        "result": result,
                    })
                }
                Err(failure) => {
                    let (pid, gen, sessions) = state_fields(mgr);
                    json!({
                        "ok": false,
                        "broker_pid": pid,
                        "state_gen": gen,
                        "sessions": sessions,
                        "failure": failure,
                    })
                }
            }
        }
        "apply_model_override" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = req.get("model").and_then(Value::as_str);
            let effort = req.get("effort").and_then(Value::as_str);
            match mgr.apply_model_override(key, model, effort) {
                Ok(applied) => json!({"ok": true, "applied": applied}),
                Err(err) => json!({"ok": false, "error": err}),
            }
        }
        "interrupt" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let handled = mgr.interrupt(key);
            let (pid, gen, sessions) = state_fields(mgr);
            json!({
                "ok": true,
                "handled": handled,
                "broker_pid": pid,
                "state_gen": gen,
                "sessions": sessions,
            })
        }
        "release_if_idle_for_terminal_with_meta" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            match mgr.release_if_idle_for_terminal_with_meta(key) {
                Ok(meta) => {
                    let (pid, gen, sessions) = state_fields(mgr);
                    json!({
                        "ok": true,
                        "meta": meta,
                        "broker_pid": pid,
                        "state_gen": gen,
                        "sessions": sessions,
                    })
                }
                Err(err) => json!({"ok": false, "error": err}),
            }
        }
        "release_for_handover" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let released = mgr.release_for_handover(key);
            let (pid, gen, sessions) = state_fields(mgr);
            json!({
                "ok": true,
                "released": released,
                "broker_pid": pid,
                "state_gen": gen,
                "sessions": sessions,
            })
        }
        "delete_session" => {
            let key = req
                .get("canonical_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let deleted = mgr.delete_session(key);
            let (pid, gen, sessions) = state_fields(mgr);
            json!({
                "ok": true,
                "deleted": deleted,
                "broker_pid": pid,
                "state_gen": gen,
                "sessions": sessions,
            })
        }
        "shutdown" => {
            let force = req.get("force").and_then(Value::as_bool).unwrap_or(false);
            let active = mgr.active_turn_keys();
            if !force && !active.is_empty() {
                json!({
                    "ok": false,
                    "code": "busy",
                    "active_keys": active,
                    "error": format!(
                        "Refusing to stop ACP broker while {} active ACP turn(s) are running ({}). Use --wait-idle or --kill-active.",
                        active.len(),
                        active.join(", ")
                    ),
                })
            } else {
                stop_flag.store(true, Ordering::Release);
                json!({"ok": true, "broker_pid": std::process::id()})
            }
        }
        other => json!({"ok": false, "error": format!("unknown op: {other}")}),
    };
    write_json_line(&mut stream, &resp);
}

/// Thin client connected to an independent persistent `corral acp-broker`.
pub struct AcpBrokerClient {
    socket_path: PathBuf,
    broker_exe: Option<PathBuf>,
    live_stream: Arc<LiveStreamBroker>,
    on_turn_finished: TurnFinishedCallback,
    state_gen: Arc<AtomicU64>,
    broker_pid: Arc<AtomicU32>,
    sessions: Arc<RwLock<HashMap<String, AcpWarmSessionMeta>>>,
    disconnected: Arc<AtomicBool>,
    sub_stream: Arc<Mutex<Option<UnixStream>>>,
}

impl AcpBrokerClient {
    pub fn new(
        socket_path: PathBuf,
        broker_exe: Option<PathBuf>,
        live_stream: Arc<LiveStreamBroker>,
        on_turn_finished: TurnFinishedCallback,
    ) -> Arc<Self> {
        let client = Arc::new(Self {
            socket_path,
            broker_exe,
            live_stream,
            on_turn_finished,
            state_gen: Arc::new(AtomicU64::new(1)),
            broker_pid: Arc::new(AtomicU32::new(0)),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            disconnected: Arc::new(AtomicBool::new(false)),
            sub_stream: Arc::new(Mutex::new(None)),
        });
        client.spawn_subscriber_loop();
        client
    }

    fn spawn_subscriber_loop(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("corral-acp-broker-sub".to_string())
            .spawn(move || {
                let mut backoff_ms = 150_u64;
                while !this.disconnected.load(Ordering::Acquire) {
                    if ensure_broker_running(&this.socket_path, this.broker_exe.as_deref()).is_err()
                    {
                        thread::sleep(Duration::from_millis(backoff_ms));
                        backoff_ms = (backoff_ms * 2).min(2000);
                        continue;
                    }
                    let Ok(mut stream) = UnixStream::connect(&this.socket_path) else {
                        thread::sleep(Duration::from_millis(backoff_ms));
                        backoff_ms = (backoff_ms * 2).min(2000);
                        continue;
                    };
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    if stream
                        .write_all(b"{\"op\":\"subscribe\"}\n")
                        .and_then(|_| stream.flush())
                        .is_err()
                    {
                        thread::sleep(Duration::from_millis(backoff_ms));
                        backoff_ms = (backoff_ms * 2).min(2000);
                        continue;
                    }
                    backoff_ms = 150;
                    if let Ok(handle) = stream.try_clone() {
                        *this.sub_stream.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                    }
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    loop {
                        if this.disconnected.load(Ordering::Acquire) {
                            break;
                        }
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if let Ok(ev) = serde_json::from_str::<AcpBrokerEvent>(line.trim())
                                {
                                    this.apply_event(ev);
                                }
                            }
                        }
                    }
                    *this.sub_stream.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    if !this.disconnected.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(backoff_ms));
                    }
                }
            });
    }

    fn apply_event(&self, event: AcpBrokerEvent) {
        match event {
            AcpBrokerEvent::State {
                broker_pid,
                state_gen,
                sessions,
            } => {
                self.update_cached_state(Some(broker_pid), Some(state_gen), Some(sessions));
            }
            AcpBrokerEvent::Chunk {
                runtime,
                native_id,
                turn_id,
                text,
            } => {
                self.live_stream
                    .ingest_acp_chunk(&runtime, &native_id, &turn_id, &text);
            }
            AcpBrokerEvent::Complete {
                runtime,
                native_id,
                turn_id,
                stop_reason,
                error,
            } => {
                self.live_stream.ingest_acp_complete(
                    &runtime,
                    &native_id,
                    &turn_id,
                    &stop_reason,
                    error.as_deref(),
                );
            }
            AcpBrokerEvent::TurnFinished { canonical_key } => {
                (self.on_turn_finished)(&canonical_key);
            }
        }
    }

    fn update_cached_state(
        &self,
        broker_pid: Option<u32>,
        state_gen: Option<u64>,
        sessions: Option<Vec<AcpWarmSessionMeta>>,
    ) {
        if let Some(pid) = broker_pid {
            if pid > 0 {
                self.broker_pid.store(pid, Ordering::Release);
            }
        }
        if let Some(list) = sessions {
            let mut map = HashMap::with_capacity(list.len());
            for item in list {
                map.insert(item.canonical_key.clone(), item);
            }
            *self.sessions.write().unwrap_or_else(|e| e.into_inner()) = map;
        }
        if let Some(gen) = state_gen {
            self.state_gen.store(gen, Ordering::Release);
        } else {
            self.state_gen.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn apply_state_from_resp(&self, resp: &Value) {
        let pid = resp
            .get("broker_pid")
            .and_then(Value::as_u64)
            .map(|v| v as u32);
        let gen = resp.get("state_gen").and_then(Value::as_u64);
        let sessions = resp
            .get("sessions")
            .cloned()
            .and_then(|v| serde_json::from_value::<Vec<AcpWarmSessionMeta>>(v).ok());
        if pid.is_some() || gen.is_some() || sessions.is_some() {
            self.update_cached_state(pid, gen, sessions);
        }
    }

    fn call_rpc(&self, req: &Value, timeout: Duration) -> Result<Value, String> {
        match rpc_roundtrip(&self.socket_path, req, timeout) {
            Ok(resp) => {
                self.apply_state_from_resp(&resp);
                Ok(resp)
            }
            Err(_) if !self.disconnected.load(Ordering::Acquire) => {
                let pid = ensure_broker_running(&self.socket_path, self.broker_exe.as_deref())?;
                self.broker_pid.store(pid, Ordering::Release);
                let resp = rpc_roundtrip(&self.socket_path, req, timeout)?;
                self.apply_state_from_resp(&resp);
                Ok(resp)
            }
            Err(err) => Err(err),
        }
    }

    pub fn broker_pid(&self) -> Option<u32> {
        let pid = self.broker_pid.load(Ordering::Acquire);
        (pid > 0).then_some(pid)
    }

    pub fn state_generation(&self) -> u64 {
        self.state_gen.load(Ordering::Acquire)
    }

    pub fn warm_default_runtimes_in_background(&self) {
        let socket = self.socket_path.clone();
        let exe = self.broker_exe.clone();
        let pid_store = Arc::clone(&self.broker_pid);
        let _ = thread::Builder::new()
            .name("corral-acp-broker-warm".to_string())
            .spawn(move || {
                if let Ok(pid) = ensure_broker_running(&socket, exe.as_deref()) {
                    pid_store.store(pid, Ordering::Release);
                    let _ =
                        rpc_roundtrip(&socket, &json!({"op": "warm_defaults"}), RPC_SHORT_TIMEOUT);
                }
            });
    }

    /// Cleanly disconnects this `corral serve` client from the persistent broker.
    /// NEVER cancels active turns or shuts down the broker or its ACP children.
    pub fn disconnect(&self) {
        self.disconnected.store(true, Ordering::Release);
        if let Some(stream) = self
            .sub_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn has_warm_session(&self, canonical_key: &str) -> bool {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(canonical_key)
    }

    pub fn warm_session_meta(&self, canonical_key: &str) -> Option<AcpWarmSessionMeta> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(canonical_key)
            .cloned()
    }

    pub fn list_warm_sessions(&self) -> Vec<AcpWarmSessionMeta> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub fn resolve_warm_canonical_key(&self, key: &str) -> Option<String> {
        let (rt, sid) = key.split_once(':')?;
        if rt.is_empty() || sid.is_empty() {
            return None;
        }
        let guard = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(key) {
            return Some(key.to_string());
        }
        let sid_alnum: String = sid.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if sid_alnum.len() < 6 {
            return None;
        }
        let mut matched: Option<String> = None;
        for (canon, meta) in guard.iter() {
            if meta.runtime != rt {
                continue;
            }
            let native_alnum: String = meta
                .native_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            if meta.native_id == sid
                || meta.native_id.starts_with(sid)
                || native_alnum.starts_with(&sid_alnum)
            {
                if matched.is_some() {
                    return None;
                }
                matched = Some(canon.clone());
            }
        }
        matched
    }

    pub fn has_active_turn(&self, canonical_key: &str) -> bool {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(canonical_key)
            .is_some_and(|m| m.active)
    }

    pub fn stage_attachment(&self, canonical_key: &str, path: String, is_image: bool) {
        let _ = self.call_rpc(
            &json!({
                "op": "stage_attachment",
                "canonical_key": canonical_key,
                "path": path,
                "is_image": is_image,
            }),
            RPC_SHORT_TIMEOUT,
        );
    }

    pub fn take_staged_attachments(&self, canonical_key: &str) -> Vec<StagedAttachment> {
        let Ok(resp) = self.call_rpc(
            &json!({
                "op": "take_staged_attachments",
                "canonical_key": canonical_key,
            }),
            RPC_SHORT_TIMEOUT,
        ) else {
            return Vec::new();
        };
        resp.get("attachments")
            .cloned()
            .and_then(|v| serde_json::from_value::<Vec<WireAttachment>>(v).ok())
            .unwrap_or_default()
            .into_iter()
            .map(StagedAttachment::from)
            .collect()
    }

    pub fn create_session(
        &self,
        runtime: &str,
        cwd: &str,
        model: Option<&str>,
        effort: Option<&str>,
        initial_prompt: Option<&str>,
    ) -> Result<AcpCreateResult, String> {
        let resp = self.call_rpc(
            &json!({
                "op": "create_session",
                "runtime": runtime,
                "cwd": cwd,
                "model": model,
                "effort": effort,
                "initial_prompt": initial_prompt,
            }),
            RPC_SESSION_TIMEOUT,
        )?;
        if resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            serde_json::from_value(resp.get("result").cloned().unwrap_or(Value::Null))
                .map_err(|e| format!("invalid create_session result: {e}"))
        } else {
            Err(resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("ACP create_session failed")
                .to_string())
        }
    }

    pub fn submit_turn(
        &self,
        canonical_key: &str,
        runtime: &str,
        native_id: &str,
        cwd: &str,
        text: &str,
    ) -> Result<AcpSubmitResult, String> {
        let resp = self.call_rpc(
            &json!({
                "op": "submit_turn",
                "canonical_key": canonical_key,
                "runtime": runtime,
                "native_id": native_id,
                "cwd": cwd,
                "text": text,
                "attachments": Value::Null,
            }),
            RPC_SESSION_TIMEOUT,
        )?;
        if resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            serde_json::from_value(resp.get("result").cloned().unwrap_or(Value::Null))
                .map_err(|e| format!("invalid submit_turn result: {e}"))
        } else if let Some(f) = resp
            .get("failure")
            .cloned()
            .and_then(|v| serde_json::from_value::<AcpSubmitFailure>(v).ok())
        {
            Err(f.into_message())
        } else {
            Err(resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("ACP submit_turn failed")
                .to_string())
        }
    }

    pub fn submit_turn_with_attachments(
        &self,
        canonical_key: &str,
        runtime: &str,
        native_id: &str,
        cwd: &str,
        text: &str,
        attachments: Vec<StagedAttachment>,
    ) -> Result<AcpSubmitResult, AcpSubmitFailure> {
        let wire_atts: Vec<WireAttachment> = attachments.iter().map(WireAttachment::from).collect();
        let resp = self
            .call_rpc(
                &json!({
                    "op": "submit_turn",
                    "canonical_key": canonical_key,
                    "runtime": runtime,
                    "native_id": native_id,
                    "cwd": cwd,
                    "text": text,
                    "attachments": wire_atts,
                }),
                RPC_SESSION_TIMEOUT,
            )
            .map_err(AcpSubmitFailure::PreDispatch)?;
        if resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            serde_json::from_value(resp.get("result").cloned().unwrap_or(Value::Null)).map_err(
                |e| AcpSubmitFailure::Ambiguous(format!("invalid submit_turn result: {e}")),
            )
        } else if let Some(f) = resp
            .get("failure")
            .cloned()
            .and_then(|v| serde_json::from_value::<AcpSubmitFailure>(v).ok())
        {
            Err(f)
        } else {
            Err(AcpSubmitFailure::PreDispatch(
                resp.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("ACP submit_turn failed")
                    .to_string(),
            ))
        }
    }

    pub fn apply_model_override(
        &self,
        canonical_key: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool, String> {
        let resp = self.call_rpc(
            &json!({
                "op": "apply_model_override",
                "canonical_key": canonical_key,
                "model": model,
                "effort": effort,
            }),
            RPC_SHORT_TIMEOUT,
        )?;
        if resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            Ok(resp
                .get("applied")
                .and_then(Value::as_bool)
                .unwrap_or(false))
        } else {
            Err(resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("ACP apply_model_override failed")
                .to_string())
        }
    }

    pub fn interrupt(&self, canonical_key: &str) -> bool {
        self.call_rpc(
            &json!({
                "op": "interrupt",
                "canonical_key": canonical_key,
            }),
            RPC_SHORT_TIMEOUT,
        )
        .ok()
        .and_then(|v| v.get("handled").and_then(Value::as_bool))
        .unwrap_or(false)
    }

    pub fn release_if_idle_for_terminal_with_meta(
        &self,
        canonical_key: &str,
    ) -> Result<Option<AcpWarmSessionMeta>, String> {
        let resp = self.call_rpc(
            &json!({
                "op": "release_if_idle_for_terminal_with_meta",
                "canonical_key": canonical_key,
            }),
            RPC_SHORT_TIMEOUT,
        )?;
        if resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            serde_json::from_value(resp.get("meta").cloned().unwrap_or(Value::Null))
                .map_err(|e| format!("invalid release meta: {e}"))
        } else {
            Err(resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("ACP session busy")
                .to_string())
        }
    }

    pub fn release_if_idle_for_terminal(&self, canonical_key: &str) -> Result<bool, String> {
        Ok(self
            .release_if_idle_for_terminal_with_meta(canonical_key)?
            .is_some())
    }

    pub fn release_for_handover(&self, canonical_key: &str) -> bool {
        self.call_rpc(
            &json!({
                "op": "release_for_handover",
                "canonical_key": canonical_key,
            }),
            RPC_SHORT_TIMEOUT,
        )
        .ok()
        .and_then(|v| v.get("released").and_then(Value::as_bool))
        .unwrap_or(false)
    }

    pub fn delete_session(&self, canonical_key: &str) -> bool {
        self.call_rpc(
            &json!({
                "op": "delete_session",
                "canonical_key": canonical_key,
            }),
            RPC_SHORT_TIMEOUT,
        )
        .ok()
        .and_then(|v| v.get("deleted").and_then(Value::as_bool))
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_survives_client_disconnect_and_reconnect_with_same_pid() {
        let tmp = PathBuf::from(format!("/tmp/c-acpb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("b.sock");
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_srv = stop_flag.clone();
        let sock_srv = sock.clone();
        let srv = thread::spawn(move || {
            run_broker_server(&sock_srv, false, stop_srv).expect("broker server");
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !query_broker_status(&sock).running {
            thread::sleep(Duration::from_millis(30));
        }
        let st1 = query_broker_status(&sock);
        assert!(st1.running, "broker should report running");
        let pid1 = st1.broker_pid.expect("broker pid present");

        // Connect client #1, verify broker PID, then disconnect (simulating `corral serve` restart).
        let dummy1 = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(|_, _| {}),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: crate::live_stream::FLUSH_INTERVAL,
            complete_grace: crate::live_stream::COMPLETE_GRACE,
            idle_draft: crate::live_stream::IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: crate::live_stream::MAX_DRAFT_BYTES,
        });
        let client1 = AcpBrokerClient::new(sock.clone(), None, dummy1, Arc::new(|_| {}));
        let wait1 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait1 && client1.broker_pid().is_none() {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(client1.broker_pid(), Some(pid1));
        client1.disconnect();
        drop(client1);

        // Broker must still be alive with the exact same PID after client disconnect.
        let st2 = query_broker_status(&sock);
        assert!(st2.running, "broker must survive client disconnect");
        assert_eq!(st2.broker_pid, Some(pid1));

        // Connect client #2 and confirm seamless re-attachment.
        let dummy2 = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(|_, _| {}),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: crate::live_stream::FLUSH_INTERVAL,
            complete_grace: crate::live_stream::COMPLETE_GRACE,
            idle_draft: crate::live_stream::IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: crate::live_stream::MAX_DRAFT_BYTES,
        });
        let client2 = AcpBrokerClient::new(sock.clone(), None, dummy2, Arc::new(|_| {}));
        let wait2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait2 && client2.broker_pid().is_none() {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(client2.broker_pid(), Some(pid1));
        client2.disconnect();

        // Clean shutdown via RPC succeeds when idle.
        request_broker_shutdown(&sock, false).expect("idle broker shutdown should succeed");
        stop_flag.store(true, Ordering::SeqCst);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }
}
