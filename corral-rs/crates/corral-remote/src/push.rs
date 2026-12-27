//! Server Push subscription hub for `sessions.watch`, `session.watch`, `layout.watch`,
//! and interactive `terminal.attach` streams.
//!
//! Works identically over both local UDS gateway (`worker.rs`) and outbound relay
//! (`relay_client.rs`) via per-channel `mpsc::UnboundedSender<Value>` push sinks.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::live_stream::{ChannelBaseline, HeldEventQueue};
use crate::protocol::ChannelId;
use crate::terminal::TerminalStreamManager;

#[derive(Clone, Debug, Default)]
struct WatchedSessionCursor {
    newest_seq: u64,
    generation: u64,
    tail_hash: u64,
    live: bool,
    attention: String,
    marker: String,
    model_initialized: bool,
    model: Option<String>,
    reasoning_level: Option<String>,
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
    /// Direct FIFO transport sink (`(channel_id, payload, wants_deflate)`) shared with RPC
    /// responses so `session.watch` baselines and `session:<key>` events are strictly ordered.
    direct_tx: Option<mpsc::UnboundedSender<(ChannelId, Value, bool)>>,
    /// Paired control-plane channel when this channel is an attached data plane.
    control_channel: Option<ChannelId>,
    /// Whether this client opted into ephemeral chat streaming (`want_chat_streaming: true`).
    chat_streaming: bool,
    watching_sessions: bool,
    last_sessions_version: String,
    watching_layout: bool,
    last_layout_revision: i64,
    /// `session_key -> WatchedSessionCursor`
    watched_sessions: HashMap<String, WatchedSessionCursor>,
    /// Per-channel held event queues active during `session.watch` snapshot handoff.
    held_events: HashMap<String, HeldEventQueue>,
    watching_plugins: bool,
    /// Arbitrary plugin event channels (`smartlist`, `workflows`, `workflow:<id>`, `quotas`).
    watched_plugin_channels: HashSet<String>,
    /// Last OSC 11/10 theme report received from this writable client.
    terminal_theme: Option<Vec<u8>>,
}

impl ChannelWatchState {
    fn send_event_direct(&self, ch: ChannelId, evt: Value) {
        if let Some(ref dtx) = self.direct_tx {
            let _ = dtx.send((ch, evt, false));
        } else {
            let _ = self.push_tx.send(evt);
        }
    }

    fn send_response_direct(&self, ch: ChannelId, resp: Value, wants_deflate: bool) -> bool {
        if let Some(ref dtx) = self.direct_tx {
            dtx.send((ch, resp, wants_deflate)).is_ok()
        } else {
            self.push_tx.send(resp).is_ok()
        }
    }

    /// Delivers a `session:<key>` event or queues it behind an active baseline gate.
    fn deliver_session_event(&mut self, ch: ChannelId, channel: &str, evt: Value) {
        if let Some(held) = self.held_events.get_mut(channel) {
            held.append(evt);
        } else {
            self.send_event_direct(ch, evt);
        }
    }
}

#[derive(Default)]
struct QuotasPollState {
    last_poll_at: Option<Instant>,
    last_fingerprint: Option<String>,
    in_flight: Arc<AtomicBool>,
}

const QUOTAS_POLL_INTERVAL: Duration = Duration::from_secs(15);

type WeakChannelMap = Weak<Mutex<HashMap<ChannelId, ChannelWatchState>>>;

static ACTIVE_HUBS: OnceLock<Mutex<Vec<WeakChannelMap>>> = OnceLock::new();
static SESSIONS_CHANGE_GEN: AtomicU64 = AtomicU64::new(0);
static SESSIONS_CHANGE_TX: OnceLock<watch::Sender<u64>> = OnceLock::new();
static SESSION_ACTIVITY_GEN: AtomicU64 = AtomicU64::new(0);
static SESSION_ACTIVITY_TX: OnceLock<watch::Sender<u64>> = OnceLock::new();
static PENDING_ACTIVITY_KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn sessions_change_sender() -> &'static watch::Sender<u64> {
    SESSIONS_CHANGE_TX.get_or_init(|| watch::channel(0u64).0)
}

