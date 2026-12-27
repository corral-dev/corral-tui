//! Production multiplexed warm ACP chat-mode engine for unhosted sessions.
//!
//! Default ON for all verified silent-resume ACP runtimes whenever installed:
//! - `antigravity` (`agy acp --dangerously-skip-permissions`)
//! - `opencode` (`opencode acp`)
//! - `claude` (`claude-agent-acp`)
//! - `codex` (`codex-acp`)
//!
//! Policy: default OFF (tmux PTY default so Terminal stays always available).
//! Opt-in: `CORRAL_CHAT_ACP=1|all` or `CORRAL_CHAT_ACP=antigravity,opencode,...`.
//! Missing adapters transparently fall back to tmux hosting.
//!
//! Powered by `corral_core::acp_mux::AcpMuxClient`:
//! - Keeps ONE shared warm ACP subprocess per runtime (Antigravity pre-warmed on
//!   daemon startup; OpenCode/Claude/Codex lazily spawned on first use and kept
//!   warm & multiplexed across concurrent workspaces);
//! - Eliminates CLI TUI trust-workspace dialogs, satisfaction surveys, screen scraping,
//!   and keystroke timing races;
//! - Supports native concurrent steering/queueing on Antigravity/Claude/Codex AND
//!   per-slot FIFO follow-up queueing on OpenCode (which rejects concurrent prompts
//!   with `-32603`);
//! - Streams live `agent_message_chunk` deltas into `LiveStreamBroker`;
//! - Encodes staged image uploads as native ACP `{"type": "image"}` content blocks;
//! - Never cancels an in-flight turn on Terminal switch (`release_if_idle_for_terminal`),
//!   and releases cleanly via `session/close` when idle or on explicit stop/delete/restart.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use seshctl_core::acp_command_for_runtime_with_options;

pub use corral_core::acp_mux::{
    build_prompt_blocks, is_eligible_for_chat_acp, supports_concurrent_prompt, AcpMuxClient,
    AcpStreamEvent, StagedAttachment,
};

use crate::live_stream::{global_live_stream_broker, LiveStreamBroker};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_OPEN_TIMEOUT: Duration = Duration::from_secs(25);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(1800);
const STAGED_ATTACHMENT_TTL: Duration = Duration::from_secs(600);

/// Outcome returned immediately once an ACP turn is accepted for execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpSubmitResult {
    pub reused_warm: bool,
    pub turn_id: String,
    pub steered: bool,
    pub queued: bool,
}

/// Failure mode of an ACP turn submission.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "message", rename_all = "snake_case")]
pub enum AcpSubmitFailure {
    /// Failed before any prompt was sent; callers may safely deliver elsewhere.
    PreDispatch(String),
    /// Prompt dispatch was attempted and its outcome is ambiguous; never replay it elsewhere.
    Ambiguous(String),
}

impl AcpSubmitFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::PreDispatch(msg) | Self::Ambiguous(msg) => msg,
        }
    }

    pub fn into_message(self) -> String {
        match self {
            Self::PreDispatch(msg) | Self::Ambiguous(msg) => msg,
        }
    }
}

/// Outcome returned when `session.new` creates a canonical session over ACP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpCreateResult {
    pub canonical_key: String,
    pub native_id: String,
    pub cwd: String,
    pub turn_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Snapshot metadata for a warm ACP session managed by `AcpChatManager`.
/// Used to project newly created empty ACP sessions (before Turn 1 lands on disk)
/// into `sessions.list`, `session.get`, `session.watch`, `session.setModel`,
/// `session.files`, `session.skills`, and idle Terminal handovers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpWarmSessionMeta {
    pub canonical_key: String,
    pub runtime: String,
    pub native_id: String,
    pub cwd: String,
    pub created_at: f64,
    pub active: bool,
}

/// Runtime child-process diagnostic snapshot reported by `corral acp-broker status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpRuntimeProcessStatus {
    pub runtime: String,
    pub pid: Option<u32>,
    pub alive: bool,
}

/// Streaming/state event emitted by `AcpChatManager` for out-of-process broker subscribers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AcpBrokerEvent {
    State {
        broker_pid: u32,
        state_gen: u64,
        sessions: Vec<AcpWarmSessionMeta>,
    },
    Chunk {
        runtime: String,
        native_id: String,
        turn_id: String,
        text: String,
    },
    Complete {
        runtime: String,
        native_id: String,
        turn_id: String,
        stop_reason: String,
        error: Option<String>,
    },
    TurnFinished {
        canonical_key: String,
    },
}

pub type AcpEventObserver = Arc<dyn Fn(AcpBrokerEvent) + Send + Sync>;

struct AcpSessionSlot {
    runtime: String,
    native_id: String,
    cwd: String,
    created_at: f64,
    client: Mutex<Arc<AcpMuxClient>>,
    active_prompts: AtomicU64,
    cancelled: AtomicBool,
    current_turn_id: Mutex<String>,
    last_applied_model: Mutex<Option<(Option<String>, Option<String>)>>,
    queued_prompts: Mutex<VecDeque<(String, Vec<serde_json::Value>)>>,
    #[cfg(test)]
    queue_test_hook: Mutex<Option<QueueTestHook>>,
}

#[cfg(test)]
type QueueTestHook = Box<dyn FnMut(QueueTestPhase) + Send>;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueTestPhase {
    BeforeIdleTransition,
    BeforeFollowupDispatch,
}

impl AcpSessionSlot {
    fn is_active(&self) -> bool {
        self.active_prompts.load(Ordering::Acquire) > 0
            || !self
                .queued_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    fn to_meta(&self, canonical_key: &str) -> AcpWarmSessionMeta {
        AcpWarmSessionMeta {
            canonical_key: canonical_key.to_string(),
            runtime: self.runtime.clone(),
            native_id: self.native_id.clone(),
            cwd: self.cwd.clone(),
            created_at: self.created_at,
            active: self.is_active(),
        }
    }

    /// Caller must hold `queued_prompts` whenever admission/dequeue can race.
    fn finish_active_locked(&self, canonical_key: &str) -> u64 {
        let remaining = self
            .active_prompts
            .fetch_sub(1, Ordering::AcqRel)
            .saturating_sub(1);
        if remaining == 0 {
            corral_core::acp_mux::unregister_active_acp_key(canonical_key);
        }
        remaining
    }

    #[cfg(test)]
    fn run_queue_test_hook(&self, phase: QueueTestPhase) {
        let hook = self
            .queue_test_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut hook) = hook {
            hook(phase);
        }
    }
}

fn emit_turn_completion(
    broker: &LiveStreamBroker,
    event_observer: Option<&AcpEventObserver>,
    slot: &AcpSessionSlot,
    turn_id: &str,
    outcome: &Result<String, String>,
    was_cancelled: bool,
) {
    match outcome {
        Ok(stop_reason) => {
            let final_stop = if was_cancelled {
                "cancelled"
            } else {
                stop_reason.as_str()
            };
            broker.ingest_acp_complete(&slot.runtime, &slot.native_id, turn_id, final_stop, None);
            if let Some(obs) = event_observer {
                obs(AcpBrokerEvent::Complete {
                    runtime: slot.runtime.clone(),
                    native_id: slot.native_id.clone(),
                    turn_id: turn_id.to_string(),
                    stop_reason: final_stop.to_string(),
                    error: None,
                });
            }
        }
        Err(msg) => {
            if was_cancelled {
                broker.ingest_acp_complete(
                    &slot.runtime,
                    &slot.native_id,
                    turn_id,
                    "cancelled",
                    None,
                );
                if let Some(obs) = event_observer {
                    obs(AcpBrokerEvent::Complete {
                        runtime: slot.runtime.clone(),
                        native_id: slot.native_id.clone(),
                        turn_id: turn_id.to_string(),
                        stop_reason: "cancelled".to_string(),
                        error: None,
                    });
                }
            } else {
                broker.ingest_acp_complete(
                    &slot.runtime,
                    &slot.native_id,
                    turn_id,
                    "error",
                    Some(msg),
                );
                if let Some(obs) = event_observer {
                    obs(AcpBrokerEvent::Complete {
                        runtime: slot.runtime.clone(),
                        native_id: slot.native_id.clone(),
                        turn_id: turn_id.to_string(),
                        stop_reason: "error".to_string(),
                        error: Some(msg.clone()),
                    });
                }
            }
        }
    }
}

/// Callback invoked after every ACP turn finishes (success, cancel, or error).
pub type TurnFinishedCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Manages shared multiplexed ACP clients and warm session slots keyed by
/// canonical session key (`runtime:id`).
pub struct AcpChatManager {
    broker: Arc<LiveStreamBroker>,
    on_turn_finished: TurnFinishedCallback,
    event_observer: Option<AcpEventObserver>,
    #[allow(dead_code)]
    idle_evict: Duration,
    clients: Mutex<HashMap<String, Arc<AcpMuxClient>>>,
    sessions: Arc<Mutex<HashMap<String, Arc<AcpSessionSlot>>>>,
    staged_attachments: Mutex<HashMap<String, Vec<StagedAttachment>>>,
    turn_counter: AtomicU64,
    state_gen: Arc<AtomicU64>,
}

/// Unified chat-mode ACP backend facade: connects to the independent persistent
/// `corral acp-broker` in `corral serve` (so restarting `corral serve` is 100%
/// lossless), or runs `AcpChatManager` in-process for unit tests and
/// `CORRAL_ACP_BROKER=0` escape hatches.
pub enum AcpChatService {
    Local(Arc<AcpChatManager>),
    #[cfg(unix)]
    Broker(Arc<crate::acp_broker::AcpBrokerClient>),
}

static BROKER_MODE_CONFIG: OnceLock<Option<PathBuf>> = OnceLock::new();
static GLOBAL_ACP_CHAT: OnceLock<Arc<AcpChatService>> = OnceLock::new();

/// Opts `global_acp_chat_manager()` into independent persistent `corral acp-broker`
/// mode (called by `corral serve` on startup before `start_global_live_stream_service`).
pub fn configure_global_acp_broker_mode(broker_exe: Option<PathBuf>) {
    let _ = BROKER_MODE_CONFIG.set(broker_exe);
}

