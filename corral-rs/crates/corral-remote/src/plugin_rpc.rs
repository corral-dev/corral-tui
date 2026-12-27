//! On-demand Rust stdio JSONL RPC bridge for Corral plugins (`smartlist.*`,
//! `quotas.*`, and any future `remote_namespaces` declared in `plugins/index.json`).
//!
//! Spawns plugin child processes lazily on first matching RPC, multiplexes request/response
//! frames over stdin/stdout JSONL, forwards unsolicited `{"event": true, "channel", "data"}`
//! push frames into `SubscriptionHub`, enforces readonly access boundaries, and reaps idle
//! child processes automatically after `idle_timeout`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use corral_core::plugins::{
    bundle_fingerprint_of, load_plugin_index_from, resolve_remote_namespace_plugin_in, PluginIndex,
    PluginIndexEntry,
};
use serde_json::{json, Value};

use crate::push::SubscriptionHub;

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Structured error returned by the plugin RPC bridge, mapped directly to wire error codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRpcError {
    pub code: &'static str,
    pub message: String,
}

impl PluginRpcError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new("unavailable", msg)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new("forbidden", msg)
    }
}

fn map_wire_error_code(raw: &str) -> &'static str {
    match raw {
        "usage_error" => "usage_error",
        "not_found" => "not_found",
        "unauthorized" => "unauthorized",
        "forbidden" => "forbidden",
        "conflict" => "conflict",
        "unavailable" => "unavailable",
        "rate_limited" => "rate_limited",
        _ => "internal_error",
    }
}

/// Returns `true` if a plugin RPC method is safe for read-only paired devices.
pub fn is_readonly_plugin_method(method: &str) -> bool {
    let suffix = method.rsplit('.').next().unwrap_or("");
    matches!(
        suffix,
        "list"
            | "snapshot"
            | "watch"
            | "unwatch"
            | "status"
            | "subscribe"
            | "unsubscribe"
            | "detail"
            | "graph"
            | "get"
            | "describe"
    )
}

type EventCallback = Arc<dyn Fn(&str, Value) + Send + Sync + 'static>;
type PendingMap = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, PluginRpcError>>>>>;

struct PluginProcess {
    entrypoint: String,
    rpc_args: Vec<String>,
    version: String,
    bundle_fingerprint: Option<String>,
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    pending: PendingMap,
    alive: Arc<AtomicBool>,
    intentional_stop: Arc<AtomicBool>,
    last_used: Mutex<Instant>,
    /// Tracks active watch/subscribe channels owned by this plugin so idle reaper
    /// does not prematurely tear down a watched poller.
    active_watches: Mutex<HashSet<String>>,
}

impl PluginProcess {
    fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::Relaxed) {
            return false;
        }
        if let Ok(mut child) = self.child.lock() {
            match child.try_wait() {
                Ok(None) => true,
                _ => {
                    self.alive.store(false, Ordering::Relaxed);
                    false
                }
            }
        } else {
            false
        }
    }

    fn touch(&self) {
        if let Ok(mut t) = self.last_used.lock() {
            *t = Instant::now();
        }
    }

    fn idle_elapsed(&self) -> Duration {
        self.last_used
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }

    fn has_active_watches(&self) -> bool {
        self.active_watches
            .lock()
            .map(|w| !w.is_empty())
            .unwrap_or(false)
    }

    fn terminate(&self) {
        self.intentional_stop.store(true, Ordering::Relaxed);
        self.alive.store(false, Ordering::Relaxed);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(mut pending) = self.pending.lock() {
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(PluginRpcError::unavailable(
                    "plugin RPC process stopped",
                )));
            }
        }
    }
}

struct ManagerInner {
    plugins_root: Option<PathBuf>,
    idle_timeout: Duration,
    next_id: AtomicU64,
    processes: Mutex<HashMap<String, Arc<PluginProcess>>>,
    hubs: Mutex<Vec<SubscriptionHub>>,
    callbacks: Mutex<Vec<EventCallback>>,
    respawn_attempts: Mutex<HashMap<String, (u32, Instant)>>,
}

/// Thread-safe manager for on-demand plugin stdio JSONL RPC subprocesses.
#[derive(Clone)]
pub struct PluginRpcManager {
    inner: Arc<ManagerInner>,
}

impl PluginRpcManager {
    /// Creates a manager bound to an explicit `plugins_root` (ideal for tests and isolated roots).
    pub fn new(plugins_root: PathBuf, idle_timeout: Duration) -> Self {
        let mgr = Self {
            inner: Arc::new(ManagerInner {
                plugins_root: Some(plugins_root),
                idle_timeout,
                next_id: AtomicU64::new(1),
                processes: Mutex::new(HashMap::new()),
                hubs: Mutex::new(Vec::new()),
                callbacks: Mutex::new(Vec::new()),
                respawn_attempts: Mutex::new(HashMap::new()),
            }),
        };
        mgr.spawn_reaper_thread();
        mgr
    }