fn session_activity_sender() -> &'static watch::Sender<u64> {
    SESSION_ACTIVITY_TX.get_or_init(|| watch::channel(0u64).0)
}

/// Wakes active watcher loops to poll transcript updates for `canonical_key` immediately
/// (e.g., when a live streaming item completes or a turn finishes).
pub fn notify_global_session_activity(canonical_key: &str) {
    if canonical_key.is_empty() {
        return;
    }
    let set = PENDING_ACTIVITY_KEYS.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        guard.insert(canonical_key.to_string());
    }
    let next = SESSION_ACTIVITY_GEN
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let _ = session_activity_sender().send(next);
}

fn drain_pending_activity_keys() -> HashSet<String> {
    let Some(set) = PENDING_ACTIVITY_KEYS.get() else {
        return HashSet::new();
    };
    set.lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
}

/// Returns the latest known durable `newest_seq` for `canonical_key` across active hubs,
/// falling back to 0 when unwatched.
pub fn latest_watched_seq_for_canonical(canonical_key: &str) -> u64 {
    let Some(lock) = ACTIVE_HUBS.get() else {
        return 0;
    };
    let hubs: Vec<Arc<Mutex<HashMap<ChannelId, ChannelWatchState>>>> = {
        let Ok(mut list) = lock.lock() else {
            return 0;
        };
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(Weak::upgrade).collect()
    };
    let mut best = 0u64;
    for channels in hubs {
        if let Ok(guard) = channels.lock() {
            for st in guard.values() {
                for (watched_key, cur) in &st.watched_sessions {
                    if watched_key == canonical_key
                        || crate::rpc::resolve_canonical_session_key(watched_key) == canonical_key
                    {
                        best = best.max(cur.newest_seq);
                    }
                }
            }
        }
    }
    best
}

/// Broadcasts an ephemeral `kind: "stream"` event on `session:<watched_key>` to every
/// opted-in (`want_chat_streaming: true`) channel watching `canonical_key` or an alias of it.
pub fn broadcast_global_stream_event(canonical_key: &str, mut payload: Value) {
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
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("kind".to_string(), json!("stream"));
    }
    for channels in hubs {
        if let Ok(mut guard) = channels.lock() {
            for (&ch_id, st) in guard.iter_mut() {
                if !st.chat_streaming || st.watched_sessions.is_empty() {
                    continue;
                }
                let matching_keys: Vec<String> = st
                    .watched_sessions
                    .keys()
                    .filter(|wk| {
                        wk.as_str() == canonical_key
                            || crate::rpc::resolve_canonical_session_key(wk) == canonical_key
                    })
                    .cloned()
                    .collect();
                for watched_key in matching_keys {
                    let channel = format!("session:{watched_key}");
                    let mut d = payload.clone();
                    if let Some(obj) = d.as_object_mut() {
                        obj.insert("session".to_string(), json!(watched_key));
                    }
                    let evt = json!({
                        "t": "evt",
                        "c": channel,
                        "d": d,
                    });
                    st.deliver_session_event(ch_id, &channel, evt);
                }
            }
        }
    }
}

fn sync_global_watched_opencode() {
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
    let mut watched_oc = HashSet::new();
    for channels in hubs {
        if let Ok(guard) = channels.lock() {
            for st in guard.values() {
                if !st.chat_streaming {
                    continue;
                }
                for key in st.watched_sessions.keys() {
                    let canonical = crate::rpc::resolve_canonical_session_key(key);
                    if let Some(sid) = canonical.strip_prefix("opencode:") {
                        if !sid.is_empty() {
                            watched_oc.insert(sid.to_string());
                        }
                    }
                }
            }
        }
    }
    crate::live_stream::global_live_stream_broker().set_watched_opencode(watched_oc);
}

/// Immediately wakes every active local/relay `SubscriptionHub` watcher loop so updated
/// session lists (red dots, live/attention transitions) push in <15ms instead of waiting
/// for the 1-second periodic poll timer.
pub fn notify_global_sessions_changed() {
    let next = SESSIONS_CHANGE_GEN
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let _ = sessions_change_sender().send(next);
}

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

type ChannelGateMap = HashMap<(ChannelId, String), (Arc<Mutex<()>>, usize)>;