pub fn global_acp_chat_manager() -> &'static Arc<AcpChatService> {
    GLOBAL_ACP_CHAT.get_or_init(|| {
        let on_turn_finished: TurnFinishedCallback = Arc::new(|canonical_key| {
            crate::push::notify_global_session_activity(canonical_key);
            crate::push::notify_global_sessions_changed();
            corral_core::attention::notify_daemon_wake();
        });
        #[cfg(unix)]
        {
            let explicit_socket = std::env::var("CORRAL_ACP_BROKER_SOCKET")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let want_broker = crate::acp_broker::broker_enabled()
                && (BROKER_MODE_CONFIG.get().is_some() || explicit_socket.is_some());
            if want_broker {
                let broker_exe = BROKER_MODE_CONFIG.get().cloned().flatten();
                let client = crate::acp_broker::AcpBrokerClient::new(
                    crate::acp_broker::broker_socket_path(),
                    broker_exe,
                    Arc::clone(global_live_stream_broker()),
                    on_turn_finished,
                );
                return Arc::new(AcpChatService::Broker(client));
            }
        }
        Arc::new(AcpChatService::Local(AcpChatManager::new(
            Arc::clone(global_live_stream_broker()),
            on_turn_finished,
            Duration::from_secs(600),
        )))
    })
}

impl AcpChatService {
    pub fn broker_pid(&self) -> Option<u32> {
        match self {
            Self::Local(_) => None,
            #[cfg(unix)]
            Self::Broker(c) => c.broker_pid(),
        }
    }

    /// Returns true if an active ACP turn lease exists for `canonical_key` in a
    /// live Corral process other than both this process and our connected
    /// independent `corral acp-broker`.
    pub fn is_active_in_unrelated_process(&self, canonical_key: &str) -> bool {
        corral_core::acp_mux::is_active_acp_key_owned_outside(canonical_key, self.broker_pid())
    }

    pub fn state_generation(&self) -> u64 {
        match self {
            Self::Local(m) => m.state_generation(),
            #[cfg(unix)]
            Self::Broker(c) => c.state_generation(),
        }
    }

    pub fn warm_default_runtimes_in_background(&self) {
        match self {
            Self::Local(m) => m.warm_default_runtimes_in_background(),
            #[cfg(unix)]
            Self::Broker(c) => c.warm_default_runtimes_in_background(),
        }
    }

    /// Disconnects from the independent persistent broker (preserving all running
    /// ACP sessions and child processes across `corral serve` restarts), or shuts
    /// down in-process ACP children when running in local fallback mode.
    pub fn disconnect_or_shutdown(&self) {
        match self {
            Self::Local(m) => m.shutdown_all(),
            #[cfg(unix)]
            Self::Broker(c) => c.disconnect(),
        }
    }

    pub fn shutdown_all(&self) {
        self.disconnect_or_shutdown();
    }