    /// Creates a manager that dynamically resolves `corral_core::paths::plugins_dir()`.
    pub fn new_dynamic(idle_timeout: Duration) -> Self {
        let mgr = Self {
            inner: Arc::new(ManagerInner {
                plugins_root: None,
                idle_timeout,
                next_id: AtomicU64::new(1),
                processes: Mutex::new(HashMap::new()),
                hubs: Mutex::new(Vec::new()),
                callbacks: Mutex::new(Vec::new()),
                respawn_attempts: Mutex::new(HashMap::new()),
            }),
        };
        mgr.spawn_reaper_thread();
        mgr
    }

    fn plugins_root(&self) -> PathBuf {
        self.inner
            .plugins_root
            .clone()
            .unwrap_or_else(corral_core::paths::plugins_dir)
    }

    pub fn load_index(&self) -> PluginIndex {
        load_plugin_index_from(&self.plugins_root())
    }

    /// Attaches a `SubscriptionHub` so plugin push events are forwarded to subscribed channels.
    pub fn attach_hub(&self, hub: SubscriptionHub) {
        if let Ok(mut hubs) = self.inner.hubs.lock() {
            // Prune hubs whose owning worker/relay loop has already dropped AND has no channels left.
            hubs.retain(|h| !h.is_orphaned_and_empty());
            hubs.push(hub);
        }
    }

    /// Returns `true` if ANY attached `SubscriptionHub` (LAN or Relay) currently has at least one
    /// subscriber watching `channel_or_prefix`.
    pub fn has_any_plugin_channel_subscribers(&self, channel_or_prefix: &str) -> bool {
        let Ok(mut hubs) = self.inner.hubs.lock() else {
            return false;
        };
        hubs.retain(|h| !h.is_orphaned_and_empty());
        hubs.iter()
            .any(|hub| hub.has_plugin_channel_subscribers(channel_or_prefix))
    }

    /// Replays watch RPCs for `plugin_name` when any attached hub still has subscribers for its
    /// channels (e.g. after a plugin upgrade or unexpected child exit), broadcasting the fresh
    /// snapshot to all subscribed clients.
    pub fn rewatch_if_subscribed(&self, plugin_name: &str) {
        let idx = self.load_index();
        let Some(entry) = idx.plugins.get(plugin_name) else {
            return;
        };
        if !entry.enabled || entry.rpc_args.is_empty() {
            return;
        }
        for ch in plugin_watch_channels_for_entry(plugin_name, entry) {
            if !self.has_any_plugin_channel_subscribers(ch) {
                continue;
            }
            let Some(watch_method) = plugin_watch_method_for_channel(ch) else {
                continue;
            };
            if let Ok(data) = self.call(watch_method, json!({}), true, DEFAULT_CALL_TIMEOUT) {
                self.dispatch_event(ch, data);
            }
        }
    }

    /// Registers a custom event callback (useful in tests).
    pub fn on_event<F>(&self, cb: F)
    where
        F: Fn(&str, Value) + Send + Sync + 'static,
    {
        if let Ok(mut cbs) = self.inner.callbacks.lock() {
            cbs.push(Arc::new(cb));
        }
    }

    fn dispatch_event(&self, channel: &str, data: Value) {
        if let Ok(hubs) = self.inner.hubs.lock() {
            for hub in hubs.iter() {
                hub.broadcast_plugin_event(channel, data.clone());
            }
        }
        if let Ok(cbs) = self.inner.callbacks.lock() {
            for cb in cbs.iter() {
                cb(channel, data.clone());
            }
        }
    }

    /// Returns `true` if any enabled plugin declares a `remote_namespaces` prefix matching `method`.
    pub fn handles(&self, method: &str) -> bool {
        resolve_remote_namespace_plugin_in(&self.plugins_root(), method)
            .is_some_and(|(_, entry)| !entry.rpc_args.is_empty())
    }

    /// Returns the `hello.capabilities.plugins` object for all enabled remote-aware plugins.
    pub fn capabilities_plugins(&self) -> Value {
        let idx = self.load_index();
        let mut map = serde_json::Map::new();
        for (name, entry) in &idx.plugins {
            if !entry.enabled || entry.remote_namespaces.is_empty() {
                continue;
            }
            map.insert(
                name.clone(),
                json!({
                    "version": entry.version,
                    "namespaces": entry.remote_namespaces,
                }),
            );
        }
        Value::Object(map)
    }

    /// Returns `true` when a quotas-capable plugin (e.g. `subswap`) is installed and enabled.
    pub fn has_quotas_plugin(&self) -> bool {
        let idx = self.load_index();
        idx.plugins.iter().any(|(name, entry)| {
            entry.enabled
                && (name == "subswap" || entry.remote_namespaces.iter().any(|ns| ns == "quotas."))
        })
    }

