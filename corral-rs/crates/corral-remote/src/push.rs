//! Server Push subscription hub for `sessions.watch`, `session.watch`, `layout.watch`,
//! and interactive `terminal.attach` streams.
//!
//! Works identically over both local UDS gateway (`worker.rs`) and outbound relay
//! (`relay_client.rs`) via per-channel `mpsc::UnboundedSender<Value>` push sinks.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::protocol::ChannelId;
use crate::terminal::TerminalStreamManager;

#[derive(Clone, Debug, Default)]
struct WatchedSessionCursor {
    newest_seq: u64,
    generation: u64,
    tail_hash: u64,
    live: bool,
    attention: String,
}

pub fn hash_last_message(page: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    if let Some(arr) = page.get("messages").and_then(Value::as_array) {
        arr.len().hash(&mut h);
        for msg in arr.iter().rev().take(3) {
            msg.to_string().hash(&mut h);
        }
    }
    h.finish()
}

#[derive(Clone)]
struct ChannelWatchState {
    push_tx: mpsc::UnboundedSender<Value>,
    watching_sessions: bool,
    last_sessions_version: String,
    watching_layout: bool,
    last_layout_revision: i64,
    /// `session_key -> WatchedSessionCursor`
    watched_sessions: HashMap<String, WatchedSessionCursor>,
    watching_plugins: bool,
    /// Arbitrary plugin event channels (`smartlist`, `workflows`, `workflow:<id>`, `quotas`).
    watched_plugin_channels: HashSet<String>,
    /// Last OSC 11/10 theme report received from this writable client.
    terminal_theme: Option<Vec<u8>>,
}

#[derive(Default)]
struct QuotasPollState {
    last_poll_at: Option<Instant>,
    last_fingerprint: Option<String>,
}

const QUOTAS_POLL_INTERVAL: Duration = Duration::from_secs(15);

type WeakChannelMap = Weak<Mutex<HashMap<ChannelId, ChannelWatchState>>>;

static ACTIVE_HUBS: OnceLock<Mutex<Vec<WeakChannelMap>>> = OnceLock::new();

fn register_active_hub_channels(channels: &Arc<Mutex<HashMap<ChannelId, ChannelWatchState>>>) {
    let lock = ACTIVE_HUBS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut list) = lock.lock() {
        list.retain(|w| w.strong_count() > 0);
        if !list.iter().any(|w| w.ptr_eq(&Arc::downgrade(channels))) {
            list.push(Arc::downgrade(channels));
        }
    }
}

/// Broadcasts a `kind: "notification"` Server Push event on the `"sessions"` channel
/// to every active local and relay transport hub so connected macOS/iOS clients can
/// surface local system notifications immediately.
pub fn broadcast_global_sessions_notification(notification_kind: &str, summary: Value) {
    let evt = json!({
        "t": "evt",
        "c": "sessions",
        "d": {
            "kind": "notification",
            "notification_kind": notification_kind,
            "notification": summary,
        }
    });
    let Some(lock) = ACTIVE_HUBS.get() else {
        return;
    };
    let hubs: Vec<Arc<Mutex<HashMap<ChannelId, ChannelWatchState>>>> = {
        let Ok(mut list) = lock.lock() else {
            return;
        };
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(Weak::upgrade).collect()
    };
    for channels in hubs {
        if let Ok(guard) = channels.lock() {
            for st in guard.values() {
                if st.watching_sessions {
                    let _ = st.push_tx.send(evt.clone());
                }
            }
        }
    }
}

/// Canonical fingerprint of a `HostQuotaResponse` payload ignoring volatile wall-clock
/// timestamps (`fetched_at` and `snapshot.generated_at`) so background polling only pushes
/// when real account quota data or availability actually changes.
pub fn quotas_payload_fingerprint(payload: &Value) -> String {
    let mut normalized = payload.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("fetched_at");
        if let Some(snap) = obj.get_mut("snapshot").and_then(Value::as_object_mut) {
            snap.remove("generated_at");
        }
    }
    normalized.to_string()
}

static LAST_TERMINAL_THEME: OnceLock<Mutex<Option<Vec<u8>>>> = OnceLock::new();