    pub fn has_warm_session(&self, canonical_key: &str) -> bool {
        match self {
            Self::Local(m) => m.has_warm_session(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.has_warm_session(canonical_key),
        }
    }

    pub fn warm_session_meta(&self, canonical_key: &str) -> Option<AcpWarmSessionMeta> {
        match self {
            Self::Local(m) => m.warm_session_meta(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.warm_session_meta(canonical_key),
        }
    }

    pub fn list_warm_sessions(&self) -> Vec<AcpWarmSessionMeta> {
        match self {
            Self::Local(m) => m.list_warm_sessions(),
            #[cfg(unix)]
            Self::Broker(c) => c.list_warm_sessions(),
        }
    }

    pub fn resolve_warm_canonical_key(&self, key: &str) -> Option<String> {
        match self {
            Self::Local(m) => m.resolve_warm_canonical_key(key),
            #[cfg(unix)]
            Self::Broker(c) => c.resolve_warm_canonical_key(key),
        }
    }

    pub fn has_active_turn(&self, canonical_key: &str) -> bool {
        match self {
            Self::Local(m) => m.has_active_turn(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.has_active_turn(canonical_key),
        }
    }

    pub fn stage_attachment(&self, canonical_key: &str, path: String, is_image: bool) {
        match self {
            Self::Local(m) => m.stage_attachment(canonical_key, path, is_image),
            #[cfg(unix)]
            Self::Broker(c) => c.stage_attachment(canonical_key, path, is_image),
        }
    }

    pub fn take_staged_attachments(&self, canonical_key: &str) -> Vec<StagedAttachment> {
        match self {
            Self::Local(m) => m.take_staged_attachments(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.take_staged_attachments(canonical_key),
        }
    }

    pub fn create_session(
        &self,
        runtime: &str,
        cwd: &str,
        model: Option<&str>,
        effort: Option<&str>,
        initial_prompt: Option<&str>,
    ) -> Result<AcpCreateResult, String> {
        match self {
            Self::Local(m) => m.create_session(runtime, cwd, model, effort, initial_prompt),
            #[cfg(unix)]
            Self::Broker(c) => c.create_session(runtime, cwd, model, effort, initial_prompt),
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
        match self {
            Self::Local(m) => m.submit_turn(canonical_key, runtime, native_id, cwd, text),
            #[cfg(unix)]
            Self::Broker(c) => c.submit_turn(canonical_key, runtime, native_id, cwd, text),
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
        match self {
            Self::Local(m) => m.submit_turn_with_attachments(
                canonical_key,
                runtime,
                native_id,
                cwd,
                text,
                attachments,
            ),
            #[cfg(unix)]
            Self::Broker(c) => c.submit_turn_with_attachments(
                canonical_key,
                runtime,
                native_id,
                cwd,
                text,
                attachments,
            ),
        }
    }

    pub fn apply_model_override(
        &self,
        canonical_key: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool, String> {
        match self {
            Self::Local(m) => m.apply_model_override(canonical_key, model, effort),
            #[cfg(unix)]
            Self::Broker(c) => c.apply_model_override(canonical_key, model, effort),
        }
    }

    pub fn interrupt(&self, canonical_key: &str) -> bool {
        match self {
            Self::Local(m) => m.interrupt(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.interrupt(canonical_key),
        }
    }

    pub fn release_if_idle_for_terminal_with_meta(
        &self,
        canonical_key: &str,
    ) -> Result<Option<AcpWarmSessionMeta>, String> {
        match self {
            Self::Local(m) => m.release_if_idle_for_terminal_with_meta(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.release_if_idle_for_terminal_with_meta(canonical_key),
        }
    }

    pub fn release_if_idle_for_terminal(&self, canonical_key: &str) -> Result<bool, String> {
        match self {
            Self::Local(m) => m.release_if_idle_for_terminal(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.release_if_idle_for_terminal(canonical_key),
        }
    }

    pub fn release_for_handover(&self, canonical_key: &str) -> bool {
        match self {
            Self::Local(m) => m.release_for_handover(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.release_for_handover(canonical_key),
        }
    }

    pub fn delete_session(&self, canonical_key: &str) -> bool {
        match self {
            Self::Local(m) => m.delete_session(canonical_key),
            #[cfg(unix)]
            Self::Broker(c) => c.delete_session(canonical_key),
        }
    }
}

fn runtime_display_label(runtime: &str) -> &'static str {
    match runtime {
        "antigravity" => "Antigravity",
        "opencode" => "OpenCode",
        "claude" => "Claude Code",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "pi" => "Pi",
        _ => "Agent",
    }
}

impl AcpChatManager {
    pub fn new(
        broker: Arc<LiveStreamBroker>,
        on_turn_finished: TurnFinishedCallback,
        idle_evict: Duration,
    ) -> Arc<Self> {
        Self::new_internal(broker, on_turn_finished, None, idle_evict)
    }

    pub fn new_with_event_observer(
        broker: Arc<LiveStreamBroker>,
        on_turn_finished: TurnFinishedCallback,
        event_observer: AcpEventObserver,
        idle_evict: Duration,
    ) -> Arc<Self> {
        Self::new_internal(broker, on_turn_finished, Some(event_observer), idle_evict)
    }

    fn new_internal(
        broker: Arc<LiveStreamBroker>,
        on_turn_finished: TurnFinishedCallback,
        event_observer: Option<AcpEventObserver>,
        idle_evict: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            broker,
            on_turn_finished,
            event_observer,
            idle_evict: idle_evict.max(Duration::from_millis(200)),
            clients: Mutex::new(HashMap::new()),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            staged_attachments: Mutex::new(HashMap::new()),
            turn_counter: AtomicU64::new(1),
            state_gen: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Monotonic counter bumped whenever any ACP session opens, starts/finishes a
    /// turn, or closes, used to invalidate cached `session.list` snapshots.
    pub fn state_generation(&self) -> u64 {
        self.state_gen.load(Ordering::Acquire)
    }

    fn bump_state_gen(&self) {
        let next = self.state_gen.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(ref obs) = self.event_observer {
            obs(AcpBrokerEvent::State {
                broker_pid: std::process::id(),
                state_gen: next,
                sessions: self.list_warm_sessions(),
            });
        }
    }

    pub fn runtime_statuses(&self) -> Vec<AcpRuntimeProcessStatus> {
        let guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<AcpRuntimeProcessStatus> = guard
            .iter()
            .map(|(rt, client)| AcpRuntimeProcessStatus {
                runtime: rt.clone(),
                pid: client.child_pid(),
                alive: client.is_alive(),
            })
            .collect();
        out.sort_by(|a, b| a.runtime.cmp(&b.runtime));
        out
    }

    pub fn active_turn_keys(&self) -> Vec<String> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys: Vec<String> = guard
            .iter()
            .filter(|(_, slot)| slot.is_active())
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    }

    /// Pre-warms Antigravity (`agy acp`, heaviest cold-start ~1.5s, ~39 MB idle) in
    /// a detached background thread on daemon startup. OpenCode/Claude/Codex init in
    /// 380–663 ms so they stay lazily warmed on first use to conserve host memory.
    pub fn warm_default_runtimes_in_background(self: &Arc<Self>) {
        if !is_eligible_for_chat_acp("antigravity") {
            return;
        }
        let mgr = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("corral-acp-warmup".to_string())
            .spawn(move || {
                let home = corral_core::paths::home_dir().display().to_string();
                let _ = mgr.get_or_spawn_client("antigravity", &home);
            });
    }

    /// Shuts down all warm multiplexed ACP processes cleanly (called on daemon stop).
    pub fn shutdown_all(&self) {
        let sessions: Vec<(String, Arc<AcpSessionSlot>)> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (key, slot) in sessions {
            corral_core::acp_mux::unregister_active_acp_key(&key);
            slot.queued_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            let client = slot
                .client
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if slot.active_prompts.load(Ordering::Acquire) > 0 {
                client.session_cancel(&slot.native_id);
            }
            client.unregister_listener(&slot.native_id);
        }
        let clients: Vec<Arc<AcpMuxClient>> = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, c)| c)
            .collect();
        for client in clients {
            client.shutdown();
        }
        self.staged_attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.bump_state_gen();
    }

    pub fn has_warm_session(&self, canonical_key: &str) -> bool {
        self.warm_session_meta(canonical_key).is_some()
    }

    pub fn warm_session_meta(&self, canonical_key: &str) -> Option<AcpWarmSessionMeta> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(canonical_key).and_then(|slot| {
            let alive = slot
                .client
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_alive();
            alive.then(|| slot.to_meta(canonical_key))
        })
    }

    pub fn list_warm_sessions(&self) -> Vec<AcpWarmSessionMeta> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter_map(|(k, slot)| {
                let alive = slot
                    .client
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_alive();
                alive.then(|| slot.to_meta(k))
            })
            .collect()
    }

    /// Resolves an exact or unique `<runtime>:<short_prefix>` key against live warm ACP slots
    /// so pre-disk empty ACP sessions remain reachable via their 8-char `corral_id`.
    pub fn resolve_warm_canonical_key(&self, key: &str) -> Option<String> {
        let (rt, sid) = key.split_once(':')?;
        if rt.is_empty() || sid.is_empty() {
            return None;
        }
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get(key) {
            if slot
                .client
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_alive()
            {
                return Some(key.to_string());
            }
        }
        let sid_alnum: String = sid.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if sid_alnum.len() < 6 {
            return None;
        }
        let mut matched: Option<String> = None;
        for (canon, slot) in guard.iter() {
            if slot.runtime != rt {
                continue;
            }
            if !slot
                .client
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_alive()
            {
                continue;
            }
            let native_alnum: String = slot
                .native_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            if slot.native_id == sid
                || slot.native_id.starts_with(sid)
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
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(canonical_key)
            .is_some_and(|slot| slot.is_active())
    }

    /// Stages an uploaded image or file for the next `input.text` turn on `canonical_key`.
    pub fn stage_attachment(&self, canonical_key: &str, path: String, is_image: bool) {
        let mut guard = self
            .staged_attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let list = guard.entry(canonical_key.to_string()).or_default();
        list.retain(|item| now.duration_since(item.staged_at) < STAGED_ATTACHMENT_TTL);
        list.push(StagedAttachment {
            path,
            is_image,
            staged_at: now,
        });
    }

    pub fn take_staged_attachments(&self, canonical_key: &str) -> Vec<StagedAttachment> {
        let mut guard = self
            .staged_attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut items = guard.remove(canonical_key).unwrap_or_default();
        items.retain(|item| now.duration_since(item.staged_at) < STAGED_ATTACHMENT_TTL);
        items
    }

    fn evict_stale_client(&self, runtime: &str, stale: &Arc<AcpMuxClient>) {
        let mut guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(runtime) {
            if Arc::ptr_eq(existing, stale) {
                guard.remove(runtime);
            }
        }
        drop(guard);
        stale.shutdown();
    }

    fn is_dead_client_retryable_failure(err: &str) -> bool {
        let lower = err.to_ascii_lowercase();
        // A timed-out open/resume may already be executing server-side and must
        // never be replayed, even if the process happened to die while waiting.
        if lower.contains("timed out") {
            return false;
        }
        lower.contains("not alive")
            || lower.contains("exited unexpectedly")
            || lower.contains("write error")
            || lower.contains("broken pipe")
    }

    /// Evicts `client` only when the shared process is definitely dead. Returns
    /// true only when the failed open/resume is safe to retry on a fresh client:
    /// healthy shared clients are never shut down and ambiguous operations are
    /// never replayed.
    fn evict_dead_client_if_retryable(
        &self,
        runtime: &str,
        client: &Arc<AcpMuxClient>,
        err: &str,
    ) -> bool {
        if client.is_alive() {
            return false;
        }
        self.evict_stale_client(runtime, client);
        Self::is_dead_client_retryable_failure(err)
    }

    fn open_new_session_with_timeout(
        &self,
        runtime: &str,
        cwd: &str,
        client: Arc<AcpMuxClient>,
        timeout: Duration,
    ) -> Result<(Arc<AcpMuxClient>, corral_core::acp_mux::AcpSessionInfo), String> {
        match client.session_new(cwd, timeout) {
            Ok(info) => Ok((client, info)),
            Err(err) => {
                if !self.evict_dead_client_if_retryable(runtime, &client, &err) {
                    return Err(err);
                }
                let fresh = self.get_or_spawn_client(runtime, cwd)?;
                let info = fresh.session_new(cwd, timeout)?;
                Ok((fresh, info))
            }
        }
    }

    fn resume_session_with_timeout(
        &self,
        runtime: &str,
        cwd: &str,
        native_id: &str,
        client: Arc<AcpMuxClient>,
        timeout: Duration,
    ) -> Result<Arc<AcpMuxClient>, String> {
        match client.session_resume_exact(native_id, cwd, timeout) {
            Ok(_) => Ok(client),
            Err(err) => {
                if !self.evict_dead_client_if_retryable(runtime, &client, &err) {
                    return Err(err);
                }
                let fresh = self.get_or_spawn_client(runtime, cwd)?;
                fresh.session_resume_exact(native_id, cwd, timeout)?;
                Ok(fresh)
            }
        }
    }

    fn get_or_spawn_client(&self, runtime: &str, cwd: &str) -> Result<Arc<AcpMuxClient>, String> {
        let expected_argv =
            acp_command_for_runtime_with_options(runtime, true).map_err(|e| e.message)?;
        {
            let guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(runtime) {
                if existing.is_alive() && existing.argv() == expected_argv.as_slice() {
                    return Ok(Arc::clone(existing));
                }
            }
        }
        let spawned = AcpMuxClient::spawn_and_init(runtime, cwd, INIT_TIMEOUT)?;
        let mut guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(runtime) {
            if existing.is_alive() && existing.argv() == expected_argv.as_slice() {
                let existing = Arc::clone(existing);
                drop(guard);
                spawned.shutdown();
                return Ok(existing);
            }
        }
        guard.insert(runtime.to_string(), Arc::clone(&spawned));
        Ok(spawned)
    }

    fn register_slot_listener(&self, client: &Arc<AcpMuxClient>, slot: &Arc<AcpSessionSlot>) {
        let broker = Arc::clone(&self.broker);
        let event_observer = self.event_observer.clone();
        let rt = slot.runtime.clone();
        let sid = slot.native_id.clone();
        let slot_weak = Arc::downgrade(slot);
        client.register_listener(
            &slot.native_id,
            Arc::new(move |event| {
                let Some(slot) = slot_weak.upgrade() else {
                    return;
                };
                if slot.cancelled.load(Ordering::Acquire) {
                    return;
                }
                match event {
                    AcpStreamEvent::TextChunk(text) => {
                        let turn_id = slot
                            .current_turn_id
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        broker.ingest_acp_chunk(&rt, &sid, &turn_id, &text);
                        if let Some(ref obs) = event_observer {
                            obs(AcpBrokerEvent::Chunk {
                                runtime: rt.clone(),
                                native_id: sid.clone(),
                                turn_id,
                                text,
                            });
                        }
                    }
                    AcpStreamEvent::ToolActivity { .. } => {}
                }
            }),
        );
    }

    fn apply_desired_model_if_needed(
        &self,
        client: &Arc<AcpMuxClient>,
        slot: &Arc<AcpSessionSlot>,
        explicit_model: Option<&str>,
        explicit_effort: Option<&str>,
        force_apply: bool,
    ) {
        let pending = crate::model_switch::load_pending_switch(&slot.runtime, &slot.native_id);
        let (desired_model, desired_effort) =
            if explicit_model.is_some() || explicit_effort.is_some() {
                (
                    explicit_model.map(str::to_string),
                    explicit_effort.map(str::to_string),
                )
            } else if let Some((pm, pe)) = pending.as_ref() {
                (pm.clone(), pe.clone())
            } else {
                let (cur_m, cur_e) =
                    crate::model_switch::resolve_session_model(&slot.runtime, &slot.native_id, "");
                (cur_m, cur_e)
            };

        if desired_model.is_none() && desired_effort.is_none() {
            return;
        }
        let target_pair = (desired_model.clone(), desired_effort.clone());
        let needs_apply = force_apply || {
            let last = slot
                .last_applied_model
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            last.as_ref() != Some(&target_pair)
        };
        if !needs_apply {
            return;
        }
        if client
            .session_set_model_and_effort(
                &slot.native_id,
                desired_model.as_deref(),
                desired_effort.as_deref(),
                CONFIG_TIMEOUT,
            )
            .is_ok()
        {
            *slot
                .last_applied_model
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(target_pair);
            if pending.is_some() {
                crate::model_switch::clear_pending_switch(&slot.runtime, &slot.native_id);
                crate::model_switch::record_switch_override(
                    &slot.runtime,
                    &slot.native_id,
                    desired_model.as_deref(),
                    desired_effort.as_deref(),
                );
            }
        }
    }

    fn dispatch_turn_on_slot(
        self: &Arc<Self>,
        canonical_key: &str,
        slot: &Arc<AcpSessionSlot>,
        client: &Arc<AcpMuxClient>,
        prompt_blocks: Vec<serde_json::Value>,
    ) -> Result<(String, bool, bool), String> {
        let seq = self.turn_counter.fetch_add(1, Ordering::AcqRel);
        let turn_id = format!("acp-{}-{seq}", std::process::id());
        let concurrent = supports_concurrent_prompt(&slot.runtime);

        // Non-concurrent ACP runtimes (e.g. OpenCode, which rejects overlapping
        // `session/prompt` with `-32603`): enqueue follow-up prompts FIFO on the
        // session slot while a turn is active, then drain automatically on completion.
        // Admission and dequeue-or-idle share `queued_prompts`, so a submission can
        // never slip into the queue after the waiter has decided to go idle.
        if !concurrent {
            let mut q = slot
                .queued_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot.active_prompts.load(Ordering::Acquire) > 0 {
                q.push_back((turn_id.clone(), prompt_blocks));
                drop(q);
                self.bump_state_gen();
                return Ok((turn_id, false, true));
            }
            // Active count is 0 while holding queue lock: reserve active slot before releasing lock
            slot.active_prompts.fetch_add(1, Ordering::AcqRel);
        }

        {
            let mut tid = slot
                .current_turn_id
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *tid = turn_id.clone();
        }
        slot.cancelled.store(false, Ordering::Release);
        let steered = if concurrent {
            let prev_active = slot.active_prompts.fetch_add(1, Ordering::AcqRel);
            prev_active > 0
        } else {
            false
        };
        self.bump_state_gen();
        corral_core::acp_mux::register_active_acp_key(canonical_key);

        let rx = match client.dispatch_prompt(&slot.native_id, &prompt_blocks) {
            Ok(rx) => rx,
            Err(err) => {
                let drained_queued: Vec<String> = if concurrent {
                    let _q = slot
                        .queued_prompts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    slot.finish_active_locked(canonical_key);
                    Vec::new()
                } else {
                    let mut q = slot
                        .queued_prompts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let drained = q.drain(..).map(|(tid, _)| tid).collect();
                    slot.finish_active_locked(canonical_key);
                    drained
                };
                for queued_tid in &drained_queued {
                    self.broker.ingest_acp_complete(
                        &slot.runtime,
                        &slot.native_id,
                        queued_tid,
                        "error",
                        Some(&err),
                    );
                    if let Some(ref obs) = self.event_observer {
                        obs(AcpBrokerEvent::Complete {
                            runtime: slot.runtime.clone(),
                            native_id: slot.native_id.clone(),
                            turn_id: queued_tid.clone(),
                            stop_reason: "error".to_string(),
                            error: Some(err.clone()),
                        });
                    }
                }
                if !drained_queued.is_empty() {
                    (self.on_turn_finished)(canonical_key);
                    if let Some(ref obs) = self.event_observer {
                        obs(AcpBrokerEvent::TurnFinished {
                            canonical_key: canonical_key.to_string(),
                        });
                    }
                }
                self.bump_state_gen();
                return Err(err);
            }
        };

        let broker = Arc::clone(&self.broker);
        let on_turn_finished = Arc::clone(&self.on_turn_finished);
        let event_observer = self.event_observer.clone();
        let sessions_ref = Arc::clone(&self.sessions);
        let state_gen = Arc::clone(&self.state_gen);
        let slot_clone = Arc::clone(slot);
        let client_clone = Arc::clone(client);
        let key_owned = canonical_key.to_string();
        let initial_tid = turn_id.clone();

        let _ = thread::Builder::new()
            .name(format!("corral-acp-wait-{}", slot.runtime))
            .spawn(move || {
                let emit_state_snapshot = |next_gen: u64| {
                    if let Some(ref obs) = event_observer {
                        let snap: Vec<AcpWarmSessionMeta> = {
                            let guard = sessions_ref.lock().unwrap_or_else(|e| e.into_inner());
                            guard
                                .iter()
                                .filter_map(|(k, s)| {
                                    let alive = s
                                        .client
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .is_alive();
                                    alive.then(|| s.to_meta(k))
                                })
                                .collect()
                        };
                        obs(AcpBrokerEvent::State {
                            broker_pid: std::process::id(),
                            state_gen: next_gen,
                            sessions: snap,
                        });
                    }
                };
                let mut current_rx = rx;
                let mut current_tid = initial_tid;

                'waiter: loop {
                    let outcome = match current_rx.recv_timeout(PROMPT_TIMEOUT) {
                        Ok(Ok(result)) => {
                            let stop = result
                                .get("stopReason")
                                .and_then(|v| v.as_str())
                                .unwrap_or("end_turn")
                                .to_string();
                            Ok(stop)
                        }
                        Ok(Err(err)) => {
                            let msg = err
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("ACP prompt failed")
                                .to_string();
                            Err(msg)
                        }
                        Err(_) => Err(format!(
                            "ACP session/prompt timed out after {}s",
                            PROMPT_TIMEOUT.as_secs()
                        )),
                    };

                    if supports_concurrent_prompt(&slot_clone.runtime) {
                        let remaining = {
                            let _q = slot_clone
                                .queued_prompts
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            slot_clone.finish_active_locked(&key_owned)
                        };
                        if remaining == 0 {
                            let was_cancelled = slot_clone.cancelled.swap(false, Ordering::AcqRel);
                            emit_turn_completion(
                                &broker,
                                event_observer.as_ref(),
                                &slot_clone,
                                &current_tid,
                                &outcome,
                                was_cancelled,
                            );
                            let next_gen = state_gen.fetch_add(1, Ordering::AcqRel) + 1;
                            emit_state_snapshot(next_gen);
                            on_turn_finished(&key_owned);
                            if let Some(ref obs) = event_observer {
                                obs(AcpBrokerEvent::TurnFinished {
                                    canonical_key: key_owned.clone(),
                                });
                            }
                        }
                        break 'waiter;
                    }

                    // For non-concurrent runtimes (OpenCode): dequeue the next queued
                    // follow-up or transition to idle while holding the queue lock so
                    // admission and active-key cleanup are atomic with this transition.
                    {
                        enum QueueStep {
                            Dispatch(String, Vec<serde_json::Value>),
                            Finish(u64),
                        }

                        let step = {
                            let mut q = slot_clone
                                .queued_prompts
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if slot_clone.cancelled.load(Ordering::Acquire) {
                                q.clear();
                                QueueStep::Finish(slot_clone.finish_active_locked(&key_owned))
                            } else if let Some((next_tid, next_blocks)) = q.pop_front() {
                                QueueStep::Dispatch(next_tid, next_blocks)
                            } else {
                                #[cfg(test)]
                                slot_clone
                                    .run_queue_test_hook(QueueTestPhase::BeforeIdleTransition);
                                QueueStep::Finish(slot_clone.finish_active_locked(&key_owned))
                            }
                        };

                        match step {
                            QueueStep::Dispatch(next_tid, next_blocks) => {
                                #[cfg(test)]
                                slot_clone
                                    .run_queue_test_hook(QueueTestPhase::BeforeFollowupDispatch);
                                {
                                    let mut tid = slot_clone
                                        .current_turn_id
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    *tid = next_tid.clone();
                                }
                                match client_clone
                                    .dispatch_prompt(&slot_clone.native_id, &next_blocks)
                                {
                                    Ok(next_rx) => {
                                        current_rx = next_rx;
                                        current_tid = next_tid;
                                        continue 'waiter;
                                    }
                                    Err(err) => {
                                        // A failed follow-up dispatch is an explicit error
                                        // for that turn, never a success for the
                                        // previously completed turn.
                                        let msg =
                                            format!("ACP session/prompt dispatch failed: {err}");
                                        let mut failed_turns = vec![(next_tid, msg.clone())];
                                        {
                                            let mut q = slot_clone
                                                .queued_prompts
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            for (queued_tid, _) in q.drain(..) {
                                                failed_turns.push((queued_tid, msg.clone()));
                                            }
                                            slot_clone.finish_active_locked(&key_owned);
                                        }
                                        let was_cancelled =
                                            slot_clone.cancelled.swap(false, Ordering::AcqRel);
                                        for (tid, error_msg) in &failed_turns {
                                            if was_cancelled {
                                                broker.ingest_acp_complete(
                                                    &slot_clone.runtime,
                                                    &slot_clone.native_id,
                                                    tid,
                                                    "cancelled",
                                                    None,
                                                );
                                                if let Some(ref obs) = event_observer {
                                                    obs(AcpBrokerEvent::Complete {
                                                        runtime: slot_clone.runtime.clone(),
                                                        native_id: slot_clone.native_id.clone(),
                                                        turn_id: tid.clone(),
                                                        stop_reason: "cancelled".to_string(),
                                                        error: None,
                                                    });
                                                }
                                            } else {
                                                broker.ingest_acp_complete(
                                                    &slot_clone.runtime,
                                                    &slot_clone.native_id,
                                                    tid,
                                                    "error",
                                                    Some(error_msg),
                                                );
                                                if let Some(ref obs) = event_observer {
                                                    obs(AcpBrokerEvent::Complete {
                                                        runtime: slot_clone.runtime.clone(),
                                                        native_id: slot_clone.native_id.clone(),
                                                        turn_id: tid.clone(),
                                                        stop_reason: "error".to_string(),
                                                        error: Some(error_msg.clone()),
                                                    });
                                                }
                                            }
                                        }
                                        let next_gen = state_gen.fetch_add(1, Ordering::AcqRel) + 1;
                                        emit_state_snapshot(next_gen);
                                        on_turn_finished(&key_owned);
                                        if let Some(ref obs) = event_observer {
                                            obs(AcpBrokerEvent::TurnFinished {
                                                canonical_key: key_owned.clone(),
                                            });
                                        }
                                        break 'waiter;
                                    }
                                }
                            }
                            QueueStep::Finish(remaining) => {
                                if remaining == 0 {
                                    let was_cancelled =
                                        slot_clone.cancelled.swap(false, Ordering::AcqRel);
                                    emit_turn_completion(
                                        &broker,
                                        event_observer.as_ref(),
                                        &slot_clone,
                                        &current_tid,
                                        &outcome,
                                        was_cancelled,
                                    );
                                    let next_gen = state_gen.fetch_add(1, Ordering::AcqRel) + 1;
                                    emit_state_snapshot(next_gen);
                                    on_turn_finished(&key_owned);
                                    if let Some(ref obs) = event_observer {
                                        obs(AcpBrokerEvent::TurnFinished {
                                            canonical_key: key_owned.clone(),
                                        });
                                    }
                                }
                                break 'waiter;
                            }
                        }
                    }
                }
            });

        Ok((turn_id, steered, false))
    }

    /// Creates a new canonical session directly via ACP (`session/new`), applies
    /// requested or remembered model/effort live, and optionally submits an initial prompt.
    pub fn create_session(
        self: &Arc<Self>,
        runtime: &str,
        cwd: &str,
        model: Option<&str>,
        effort: Option<&str>,
        initial_prompt: Option<&str>,
    ) -> Result<AcpCreateResult, String> {
        let effective_cwd = if Path::new(cwd).is_dir() {
            cwd.to_string()
        } else {
            corral_core::paths::home_dir().display().to_string()
        };
        let client = self.get_or_spawn_client(runtime, &effective_cwd)?;
        let (client, info) = self.open_new_session_with_timeout(
            runtime,
            &effective_cwd,
            client,
            SESSION_OPEN_TIMEOUT,
        )?;
        let canonical_key = format!("{runtime}:{}", info.session_id);

        let mut desired_model = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut desired_effort = effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if desired_model.is_none() && desired_effort.is_none() {
            let (_extra, saved_m, saved_e) =
                crate::model_switch::resolve_remembered_launch_flags(runtime);
            if saved_m.is_some() || saved_e.is_some() {
                desired_model = saved_m;
                desired_effort = saved_e;
            } else {
                let (def_m, def_e) = crate::model_switch::resolve_runtime_default_model(runtime);
                desired_model = def_m;
                desired_effort = def_e;
            }
        }

        let slot = Arc::new(AcpSessionSlot {
            runtime: runtime.to_string(),
            native_id: info.session_id.clone(),
            cwd: effective_cwd.clone(),
            created_at: corral_core::attention::now_unix_f64(),
            client: Mutex::new(Arc::clone(&client)),
            active_prompts: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            current_turn_id: Mutex::new(String::new()),
            last_applied_model: Mutex::new(None),
            queued_prompts: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            queue_test_hook: Mutex::new(None),
        });
        self.register_slot_listener(&client, &slot);
        self.apply_desired_model_if_needed(
            &client,
            &slot,
            desired_model.as_deref(),
            desired_effort.as_deref(),
            true,
        );
        if desired_model.is_some() || desired_effort.is_some() {
            crate::model_switch::record_switch_override(
                runtime,
                &info.session_id,
                desired_model.as_deref(),
                desired_effort.as_deref(),
            );
        }

        {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(canonical_key.clone(), Arc::clone(&slot));
        }
        self.bump_state_gen();

        let turn_id = if let Some(prompt_text) =
            initial_prompt.map(str::trim).filter(|s| !s.is_empty())
        {
            let blocks = build_prompt_blocks(prompt_text, Vec::new());
            let (tid, _, _) = self.dispatch_turn_on_slot(&canonical_key, &slot, &client, blocks)?;
            Some(tid)
        } else {
            None
        };

        let (cur_model, cur_effort) =
            crate::model_switch::resolve_session_model(runtime, &info.session_id, "");
        Ok(AcpCreateResult {
            canonical_key,
            native_id: info.session_id,
            cwd: effective_cwd,
            turn_id,
            model: cur_model.or(desired_model).or(info.current_model),
            effort: cur_effort.or(desired_effort),
        })
    }

    /// Submits `text` (plus any staged image/file attachments) to `canonical_key` over ACP.
    ///
    /// Reuses an existing warm session slot (concurrent steering/queueing on
    /// Antigravity/Claude/Codex, FIFO slot queueing on OpenCode) or runs exact
    /// `session/resume` on the shared multiplexed ACP process. Returns `Err(...)` if
    /// the session cannot be resumed so callers can fall back cleanly to tmux.
    pub fn submit_turn(
        self: &Arc<Self>,
        canonical_key: &str,
        runtime: &str,
        native_id: &str,
        cwd: &str,
        text: &str,
    ) -> Result<AcpSubmitResult, String> {
        self.submit_turn_impl(canonical_key, runtime, native_id, cwd, text, None)
            .map_err(AcpSubmitFailure::into_message)
    }

    /// Like `submit_turn`, but consumes an already-taken staged attachment batch.
    /// Pre-dispatch failures leave delivery to the caller; ambiguous dispatch
    /// failures are reported distinctly so callers never replay the turn elsewhere.
    pub fn submit_turn_with_attachments(
        self: &Arc<Self>,
        canonical_key: &str,
        runtime: &str,
        native_id: &str,
        cwd: &str,
        text: &str,
        attachments: Vec<StagedAttachment>,
    ) -> Result<AcpSubmitResult, AcpSubmitFailure> {
        self.submit_turn_impl(
            canonical_key,
            runtime,
            native_id,
            cwd,
            text,
            Some(attachments),
        )
    }

    fn submit_turn_impl(
        self: &Arc<Self>,
        canonical_key: &str,
        runtime: &str,
        native_id: &str,
        cwd: &str,
        text: &str,
        provided_attachments: Option<Vec<StagedAttachment>>,
    ) -> Result<AcpSubmitResult, AcpSubmitFailure> {
        let effective_cwd = if Path::new(cwd).is_dir() {
            cwd.to_string()
        } else {
            corral_core::paths::home_dir().display().to_string()
        };
        let client = self
            .get_or_spawn_client(runtime, &effective_cwd)
            .map_err(AcpSubmitFailure::PreDispatch)?;

        let existing_slot = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(canonical_key).cloned()
        };

        let (slot, reused_warm, client) = match existing_slot {
            Some(slot)
                if {
                    let slot_client = slot.client.lock().unwrap_or_else(|e| e.into_inner());
                    Arc::ptr_eq(&slot_client, &client) && client.is_alive()
                } =>
            {
                (slot, true, client)
            }
            _ => {
                // Synchronously verify exact resume on the shared mux client BEFORE
                // registering the live stream listener so any replay chunks emitted
                // during `session/resume` (e.g. Codex adapter replay) are dropped silently.
                let client = self
                    .resume_session_with_timeout(
                        runtime,
                        &effective_cwd,
                        native_id,
                        client,
                        SESSION_OPEN_TIMEOUT,
                    )
                    .map_err(AcpSubmitFailure::PreDispatch)?;
                let slot = Arc::new(AcpSessionSlot {
                    runtime: runtime.to_string(),
                    native_id: native_id.to_string(),
                    cwd: effective_cwd.clone(),
                    created_at: corral_core::attention::now_unix_f64(),
                    client: Mutex::new(Arc::clone(&client)),
                    active_prompts: AtomicU64::new(0),
                    cancelled: AtomicBool::new(false),
                    current_turn_id: Mutex::new(String::new()),
                    last_applied_model: Mutex::new(None),
                    queued_prompts: Mutex::new(VecDeque::new()),
                    #[cfg(test)]
                    queue_test_hook: Mutex::new(None),
                });
                self.register_slot_listener(&client, &slot);
                {
                    let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    guard.insert(canonical_key.to_string(), Arc::clone(&slot));
                }
                self.bump_state_gen();
                (slot, false, client)
            }
        };

        // Ensure per-session model/effort override (including any pending switch) is live.
        self.apply_desired_model_if_needed(&client, &slot, None, None, !reused_warm);

        let attachments =
            provided_attachments.unwrap_or_else(|| self.take_staged_attachments(canonical_key));
        let prompt_blocks = build_prompt_blocks(text, attachments);
        let (turn_id, steered, queued) = self
            .dispatch_turn_on_slot(canonical_key, &slot, &client, prompt_blocks)
            .map_err(AcpSubmitFailure::Ambiguous)?;

        Ok(AcpSubmitResult {
            reused_warm,
            turn_id,
            steered,
            queued,
        })
    }

    /// Applies a model/effort switch live on a warm ACP session (~2–30 ms) without
    /// spawning or killing any tmux pane. Returns `Ok(true)` if applied live to a
    /// warm session, or `Ok(false)` if no warm session is currently open.
    pub fn apply_model_override(
        &self,
        canonical_key: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool, String> {
        let slot = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(canonical_key).cloned()
        };
        let Some(slot) = slot else {
            return Ok(false);
        };
        let client = slot
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !client.is_alive() {
            return Ok(false);
        }
        client.session_set_model_and_effort(&slot.native_id, model, effort, CONFIG_TIMEOUT)?;
        *slot
            .last_applied_model
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some((model.map(str::to_string), effort.map(str::to_string)));
        Ok(true)
    }

    /// Sends deterministic ACP `session/cancel` for an active turn on `canonical_key`
    /// and discards any queued follow-ups. Returns `true` if an ACP session handled it.
    pub fn interrupt(&self, canonical_key: &str) -> bool {
        let slot = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(canonical_key).cloned()
        };
        let Some(slot) = slot else {
            return false;
        };
        slot.queued_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if slot.active_prompts.load(Ordering::Acquire) == 0 {
            return false;
        }
        slot.cancelled.store(true, Ordering::Release);
        let client = slot
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        client.session_cancel(&slot.native_id);
        true
    }

    /// Safe handover for `terminal.attach` / `session.resume`: refuses to kill an
    /// in-flight ACP turn, and gracefully calls `session/close` when idle, returning
    /// the released session's metadata so empty 0-turn ACP sessions still know their
    /// original `cwd` when spawning a fresh tmux pane.
    pub fn release_if_idle_for_terminal_with_meta(
        &self,
        canonical_key: &str,
    ) -> Result<Option<AcpWarmSessionMeta>, String> {
        if self.has_active_turn(canonical_key)
            || corral_core::acp_mux::is_active_acp_key_in_other_process(canonical_key)
        {
            let rt = canonical_key.split_once(':').map(|(r, _)| r).unwrap_or("");
            let label = runtime_display_label(rt);
            return Err(format!(
                "{label} is currently finishing a turn over ACP. Watch live progress in Chat, or stop the turn before switching to Terminal."
            ));
        }
        let meta = self.warm_session_meta(canonical_key);
        let _ = self.release_for_handover(canonical_key);
        Ok(meta)
    }

    /// Safe handover for `terminal.attach`: refuses to kill an in-flight ACP turn
    /// (preserving live streaming work), and gracefully calls `session/close` when idle
    /// so tmux can resume the native CLI cleanly.
    pub fn release_if_idle_for_terminal(&self, canonical_key: &str) -> Result<bool, String> {
        Ok(self
            .release_if_idle_for_terminal_with_meta(canonical_key)?
            .is_some())
    }

    /// Releases `canonical_key` from the ACP manager via `session/close` (and
    /// `session/cancel` if an explicit stop/delete/restart occurred while active).
    pub fn release_for_handover(&self, canonical_key: &str) -> bool {
        corral_core::acp_mux::unregister_active_acp_key(canonical_key);
        // Staged uploads belong to the session's next turn, so keep them across
        // terminal/resume handover; only deletion or manager shutdown drops them.
        let slot = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(canonical_key)
        };
        let Some(slot) = slot else {
            return false;
        };
        slot.queued_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let client = slot
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if slot.active_prompts.load(Ordering::Acquire) > 0 {
            slot.cancelled.store(true, Ordering::Release);
            client.session_cancel(&slot.native_id);
        }
        client.session_close(&slot.native_id, CLOSE_TIMEOUT);
        self.bump_state_gen();
        true
    }

    /// Deletes a warm ACP session via `session/delete` (best-effort) and drops its slot.
    pub fn delete_session(&self, canonical_key: &str) -> bool {
        corral_core::acp_mux::unregister_active_acp_key(canonical_key);
        self.staged_attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(canonical_key);
        let slot = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(canonical_key)
        };
        let Some(slot) = slot else {
            return false;
        };
        slot.queued_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let client = slot
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if slot.active_prompts.load(Ordering::Acquire) > 0 {
            slot.cancelled.store(true, Ordering::Release);
            client.session_cancel(&slot.native_id);
        }
        let _ = client.session_delete(&slot.native_id, CLOSE_TIMEOUT);
        self.bump_state_gen();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_stream::{
        LiveStreamBrokerConfig, COMPLETE_GRACE, IDLE_DRAFT_TIMEOUT, MAX_DRAFT_BYTES,
    };
    use base64::Engine as _;
    use serde_json::Value;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let mut rand = [0u8; 4];
            let _ = getrandom::getrandom(&mut rand);
            let p = std::env::temp_dir().join(format!(
                "corral-e2e-acp-{label}-{}-{:08x}",
                std::process::id(),
                u32::from_be_bytes(rand),
            ));
            fs::create_dir_all(&p).unwrap();
            let _ = fs::write(p.join(".seshkit-ignore"), "");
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
        let log_file = dir.join(format!("{name}.log"));
        let body = format!(
            r#"#!/usr/bin/env python3
import json, os, sys, threading, time

MODE = {mode:?}
PID_FILE = {pid_file:?}
LOG_FILE = {log_file:?}
with open(PID_FILE, "a") as f:
    f.write(f"{{os.getpid()}}\n")

lock = threading.RLock()
active_prompts = {{}}
counter = [0]

def emit(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def log_event(obj):
    with open(LOG_FILE, "a") as f:
        f.write(json.dumps(obj) + "\n")

def run_slow_prompt(req_id, sid, text, ticks=40):
    emit({{
        "jsonrpc": "2.0", "method": "session/update",
        "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "part1-"}}}}}}
    }})
    for _ in range(ticks):
        time.sleep(0.05)
        with lock:
            state = active_prompts.get(sid)
            if state is None or state.get("req_id") != req_id:
                return
            if state.get("cancelled"):
                active_prompts.pop(sid, None)
                emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "cancelled"}}}})
                return
    with lock:
        active_prompts.pop(sid, None)
    emit({{
        "jsonrpc": "2.0", "method": "session/update",
        "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "done:" + text}}}}}}
    }})
    emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {{}}
    log_event({{"method": method, "params": params}})