/// Shared subscription hub for all connected channels on a transport (local worker or relay).
#[derive(Clone, Default)]
pub struct SubscriptionHub {
    channels: Arc<Mutex<HashMap<ChannelId, ChannelWatchState>>>,
    channel_gates: Arc<Mutex<ChannelGateMap>>,
    terminals: TerminalStreamManager,
    quotas_poll: Arc<Mutex<QuotasPollState>>,
    last_terminal_theme: Arc<Mutex<Option<Vec<u8>>>>,
}

/// Safe handle passed into `SubscriptionHub::with_channel_baseline` to deliver the
/// `session.watch` response atomically ahead of rebased held frames.
pub struct ChannelBaselineHandle<'a> {
    hub: &'a SubscriptionHub,
    control_ch: ChannelId,
    channel: &'a str,
    baseline: ChannelBaseline,
    flushed: bool,
}

impl<'a> ChannelBaselineHandle<'a> {
    /// Atomically enqueues the `session.watch` response on the control lane, records its
    /// `active_streams` baseline, and flushes all rebased held frames immediately behind it.
    pub fn deliver_response_and_flush(
        &mut self,
        resp: Value,
        payload: &Value,
        wants_deflate: bool,
    ) -> bool {
        self.flushed = true;
        if let Ok(mut guard) = self.hub.channels.lock() {
            if let Some(st) = guard.get_mut(&self.control_ch) {
                let delivered = st.send_response_direct(self.control_ch, resp, wants_deflate);
                if delivered {
                    self.baseline.snapshot(payload);
                }
                if let Some(held) = st.held_events.remove(self.channel) {
                    for frame in held.flush(self.channel, &self.baseline) {
                        st.send_event_direct(self.control_ch, frame);
                    }
                }
                return delivered;
            }
        }
        false
    }
}

impl<'a> Drop for ChannelBaselineHandle<'a> {
    fn drop(&mut self) {
        if !self.flushed {
            if let Ok(mut guard) = self.hub.channels.lock() {
                if let Some(st) = guard.get_mut(&self.control_ch) {
                    if let Some(held) = st.held_events.remove(self.channel) {
                        for frame in held.flush(self.channel, &self.baseline) {
                            st.send_event_direct(self.control_ch, frame);
                        }
                    }
                }
            }
        }
    }
}