    /// Returns names of currently running plugin RPC child processes.
    pub fn active_plugin_names(&self) -> Vec<String> {
        self.reap_idle();
        let Ok(guard) = self.inner.processes.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter(|(_, p)| p.is_alive())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Stops a specific plugin child process (e.g. after `plugin.set_enabled(false)` or `remove`).
    pub fn stop_plugin(&self, name: &str) {
        let proc = self
            .inner
            .processes
            .lock()
            .ok()
            .and_then(|mut g| g.remove(name));
        if let Some(p) = proc {
            p.terminate();
        }
    }

    /// Stops all active plugin child processes.
    pub fn stop_all(&self) {
        let procs: Vec<Arc<PluginProcess>> = self
            .inner
            .processes
            .lock()
            .ok()
            .map(|mut g| g.drain().map(|(_, p)| p).collect())
            .unwrap_or_default();
        for p in procs {
            p.terminate();
        }
    }

    /// Reaps any dead or idle (past `idle_timeout` with no active watches) plugin processes.
    pub fn reap_idle(&self) {
        let timeout = self.inner.idle_timeout;
        let to_stop: Vec<Arc<PluginProcess>> = {
            let Ok(mut guard) = self.inner.processes.lock() else {
                return;
            };
            let mut remove_keys = Vec::new();
            for (name, proc) in guard.iter() {
                if !proc.is_alive()
                    || (!proc.has_active_watches() && proc.idle_elapsed() >= timeout)
                {
                    remove_keys.push(name.clone());
                }
            }
            remove_keys
                .into_iter()
                .filter_map(|k| guard.remove(&k))
                .collect()
        };
        for p in to_stop {
            p.terminate();
        }
    }

    fn spawn_reaper_thread(&self) {
        let weak = Arc::downgrade(&self.inner);
        let sleep_step = self
            .inner
            .idle_timeout
            .div_f32(2.0)
            .clamp(Duration::from_millis(50), Duration::from_secs(15));
        let _ = std::thread::Builder::new()
            .name("corral-plugin-rpc-reaper".into())
            .spawn(move || loop {
                std::thread::sleep(sleep_step);
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let mgr = PluginRpcManager { inner };
                mgr.reap_idle();
            });
    }

    fn get_or_spawn(
        &self,
        plugin_name: &str,
        entry: &PluginIndexEntry,
    ) -> Result<(Arc<PluginProcess>, bool, HashSet<String>), PluginRpcError> {
        let mut inherited_watches = HashSet::new();
        {
            let mut guard = self
                .inner
                .processes
                .lock()
                .map_err(|_| PluginRpcError::new("internal_error", "plugin lock poisoned"))?;
            if let Some(existing) = guard.get(plugin_name) {
                let current_fp = bundle_fingerprint_of(entry);
                if existing.is_alive()
                    && existing.entrypoint == entry.entrypoint
                    && existing.rpc_args == entry.rpc_args
                    && existing.version == entry.version
                    && existing.bundle_fingerprint.as_deref() == current_fp
                {
                    existing.touch();
                    return Ok((Arc::clone(existing), false, inherited_watches));
                }
                if let Some(stale) = guard.remove(plugin_name) {
                    if let Ok(w) = stale.active_watches.lock() {
                        inherited_watches.extend(w.iter().cloned());
                    }
                    stale.terminate();
                }
            }
        }
        for ch in plugin_watch_channels_for_entry(plugin_name, entry) {
            if self.has_any_plugin_channel_subscribers(ch) {
                inherited_watches.insert(ch.to_string());
            }
        }

        let ep = Path::new(&entry.entrypoint);
        if entry.entrypoint.is_empty() || !ep.is_file() {
            return Err(PluginRpcError::unavailable(format!(
                "plugin `{plugin_name}` entrypoint not found: {}",
                entry.entrypoint
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec = std::fs::metadata(ep)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
            if !exec {
                return Err(PluginRpcError::unavailable(format!(
                    "plugin `{plugin_name}` entrypoint is not executable: {}",
                    entry.entrypoint
                )));
            }
        }

        let mut cmd = Command::new(ep);
        if entry.rpc_args.is_empty() {
            cmd.arg("--rpc-stdio");
        } else {
            cmd.args(&entry.rpc_args);
        }
        corral_core::shell_env::apply_to_command(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        if let Ok(exe) = std::env::current_exe() {
            cmd.env("CORRAL_BIN", exe);
        }
        cmd.env("CORRAL_PLUGIN_NAME", plugin_name);
        if !entry.plugin_dir.is_empty() {
            cmd.env("CORRAL_PLUGIN_DIR", &entry.plugin_dir);
        }
        cmd.env("CORRAL_CONFIG_DIR", corral_core::paths::config_dir());
        cmd.env("CORRAL_STATE_DIR", corral_core::paths::config_state_dir());
        cmd.env("CORRAL_COCO_DIR", corral_core::paths::coco_workspace_dir());
        cmd.env("CORRAL_CACHE_DIR", corral_core::paths::cache_dir());
        cmd.env(
            "CORRAL_ACTIVE_RUNTIMES",
            "claude,codex,cursor,opencode,pi,antigravity",
        );

        let mut child = cmd.spawn().map_err(|e| {
            PluginRpcError::unavailable(format!("failed spawning plugin `{plugin_name}`: {e}"))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            PluginRpcError::unavailable(format!("plugin `{plugin_name}` stdin unavailable"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            PluginRpcError::unavailable(format!("plugin `{plugin_name}` stdout unavailable"))
        })?;

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let intentional_stop = Arc::new(AtomicBool::new(false));

        let reader_pending = Arc::clone(&pending);
        let reader_alive = Arc::clone(&alive);
        let reader_intentional_stop = Arc::clone(&intentional_stop);
        let reader_mgr = self.clone();
        let pname_for_thread = plugin_name.to_string();
        let channels_for_thread: Vec<String> = plugin_watch_channels_for_entry(plugin_name, entry)
            .into_iter()
            .map(str::to_string)
            .collect();

        let _ = std::thread::Builder::new()
            .name(format!("corral-plugin-rpc-{plugin_name}"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                                continue;
                            };
                            if frame.get("event").and_then(Value::as_bool) == Some(true) {
                                let ch = frame
                                    .get("channel")
                                    .and_then(Value::as_str)
                                    .unwrap_or(&pname_for_thread);
                                let mut data =
                                    frame.get("data").cloned().unwrap_or_else(|| json!({}));
                                if ch == "smartlist" {
                                    sanitize_smartlist_payload(&mut data);
                                }
                                reader_mgr.dispatch_event(ch, data);
                                continue;
                            }
                            if let Some(id) = frame.get("id").and_then(Value::as_u64) {
                                let waiter =
                                    reader_pending.lock().ok().and_then(|mut g| g.remove(&id));
                                if let Some(tx) = waiter {
                                    let res = parse_rpc_response(&frame);
                                    let _ = tx.send(res);
                                }
                            }
                        }
                    }
                }
                reader_alive.store(false, Ordering::Relaxed);
                if let Ok(mut g) = reader_pending.lock() {
                    for (_, tx) in g.drain() {
                        let _ = tx.send(Err(PluginRpcError::unavailable(format!(
                            "plugin `{pname_for_thread}` RPC process exited"
                        ))));
                    }
                }
                if !reader_intentional_stop.load(Ordering::Relaxed) {
                    let has_subs = channels_for_thread
                        .iter()
                        .any(|ch| reader_mgr.has_any_plugin_channel_subscribers(ch));
                    if has_subs {
                        reader_mgr.schedule_unexpected_exit_rewatch(pname_for_thread);
                    }
                }
            });

        let proc = Arc::new(PluginProcess {
            entrypoint: entry.entrypoint.clone(),
            rpc_args: entry.rpc_args.clone(),
            version: entry.version.clone(),
            bundle_fingerprint: bundle_fingerprint_of(entry).map(str::to_string),
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            pending,
            alive,
            intentional_stop,
            last_used: Mutex::new(Instant::now()),
            active_watches: Mutex::new(HashSet::new()),
        });

        if let Ok(mut guard) = self.inner.processes.lock() {
            guard.insert(plugin_name.to_string(), Arc::clone(&proc));
        }
        Ok((proc, true, inherited_watches))
    }

    fn schedule_unexpected_exit_rewatch(&self, plugin_name: String) {
        let backoff = {
            let Ok(mut attempts) = self.inner.respawn_attempts.lock() else {
                return;
            };
            let now = Instant::now();
            let entry = attempts.entry(plugin_name.clone()).or_insert((0, now));
            if now.duration_since(entry.1) > Duration::from_secs(60) {
                entry.0 = 0;
            }
            if entry.0 >= 3 {
                return;
            }
            entry.0 += 1;
            entry.1 = now;
            match entry.0 {
                1 => Duration::from_millis(200),
                2 => Duration::from_secs(1),
                _ => Duration::from_secs(3),
            }
        };
        let mgr = self.clone();
        let _ = std::thread::Builder::new()
            .name(format!("corral-plugin-rpc-rewatch-{plugin_name}"))
            .spawn(move || {
                std::thread::sleep(backoff);
                mgr.rewatch_if_subscribed(&plugin_name);
            });
    }

    fn send_on_process(
        &self,
        plugin_name: &str,
        proc: &Arc<PluginProcess>,
        method: &str,
        params: Value,
        readonly: bool,
        timeout: Duration,
    ) -> Result<Value, PluginRpcError> {
        let req_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();

        {
            let mut pending = proc
                .pending
                .lock()
                .map_err(|_| PluginRpcError::new("internal_error", "pending map poisoned"))?;
            pending.insert(req_id, tx);
        }

        let req = json!({
            "id": req_id,
            "method": method,
            "params": params,
            "readonly": readonly,
        });
        let wire = serde_json::to_string(&req)
            .map_err(|e| PluginRpcError::new("internal_error", e.to_string()))?;

        {
            let mut stdin = proc
                .stdin
                .lock()
                .map_err(|_| PluginRpcError::unavailable("plugin stdin lock poisoned"))?;
            if let Err(e) = writeln!(stdin, "{wire}").and_then(|_| stdin.flush()) {
                if let Ok(mut pending) = proc.pending.lock() {
                    pending.remove(&req_id);
                }
                self.stop_plugin(plugin_name);
                return Err(PluginRpcError::unavailable(format!(
                    "failed writing to plugin `{plugin_name}`: {e}"
                )));
            }
        }
        proc.touch();

        let mut result = match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut pending) = proc.pending.lock() {
                    pending.remove(&req_id);
                }
                Err(PluginRpcError::unavailable(format!(
                    "plugin `{plugin_name}` timed out handling `{method}`"
                )))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(PluginRpcError::unavailable(format!(
                "plugin `{plugin_name}` disconnected while handling `{method}`"
            ))),
        };

        if method.starts_with("smartlist.") {
            if let Ok(ref mut val) = result {
                sanitize_smartlist_payload(val);
            }
        }

        // Track watch/unwatch state on the process so idle reaper respects active watches.
        if result.is_ok() {
            if let Ok(mut watches) = proc.active_watches.lock() {
                if let Some(ch) = plugin_watch_channel_for_method(method, &params) {
                    if method.ends_with(".watch") || method.ends_with(".subscribe") {
                        watches.insert(ch);
                        if let Ok(mut attempts) = self.inner.respawn_attempts.lock() {
                            attempts.remove(plugin_name);
                        }
                    } else if method.ends_with(".unwatch") || method.ends_with(".unsubscribe") {
                        watches.remove(&ch);
                    }
                }
            }
        }

        result
    }

    /// Calls a plugin RPC method over stdio JSONL, enforcing readonly checks and timeouts.
    pub fn call(
        &self,
        method: &str,
        params: Value,
        readonly: bool,
        timeout: Duration,
    ) -> Result<Value, PluginRpcError> {
        let Some((plugin_name, entry)) =
            resolve_remote_namespace_plugin_in(&self.plugins_root(), method)
        else {
            return Err(PluginRpcError::unavailable(format!(
                "no enabled plugin handles `{method}`"
            )));
        };

        if readonly && !is_readonly_plugin_method(method) {
            return Err(PluginRpcError::forbidden(format!(
                "read-only pairing cannot call mutating plugin method `{method}`"
            )));
        }

        let (proc, spawned_fresh, inherited_watches) = self.get_or_spawn(&plugin_name, &entry)?;
        if spawned_fresh && !inherited_watches.is_empty() {
            let current_watch_ch = plugin_watch_channel_for_method(method, &params);
            for ch in inherited_watches {
                if current_watch_ch.as_deref() == Some(ch.as_str()) {
                    continue;
                }
                let Some(watch_method) = plugin_watch_method_for_channel(&ch) else {
                    continue;
                };
                if let Ok(data) = self.send_on_process(
                    &plugin_name,
                    &proc,
                    watch_method,
                    json!({}),
                    true,
                    DEFAULT_CALL_TIMEOUT,
                ) {
                    self.dispatch_event(&ch, data);
                }
            }
        }

        self.send_on_process(&plugin_name, &proc, method, params, readonly, timeout)
    }
}

fn sanitize_smartlist_payload(val: &mut Value) {
    let coco_dir = corral_core::paths::coco_workspace_dir();
    let mut blocked = corral_core::coco_timeline::list_all_coco_loop_session_keys(&coco_dir);
    if let Ok(snap) = corral_core::snapshot::SidebarSnapshot::read_cached_from(
        &corral_core::paths::sidebar_snapshot_path(),
    ) {
        for s in snap.sessions.values().flatten() {
            if corral_core::paths::is_coco_workspace_cwd(&s.cwd) {
                let k = s.key();
                blocked.insert(k.to_ascii_lowercase());
                if !s.short_id.is_empty() {
                    blocked.insert(format!("{}:{}", s.source, s.short_id).to_ascii_lowercase());
                }
            }
        }
    }
    let is_blocked = |entry: &Value| -> bool {
        let key = entry
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if key.starts_with("coco:") || blocked.contains(&key) {
            return true;
        }
        if let Some(cwd) = entry.get("cwd").and_then(Value::as_str) {
            if corral_core::paths::is_coco_workspace_cwd(cwd) {
                return true;
            }
        }
        false
    };
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    for list_key in ["staging_new", "pinned_active", "fallback_recent"] {
        if let Some(arr) = obj.get_mut(list_key).and_then(Value::as_array_mut) {
            arr.retain(|entry| !is_blocked(entry));
        }
    }
    if let Some(groups) = obj.get_mut("groups").and_then(Value::as_array_mut) {
        for g in groups.iter_mut() {
            if let Some(sessions) = g.get_mut("sessions").and_then(Value::as_array_mut) {
                sessions.retain(|entry| !is_blocked(entry));
            }
        }
        groups.retain(|g| {
            g.get("sessions")
                .and_then(Value::as_array)
                .is_none_or(|s| !s.is_empty())
        });
    }
    if let Some(sections) = obj.get_mut("sections").and_then(Value::as_array_mut) {
        for sec in sections.iter_mut() {
            if let Some(sessions) = sec.get_mut("sessions").and_then(Value::as_array_mut) {
                sessions.retain(|entry| !is_blocked(entry));
            }
        }
        sections.retain(|sec| {
            sec.get("sessions")
                .and_then(Value::as_array)
                .is_none_or(|s| !s.is_empty())
        });
    }
}

fn parse_rpc_response(frame: &Value) -> Result<Value, PluginRpcError> {
    if let Some(ok) = frame.get("ok").and_then(Value::as_bool) {
        if ok {
            return Ok(frame
                .get("data")
                .cloned()
                .unwrap_or_else(|| json!({ "ok": true })));
        }
        let err = frame.get("error").unwrap_or(&Value::Null);
        let code = err
            .get("code")
            .and_then(Value::as_str)
            .map(map_wire_error_code)
            .unwrap_or("internal_error");
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("plugin RPC error")
            .to_string();
        return Err(PluginRpcError::new(code, msg));
    }
    // JSON-RPC 2.0 fallback (`result` / `error`)
    if let Some(err) = frame.get("error").filter(|v| !v.is_null()) {
        let code = err
            .get("code")
            .and_then(Value::as_str)
            .map(map_wire_error_code)
            .unwrap_or("internal_error");
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return Err(PluginRpcError::new(code, msg));
    }
    Ok(frame
        .get("result")
        .cloned()
        .unwrap_or_else(|| frame.clone()))
}

/// Maps a plugin watch/subscribe/unwatch/unsubscribe RPC to its push channel name.
pub fn plugin_watch_channel_for_method(method: &str, _params: &Value) -> Option<String> {
    match method {
        "smartlist.watch" | "smartlist.unwatch" => Some("smartlist".to_string()),
        "quotas.watch" | "quotas.unwatch" => Some("quotas".to_string()),
        _ => None,
    }
}

fn plugin_watch_method_for_channel(channel: &str) -> Option<&'static str> {
    match channel {
        "smartlist" => Some("smartlist.watch"),
        "quotas" => Some("quotas.watch"),
        _ => None,
    }
}