    if method == "initialize":
        emit({{
            "jsonrpc": "2.0", "id": req_id,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{"sessionCapabilities": {{"resume": {{}}, "close": {{}}, "delete": {{}}}}}},
            }},
        }})
    elif method == "session/new":
        counter[0] += 1
        sid = f"new-sid-{{counter[0]}}"
        if MODE == "new_slow_once":
            time.sleep(0.6)
        if MODE == "new_error_once" and counter[0] == 1:
            emit({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32603, "message": "new server exploded"}}}})
        elif MODE == "die_first_new" and not os.path.exists(LOG_FILE + ".died"):
            with open(LOG_FILE + ".died", "w") as f:
                f.write("1")
            os._exit(0)
        else:
            emit({{
                "jsonrpc": "2.0", "id": req_id,
                "result": {{
                    "sessionId": sid,
                    "configOptions": [
                        {{"id": "model", "category": "model", "currentValue": "m1", "options": [{{"value": "m1"}}, {{"value": "m2"}}]}},
                        {{"id": "effort", "category": "thought_level", "currentValue": "low", "options": [{{"value": "low"}}, {{"value": "high"}}]}},
                    ],
                }},
            }})
    elif method == "session/resume":
        if MODE == "not_found":
            emit({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32002, "message": "Session not found"}}}})
        elif MODE == "resume_slow_once":
            time.sleep(0.6)
            emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"sessionId": params.get("sessionId")}}}})
        elif MODE == "resume_error_once" and not os.path.exists(LOG_FILE + ".resume_failed"):
            with open(LOG_FILE + ".resume_failed", "w") as f:
                f.write("1")
            emit({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32603, "message": "resume server exploded"}}}})
        else:
            emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"sessionId": params.get("sessionId")}}}})
    elif method in ("session/set_model", "session/set_config_option", "session/close", "session/delete"):
        emit({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
    elif method == "session/cancel":
        sid = params.get("sessionId", "")
        with lock:
            if sid in active_prompts:
                active_prompts[sid]["cancelled"] = True
    elif method == "session/prompt":
        sid = params.get("sessionId", "")
        blocks = params.get("prompt") or []
        text = "".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        has_img = any(b.get("type") == "image" for b in blocks)
        if MODE == "strict_serial":
            # Simulates OpenCode: errors -32603 if a second prompt arrives while active!
            with lock:
                if sid in active_prompts:
                    emit({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32603, "message": "Session already has an active ACP prompt"}}}})
                    continue
                active_prompts[sid] = {{"req_id": req_id, "cancelled": False}}
            threading.Thread(target=run_slow_prompt, args=(req_id, sid, text, 6), daemon=True).start()
        elif MODE == "steer":
            with lock:
                prev = active_prompts.get(sid)
                if prev is not None:
                    prev_id = prev["req_id"]
                    active_prompts[sid] = {{"req_id": req_id, "cancelled": False}}
                    emit({{"jsonrpc": "2.0", "id": prev_id, "result": {{"stopReason": "end_turn"}}}})
                    emit({{
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "steered:" + text}}}}}}
                    }})
                    emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})
                    active_prompts.pop(sid, None)
                else:
                    active_prompts[sid] = {{"req_id": req_id, "cancelled": False}}
                    threading.Thread(target=run_slow_prompt, args=(req_id, sid, text), daemon=True).start()
        elif MODE == "cancel":
            with lock:
                active_prompts[sid] = {{"req_id": req_id, "cancelled": False}}
            threading.Thread(target=run_slow_prompt, args=(req_id, sid, text), daemon=True).start()
        else:
            prefix = "img+" if has_img else ""
            emit({{
                "jsonrpc": "2.0", "method": "session/update",
                "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": f"{{prefix}}echo:{{text}}"}}}}}}
            }})
            emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})