pub fn global_last_terminal_theme() -> Option<Vec<u8>> {
    LAST_TERMINAL_THEME
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

pub fn set_global_last_terminal_theme(report: Vec<u8>) {
    if report.is_empty() {
        return;
    }
    let lock = LAST_TERMINAL_THEME.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(report);
    }
}

/// Shared subscription hub for all connected channels on a transport (local worker or relay).
#[derive(Clone, Default)]
pub struct SubscriptionHub {
    channels: Arc<Mutex<HashMap<ChannelId, ChannelWatchState>>>,
    terminals: TerminalStreamManager,
    quotas_poll: Arc<Mutex<QuotasPollState>>,
    last_terminal_theme: Arc<Mutex<Option<Vec<u8>>>>,
}

impl SubscriptionHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn terminals(&self) -> &TerminalStreamManager {
        &self.terminals
    }

    pub fn register_channel(&self, ch: ChannelId, push_tx: mpsc::UnboundedSender<Value>) {
        if let Ok(mut guard) = self.channels.lock() {
            guard.insert(
                ch,
                ChannelWatchState {
                    push_tx,
                    watching_sessions: false,
                    last_sessions_version: String::new(),
                    watching_layout: false,
                    last_layout_revision: 0,
                    watched_sessions: HashMap::new(),
                    watching_plugins: false,
                    watched_plugin_channels: HashSet::new(),
                    terminal_theme: None,
                },
            );
        }
    }

    /// Remembers a writable client's terminal OSC 11/10 theme report on the channel,
    /// hub, and process-wide fallback so newly spawned panes inherit `COLORFGBG` and
    /// initial theme colors at launch time.
    pub fn note_terminal_theme(&self, ch: &ChannelId, report: Vec<u8>) {
        if report.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.terminal_theme = Some(report.clone());
            }
        }
        if let Ok(mut guard) = self.last_terminal_theme.lock() {
            *guard = Some(report.clone());
        }
        set_global_last_terminal_theme(report);
    }

    /// Returns the best known terminal theme report for `ch`, falling back to the
    /// hub's or process's latest writable client theme.
    pub fn terminal_theme_for(&self, ch: &ChannelId) -> Option<Vec<u8>> {
        if let Ok(guard) = self.channels.lock() {
            if let Some(report) = guard.get(ch).and_then(|st| st.terminal_theme.clone()) {
                return Some(report);
            }
        }
        if let Ok(guard) = self.last_terminal_theme.lock() {
            if let Some(report) = guard.clone() {
                return Some(report);
            }
        }
        global_last_terminal_theme()
    }

    pub fn remove_channel(&self, ch: &ChannelId) {
        self.terminals.detach_all_for_channel(ch);
        if let Ok(mut guard) = self.channels.lock() {
            guard.remove(ch);
        }
    }

    pub fn push_sender_for(&self, ch: &ChannelId) -> Option<mpsc::UnboundedSender<Value>> {
        self.channels
            .lock()
            .ok()
            .and_then(|g| g.get(ch).map(|s| s.push_tx.clone()))
    }

    pub fn watch_sessions(&self, ch: &ChannelId, initial_version: String) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watching_sessions = true;
                st.last_sessions_version = initial_version;
            }
        }
    }

    pub fn unwatch_sessions(&self, ch: &ChannelId) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watching_sessions = false;
            }
        }
    }

    pub fn watch_layout(&self, ch: &ChannelId, initial_revision: i64) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watching_layout = true;
                st.last_layout_revision = initial_revision;
            }
        }
    }

    pub fn unwatch_layout(&self, ch: &ChannelId) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watching_layout = false;
            }
        }
    }

    pub fn watch_plugins(&self, ch: &ChannelId) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watching_plugins = true;
            }
        }
    }

    pub fn unwatch_plugins(&self, ch: &ChannelId) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watching_plugins = false;
            }
        }
    }

    pub fn watch_plugin_channel(&self, ch: &ChannelId, channel: impl Into<String>) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watched_plugin_channels.insert(channel.into());
            }
        }
    }

    pub fn unwatch_plugin_channel(&self, ch: &ChannelId, channel: &str) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watched_plugin_channels.remove(channel);
            }
        }
    }

    pub fn has_plugin_channel_subscribers(&self, channel_or_prefix: &str) -> bool {
        self.channels
            .lock()
            .ok()
            .map(|guard| {
                guard.values().any(|st| {
                    st.watched_plugin_channels
                        .iter()
                        .any(|c| c == channel_or_prefix || c.starts_with(channel_or_prefix))
                })
            })
            .unwrap_or(false)
    }

    /// Broadcasts a refreshed `plugin.list` snapshot to all channels watching `plugins`.
    pub fn broadcast_plugins_snapshot(&self, payload: Value) {
        let evt = json!({
            "t": "evt",
            "c": "plugins",
            "d": payload,
        });
        if let Ok(guard) = self.channels.lock() {
            for st in guard.values() {
                if st.watching_plugins {
                    let _ = st.push_tx.send(evt.clone());
                }
            }
        }
    }

    /// Broadcasts `capabilities.changed` to all connected channels when plugins toggle/install/remove.
    pub fn broadcast_capabilities_changed(&self, plugins_caps: Value) {
        let has_quotas = plugins_caps
            .as_object()
            .and_then(|m| m.get("quotas"))
            .is_some();
        let evt = json!({
            "t": "evt",
            "c": "capabilities",
            "d": {
                "capabilities": {
                    "quotas": has_quotas,
                    "plugins": plugins_caps,
                }
            },
        });
        if let Ok(guard) = self.channels.lock() {
            for st in guard.values() {
                let _ = st.push_tx.send(evt.clone());
            }
        }
    }

    /// Records the latest observed quotas payload as the baseline for diffing subsequent
    /// background polls without broadcasting a duplicate event.
    pub fn record_quotas_snapshot(&self, payload: &Value) {
        let fp = quotas_payload_fingerprint(payload);
        if let Ok(mut guard) = self.quotas_poll.lock() {
            guard.last_poll_at = Some(Instant::now());
            guard.last_fingerprint = Some(fp);
        }
    }

    /// Updates the quotas baseline and broadcasts the payload to all channels subscribed
    /// to `quotas` (e.g. after an explicit `quotas.snapshot(refresh: true)`).
    pub fn record_and_broadcast_quotas(&self, payload: Value) {
        let fp = quotas_payload_fingerprint(&payload);
        if let Ok(mut guard) = self.quotas_poll.lock() {
            guard.last_poll_at = Some(Instant::now());
            guard.last_fingerprint = Some(fp);
        }
        self.broadcast_plugin_event("quotas", payload);
    }

    /// Broadcasts an event emitted by a plugin stdio RPC bridge to all channels subscribed
    /// to `channel` (e.g. `smartlist`, `workflows`, `workflow:<id>`, `quotas`).
    pub fn broadcast_plugin_event(&self, channel: &str, data: Value) {
        if channel == "plugins" {
            self.broadcast_plugins_snapshot(data);
            return;
        }
        if channel == "capabilities" {
            let evt = json!({ "t": "evt", "c": "capabilities", "d": data });
            if let Ok(guard) = self.channels.lock() {
                for st in guard.values() {
                    let _ = st.push_tx.send(evt.clone());
                }
            }
            return;
        }
        let evt = json!({
            "t": "evt",
            "c": channel,
            "d": data,
        });
        if let Ok(guard) = self.channels.lock() {
            for st in guard.values() {
                if st.watched_plugin_channels.contains(channel) {
                    let _ = st.push_tx.send(evt.clone());
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn watch_session(
        &self,
        ch: &ChannelId,
        key: String,
        newest_seq: u64,
        generation: u64,
        tail_hash: u64,
        live: bool,
        attention: String,
    ) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watched_sessions.insert(
                    key,
                    WatchedSessionCursor {
                        newest_seq,
                        generation,
                        tail_hash,
                        live,
                        attention,
                    },
                );
            }
        }
    }

    pub fn unwatch_session(&self, ch: &ChannelId, key: &str) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                st.watched_sessions.remove(key);
            }
        }
    }

    /// Immediately broadcasts a layout snapshot event to all channels watching `layout`.
    fn has_stale_layout_watcher(&self, revision: i64) -> bool {
        self.channels.lock().ok().is_some_and(|g| {
            g.values()
                .any(|st| st.watching_layout && st.last_layout_revision != revision)
        })
    }

    fn has_stale_sessions_watcher(&self, version: &str) -> bool {
        self.channels.lock().ok().is_some_and(|g| {
            g.values()
                .any(|st| st.watching_sessions && st.last_sessions_version != version)
        })
    }

    pub fn broadcast_layout(&self, revision: i64, payload: Value) {
        let evt = json!({
            "t": "evt",
            "c": "layout",
            "d": payload,
        });
        if let Ok(mut guard) = self.channels.lock() {
            for st in guard.values_mut() {
                if st.watching_layout && st.last_layout_revision != revision {
                    st.last_layout_revision = revision;
                    let _ = st.push_tx.send(evt.clone());
                }
            }
        }
    }

    /// Immediately broadcasts a sessions list update to all channels watching `sessions`
    /// if the version changed.
    pub fn broadcast_sessions_if_changed(&self, version: &str, payload: Value) {
        let evt = json!({
            "t": "evt",
            "c": "sessions",
            "d": payload,
        });
        if let Ok(mut guard) = self.channels.lock() {
            for st in guard.values_mut() {
                if st.watching_sessions && st.last_sessions_version != version {
                    st.last_sessions_version = version.to_string();
                    let _ = st.push_tx.send(evt.clone());
                }
            }
        }
    }

    /// Broadcasts an immediate user echo + provisional `working` hint after `input.text(submit=true)`.
    pub fn broadcast_session_input_echo(&self, key: &str, text: &str, command_id: Option<&str>) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let channel = format!("session:{key}");
        let mut echo_d = json!({
            "kind": "echo",
            "session": key,
            "text": trimmed,
        });
        if let Some(cid) = command_id.filter(|s| !s.is_empty()) {
            echo_d["command_id"] = json!(cid);
        }
        let echo_evt = json!({ "t": "evt", "c": channel, "d": echo_d });
        let attn_evt = json!({
            "t": "evt",
            "c": channel,
            "d": {
                "kind": "attention",
                "session": key,
                "attention": "working",
                "provisional": true,
                "live": true,
            }
        });
        if let Ok(guard) = self.channels.lock() {
            for st in guard.values() {
                if st.watched_sessions.contains_key(key) {
                    let _ = st.push_tx.send(echo_evt.clone());
                    let _ = st.push_tx.send(attn_evt.clone());
                }
            }
        }
    }

    /// Broadcasts a `kind: "notification"` event on the `"sessions"` channel to all
    /// channels watching `sessions` on this hub.
    pub fn broadcast_sessions_notification(&self, notification_kind: &str, summary: Value) {
        let evt = json!({
            "t": "evt",
            "c": "sessions",
            "d": {
                "kind": "notification",
                "notification_kind": notification_kind,
                "notification": summary,
            }
        });
        if let Ok(guard) = self.channels.lock() {
            for st in guard.values() {
                if st.watching_sessions {
                    let _ = st.push_tx.send(evt.clone());
                }
            }
        }
    }

    /// Pushes a `kind: "metadata"` event carrying a full `SessionSummary` on `session:<key>`.
    pub fn push_session_metadata(&self, ch: &ChannelId, key: &str, summary: Value) {
        let evt = json!({
            "t": "evt",
            "c": format!("session:{key}"),
            "d": {
                "kind": "metadata",
                "session": key,
                "summary": summary,
            }
        });
        if let Ok(guard) = self.channels.lock() {
            if let Some(st) = guard.get(ch) {
                if st.watched_sessions.contains_key(key) {
                    let _ = st.push_tx.send(evt);
                }
            }
        }
    }

    /// Pushes an authoritative `attention` / `live` change for a watched session.
    pub fn push_session_attention(&self, ch: &ChannelId, key: &str, live: bool, attention: &str) {
        let evt = json!({
            "t": "evt",
            "c": format!("session:{key}"),
            "d": {
                "kind": "attention",
                "session": key,
                "attention": attention,
                "live": live,
            }
        });
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                if let Some(cur) = st.watched_sessions.get_mut(key) {
                    cur.live = live;
                    cur.attention = attention.to_string();
                    let _ = st.push_tx.send(evt);
                }
            }
        }
    }

    /// Pushes incremental messages (or a full `history_reset` on generation change) for a watched session.
    #[allow(clippy::too_many_arguments)]
    pub fn push_session_update(
        &self,
        ch: &ChannelId,
        key: &str,
        kind: &str,
        messages: Vec<Value>,
        oldest_seq: u64,
        newest_seq: u64,
        has_more: bool,
        total: u64,
        generation: u64,
        tail_hash: u64,
        live: bool,
        attention: &str,
    ) {
        if messages.is_empty() && kind != "history_reset" {
            return;
        }
        let from_seq = messages
            .first()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let d = if kind == "history_reset" {
            json!({
                "version": 1,
                "kind": "history_reset",
                "resume": "tail",
                "session": key,
                "generation": generation,
                "oldest_seq": oldest_seq,
                "newest_seq": newest_seq,
                "has_more": has_more,
                "total": total,
                "live": live,
                "attention": attention,
                "messages": messages,
            })
        } else {
            json!({
                "kind": kind,
                "session": key,
                "generation": generation,
                "from_seq": from_seq,
                "newest_seq": newest_seq,
                "live": live,
                "attention": attention,
                "messages": messages,
            })
        };
        let evt = json!({
            "t": "evt",
            "c": format!("session:{key}"),
            "d": d,
        });
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                if st.watched_sessions.contains_key(key) {
                    st.watched_sessions.insert(
                        key.to_string(),
                        WatchedSessionCursor {
                            newest_seq,
                            generation,
                            tail_hash,
                            live,
                            attention: attention.to_string(),
                        },
                    );
                    let _ = st.push_tx.send(evt);
                }
            }
        }
    }

    /// Spawns a lightweight background poller that checks active `sessions.watch`,
    /// `layout.watch`, and `session.watch` subscriptions and pushes Server Push events
    /// only when underlying data actually changes.
    pub fn spawn_watcher_loop(
        &self,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        register_active_hub_channels(&self.channels);
        let hub = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        let hub_clone = hub.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            hub_clone.poll_once();
                        }).await;
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }

    pub fn poll_once(&self) {
        let (any_sessions, any_layout, any_quotas, watched_pairs): (
            bool,
            bool,
            bool,
            Vec<(ChannelId, String, WatchedSessionCursor)>,
        ) = {
            let Ok(guard) = self.channels.lock() else {
                return;
            };
            let any_s = guard.values().any(|s| s.watching_sessions);
            let any_l = guard.values().any(|s| s.watching_layout);
            let any_q = guard
                .values()
                .any(|s| s.watched_plugin_channels.contains("quotas"));
            let mut pairs = Vec::new();
            for (ch, st) in guard.iter() {
                for (k, cur) in &st.watched_sessions {
                    pairs.push((*ch, k.clone(), cur.clone()));
                }
            }
            (any_s, any_l, any_q, pairs)
        };

        if any_sessions {
            let (ver, payload_arc) = crate::rpc::session_list::default_sessions_list_cached();
            if !ver.is_empty() && self.has_stale_sessions_watcher(&ver) {
                self.broadcast_sessions_if_changed(&ver, (*payload_arc).clone());
            }
        }

        if any_layout {
            let snap = corral_core::layout::LayoutStore::default_store().read_snapshot();
            let rev = snap.revision;
            if self.has_stale_layout_watcher(rev) {
                let payload = crate::worker::layout_wire_payload(&snap);
                self.broadcast_layout(rev, payload);
            }
        }

        if any_quotas {
            let due = self
                .quotas_poll
                .lock()
                .ok()
                .map(|g| {
                    g.last_poll_at
                        .is_none_or(|t| t.elapsed() >= QUOTAS_POLL_INTERVAL)
                })
                .unwrap_or(false);
            if due {
                if let Ok(mut guard) = self.quotas_poll.lock() {
                    guard.last_poll_at = Some(Instant::now());
                }
                let payload = crate::rpc::plugins::fetch_quotas_snapshot(false);
                let fp = quotas_payload_fingerprint(&payload);
                let changed = self
                    .quotas_poll
                    .lock()
                    .ok()
                    .map(|mut guard| {
                        let is_diff = guard.last_fingerprint.as_deref() != Some(fp.as_str());
                        guard.last_fingerprint = Some(fp);
                        is_diff
                    })
                    .unwrap_or(false);
                if changed {
                    self.broadcast_plugin_event("quotas", payload);
                }
            }
        }

        if !watched_pairs.is_empty() {
            // Deduplicate transcript reads across channels watching the same session
            let unique_keys: HashSet<String> =
                watched_pairs.iter().map(|(_, k, _)| k.clone()).collect();
            let mut pages: HashMap<String, Value> = HashMap::new();
            for key in unique_keys {
                if let Ok(page) = crate::worker::build_messages_page(&key, &json!({ "limit": 200 }))
                {
                    pages.insert(key, page);
                }
            }
            for (ch, key, prev) in watched_pairs {
                let Some(page) = pages.get(&key) else {
                    continue;
                };
                let oldest = page.get("oldest_seq").and_then(Value::as_u64).unwrap_or(0);
                let newest = page.get("newest_seq").and_then(Value::as_u64).unwrap_or(0);
                let has_more = page
                    .get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let total = page.get("total").and_then(Value::as_u64).unwrap_or(0);
                let generation = page.get("generation").and_then(Value::as_u64).unwrap_or(0);
                let live = page.get("live").and_then(Value::as_bool).unwrap_or(false);
                let attention = page
                    .get("attention")
                    .and_then(Value::as_str)
                    .unwrap_or("none");
                let tail_hash = hash_last_message(page);
                let state_changed = live != prev.live || attention != prev.attention;

                if prev.generation > 0 && generation > 0 && generation != prev.generation {
                    let all_tail: Vec<Value> = page
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    self.push_session_update(
                        &ch,
                        &key,
                        "history_reset",
                        all_tail,
                        oldest,
                        newest,
                        has_more,
                        total,
                        generation,
                        tail_hash,
                        live,
                        attention,
                    );
                    if state_changed {
                        self.push_session_attention(&ch, &key, live, attention);
                    }
                } else if newest > prev.newest_seq {
                    let delta: Vec<Value> = page
                        .get("messages")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter(|m| {
                                    m.get("seq").and_then(Value::as_u64).unwrap_or(0)
                                        > prev.newest_seq
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    self.push_session_update(
                        &ch, &key, "messages", delta, oldest, newest, has_more, total, generation,
                        tail_hash, live, attention,
                    );
                    if state_changed {
                        self.push_session_attention(&ch, &key, live, attention);
                    }
                } else if newest > 0 && tail_hash != prev.tail_hash {
                    let last_only: Vec<Value> = page
                        .get("messages")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.last())
                        .cloned()
                        .into_iter()
                        .collect();
                    self.push_session_update(
                        &ch, &key, "messages", last_only, oldest, newest, has_more, total,
                        generation, tail_hash, live, attention,
                    );
                    if state_changed {
                        self.push_session_attention(&ch, &key, live, attention);
                    }
                } else if state_changed {
                    self.push_session_attention(&ch, &key, live, attention);
                }
                if state_changed {
                    if let Some(summary) =
                        crate::rpc::session_list::build_session_summary_by_key(&key)
                    {
                        self.push_session_metadata(&ch, &key, summary);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_hub_pushes_sessions_and_layout_events_on_change() {
        let hub = SubscriptionHub::new();
        let ch = [1u8; 16];
        let (tx, mut rx) = mpsc::unbounded_channel();
        hub.register_channel(ch, tx);
        hub.watch_sessions(&ch, "v1:old".to_string());
        hub.watch_layout(&ch, 1);

        // Same version should NOT push
        hub.broadcast_sessions_if_changed("v1:old", json!({"version": "v1:old", "sessions": []}));
        assert!(rx.try_recv().is_err());

        // New version SHOULD push `sessions` event
        hub.broadcast_sessions_if_changed("v1:new", json!({"version": "v1:new", "sessions": []}));
        let evt1 = rx.try_recv().expect("expected sessions push event");
        assert_eq!(evt1["t"], "evt");
        assert_eq!(evt1["c"], "sessions");
        assert_eq!(evt1["d"]["version"], "v1:new");

        // Layout revision bump SHOULD push `layout` event
        hub.broadcast_layout(
            2,
            json!({"revision": 2, "groups": [], "pinned_sessions": {}}),
        );
        let evt2 = rx.try_recv().expect("expected layout push event");
        assert_eq!(evt2["t"], "evt");
        assert_eq!(evt2["c"], "layout");
        assert_eq!(evt2["d"]["revision"], 2);

        // Unwatch stops further pushes
        hub.unwatch_sessions(&ch);
        hub.broadcast_sessions_if_changed(
            "v1:newer",
            json!({"version": "v1:newer", "sessions": []}),
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn quotas_fingerprint_ignores_volatile_timestamps_and_detects_quota_changes() {
        let a = json!({
            "available": true,
            "fetched_at": 100.0,
            "snapshot": {
                "generated_at": "2026-12-05T16:00:00Z",
                "accounts": [{ "id": "u1", "quotas": [{ "used": 10, "limit": 100 }] }]
            }
        });
        let b = json!({
            "available": true,
            "fetched_at": 200.0,
            "snapshot": {
                "generated_at": "2026-12-05T16:05:00Z",
                "accounts": [{ "id": "u1", "quotas": [{ "used": 10, "limit": 100 }] }]
            }
        });
        let c = json!({
            "available": true,
            "fetched_at": 200.0,
            "snapshot": {
                "generated_at": "2026-12-05T16:05:00Z",
                "accounts": [{ "id": "u1", "quotas": [{ "used": 15, "limit": 100 }] }]
            }
        });
        assert_eq!(
            quotas_payload_fingerprint(&a),
            quotas_payload_fingerprint(&b)
        );
        assert_ne!(
            quotas_payload_fingerprint(&b),
            quotas_payload_fingerprint(&c)
        );

        let hub = SubscriptionHub::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ch: ChannelId = [1u8; 16];
        hub.register_channel(ch, tx);
        hub.watch_plugin_channel(&ch, "quotas");
        hub.record_and_broadcast_quotas(c.clone());
        let evt = rx.try_recv().expect("expected quotas push event");
        assert_eq!(evt["c"], "quotas");
        assert_eq!(evt["d"]["available"], true);
        assert_eq!(evt["d"]["snapshot"]["accounts"][0]["quotas"][0]["used"], 15);
    }

    #[test]
    fn session_watch_pushes_attention_history_reset_and_input_echo() {
        let hub = SubscriptionHub::new();
        let ch: ChannelId = [2u8; 16];
        let (tx, mut rx) = mpsc::unbounded_channel();
        hub.register_channel(ch, tx);
        hub.watch_session(
            &ch,
            "antigravity:d6cd5b8a".into(),
            10,
            100,
            12345,
            true,
            "working".into(),
        );

        // Attention transition working -> none emits `kind: "attention"`
        hub.push_session_attention(&ch, "antigravity:d6cd5b8a", true, "none");
        let e1 = rx.try_recv().expect("expected attention event");
        assert_eq!(e1["c"], "session:antigravity:d6cd5b8a");
        assert_eq!(e1["d"]["kind"], "attention");
        assert_eq!(e1["d"]["attention"], "none");
        assert_eq!(e1["d"]["live"], true);

        // Generation change emits `kind: "history_reset"` with snapshot fields
        hub.push_session_update(
            &ch,
            "antigravity:d6cd5b8a",
            "history_reset",
            vec![json!({"seq": 1, "role": "assistant", "text": "Quota reached"})],
            1,
            1,
            false,
            1,
            101,
            999,
            true,
            "none",
        );
        let e2 = rx.try_recv().expect("expected history_reset event");
        assert_eq!(e2["d"]["kind"], "history_reset");
        assert_eq!(e2["d"]["generation"], 101);
        assert_eq!(e2["d"]["oldest_seq"], 1);
        assert_eq!(e2["d"]["newest_seq"], 1);

        // Input echo emits `echo` + provisional `working` attention
        hub.broadcast_session_input_echo("antigravity:d6cd5b8a", "hello", Some("cmd-1"));
        let e3 = rx.try_recv().expect("expected echo event");
        let e4 = rx.try_recv().expect("expected provisional attention event");
        assert_eq!(e3["d"]["kind"], "echo");
        assert_eq!(e3["d"]["text"], "hello");
        assert_eq!(e3["d"]["command_id"], "cmd-1");
        assert_eq!(e4["d"]["kind"], "attention");
        assert_eq!(e4["d"]["attention"], "working");
        assert_eq!(e4["d"]["provisional"], true);
    }
}