impl SubscriptionHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn terminals(&self) -> &TerminalStreamManager {
        &self.terminals
    }

    pub fn register_channel(&self, ch: ChannelId, push_tx: mpsc::UnboundedSender<Value>) {
        self.register_channel_inner(ch, push_tx, None);
    }

    pub fn register_channel_with_direct(
        &self,
        ch: ChannelId,
        push_tx: mpsc::UnboundedSender<Value>,
        direct_tx: mpsc::UnboundedSender<(ChannelId, Value, bool)>,
    ) {
        self.register_channel_inner(ch, push_tx, Some(direct_tx));
    }

    fn register_channel_inner(
        &self,
        ch: ChannelId,
        push_tx: mpsc::UnboundedSender<Value>,
        direct_tx: Option<mpsc::UnboundedSender<(ChannelId, Value, bool)>>,
    ) {
        if let Ok(mut guard) = self.channels.lock() {
            guard.insert(
                ch,
                ChannelWatchState {
                    push_tx,
                    direct_tx,
                    control_channel: None,
                    chat_streaming: false,
                    watching_sessions: false,
                    last_sessions_version: String::new(),
                    watching_layout: false,
                    last_layout_revision: 0,
                    watched_sessions: HashMap::new(),
                    held_events: HashMap::new(),
                    watching_plugins: false,
                    watched_plugin_channels: HashSet::new(),
                    terminal_theme: None,
                },
            );
        }
    }

    /// Links a data-plane channel to its paired control-plane channel so `session.watch`,
    /// `session.unwatch`, and `chat_streaming` state resolve to the logical client's control lane.
    pub fn bind_data_plane(&self, data_ch: &ChannelId, control_ch: ChannelId) {
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(data_ch) {
                st.control_channel = Some(control_ch);
            }
        }
    }

    /// Returns the paired control-plane channel when `ch` is an attached data plane (and its
    /// control channel is still connected), or `ch` itself otherwise.
    pub fn control_channel_for(&self, ch: &ChannelId) -> ChannelId {
        if let Ok(guard) = self.channels.lock() {
            if let Some(ctrl) = guard.get(ch).and_then(|st| st.control_channel) {
                if guard.contains_key(&ctrl) {
                    return ctrl;
                }
            }
        }
        *ch
    }

    pub fn set_chat_streaming(&self, ch: &ChannelId, enabled: bool) {
        let ctrl = self.control_channel_for(ch);
        let changed = if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(&ctrl) {
                let prev = st.chat_streaming;
                st.chat_streaming = enabled;
                prev != enabled
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            sync_global_watched_opencode();
        }
    }

    pub fn is_chat_streaming(&self, ch: &ChannelId) -> bool {
        let ctrl = self.control_channel_for(ch);
        self.channels
            .lock()
            .ok()
            .and_then(|g| g.get(&ctrl).map(|st| st.chat_streaming))
            .unwrap_or(false)
    }

    fn acquire_channel_gate(&self, control_ch: ChannelId, channel: &str) -> Arc<Mutex<()>> {
        let mut gates = self.channel_gates.lock().unwrap_or_else(|e| e.into_inner());
        let entry = gates
            .entry((control_ch, channel.to_string()))
            .or_insert_with(|| (Arc::new(Mutex::new(())), 0));
        entry.1 += 1;
        Arc::clone(&entry.0)
    }

    fn release_channel_gate(&self, control_ch: &ChannelId, channel: &str) {
        let mut gates = self.channel_gates.lock().unwrap_or_else(|e| e.into_inner());
        let key = (*control_ch, channel.to_string());
        if let Some(entry) = gates.get_mut(&key) {
            if entry.1 <= 1 {
                gates.remove(&key);
            } else {
                entry.1 -= 1;
            }
        }
    }

    /// Serializes `session.watch` snapshot handoffs per `(control_ch, channel)` and holds all
    /// `session:<key>` events on `control_ch` until the response is enqueued and flushed.
    pub fn with_channel_baseline<R, F>(&self, control_ch: ChannelId, channel: &str, f: F) -> R
    where
        F: FnOnce(&mut ChannelBaselineHandle<'_>) -> R,
    {
        let gate = self.acquire_channel_gate(control_ch, channel);
        let result = {
            let _gate_guard = gate.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(mut guard) = self.channels.lock() {
                if let Some(st) = guard.get_mut(&control_ch) {
                    st.held_events
                        .insert(channel.to_string(), HeldEventQueue::default());
                }
            }
            let mut handle = ChannelBaselineHandle {
                hub: self,
                control_ch,
                channel,
                baseline: ChannelBaseline::default(),
                flushed: false,
            };
            f(&mut handle)
        };
        self.release_channel_gate(&control_ch, channel);
        result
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
        let had_watched = if let Ok(mut guard) = self.channels.lock() {
            guard
                .remove(ch)
                .is_some_and(|st| !st.watched_sessions.is_empty())
        } else {
            false
        };
        if had_watched {
            sync_global_watched_opencode();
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
        let ctrl = self.control_channel_for(ch);
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(&ctrl) {
                st.watched_plugin_channels.insert(channel.into());
            }
        }
    }

    pub fn unwatch_plugin_channel(&self, ch: &ChannelId, channel: &str) {
        let ctrl = self.control_channel_for(ch);
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(&ctrl) {
                st.watched_plugin_channels.remove(channel);
            }
        }
    }

    pub(crate) fn is_orphaned_and_empty(&self) -> bool {
        if Arc::strong_count(&self.channels) > 1 {
            return false;
        }
        self.channels.lock().map(|g| g.is_empty()).unwrap_or(true)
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

    /// Broadcasts `capabilities.changed` to all connected channels when plugins or Coco toggle.
    pub fn broadcast_capabilities_changed(&self, plugins_caps: Value) {
        let has_quotas = plugins_caps
            .as_object()
            .and_then(|m| m.get("quotas"))
            .is_some();
        let coco_enabled = corral_core::coco_frontoffice::coco_enabled();
        let evt = json!({
            "t": "evt",
            "c": "capabilities",
            "d": {
                "capabilities": {
                    "quotas": has_quotas,
                    "coco_enabled": coco_enabled,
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
            for (&ch_id, st) in guard.iter() {
                if st.watched_plugin_channels.contains(channel) {
                    st.send_event_direct(ch_id, evt.clone());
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
        marker: String,
    ) {
        let ctrl = self.control_channel_for(ch);
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(&ctrl) {
                st.watched_sessions.insert(
                    key,
                    WatchedSessionCursor {
                        newest_seq,
                        generation,
                        tail_hash,
                        live,
                        attention,
                        marker,
                        model_initialized: false,
                        model: None,
                        reasoning_level: None,
                    },
                );
            }
        }
        sync_global_watched_opencode();
    }

    pub fn unwatch_session(&self, ch: &ChannelId, key: &str) {
        let ctrl = self.control_channel_for(ch);
        let removed = if let Ok(mut guard) = self.channels.lock() {
            guard
                .get_mut(&ctrl)
                .is_some_and(|st| st.watched_sessions.remove(key).is_some())
        } else {
            false
        };
        if removed {
            sync_global_watched_opencode();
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
        let normalized = corral_core::chat_projection::normalize_chat_line_endings(text);
        let trimmed = normalized.trim();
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
        if let Ok(mut guard) = self.channels.lock() {
            for (&ch_id, st) in guard.iter_mut() {
                if st.watched_sessions.contains_key(key) {
                    st.deliver_session_event(ch_id, &channel, echo_evt.clone());
                    st.deliver_session_event(ch_id, &channel, attn_evt.clone());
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
        let channel = format!("session:{key}");
        let evt = json!({
            "t": "evt",
            "c": channel,
            "d": {
                "kind": "metadata",
                "session": key,
                "summary": summary,
            }
        });
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                if st.watched_sessions.contains_key(key) {
                    st.deliver_session_event(*ch, &channel, evt);
                }
            }
        }
    }

    /// Pushes an authoritative `attention` / `marker` / `live` change for a watched session.
    pub fn push_session_attention(
        &self,
        ch: &ChannelId,
        key: &str,
        live: bool,
        attention: &str,
        marker: &str,
    ) {
        let channel = format!("session:{key}");
        let evt = json!({
            "t": "evt",
            "c": channel,
            "d": {
                "kind": "attention",
                "session": key,
                "attention": attention,
                "marker": marker,
                "live": live,
            }
        });
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                if let Some(cur) = st.watched_sessions.get_mut(key) {
                    cur.live = live;
                    cur.attention = attention.to_string();
                    cur.marker = marker.to_string();
                    st.deliver_session_event(*ch, &channel, evt);
                }
            }
        }
    }

    pub fn seed_watched_session_model(
        &self,
        ch: &ChannelId,
        key: &str,
        model: Option<String>,
        reasoning_level: Option<String>,
    ) {
        let ctrl = self.control_channel_for(ch);
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(&ctrl) {
                if let Some(cur) = st.watched_sessions.get_mut(key) {
                    cur.model_initialized = true;
                    cur.model = model;
                    cur.reasoning_level = reasoning_level;
                }
            }
        }
    }

    pub fn push_session_model(
        &self,
        ch: &ChannelId,
        key: &str,
        model: Option<&str>,
        reasoning_level: Option<&str>,
        model_catalog: Option<&Value>,
    ) {
        let channel = format!("session:{key}");
        let mut d = json!({
            "kind": "model",
            "session": key,
            "model": model,
            "reasoning_level": reasoning_level,
        });
        if let Some(cat) = model_catalog {
            d["model_catalog"] = cat.clone();
        }
        let evt = json!({
            "t": "evt",
            "c": channel,
            "d": d,
        });
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                if let Some(cur) = st.watched_sessions.get_mut(key) {
                    cur.model_initialized = true;
                    cur.model = model.map(str::to_string);
                    cur.reasoning_level = reasoning_level.map(str::to_string);
                    st.deliver_session_event(*ch, &channel, evt);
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
        marker: &str,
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
                "marker": marker,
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
                "marker": marker,
                "messages": messages,
            })
        };
        let channel = format!("session:{key}");
        let evt = json!({
            "t": "evt",
            "c": channel,
            "d": d,
        });
        if let Ok(mut guard) = self.channels.lock() {
            if let Some(st) = guard.get_mut(ch) {
                if let Some(prev) = st.watched_sessions.get(key).cloned() {
                    st.watched_sessions.insert(
                        key.to_string(),
                        WatchedSessionCursor {
                            newest_seq,
                            generation,
                            tail_hash,
                            live,
                            attention: attention.to_string(),
                            marker: marker.to_string(),
                            model_initialized: prev.model_initialized,
                            model: prev.model,
                            reasoning_level: prev.reasoning_level,
                        },
                    );
                    st.deliver_session_event(*ch, &channel, evt);
                }
            }
        }
    }

    /// Spawns a lightweight background poller that checks active `sessions.watch`,
    /// `layout.watch`, and `session.watch` subscriptions and pushes Server Push events
    /// only when underlying data actually changes. Also reacts immediately to
    /// `notify_global_sessions_changed()` and `notify_global_session_activity()` so
    /// daemon updates and completed live turns hand off in milliseconds.
    pub fn spawn_watcher_loop(
        &self,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        register_active_hub_channels(&self.channels);
        let hub = self.clone();
        let mut sessions_rx = sessions_change_sender().subscribe();
        let mut activity_rx = session_activity_sender().subscribe();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.tick().await;
            loop {
                tokio::select! {
                    changed = sessions_rx.changed() => {
                        if changed.is_ok() {
                            let hub_clone = hub.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                hub_clone.poll_sessions_and_layout_only();
                            }).await;
                        }
                    }
                    act = activity_rx.changed() => {
                        if act.is_ok() {
                            let keys = drain_pending_activity_keys();
                            if !keys.is_empty() {
                                let hub_clone = hub.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    hub_clone.poll_watched_sessions_for_canonical_keys(&keys);
                                }).await;
                            }
                        }
                    }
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

    /// Fast-path push invoked immediately on daemon snapshot/attention updates:
    /// broadcasts `sessions` (red dots / live state) and `layout` without waiting
    /// on slow per-session transcript reads or plugin quota RPCs.
    pub fn poll_sessions_and_layout_only(&self) {
        let (any_sessions, any_layout) = {
            let Ok(guard) = self.channels.lock() else {
                return;
            };
            (
                guard.values().any(|s| s.watching_sessions),
                guard.values().any(|s| s.watching_layout),
            )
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
    }

    pub fn poll_once(&self) {
        // Converge any deferred model/effort switches whose sessions have become idle.
        crate::rpc::sessions::flush_all_idle_pending_model_switches();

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
            let maybe_flag = self.quotas_poll.lock().ok().and_then(|mut g| {
                let due = g
                    .last_poll_at
                    .is_none_or(|t| t.elapsed() >= QUOTAS_POLL_INTERVAL);
                if due
                    && g.in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    g.last_poll_at = Some(Instant::now());
                    Some(Arc::clone(&g.in_flight))
                } else {
                    None
                }
            });
            if let Some(in_flight) = maybe_flag {
                let hub_q = self.clone();
                std::thread::Builder::new()
                    .name("corral-quotas-poll".into())
                    .spawn(move || {
                        let payload = crate::rpc::plugins::fetch_quotas_snapshot(false);
                        let fp = quotas_payload_fingerprint(&payload);
                        let changed = hub_q
                            .quotas_poll
                            .lock()
                            .ok()
                            .map(|mut guard| {
                                let is_diff =
                                    guard.last_fingerprint.as_deref() != Some(fp.as_str());
                                guard.last_fingerprint = Some(fp);
                                is_diff
                            })
                            .unwrap_or(false);
                        if changed {
                            hub_q.broadcast_plugin_event("quotas", payload);
                        }
                        in_flight.store(false, Ordering::Release);
                    })
                    .ok();
            }
        }

        if !watched_pairs.is_empty() {
            self.poll_watched_pairs(watched_pairs);
        }
    }

    fn poll_watched_sessions_for_canonical_keys(&self, canonical_keys: &HashSet<String>) {
        let watched_pairs: Vec<(ChannelId, String, WatchedSessionCursor)> = {
            let Ok(guard) = self.channels.lock() else {
                return;
            };
            let mut pairs = Vec::new();
            for (ch, st) in guard.iter() {
                for (k, cur) in &st.watched_sessions {
                    if canonical_keys.contains(k)
                        || canonical_keys.contains(&crate::rpc::resolve_canonical_session_key(k))
                    {
                        pairs.push((*ch, k.clone(), cur.clone()));
                    }
                }
            }
            pairs
        };
        if !watched_pairs.is_empty() {
            self.poll_watched_pairs(watched_pairs);
        }
    }

    fn poll_watched_pairs(&self, watched_pairs: Vec<(ChannelId, String, WatchedSessionCursor)>) {
        // Deduplicate transcript reads across channels watching the same session
        let unique_keys: HashSet<String> =
            watched_pairs.iter().map(|(_, k, _)| k.clone()).collect();
        let mut pages: HashMap<String, Value> = HashMap::new();
        for key in unique_keys {
            if let Ok(page) = crate::worker::build_messages_page(&key, &json!({ "limit": 200 })) {
                pages.insert(key, page);
            }
        }
        let broker = crate::live_stream::global_live_stream_broker();
        for (ch, key, prev) in watched_pairs {
            let Some(page) = pages.get(&key) else {
                continue;
            };
            let canonical_key = crate::rpc::resolve_canonical_session_key(&key);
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
            let marker = page.get("marker").and_then(Value::as_str).unwrap_or("");
            let tail_hash = hash_last_message(page);
            let state_changed =
                live != prev.live || attention != prev.attention || marker != prev.marker;

            if prev.generation > 0 && generation > 0 && generation != prev.generation {
                let all_tail: Vec<Value> = page
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let _ = broker.clear_session(&canonical_key);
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
                    marker,
                );
                if state_changed {
                    self.push_session_attention(&ch, &key, live, attention, marker);
                }
            } else if newest > prev.newest_seq {
                let delta: Vec<Value> = page
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|m| {
                                m.get("seq").and_then(Value::as_u64).unwrap_or(0) > prev.newest_seq
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = broker.reconcile_official(&canonical_key, &delta);
                self.push_session_update(
                    &ch, &key, "messages", delta, oldest, newest, has_more, total, generation,
                    tail_hash, live, attention, marker,
                );
                if state_changed {
                    self.push_session_attention(&ch, &key, live, attention, marker);
                }
            } else if newest > 0 && tail_hash != prev.tail_hash {
                let last_only: Vec<Value> = page
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .cloned()
                    .into_iter()
                    .collect();
                let _ = broker.reconcile_official(&canonical_key, &last_only);
                self.push_session_update(
                    &ch, &key, "messages", last_only, oldest, newest, has_more, total, generation,
                    tail_hash, live, attention, marker,
                );
                if state_changed {
                    self.push_session_attention(&ch, &key, live, attention, marker);
                }
            } else if state_changed {
                self.push_session_attention(&ch, &key, live, attention, marker);
            }
            if state_changed {
                if let Some(summary) = crate::rpc::session_list::build_session_summary_by_key(&key)
                {
                    self.push_session_metadata(&ch, &key, summary);
                }
            }
            let cur_model = page
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let cur_effort = page
                .get("reasoning_level")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if !prev.model_initialized {
                self.seed_watched_session_model(&ch, &key, cur_model, cur_effort);
            } else if cur_model != prev.model || cur_effort != prev.reasoning_level {
                self.push_session_model(
                    &ch,
                    &key,
                    cur_model.as_deref(),
                    cur_effort.as_deref(),
                    page.get("model_catalog"),
                );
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
            "working".into(),
        );

        // Attention transition working -> none emits `kind: "attention"` with `marker`
        hub.push_session_attention(&ch, "antigravity:d6cd5b8a", true, "none", "");
        let e1 = rx.try_recv().expect("expected attention event");
        assert_eq!(e1["c"], "session:antigravity:d6cd5b8a");
        assert_eq!(e1["d"]["kind"], "attention");
        assert_eq!(e1["d"]["attention"], "none");
        assert_eq!(e1["d"]["marker"], "");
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
            "",
        );
        let e2 = rx.try_recv().expect("expected history_reset event");
        assert_eq!(e2["d"]["kind"], "history_reset");
        assert_eq!(e2["d"]["generation"], 101);
        assert_eq!(e2["d"]["oldest_seq"], 1);
        assert_eq!(e2["d"]["newest_seq"], 1);
        assert_eq!(e2["d"]["marker"], "");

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

    #[test]
    fn channel_baseline_holds_stream_events_and_flushes_rebased_after_watch_response_on_control_lane(
    ) {
        let hub = SubscriptionHub::new();
        let ctrl_ch: ChannelId = [0xAAu8; 16];
        let data_ch: ChannelId = [0xBBu8; 16];
        let (ctrl_push_tx, _ctrl_push_rx) = mpsc::unbounded_channel();
        let (data_push_tx, _data_push_rx) = mpsc::unbounded_channel();
        let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<(ChannelId, Value, bool)>();

        hub.register_channel_with_direct(ctrl_ch, ctrl_push_tx, direct_tx.clone());
        hub.register_channel_with_direct(data_ch, data_push_tx, direct_tx);
        hub.bind_data_plane(&data_ch, ctrl_ch);
        hub.set_chat_streaming(&ctrl_ch, true);
        assert!(hub.is_chat_streaming(&data_ch));
        assert_eq!(hub.control_channel_for(&data_ch), ctrl_ch);

        // Watch initiated on data plane registers under the control plane.
        let key = "codex:stream-handoff-test";
        let channel = format!("session:{key}");
        hub.watch_session(
            &data_ch,
            key.into(),
            5,
            10,
            0,
            true,
            "working".into(),
            "working".into(),
        );

        // Simulate baseline gate holding concurrent stream deltas while response is built.
        hub.with_channel_baseline(ctrl_ch, &channel, |baseline| {
            // Deltas rev 2 (already in snapshot) and rev 3 (newer) arrive mid-watch.
            if let Ok(mut guard) = hub.channels.lock() {
                let st = guard.get_mut(&ctrl_ch).unwrap();
                st.deliver_session_event(
                    ctrl_ch,
                    &channel,
                    json!({
                        "t": "evt",
                        "c": channel,
                        "d": { "kind": "stream", "op": "delta", "stream_id": "m1", "rev": 2, "delta": "bb" }
                    }),
                );
                st.deliver_session_event(
                    ctrl_ch,
                    &channel,
                    json!({
                        "t": "evt",
                        "c": channel,
                        "d": { "kind": "stream", "op": "delta", "stream_id": "m1", "rev": 3, "delta": "cc" }
                    }),
                );
            }
            // Nothing should have reached the wire yet while gate is held.
            assert!(direct_rx.try_recv().is_err());

            let payload = json!({
                "kind": "snapshot",
                "active_streams": [
                    { "stream_id": "m1", "rev": 2, "text": "aabb", "after_seq": 5, "complete": false }
                ]
            });
            let resp = json!({ "t": "res", "id": 77, "ok": true, "d": payload });
            assert!(baseline.deliver_response_and_flush(resp, &payload, false));
        });

        // First frame on the control lane MUST be the session.watch response.
        let (ch1, msg1, _) = direct_rx.try_recv().expect("expected watch response");
        assert_eq!(ch1, ctrl_ch);
        assert_eq!(msg1["t"], "res");
        assert_eq!(msg1["id"], 77);

        // Second frame MUST be the rebased delta (rev 3 only, with first_rev=3).
        let (ch2, msg2, _) = direct_rx.try_recv().expect("expected rebased delta");
        assert_eq!(ch2, ctrl_ch);
        assert_eq!(msg2["t"], "evt");
        assert_eq!(msg2["d"]["kind"], "stream");
        assert_eq!(msg2["d"]["op"], "delta");
        assert_eq!(msg2["d"]["first_rev"], 3);
        assert_eq!(msg2["d"]["rev"], 3);
        assert_eq!(msg2["d"]["delta"], "cc");
        assert!(direct_rx.try_recv().is_err());
    }
}