"#,
            mode = mode,
            pid_file = pid_file.display().to_string(),
            log_file = log_file.display().to_string(),
        );
        fs::write(&script_path, body).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        script_path.display().to_string()
    }

    fn make_test_broker(events: Arc<Mutex<Vec<(String, Value)>>>) -> Arc<LiveStreamBroker> {
        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |key, payload| {
                events.lock().unwrap().push((key.to_string(), payload));
            }),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: Duration::from_millis(15),
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: MAX_DRAFT_BYTES,
        });
        broker.start();
        broker
    }

    fn pid_lines(tmp: &TestDir, script_name: &str) -> usize {
        fs::read_to_string(tmp.path().join(format!("{script_name}.pids")))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn logged_methods(tmp: &TestDir, script_name: &str, method: &str) -> usize {
        fs::read_to_string(tmp.path().join(format!("{script_name}.log")))
            .unwrap_or_default()
            .lines()
            .filter(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_string))
                    .as_deref()
                    == Some(method)
            })
            .count()
    }

    #[test]
    fn mux_reuses_one_process_across_sessions_and_supports_images_and_models() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("mux");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_mux.py", "ok");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &script);

        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let fin_ref = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
            Duration::from_secs(60),
        );

        let created = mgr
            .create_session(
                "antigravity",
                &tmp.path().display().to_string(),
                Some("gemini-helium"),
                Some("low"),
                Some("first"),
            )
            .expect("create_session");
        assert_eq!(created.canonical_key, "antigravity:new-sid-1");

        assert!(mgr
            .apply_model_override(&created.canonical_key, Some("gemini-4-neon"), Some("high"))
            .unwrap());

        let img = tmp.path().join("shot.png");
        fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();
        mgr.stage_attachment("antigravity:s2", img.display().to_string(), true);
        let r2 = mgr
            .submit_turn(
                "antigravity:s2",
                "antigravity",
                "s2",
                &tmp.path().display().to_string(),
                "check pic",
            )
            .expect("submit s2");
        assert!(!r2.reused_warm);
        assert!(!r2.queued);

        let deadline = Instant::now() + Duration::from_secs(5);
        while finished.lock().unwrap().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 2);

        let pids = fs::read_to_string(tmp.path().join("fake_acp_mux.py.pids")).unwrap();
        assert_eq!(pids.lines().count(), 1, "shared mux must spawn 1 process");

        let saw_img_echo = events.lock().unwrap().iter().any(|(k, v)| {
            k == "antigravity:s2"
                && v.get("text")
                    .or_else(|| v.get("delta"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains("img+echo:check pic"))
        });
        assert!(saw_img_echo, "expected native image block echo on s2");

        assert!(mgr.release_if_idle_for_terminal("antigravity:s2").unwrap());
        assert!(!mgr.has_warm_session("antigravity:s2"));

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_ANTIGRAVITY");
    }

    #[test]
    fn non_concurrent_runtime_queues_followup_prompts_fifo_without_error() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("serial");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_serial.py", "strict_serial");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);

        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let fin_ref = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
            Duration::from_secs(60),
        );

        let r1 = mgr
            .submit_turn(
                "opencode:oc1",
                "opencode",
                "oc1",
                &tmp.path().display().to_string(),
                "first_job",
            )
            .unwrap();
        assert!(!r1.queued);
        assert!(mgr.has_active_turn("opencode:oc1"));

        // Second prompt while first is active MUST queue FIFO without triggering -32603!
        let r2 = mgr
            .submit_turn(
                "opencode:oc1",
                "opencode",
                "oc1",
                &tmp.path().display().to_string(),
                "second_queued",
            )
            .unwrap();
        assert!(r2.reused_warm);
        assert!(r2.queued);
        assert!(!r2.steered);

        let deadline = Instant::now() + Duration::from_secs(6);
        while finished.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(finished.lock().unwrap().len(), 1);
        assert!(!mgr.has_active_turn("opencode:oc1"));

        let all_text: String = events
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == "opencode:oc1")
            .filter_map(|(_, v)| {
                v.get("text")
                    .or_else(|| v.get("delta"))
                    .and_then(Value::as_str)
            })
            .collect();
        assert!(all_text.contains("done:first_job"), "text={all_text}");
        assert!(all_text.contains("done:second_queued"), "text={all_text}");

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn session_new_server_error_keeps_shared_client_and_never_retries() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("new_err");
        let name = "fake_acp_new_err.py";
        let script = write_fake_acp_script(tmp.path(), name, "new_error_once");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(|_| {}),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let err = match mgr.create_session("opencode", &cwd, None, None, None) {
            Ok(_) => panic!("first session/new must surface the server error"),
            Err(err) => err,
        };
        assert!(err.contains("new server exploded"), "err={err}");
        let shared = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .expect("shared client retained after server error");
        assert!(
            shared.is_alive(),
            "server error must keep shared client alive"
        );
        assert_eq!(
            pid_lines(&tmp, name),
            1,
            "server error must not respawn client"
        );
        assert_eq!(
            logged_methods(&tmp, name, "session/new"),
            1,
            "server error must not retry session/new"
        );

        let created = mgr
            .create_session("opencode", &cwd, None, None, None)
            .expect("explicit second open succeeds");
        assert_eq!(created.canonical_key, "opencode:new-sid-2");
        let shared_after = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .unwrap();
        assert!(Arc::ptr_eq(&shared, &shared_after));
        assert_eq!(pid_lines(&tmp, name), 1);
        assert_eq!(logged_methods(&tmp, name, "session/new"), 2);

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn session_new_timeout_keeps_shared_client_and_never_retries() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("new_timeout");
        let name = "fake_acp_new_timeout.py";
        let script = write_fake_acp_script(tmp.path(), name, "new_slow_once");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(|_| {}),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let client = mgr
            .get_or_spawn_client("opencode", &cwd)
            .expect("shared client");
        let original = Arc::clone(&client);
        let err = match mgr.open_new_session_with_timeout(
            "opencode",
            &cwd,
            client,
            Duration::from_millis(150),
        ) {
            Ok(_) => panic!("open must time out"),
            Err(err) => err,
        };
        assert!(err.to_ascii_lowercase().contains("timed out"), "err={err}");
        assert!(
            original.is_alive(),
            "open timeout must keep shared client alive"
        );
        let retained = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .expect("timed-out open must not evict shared client");
        assert!(Arc::ptr_eq(&original, &retained));
        assert_eq!(pid_lines(&tmp, name), 1);
        assert_eq!(
            logged_methods(&tmp, name, "session/new"),
            1,
            "open timeout must not replay session/new"
        );

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn session_resume_server_error_keeps_shared_client_and_never_retries() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("resume_err");
        let name = "fake_acp_resume_err.py";
        let script = write_fake_acp_script(tmp.path(), name, "resume_error_once");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(|_| {}),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let err = mgr
            .submit_turn("opencode:oc1", "opencode", "oc1", &cwd, "hello")
            .expect_err("resume server error must surface");
        assert!(err.contains("resume server exploded"), "err={err}");
        let shared = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .expect("shared client retained after resume error");
        assert!(
            shared.is_alive(),
            "resume error must keep shared client alive"
        );
        assert_eq!(pid_lines(&tmp, name), 1);
        assert_eq!(
            logged_methods(&tmp, name, "session/resume"),
            1,
            "resume error must not retry session/resume"
        );
        assert!(!mgr.has_warm_session("opencode:oc1"));

        let submitted = mgr
            .submit_turn("opencode:oc1", "opencode", "oc1", &cwd, "hello again")
            .expect("explicit second resume succeeds");
        let shared_after = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .unwrap();
        assert!(Arc::ptr_eq(&shared, &shared_after));
        assert!(!submitted.queued);
        assert_eq!(pid_lines(&tmp, name), 1);
        assert_eq!(logged_methods(&tmp, name, "session/resume"), 2);

        let deadline = Instant::now() + Duration::from_secs(5);
        while mgr.has_active_turn("opencode:oc1") && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!mgr.has_active_turn("opencode:oc1"));
        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn session_resume_timeout_keeps_shared_client_and_never_retries() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("resume_timeout");
        let name = "fake_acp_resume_timeout.py";
        let script = write_fake_acp_script(tmp.path(), name, "resume_slow_once");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(|_| {}),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let client = mgr
            .get_or_spawn_client("opencode", &cwd)
            .expect("shared client");
        let original = Arc::clone(&client);
        let err = match mgr.resume_session_with_timeout(
            "opencode",
            &cwd,
            "oc1",
            client,
            Duration::from_millis(150),
        ) {
            Ok(_) => panic!("resume must time out"),
            Err(err) => err,
        };
        assert!(err.to_ascii_lowercase().contains("timed out"), "err={err}");
        assert!(
            original.is_alive(),
            "resume timeout must keep shared client alive"
        );
        let retained = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .expect("timed-out resume must not evict shared client");
        assert!(Arc::ptr_eq(&original, &retained));
        assert_eq!(pid_lines(&tmp, name), 1);
        assert_eq!(
            logged_methods(&tmp, name, "session/resume"),
            1,
            "resume timeout must not replay session/resume"
        );

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn definitely_dead_shared_client_is_evicted_and_retried_once() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("dead_client");
        let name = "fake_acp_die_first.py";
        let script = write_fake_acp_script(tmp.path(), name, "die_first_new");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(|_| {}),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let created = mgr
            .create_session("opencode", &cwd, None, None, None)
            .expect("definitely dead client must be evicted and retried once");
        assert_eq!(created.canonical_key, "opencode:new-sid-1");
        assert_eq!(pid_lines(&tmp, name), 2);
        assert_eq!(logged_methods(&tmp, name, "session/new"), 2);
        let active = mgr
            .clients
            .lock()
            .unwrap()
            .get("opencode")
            .cloned()
            .expect("fresh shared client retained");
        assert!(active.is_alive());

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn non_concurrent_admission_during_idle_transition_is_not_lost() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("queue_wakeup");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_queue.py", "strict_serial");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let fin_ref = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let r1 = mgr
            .submit_turn("opencode:race", "opencode", "race", &cwd, "first_job")
            .expect("first turn");
        assert!(!r1.queued);
        let slot = mgr
            .sessions
            .lock()
            .unwrap()
            .get("opencode:race")
            .cloned()
            .expect("slot");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        *slot.queue_test_hook.lock().unwrap() = Some(Box::new(move |phase| {
            if phase == QueueTestPhase::BeforeIdleTransition {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        }));
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter must reach idle transition");

        let mgr2 = Arc::clone(&mgr);
        let cwd2 = cwd.clone();
        let submit = thread::spawn(move || {
            mgr2.submit_turn("opencode:race", "opencode", "race", &cwd2, "second_job")
        });
        thread::sleep(Duration::from_millis(80));
        release_tx.send(()).unwrap();
        let r2 = submit
            .join()
            .unwrap()
            .expect("second submit during idle transition");
        assert!(
            !r2.queued,
            "admission racing idle transition must start a new active cycle, not queue"
        );
        assert_ne!(r1.turn_id, r2.turn_id);

        let deadline = Instant::now() + Duration::from_secs(5);
        while (mgr.has_active_turn("opencode:race") || finished.lock().unwrap().len() < 2)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!mgr.has_active_turn("opencode:race"));
        assert_eq!(finished.lock().unwrap().len(), 2);

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn failed_followup_dispatch_is_explicit_error_and_drains_queue() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("followup_fail");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_fail.py", "strict_serial");
        std::env::set_var("SESHCTL_ACP_CMD_OPENCODE", &script);
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let fin_ref = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
            Duration::from_secs(60),
        );
        let cwd = tmp.path().display().to_string();

        let r1 = mgr
            .submit_turn("opencode:fail", "opencode", "fail", &cwd, "first_ok")
            .expect("first turn");
        assert!(!r1.queued);
        let r2 = mgr
            .submit_turn("opencode:fail", "opencode", "fail", &cwd, "second_fails")
            .expect("second queued");
        assert!(r2.queued);
        let r3 = mgr
            .submit_turn("opencode:fail", "opencode", "fail", &cwd, "third_drained")
            .expect("third queued");
        assert!(r3.queued);
        let slot = mgr
            .sessions
            .lock()
            .unwrap()
            .get("opencode:fail")
            .cloned()
            .expect("slot");
        let client = slot.client.lock().unwrap().clone();
        *slot.queue_test_hook.lock().unwrap() = Some(Box::new(move |phase| {
            if phase == QueueTestPhase::BeforeFollowupDispatch {
                client.shutdown();
            }
        }));

        let deadline = Instant::now() + Duration::from_secs(5);
        while finished.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 1);
        assert!(!mgr.has_active_turn("opencode:fail"));
        assert_eq!(slot.active_prompts.load(Ordering::Acquire), 0);
        assert!(slot.queued_prompts.lock().unwrap().is_empty());

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_OPENCODE");
    }

    #[test]
    fn mid_turn_steering_and_terminal_handover_protection() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("steer");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_steer.py", "steer");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &script);

        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let fin_ref = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
            Duration::from_secs(60),
        );

        let r1 = mgr
            .submit_turn(
                "antigravity:steer1",
                "antigravity",
                "steer1",
                &tmp.path().display().to_string(),
                "slow job",
            )
            .unwrap();
        assert!(!r1.steered);
        assert!(mgr.has_active_turn("antigravity:steer1"));

        assert!(mgr
            .release_if_idle_for_terminal("antigravity:steer1")
            .is_err());
        assert!(mgr.has_active_turn("antigravity:steer1"));

        let r2 = mgr
            .submit_turn(
                "antigravity:steer1",
                "antigravity",
                "steer1",
                &tmp.path().display().to_string(),
                "steer now",
            )
            .unwrap();
        assert!(r2.reused_warm);
        assert!(r2.steered);
        assert!(!r2.queued);

        let deadline = Instant::now() + Duration::from_secs(5);
        while finished.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 1);
        assert!(!mgr.has_active_turn("antigravity:steer1"));

        let saw_steered = events.lock().unwrap().iter().any(|(k, v)| {
            k == "antigravity:steer1"
                && v.get("text")
                    .or_else(|| v.get("delta"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains("steered:steer now"))
        });
        assert!(saw_steered, "expected steered chunk in broker stream");

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_ANTIGRAVITY");
    }

    #[test]
    fn interrupt_cancels_active_turn_and_missing_session_fails_closed() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TestDir::new("cancel");
        let cancel_script = write_fake_acp_script(tmp.path(), "fake_acp_cancel.py", "cancel");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &cancel_script);

        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let broker = make_test_broker(Arc::clone(&events));
        let finished = Arc::new(Mutex::new(Vec::<String>::new()));
        let fin_ref = Arc::clone(&finished);
        let mgr = AcpChatManager::new(
            Arc::clone(&broker),
            Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
            Duration::from_secs(60),
        );

        mgr.submit_turn(
            "antigravity:c1",
            "antigravity",
            "c1",
            &tmp.path().display().to_string(),
            "long task",
        )
        .unwrap();
        thread::sleep(Duration::from_millis(120));
        assert!(mgr.interrupt("antigravity:c1"));

        let deadline = Instant::now() + Duration::from_secs(4);
        while finished.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(finished.lock().unwrap().len(), 1);
        assert!(!mgr.has_active_turn("antigravity:c1"));

        let nf_script = write_fake_acp_script(tmp.path(), "fake_acp_nf.py", "not_found");
        std::env::set_var("SESHCTL_ACP_CMD_ANTIGRAVITY", &nf_script);
        let err = mgr
            .submit_turn(
                "antigravity:missing",
                "antigravity",
                "missing",
                &tmp.path().display().to_string(),
                "hello",
            )
            .unwrap_err();
        assert!(err.to_lowercase().contains("not found"), "err={err}");
        assert!(!mgr.has_warm_session("antigravity:missing"));

        mgr.shutdown_all();
        broker.stop();
        std::env::remove_var("SESHCTL_ACP_CMD_ANTIGRAVITY");
    }

    #[test]
    fn chat_acp_defaults_off_and_supports_explicit_opt_in() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let env_keys = [
            "CORRAL_CHAT_ACP",
            "SESHCTL_ACP_CMD_ANTIGRAVITY",
            "SESHCTL_ACP_CMD_OPENCODE",
            "SESHCTL_ACP_CMD_CLAUDE",
            "SESHCTL_ACP_CMD_CODEX",
            "SESHCTL_ACP_CMD_CURSOR",
            "SESHCTL_ACP_CMD_PI",
        ];
        let saved: Vec<(&str, Option<String>)> = env_keys
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();

        let tmp = TestDir::new("policy");
        let script = write_fake_acp_script(tmp.path(), "fake_acp_policy.py", "ok");
        for k in &env_keys[1..] {
            std::env::set_var(k, &script);
        }

        // Default (unset): OFF for all runtimes (tmux PTY default)
        std::env::remove_var("CORRAL_CHAT_ACP");
        assert!(!is_eligible_for_chat_acp("antigravity"));
        assert!(!is_eligible_for_chat_acp("opencode"));
        assert!(!is_eligible_for_chat_acp("claude"));
        assert!(!is_eligible_for_chat_acp("codex"));
        assert!(!is_eligible_for_chat_acp("cursor"));
        assert!(!is_eligible_for_chat_acp("pi"));

        // Explicit opt-in enables all 4 verified runtimes, still blocks cursor & pi
        std::env::set_var("CORRAL_CHAT_ACP", "1");
        assert!(is_eligible_for_chat_acp("antigravity"));
        assert!(is_eligible_for_chat_acp("opencode"));
        assert!(is_eligible_for_chat_acp("claude"));
        assert!(is_eligible_for_chat_acp("codex"));
        assert!(!is_eligible_for_chat_acp("cursor"));
        assert!(!is_eligible_for_chat_acp("pi"));

        // Explicit opt-out disables all runtimes
        for off in ["0", "false", "off", "no"] {
            std::env::set_var("CORRAL_CHAT_ACP", off);
            assert!(!is_eligible_for_chat_acp("antigravity"), "value={off}");
            assert!(!is_eligible_for_chat_acp("opencode"), "value={off}");
            assert!(!is_eligible_for_chat_acp("claude"), "value={off}");
            assert!(!is_eligible_for_chat_acp("codex"), "value={off}");
        }

        // Comma-separated runtime subset
        std::env::set_var("CORRAL_CHAT_ACP", "opencode,claude");
        assert!(!is_eligible_for_chat_acp("antigravity"));
        assert!(is_eligible_for_chat_acp("opencode"));
        assert!(is_eligible_for_chat_acp("claude"));
        assert!(!is_eligible_for_chat_acp("codex"));

        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }

    #[test]
    #[ignore]
    fn real_multi_runtime_acp_e2e_all_four_verified_runtimes() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in [
            "CORRAL_CHAT_ACP",
            "SESHCTL_ACP_CMD_ANTIGRAVITY",
            "SESHCTL_ACP_CMD_OPENCODE",
            "SESHCTL_ACP_CMD_CLAUDE",
            "SESHCTL_ACP_CMD_CODEX",
        ] {
            std::env::remove_var(k);
        }

        let cases: &[(&str, Option<&str>, Option<&str>, &str)] = &[
            ("opencode", None, Some("low"), "OC_E2E_901"),
            ("claude", Some("claude-opus-5-5"), Some("low"), "CL_E2E_902"),
            ("codex", Some("gpt-6.2-sol"), Some("low"), "CX_E2E_903"),
            (
                "antigravity",
                Some("gemini-helium"),
                Some("low"),
                "AG_E2E_904",
            ),
        ];

        for &(rt, model, effort, token) in cases {
            assert!(
                is_eligible_for_chat_acp(rt),
                "expected {rt} to be default-eligible on this host"
            );
            let tmp = TestDir::new(&format!("real-{rt}"));
            let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
            let broker = make_test_broker(Arc::clone(&events));
            let finished = Arc::new(Mutex::new(Vec::<String>::new()));
            let fin_ref = Arc::clone(&finished);
            let mgr = AcpChatManager::new(
                Arc::clone(&broker),
                Arc::new(move |k| fin_ref.lock().unwrap().push(k.to_string())),
                Duration::from_secs(60),
            );

            // 1. Create canonical session in untrusted temp dir + initial prompt
            let created = mgr
                .create_session(
                    rt,
                    &tmp.path().display().to_string(),
                    model,
                    effort,
                    Some(&format!("Remember {token}. Reply with ONLY: {token}")),
                )
                .unwrap_or_else(|e| panic!("{rt} create_session failed: {e}"));
            assert!(created.canonical_key.starts_with(&format!("{rt}:")));

            let deadline = Instant::now() + Duration::from_secs(60);
            while finished.lock().unwrap().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(finished.lock().unwrap().len(), 1, "{rt} turn 1 must finish");

            let text1: String = events
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k == &created.canonical_key)
                .filter_map(|(_, v)| {
                    v.get("text")
                        .or_else(|| v.get("delta"))
                        .and_then(Value::as_str)
                })
                .collect();
            assert!(
                text1.contains(token),
                "{rt} turn 1 missing {token}: {text1:?}"
            );

            // 2. Live model/effort switch
            assert!(mgr
                .apply_model_override(&created.canonical_key, model, Some("medium"))
                .unwrap_or_else(|e| panic!("{rt} live model switch failed: {e}")));

            // 3. Stage native 1x1 PNG image + warm Turn 2 recall
            let img = tmp.path().join("dot.png");
            let png_bytes = base64::engine::general_purpose::STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
                .unwrap();
            fs::write(&img, png_bytes).unwrap();
            mgr.stage_attachment(&created.canonical_key, img.display().to_string(), true);

            let r2 = mgr
                .submit_turn(
                    &created.canonical_key,
                    rt,
                    &created.native_id,
                    &tmp.path().display().to_string(),
                    "What exact token did I ask you to remember? Reply with ONLY that token.",
                )
                .unwrap_or_else(|e| panic!("{rt} turn 2 failed: {e}"));
            assert!(r2.reused_warm, "{rt} turn 2 must reuse warm session");

            let deadline2 = Instant::now() + Duration::from_secs(60);
            while finished.lock().unwrap().len() < 2 && Instant::now() < deadline2 {
                thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(finished.lock().unwrap().len(), 2, "{rt} turn 2 must finish");

            // 4. Clean idle Terminal handover (`session/close`) + cleanup (`session/delete`)
            if rt != "antigravity" {
                // Reopen briefly or delete directly after verifying idle release
                assert!(mgr.delete_session(&created.canonical_key));
            } else {
                assert!(mgr
                    .release_if_idle_for_terminal(&created.canonical_key)
                    .expect("antigravity idle handover"));
                // Remove ONLY the exact temp Antigravity session ID returned by create_session
                let home = corral_core::paths::home_dir();
                let base = home.join(".gemini/antigravity-cli");
                let sid = &created.native_id;
                let _ = fs::remove_file(base.join(format!("annotations/{sid}.pbtxt")));
                let _ = fs::remove_file(base.join(format!("conversations/{sid}.db")));
                let _ = fs::remove_file(base.join(format!("conversations/{sid}.db-wal")));
                let _ = fs::remove_file(base.join(format!("conversations/{sid}.db-shm")));
                let _ = fs::remove_dir_all(base.join(format!("brain/{sid}")));
            }

            mgr.shutdown_all();
            broker.stop();
        }
    }
}