fn plugin_watch_channels_for_entry(
    plugin_name: &str,
    entry: &PluginIndexEntry,
) -> Vec<&'static str> {
    let mut channels = Vec::new();
    if plugin_name == "smartlist" || entry.remote_namespaces.iter().any(|ns| ns == "smartlist.") {
        channels.push("smartlist");
    }
    if entry.remote_namespaces.iter().any(|ns| ns == "quotas.") {
        channels.push("quotas");
    }
    channels
}

/// Process-wide singleton `PluginRpcManager` used by `corral-remote` RPC handlers.
pub fn global_plugin_rpc_manager() -> &'static PluginRpcManager {
    static MGR: OnceLock<PluginRpcManager> = OnceLock::new();
    MGR.get_or_init(|| PluginRpcManager::new_dynamic(DEFAULT_IDLE_TIMEOUT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn create_mock_plugin(root: &Path, name: &str, namespace: &str) {
        let pdir = root.join(name);
        let bin_dir = pdir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join("mock-plugin");
        let py = r#"#!/usr/bin/env python3
import json, os, sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req["id"]
    m = req["method"]
    params = req.get("params") or {}
    if m.endswith(".status"):
        resp = {"id": rid, "ok": True, "data": {"pid": os.getpid(), "plugin": os.environ.get("CORRAL_PLUGIN_NAME", ""), "revision": 7}}
        print(json.dumps(resp), flush=True)
    elif m.endswith(".watch"):
        print(json.dumps({"id": rid, "ok": True, "data": {"watching": True}}), flush=True)
        print(json.dumps({"event": True, "channel": "smartlist", "data": {"revision": 8, "groups": []}}), flush=True)
    elif m.endswith(".unwatch"):
        print(json.dumps({"id": rid, "ok": True, "data": {"ok": True}}), flush=True)
    elif m.endswith(".refresh"):
        print(json.dumps({"id": rid, "ok": True, "data": {"refreshed": True}}), flush=True)
    else:
        print(json.dumps({"id": rid, "ok": False, "error": {"code": "usage_error", "message": f"unknown {m}"}}), flush=True)
"#;
        std::fs::write(&script, py).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        std::fs::write(
            pdir.join("plugin.json"),
            serde_json::to_string_pretty(&json!({
                "schema_version": 1,
                "name": name,
                "version": "0.1.0",
                "description": "Mock RPC plugin",
                "runtime": "executable",
                "commands": [name],
                "entrypoint": "bin/mock-plugin",
                "rpc_args": ["--rpc-stdio"],
                "remote_namespaces": [namespace],
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        corral_core::plugins::rebuild_plugin_index_in(root).unwrap();
    }

    #[test]
    fn lazy_spawn_reuses_process_pushes_events_enforces_readonly_and_reaps_idle() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-plugin-rpc-{nanos}"));
        create_mock_plugin(&root, "smartlist", "smartlist.");

        let mgr = PluginRpcManager::new(root.clone(), Duration::from_millis(250));
        assert!(mgr.handles("smartlist.status"));
        assert!(!mgr.handles("unknown.status"));
        assert!(mgr.active_plugin_names().is_empty());

        let caps = mgr.capabilities_plugins();
        assert_eq!(caps["smartlist"]["version"], "0.1.0");
        assert_eq!(caps["smartlist"]["namespaces"], json!(["smartlist."]));

        // Readonly enforcement on mutating RPC
        let err = mgr
            .call("smartlist.refresh", json!({}), true, Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(err.code, "forbidden");

        // Lazy spawn & reuse same PID
        let r1 = mgr
            .call("smartlist.status", json!({}), true, Duration::from_secs(5))
            .unwrap();
        assert_eq!(r1["revision"], 7);
        assert_eq!(r1["plugin"], "smartlist");
        let pid1 = r1["pid"].as_u64().unwrap();

        let r2 = mgr
            .call("smartlist.status", json!({}), false, Duration::from_secs(5))
            .unwrap();
        assert_eq!(r2["pid"].as_u64().unwrap(), pid1);
        assert_eq!(mgr.active_plugin_names(), vec!["smartlist".to_string()]);

        // Event forwarding to SubscriptionHub
        let hub = SubscriptionHub::new();
        let ch = [9u8; 16];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        hub.register_channel(ch, tx);
        hub.watch_plugin_channel(&ch, "smartlist");
        mgr.attach_hub(hub);

        let w = mgr
            .call("smartlist.watch", json!({}), true, Duration::from_secs(5))
            .unwrap();
        assert_eq!(w["watching"], true);

        // Give stdout reader thread a moment to forward the push frame
        std::thread::sleep(Duration::from_millis(80));
        let evt = rx.try_recv().expect("expected smartlist push event");
        assert_eq!(evt["t"], "evt");
        assert_eq!(evt["c"], "smartlist");
        assert_eq!(evt["d"]["revision"], 8);

        // Unwatch and wait for idle timeout reap
        let _ = mgr
            .call("smartlist.unwatch", json!({}), true, Duration::from_secs(5))
            .unwrap();
        std::thread::sleep(Duration::from_millis(350));
        assert!(
            mgr.active_plugin_names().is_empty(),
            "expected idle plugin process to be reaped"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recycles_live_plugin_process_when_bundle_fingerprint_changes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-plugin-rpc-recycle-{nanos}"));
        create_mock_plugin(&root, "smartlist", "smartlist.");

        let mgr = PluginRpcManager::new(root.clone(), Duration::from_secs(30));
        let r1 = mgr
            .call("smartlist.status", json!({}), true, Duration::from_secs(5))
            .unwrap();
        let pid1 = r1["pid"].as_u64().unwrap();

        // Update plugin manifest bundle_fingerprint in place (simulating auto-sync upgrade)
        let manifest_path = root.join("smartlist/plugin.json");
        let mut val: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        val["version"] = json!("0.2.0");
        val["source"] = json!({"type": "official", "bundle_fingerprint": "sha256:newversion"});
        std::fs::write(&manifest_path, serde_json::to_vec_pretty(&val).unwrap()).unwrap();
        corral_core::plugins::rebuild_plugin_index_in(&root).unwrap();

        let r2 = mgr
            .call("smartlist.status", json!({}), true, Duration::from_secs(5))
            .unwrap();
        let pid2 = r2["pid"].as_u64().unwrap();
        assert_ne!(
            pid1, pid2,
            "upgraded plugin bundle_fingerprint must recycle the live RPC child process"
        );

        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn replays_active_watch_on_recycle_and_preserves_cross_hub_subscribers() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-plugin-rpc-rewatch-{nanos}"));
        create_mock_plugin(&root, "smartlist", "smartlist.");

        let mgr = PluginRpcManager::new(root.clone(), Duration::from_secs(30));

        // Simulate LAN hub (Mac) + Relay hub (iPhone) sharing one PluginRpcManager.
        let hub_lan = SubscriptionHub::new();
        let hub_relay = SubscriptionHub::new();
        let ch_mac = [1u8; 16];
        let ch_phone = [2u8; 16];
        let (tx_mac, mut rx_mac) = tokio::sync::mpsc::unbounded_channel();
        let (tx_phone, mut rx_phone) = tokio::sync::mpsc::unbounded_channel();
        hub_lan.register_channel(ch_mac, tx_mac);
        hub_relay.register_channel(ch_phone, tx_phone);
        hub_lan.watch_plugin_channel(&ch_mac, "smartlist");
        hub_relay.watch_plugin_channel(&ch_phone, "smartlist");
        mgr.attach_hub(hub_lan.clone());
        mgr.attach_hub(hub_relay.clone());

        assert!(mgr.has_any_plugin_channel_subscribers("smartlist"));
        // Phone unwatch on relay hub must NOT clear cross-hub subscriber presence while Mac watches on LAN.
        hub_relay.unwatch_plugin_channel(&ch_phone, "smartlist");
        assert!(!hub_relay.has_plugin_channel_subscribers("smartlist"));
        assert!(mgr.has_any_plugin_channel_subscribers("smartlist"));

        let _ = mgr
            .call("smartlist.watch", json!({}), true, Duration::from_secs(5))
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        while rx_mac.try_recv().is_ok() {}
        while rx_phone.try_recv().is_ok() {}

        // Trigger bundle_fingerprint change -> next non-watch RPC recycles child and MUST replay smartlist.watch.
        let manifest_path = root.join("smartlist/plugin.json");
        let mut val: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        val["version"] = json!("0.2.0");
        val["source"] = json!({"type": "official", "bundle_fingerprint": "sha256:rewatch"});
        std::fs::write(&manifest_path, serde_json::to_vec_pretty(&val).unwrap()).unwrap();
        corral_core::plugins::rebuild_plugin_index_in(&root).unwrap();

        let _ = mgr
            .call("smartlist.status", json!({}), true, Duration::from_secs(5))
            .unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let evt = rx_mac
            .try_recv()
            .expect("Mac subscriber on LAN hub must receive replayed smartlist watch snapshot after recycle");
        assert_eq!(evt["c"], "smartlist");
        assert!(
            rx_phone.try_recv().is_err(),
            "unwatched phone channel must not receive events"
        );

        // Once Mac also unwatches, cross-hub subscriber count reaches zero.
        hub_lan.unwatch_plugin_channel(&ch_mac, "smartlist");
        assert!(!mgr.has_any_plugin_channel_subscribers("smartlist"));

        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_respawns_and_rewatches_after_unexpected_plugin_exit() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-plugin-rpc-crash-{nanos}"));
        create_mock_plugin(&root, "smartlist", "smartlist.");

        let mgr = PluginRpcManager::new(root.clone(), Duration::from_secs(30));
        let hub = SubscriptionHub::new();
        let ch = [3u8; 16];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        hub.register_channel(ch, tx);
        hub.watch_plugin_channel(&ch, "smartlist");
        mgr.attach_hub(hub.clone());

        let _ = mgr
            .call("smartlist.watch", json!({}), true, Duration::from_secs(5))
            .unwrap();
        let pid1 = mgr
            .call("smartlist.status", json!({}), true, Duration::from_secs(5))
            .unwrap()["pid"]
            .as_u64()
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        while rx.try_recv().is_ok() {}

        // Kill the child process directly (simulating unexpected crash without intentional_stop).
        {
            let guard = mgr.inner.processes.lock().unwrap();
            let proc = guard.get("smartlist").unwrap();
            let mut child = proc.child.lock().unwrap();
            let _ = child.kill();
            let _ = child.wait();
        }

        // Wait for automatic respawn + rewatch (~200ms backoff + spawn).
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut received = false;
        while Instant::now() < deadline {
            if let Ok(evt) = rx.try_recv() {
                if evt["c"] == "smartlist" {
                    received = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            received,
            "expected automatic respawn and smartlist snapshot broadcast after unexpected child exit"
        );
        let pid2 = mgr
            .call("smartlist.status", json!({}), true, Duration::from_secs(5))
            .unwrap()["pid"]
            .as_u64()
            .unwrap();
        assert_ne!(pid1, pid2);

        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&root);
    }
}
