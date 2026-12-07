//! Encrypted APNs push notification engine (`FRAME_PUSH` 0x06 / `FRAME_PUSH_RECEIPT` 0x09).
//!
//! Preserves 100% on-disk compatibility with `~/.local/state/corral/remote/push-pending.json`
//! and `push-sent.json` (0600 atomic writes under a single flat mutex, never held across
//! network sends). Implements:
//! - Startup baseline suppression (restarts never replay historical completions)
//! - Native terminal `completion_id` derivation (never using `file_mtime`/`size_bytes`)
//! - Permanent weak-evidence safety gate (empty `completion_id` never emits `completed`)
//! - Per-device preference filtering (`notify_completed`, `notify_aborted`, `notify_transient`)
//! - 120s same-round debounce that never blocks a new `completion_id`
//! - Receipt-driven settlement (`ok: true` only marks sent), Apple 5xx 900s retry floor,
//!   permanent error parking (`bad_token`, `bad_request`, `rejected`), and targeted retries.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use corral_core::snapshot::{SidebarSnapshot, SnapshotSession};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const KIND_COMPLETED: &str = "completed";
pub const KIND_ABORTED: &str = "aborted";
pub const KIND_TRANSIENT: &str = "transient";
pub const KIND_WAITING: &str = "waiting";

const STATUS_DONE: &str = "✅已完成";
const STATUS_ABORTED: &str = "⚠️已中断";

const THROTTLE_SECONDS: f64 = 120.0;
const NEW_SESSION_FRESHNESS_SECS: f64 = 300.0;
const ABORT_SETTLE_SECONDS: f64 = 75.0;
const APPLE_5XX_RETRY_SECS: f64 = 900.0;
const MAX_ATTEMPTS: u32 = 5;
const MAX_SENT_ENTRIES: usize = 4096;
const MAX_PENDING_ENTRIES: usize = 2048;

const PERMANENT_CODES: &[&str] = &["bad_token", "bad_request", "rejected"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PushDevice {
    pub id: String,
    pub public_key: String,
    pub push_token: String,
    pub push_env: String,
    pub notify_completed: bool,
    pub notify_aborted: bool,
    pub notify_transient: bool,
}

impl PushDevice {
    pub fn device_key(&self) -> &str {
        if self.id.is_empty() {
            &self.push_token
        } else {
            &self.id
        }
    }

    pub fn allows(&self, kind: &str) -> bool {
        match kind {
            KIND_COMPLETED => self.notify_completed,
            KIND_ABORTED => self.notify_aborted,
            KIND_TRANSIENT => self.notify_transient,
            _ => true,
        }
    }
}

/// Outbound `FRAME_PUSH` (`0x06`) wire JSON payload sent to `Corral/relay`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PushFramePayload {
    pub token: String,
    pub env: String,
    pub payload: String,
    pub id: String,
}

/// Inbound `FRAME_PUSH_RECEIPT` (`0x09`) wire JSON payload from `Corral/relay`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PushReceipt {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub apns_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingPushEntry {
    pub round: String,
    pub device: String,
    pub kind: String,
    pub session: String,
    pub completion: String,
    pub ts: f64,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub last_code: String,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub parked: bool,
}

/// Local notification event emitted whenever a session completes, aborts, hits a
/// transient error, or starts waiting for user input. Forwarded to connected Mac/iOS
/// clients over the `sessions` Server Push channel in addition to APNs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalNotificationEvent {
    pub key: String,
    pub title: String,
    pub runtime: String,
    pub cwd: String,
    pub body: String,
    pub kind: String,
    pub completion_id: String,
    pub ts: f64,
}

#[derive(Clone, Debug)]
struct PendingAbortSettle {
    completion_id: String,
    first_seen: f64,
    transient_emitted: bool,
}

#[derive(Default)]
struct PushState {
    initialized: bool,
    last_status: HashMap<String, String>,
    last_completion_id: HashMap<String, String>,
    last_waiting_token: HashMap<String, String>,
    /// Retryable aborts waiting `ABORT_SETTLE_SECONDS` before escalating to `aborted`.
    pending_aborts: HashMap<String, PendingAbortSettle>,
    /// `"{session_key}:{kind}" -> (ts, round_key)`
    throttle: HashMap<String, (f64, String)>,
    /// Persisted in `push-sent.json`: `"{round}\0{device_id}" -> accepted_ts`
    sent: BTreeMap<String, f64>,
    /// Persisted in `push-pending.json`: `"{push_id}" -> PendingPushEntry`
    pending: BTreeMap<String, PendingPushEntry>,
}

pub fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn new_push_id(seed_hint: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(seed_hint.len() + 24);
    buf.extend_from_slice(&nanos.to_le_bytes());
    buf.extend_from_slice(&std::process::id().to_le_bytes());
    buf.extend_from_slice(seed_hint.as_bytes());
    format!("{:016x}", fnv1a_64(&buf))
}

fn atomic_write_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed creating dir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let uniq = new_push_id(path.to_string_lossy().as_ref());
    let tmp = path.with_extension(format!("tmp-{}-{uniq}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("failed opening temp {}", tmp.display()))?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, bytes)?;
    }
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("failed committing {}", path.display())
    })?;
    Ok(())
}

/// Returns the restart-stable, native-evidence-only `completion_id` for terminal sessions.
/// Prefers SeshKit's authoritative `session.completion_id`. Never incorporates `file_mtime`
/// or `size_bytes`. Returns empty string when native terminal evidence is insufficient
/// (e.g. Cursor heuristic DONE without an authoritative `completion_id`).
pub fn derive_completion_id(session: &SnapshotSession) -> String {
    if session.status_tag != STATUS_DONE && session.status_tag != STATUS_ABORTED {
        return String::new();
    }
    let native = session.completion_id.trim();
    if !native.is_empty() {
        return native.to_string();
    }
    // Permanent weak-evidence safety gate: Cursor heuristic DONE with empty SeshKit
    // `completion_id` must never fabricate a completion identity.
    if session.source == "cursor" && session.status_tag == STATUS_DONE {
        return String::new();
    }
    let last_agent = session.last_agent_msg.trim();
    if last_agent.is_empty() && session.event_time.is_none() && session.loop_count.is_none() {
        return String::new();
    }
    let mut material = String::new();
    material.push_str(&session.status_tag);
    material.push('|');
    if let Some(et) = session.event_time {
        if et.is_finite() && et > 0.0 {
            material.push_str(&format!("{:.3}", et));
        }
    }
    material.push('|');
    if let Some(lc) = session.loop_count {
        material.push_str(&lc.to_string());
    }
    material.push('|');
    material.push_str(last_agent);
    let digest = fnv1a_64(material.as_bytes());
    format!("{}:{digest:016x}", session.status_tag)
}

fn plain_text_preview(raw: &str, max_chars: usize) -> String {
    let cleaned = raw
        .replace("```", " ")
        .replace('`', "")
        .replace("**", "")
        .replace("__", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        let mut s: String = cleaned.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn build_notification_event(
    session: &SnapshotSession,
    kind: &str,
    completion_id: &str,
    now: f64,
) -> LocalNotificationEvent {
    let preview = plain_text_preview(&session.last_agent_msg, 160);
    let body = if !preview.is_empty() {
        preview
    } else {
        match kind {
            KIND_WAITING => "助手在等你回答".to_string(),
            KIND_ABORTED => "Session stopped with an error".to_string(),
            KIND_TRANSIENT => "Session hit a retryable error".to_string(),
            _ => "Session finished".to_string(),
        }
    };
    LocalNotificationEvent {
        key: session.key(),
        title: session.display_title(),
        runtime: session.source.clone(),
        cwd: session.cwd_display.clone(),
        body,
        kind: kind.to_string(),
        completion_id: completion_id.to_string(),
        ts: now,
    }
}

fn render_notification_plaintext(session: &SnapshotSession, kind: &str, now: f64) -> Vec<u8> {
    let ev = build_notification_event(session, kind, "", now);
    let payload = json!({
        "key": ev.key,
        "title": ev.title,
        "runtime": ev.runtime,
        "cwd": ev.cwd,
        "body": ev.body,
        "kind": ev.kind,
        "ts": ev.ts,
    });
    serde_json::to_vec(&payload).unwrap_or_default()
}

fn round_key_for(session_key: &str, completion_id: &str, status_tag: &str, kind: &str) -> String {
    let token = if !completion_id.is_empty() {
        completion_id
    } else {
        status_tag
    };
    format!("{session_key}\0{token}\0{kind}")
}

fn sent_key_for(round_key: &str, device_id: &str) -> String {
    format!("{round_key}\0{device_id}")
}

fn backoff_for(entry: &PendingPushEntry) -> f64 {
    let base = (60.0 * f64::from(entry.attempts.max(1))).min(600.0);
    if entry.status >= 500 {
        base.max(APPLE_5XX_RETRY_SECS)
    } else {
        base
    }
}

pub struct PushEngine {
    state_dir: PathBuf,
    inner: Mutex<PushState>,
}

impl PushEngine {
    pub fn open(state_dir: PathBuf) -> Self {
        let sent = Self::load_sent(&state_dir);
        let pending = Self::load_pending(&state_dir);
        Self {
            state_dir,
            inner: Mutex::new(PushState {
                initialized: false,
                last_status: HashMap::new(),
                last_completion_id: HashMap::new(),
                last_waiting_token: HashMap::new(),
                pending_aborts: HashMap::new(),
                throttle: HashMap::new(),
                sent,
                pending,
            }),
        }
    }

    pub fn sent_path(&self) -> PathBuf {
        self.state_dir.join("push-sent.json")
    }

    pub fn pending_path(&self) -> PathBuf {
        self.state_dir.join("push-pending.json")
    }

    fn load_sent(dir: &Path) -> BTreeMap<String, f64> {
        fs::read_to_string(dir.join("push-sent.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, f64>>(&raw).ok())
            .unwrap_or_default()
    }

    fn load_pending(dir: &Path) -> BTreeMap<String, PendingPushEntry> {
        fs::read_to_string(dir.join("push-pending.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, PendingPushEntry>>(&raw).ok())
            .unwrap_or_default()
    }

    fn persist_sent_locked(&self, state: &mut PushState) {
        if state.sent.len() > MAX_SENT_ENTRIES {
            let mut items: Vec<(String, f64)> =
                state.sent.iter().map(|(k, v)| (k.clone(), *v)).collect();
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let drop_n = items.len().saturating_sub(MAX_SENT_ENTRIES);
            for (k, _) in items.into_iter().take(drop_n) {
                state.sent.remove(&k);
            }
        }
        if let Ok(bytes) = serde_json::to_vec(&state.sent) {
            let _ = atomic_write_0600(&self.sent_path(), &bytes);
        }
    }

    fn persist_pending_locked(&self, state: &mut PushState) {
        if state.pending.len() > MAX_PENDING_ENTRIES {
            let mut items: Vec<(String, f64)> = state
                .pending
                .iter()
                .map(|(k, v)| (k.clone(), v.ts))
                .collect();
            items.sort_by(|a, b| a.1.total_cmp(&b.1));
            let drop_n = items.len().saturating_sub(MAX_PENDING_ENTRIES);
            for (k, _) in items.into_iter().take(drop_n) {
                state.pending.remove(&k);
            }
        }
        if let Ok(bytes) = serde_json::to_vec(&state.pending) {
            let _ = atomic_write_0600(&self.pending_path(), &bytes);
        }
    }

    fn already_sent_locked(state: &PushState, round_key: &str, device_id: &str) -> bool {
        state.sent.contains_key(&sent_key_for(round_key, device_id))
            || state.sent.contains_key(round_key)
    }

    fn is_parked_locked(state: &PushState, round_key: &str, device_id: &str) -> bool {
        state
            .pending
            .values()
            .any(|e| e.round == round_key && e.device == device_id && e.parked)
    }

    fn is_inflight_locked(
        state: &PushState,
        round_key: &str,
        device_id: &str,
        exclude_push_id: Option<&str>,
        now: f64,
    ) -> bool {
        state.pending.iter().any(|(pid, e)| {
            if exclude_push_id.is_some_and(|ex| ex == pid) {
                return false;
            }
            !e.parked
                && e.round == round_key
                && e.device == device_id
                && (now - e.ts) < backoff_for(e)
        })
    }

    /// Processes a new `SidebarSnapshot`, detecting terminal transitions and running due retries.
    /// First snapshot establishes baseline only (never emits historical notifications).
    /// Returns the number of `FRAME_PUSH` envelopes queued.
    pub fn on_snapshot<S, F>(
        &self,
        snap: &SidebarSnapshot,
        devices: &[PushDevice],
        now: f64,
        seal_fn: S,
        send_fn: F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        let empty_att = HashMap::new();
        let (queued, _) =
            self.on_snapshot_with_attention(snap, &empty_att, devices, now, seal_fn, send_fn);
        queued
    }

    /// Processes a new `SidebarSnapshot` together with reconciled `session_attention` rows,
    /// detecting `completed` (including consecutive `DONE -> DONE` with a new `completion_id`),
    /// `aborted` / `transient` (with 75s settle window for retryable errors), and `waiting`
    /// transitions. Returns `(queued_apns_count, local_notification_events)`.
    pub fn on_snapshot_with_attention<S, F>(
        &self,
        snap: &SidebarSnapshot,
        attention_map: &HashMap<String, corral_core::attention::AttentionRow>,
        devices: &[PushDevice],
        now: f64,
        mut seal_fn: S,
        mut send_fn: F,
    ) -> (usize, Vec<LocalNotificationEvent>)
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        let all_sessions: Vec<&SnapshotSession> = snap.sessions.values().flatten().collect();
        let mut transitions: Vec<(&SnapshotSession, &'static str, String)> = Vec::new();

        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !state.initialized {
                for s in &all_sessions {
                    let key = s.key();
                    let cid = derive_completion_id(s);
                    state.last_status.insert(key.clone(), s.status_tag.clone());
                    if !cid.is_empty() {
                        state.last_completion_id.insert(key.clone(), cid);
                    }
                    if let Some(row) = attention_map.get(&key) {
                        if row.phase == "waiting" {
                            if let Some(ref qt) = row.question_token {
                                if !qt.trim().is_empty() {
                                    state.last_waiting_token.insert(key, qt.clone());
                                }
                            }
                        }
                    }
                }
                state.initialized = true;
                return (0, Vec::new());
            }

            for s in &all_sessions {
                let key = s.key();
                let prev = state.last_status.insert(key.clone(), s.status_tag.clone());
                let cid = derive_completion_id(s);
                let prev_cid = if !cid.is_empty() {
                    state.last_completion_id.insert(key.clone(), cid.clone())
                } else {
                    state.last_completion_id.get(&key).cloned()
                };
                let is_fresh_new = prev.is_none()
                    && (now - s.effective_mtime()).abs() <= NEW_SESSION_FRESHNESS_SECS;

                // Clear pending abort settle if session recovered to non-aborted status.
                if s.status_tag != STATUS_ABORTED {
                    state.pending_aborts.remove(&key);
                }

                let became_done = s.status_tag == STATUS_DONE
                    && match prev.as_deref() {
                        Some(p) if p != STATUS_DONE => true,
                        Some(_) => !cid.is_empty() && prev_cid.as_deref() != Some(cid.as_str()),
                        None => is_fresh_new,
                    };
                let became_aborted = s.status_tag == STATUS_ABORTED
                    && match prev.as_deref() {
                        Some(p) if p != STATUS_ABORTED => true,
                        Some(_) => !cid.is_empty() && prev_cid.as_deref() != Some(cid.as_str()),
                        None => is_fresh_new,
                    };

                if became_done {
                    if !cid.is_empty() {
                        transitions.push((s, KIND_COMPLETED, cid.clone()));
                    }
                } else if became_aborted {
                    if s.terminal_error_retryable == Some(true) {
                        let entry = PendingAbortSettle {
                            completion_id: cid.clone(),
                            first_seen: now,
                            transient_emitted: true,
                        };
                        state.pending_aborts.insert(key.clone(), entry);
                        transitions.push((s, KIND_TRANSIENT, cid.clone()));
                    } else {
                        transitions.push((s, KIND_ABORTED, cid.clone()));
                    }
                } else if s.status_tag == STATUS_ABORTED {
                    // Check if a staged retryable abort has persisted past the 75s settle window.
                    let settled = state.pending_aborts.get(&key).is_some_and(|pa| {
                        pa.completion_id == cid && (now - pa.first_seen) >= ABORT_SETTLE_SECONDS
                    });
                    if settled {
                        if let Some(pa) = state.pending_aborts.remove(&key) {
                            let _ = pa.transient_emitted;
                            transitions.push((s, KIND_ABORTED, pa.completion_id));
                        }
                    }
                }

                // Check reconciled `waiting` transition on live sessions.
                if s.live || s.keepalive_name.is_some() {
                    if let Some(row) = attention_map.get(&key) {
                        if row.phase == "waiting" {
                            if let Some(ref qt) = row.question_token {
                                let trimmed = qt.trim();
                                if !trimmed.is_empty()
                                    && state.last_waiting_token.get(&key).map(String::as_str)
                                        != Some(trimmed)
                                {
                                    state
                                        .last_waiting_token
                                        .insert(key.clone(), trimmed.to_string());
                                    transitions.push((s, KIND_WAITING, trimmed.to_string()));
                                }
                            }
                        } else {
                            state.last_waiting_token.remove(&key);
                        }
                    }
                } else {
                    state.last_waiting_token.remove(&key);
                }
            }
        }

        let mut queued = 0usize;
        let mut local_events = Vec::with_capacity(transitions.len());
        for (session, kind, cid) in transitions {
            local_events.push(build_notification_event(session, kind, &cid, now));
            queued += self.emit_session(
                session,
                kind,
                &cid,
                devices,
                now,
                &mut seal_fn,
                &mut send_fn,
            );
        }
        queued += self.retry_due(&all_sessions, devices, now, &mut seal_fn, &mut send_fn);
        (queued, local_events)
    }

    /// Emits a `waiting` notification for a session explicitly.
    pub fn on_waiting<S, F>(
        &self,
        session: &SnapshotSession,
        devices: &[PushDevice],
        now: f64,
        mut seal_fn: S,
        mut send_fn: F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        self.emit_session(
            session,
            KIND_WAITING,
            "",
            devices,
            now,
            &mut seal_fn,
            &mut send_fn,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_session<S, F>(
        &self,
        session: &SnapshotSession,
        kind: &str,
        completion_id: &str,
        devices: &[PushDevice],
        now: f64,
        seal_fn: &mut S,
        send_fn: &mut F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        let session_key = session.key();
        if session_key.is_empty() {
            return 0;
        }
        let eligible: Vec<&PushDevice> = devices
            .iter()
            .filter(|d| !d.push_token.trim().is_empty() && d.allows(kind))
            .collect();
        if eligible.is_empty() {
            return 0;
        }

        let round_key = round_key_for(&session_key, completion_id, &session.status_tag, kind);
        let throttle_key = format!("{session_key}:{kind}");

        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((last_ts, last_round)) = state.throttle.get(&throttle_key) {
                if (now - *last_ts) < THROTTLE_SECONDS && last_round == &round_key {
                    return 0;
                }
            }
            state
                .throttle
                .insert(throttle_key, (now, round_key.clone()));
        }

        let plaintext = render_notification_plaintext(session, kind, now);
        let mut queued = 0usize;
        for device in eligible {
            let device_id = device.device_key().to_string();
            {
                let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if Self::already_sent_locked(&state, &round_key, &device_id)
                    || Self::is_parked_locked(&state, &round_key, &device_id)
                    || Self::is_inflight_locked(&state, &round_key, &device_id, None, now)
                {
                    continue;
                }
            }
            if self.send_to_device(
                device,
                &plaintext,
                kind,
                &round_key,
                &session_key,
                completion_id,
                0,
                None,
                0,
                now,
                seal_fn,
                send_fn,
            ) {
                queued += 1;
            }
        }
        queued
    }

    #[allow(clippy::too_many_arguments)]
    fn send_to_device<S, F>(
        &self,
        device: &PushDevice,
        plaintext: &[u8],
        kind: &str,
        round_key: &str,
        session_key: &str,
        completion_id: &str,
        attempts_base: u32,
        replace_push_id: Option<&str>,
        status_base: u16,
        now: f64,
        seal_fn: &mut S,
        send_fn: &mut F,
    ) -> bool
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        let Ok(sealed) = seal_fn(device, plaintext) else {
            return false;
        };
        let push_id = new_push_id(&format!("{round_key}:{}", device.device_key()));
        let entry = PendingPushEntry {
            round: round_key.to_string(),
            device: device.device_key().to_string(),
            kind: kind.to_string(),
            session: session_key.to_string(),
            completion: completion_id.to_string(),
            ts: now,
            attempts: attempts_base + 1,
            last_code: "queued".to_string(),
            status: status_base,
            parked: false,
        };
        // Persist pending BEFORE invoking network send so a synchronous receipt never races.
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old_id) = replace_push_id {
                state.pending.remove(old_id);
            }
            state.pending.insert(push_id.clone(), entry);
            self.persist_pending_locked(&mut state);
        }

        let frame = PushFramePayload {
            token: device.push_token.clone(),
            env: if device.push_env.trim().is_empty() {
                "production".to_string()
            } else {
                device.push_env.clone()
            },
            payload: BASE64_STD.encode(&sealed),
            id: push_id.clone(),
        };

        if send_fn(frame).is_err() {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = state.pending.get_mut(&push_id) {
                kept.ts = now;
                kept.last_code = "local_send".to_string();
                self.persist_pending_locked(&mut state);
            }
            return false;
        }
        true
    }

    /// Handles an inbound `FRAME_PUSH_RECEIPT` (`0x09`) from `Corral/relay`.
    /// Only `ok == true` marks the `(round, device)` as sent in `push-sent.json`.
    pub fn on_push_receipt(&self, receipt: &PushReceipt, now: f64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.pending.get(&receipt.id).cloned() else {
            return;
        };
        if receipt.ok {
            state.pending.remove(&receipt.id);
            self.persist_pending_locked(&mut state);
            state
                .sent
                .insert(sent_key_for(&entry.round, &entry.device), now);
            self.persist_sent_locked(&mut state);
            return;
        }

        let code = if receipt.code.is_empty() {
            "internal".to_string()
        } else {
            receipt.code.clone()
        };
        if PERMANENT_CODES.contains(&code.as_str()) {
            if let Some(parked) = state.pending.get_mut(&receipt.id) {
                parked.parked = true;
                parked.last_code = code;
                parked.status = receipt.status;
                self.persist_pending_locked(&mut state);
            }
            return;
        }

        if let Some(kept) = state.pending.get_mut(&receipt.id) {
            kept.ts = now;
            kept.last_code = code;
            kept.status = receipt.status;
            self.persist_pending_locked(&mut state);
        }
        state
            .throttle
            .remove(&format!("{}:{}", entry.session, entry.kind));
    }

    /// Retries due pending entries still on the latest `completion_id`, targeted per device.
    pub fn retry_due<S, F>(
        &self,
        sessions: &[&SnapshotSession],
        devices: &[PushDevice],
        now: f64,
        seal_fn: &mut S,
        send_fn: &mut F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        let due: Vec<(String, PendingPushEntry)> = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state
                .pending
                .iter()
                .filter(|(_, e)| !e.parked && (now - e.ts) >= backoff_for(e))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        if due.is_empty() {
            return 0;
        }
        let live_by_key: HashMap<String, &SnapshotSession> =
            sessions.iter().map(|s| (s.key(), *s)).collect();

        let mut resent = 0usize;
        for (push_id, entry) in due {
            let Some(&session) = live_by_key.get(&entry.session) else {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                state.pending.remove(&push_id);
                self.persist_pending_locked(&mut state);
                continue;
            };
            let current_cid = derive_completion_id(session);
            if current_cid != entry.completion {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                state.pending.remove(&push_id);
                self.persist_pending_locked(&mut state);
                continue;
            }
            if entry.attempts >= MAX_ATTEMPTS {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(parked) = state.pending.get_mut(&push_id) {
                    parked.parked = true;
                    self.persist_pending_locked(&mut state);
                }
                continue;
            }
            {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if Self::already_sent_locked(&state, &entry.round, &entry.device) {
                    state.pending.remove(&push_id);
                    self.persist_pending_locked(&mut state);
                    continue;
                }
                if Self::is_inflight_locked(
                    &state,
                    &entry.round,
                    &entry.device,
                    Some(&push_id),
                    now,
                ) {
                    continue;
                }
                state
                    .throttle
                    .remove(&format!("{}:{}", entry.session, entry.kind));
            }
            let Some(device) = devices.iter().find(|d| d.device_key() == entry.device) else {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                state.pending.remove(&push_id);
                self.persist_pending_locked(&mut state);
                continue;
            };
            let plaintext = render_notification_plaintext(session, &entry.kind, now);
            let ok = self.send_to_device(
                device,
                &plaintext,
                &entry.kind,
                &entry.round,
                &entry.session,
                &entry.completion,
                entry.attempts,
                Some(&push_id),
                entry.status,
                now,
                seal_fn,
                send_fn,
            );
            if ok {
                resent += 1;
            } else {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(kept) = state.pending.get_mut(&push_id) {
                    kept.ts = now;
                    kept.attempts = entry.attempts + 1;
                    self.persist_pending_locked(&mut state);
                }
            }
        }
        resent
    }

    pub fn pending_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .len()
    }

    pub fn sent_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sent
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("corral-push-{tag}-{nanos}"))
    }

    fn make_session(
        source: &str,
        id: &str,
        status_tag: &str,
        last_agent: &str,
        event_time: f64,
    ) -> SnapshotSession {
        SnapshotSession {
            source: source.into(),
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            keepalive_name: None,
            path: format!("/tmp/{id}.jsonl"),
            cwd: "/tmp/proj".into(),
            cwd_display: "/tmp/proj".into(),
            mtime: event_time,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(event_time),
            file_mtime: event_time,
            size_bytes: 1024,
            size_kb: 1.0,
            native_title: Some("Fix API".into()),
            fallback_title: "Fix API".into(),
            status_tag: status_tag.into(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: true,
            pid: None,
            pid_started_at: None,
            first_user_msg: "fix".into(),
            last_user_msg: "fix".into(),
            last_agent_msg: last_agent.into(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(1),
            viewed_at: None,
        }
    }

    fn make_snap(sessions: Vec<SnapshotSession>) -> SidebarSnapshot {
        let mut map = BTreeMap::new();
        let mut order = Vec::new();
        for s in sessions {
            order.push(s.key());
            map.entry(s.source.clone()).or_insert_with(Vec::new).push(s);
        }
        SidebarSnapshot {
            version: 1,
            order,
            sessions: map,
        }
    }

    fn test_device(id: &str, completed: bool, aborted: bool) -> PushDevice {
        PushDevice {
            id: id.into(),
            public_key: "aa".repeat(32),
            push_token: format!("tok-{id}"),
            push_env: "production".into(),
            notify_completed: completed,
            notify_aborted: aborted,
            notify_transient: false,
        }
    }

    #[test]
    fn baseline_suppresses_history_two_rounds_both_push_and_restart_dedupes() {
        let dir = temp_dir("rounds");
        let engine = PushEngine::open(dir.clone());
        let devices = vec![test_device("iphone-1", true, true)];
        let mut sent_frames: Vec<PushFramePayload> = Vec::new();

        // Tick 0: baseline has an already-done session -> zero pushes
        let s_old = make_session("codex", "s1", STATUS_DONE, "old answer", 1000.0);
        let q0 = engine.on_snapshot(
            &make_snap(vec![s_old]),
            &devices,
            1010.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                sent_frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q0, 0);
        assert!(sent_frames.is_empty());

        // Tick 1: s1 goes pending -> then finishes round 1
        let s_pend = make_session("codex", "s1", "⏳待回复", "old answer", 1020.0);
        engine.on_snapshot(
            &make_snap(vec![s_pend]),
            &devices,
            1021.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                sent_frames.push(f);
                Ok(())
            },
        );
        let s_r1 = make_session("codex", "s1", STATUS_DONE, "round 1 finished", 1030.0);
        let q1 = engine.on_snapshot(
            &make_snap(vec![s_r1]),
            &devices,
            1031.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                sent_frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q1, 1);
        assert_eq!(engine.pending_count(), 1);
        let pid1 = sent_frames[0].id.clone();

        // Relay accepts round 1 -> moves from pending to sent
        engine.on_push_receipt(
            &PushReceipt {
                id: pid1,
                ok: true,
                code: "ok".into(),
                status: 200,
                reason: String::new(),
                apns_id: "apns-1".into(),
            },
            1032.0,
        );
        assert_eq!(engine.pending_count(), 0);
        assert_eq!(engine.sent_count(), 1);

        // Within 120s throttle window: round 2 completes with NEW completion_id -> MUST push!
        let s_pend2 = make_session("codex", "s1", "⏳待回复", "round 1 finished", 1040.0);
        engine.on_snapshot(
            &make_snap(vec![s_pend2]),
            &devices,
            1041.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                sent_frames.push(f);
                Ok(())
            },
        );
        let s_r2 = make_session("codex", "s1", STATUS_DONE, "round 2 finished", 1050.0);
        let q2 = engine.on_snapshot(
            &make_snap(vec![s_r2.clone()]),
            &devices,
            1051.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                sent_frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q2, 1, "new completion_id must escape 120s throttle");
        let pid2 = sent_frames[1].id.clone();
        engine.on_push_receipt(
            &PushReceipt {
                id: pid2,
                ok: true,
                code: "ok".into(),
                status: 200,
                reason: String::new(),
                apns_id: "apns-2".into(),
            },
            1052.0,
        );

        // Simulated restart: reloads push-sent.json, must NOT re-push round 2
        let restarted = PushEngine::open(dir.clone());
        assert_eq!(restarted.sent_count(), 2);
        let q_restart = restarted.on_snapshot(
            &make_snap(vec![s_r2]),
            &devices,
            1060.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                sent_frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_restart, 0);
        assert_eq!(sent_frames.len(), 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn apple_5xx_enforces_900s_floor_bad_token_parks_and_weak_cursor_suppressed() {
        let dir = temp_dir("retry");
        let engine = PushEngine::open(dir.clone());
        let devices = vec![
            test_device("dev-5xx", true, true),
            test_device("dev-bad", true, true),
            test_device("dev-muted", false, true),
        ];
        let mut frames = Vec::new();

        // Baseline
        let s0 = make_session("claude", "c1", "⏳待回复", "", 2000.0);
        let cursor_weak = make_session("cursor", "cur1", "⏳待回复", "", 2000.0);
        engine.on_snapshot(
            &make_snap(vec![s0, cursor_weak]),
            &devices,
            2001.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );

        // Transition: claude done (valid), cursor done with empty last_agent (weak -> suppressed)
        let s1 = make_session("claude", "c1", STATUS_DONE, "All tests pass.", 2010.0);
        let cursor_done_weak = make_session("cursor", "cur1", STATUS_DONE, "", 2010.0);
        let q = engine.on_snapshot(
            &make_snap(vec![s1.clone(), cursor_done_weak]),
            &devices,
            2011.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        // Only dev-5xx and dev-bad receive (dev-muted has notify_completed=false, cursor suppressed)
        assert_eq!(q, 2);
        let f_5xx = frames
            .iter()
            .find(|f| f.token == "tok-dev-5xx")
            .unwrap()
            .clone();
        let f_bad = frames
            .iter()
            .find(|f| f.token == "tok-dev-bad")
            .unwrap()
            .clone();

        // Receipt: 503 for dev-5xx, bad_token for dev-bad
        engine.on_push_receipt(
            &PushReceipt {
                id: f_5xx.id,
                ok: false,
                code: "transport".into(),
                status: 503,
                reason: "ServiceUnavailable".into(),
                apns_id: String::new(),
            },
            2012.0,
        );
        engine.on_push_receipt(
            &PushReceipt {
                id: f_bad.id,
                ok: false,
                code: "bad_token".into(),
                status: 400,
                reason: "BadDeviceToken".into(),
                apns_id: String::new(),
            },
            2012.0,
        );

        // After 300s (< 900s Apple 5xx floor): neither retries
        let q_early = engine.on_snapshot(
            &make_snap(vec![s1.clone()]),
            &devices,
            2312.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_early, 0);

        // After 901s: ONLY dev-5xx retries (dev-bad stays parked)
        let q_due = engine.on_snapshot(
            &make_snap(vec![s1]),
            &devices,
            2913.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_due, 1);
        assert_eq!(frames.last().unwrap().token, "tok-dev-5xx");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn consecutive_done_to_done_new_completion_id_and_waiting_and_transient_settle() {
        let dir = temp_dir("done2done-transient-waiting");
        let engine = PushEngine::open(dir.clone());
        let mut dev = test_device("iphone-all", true, true);
        dev.notify_transient = true;
        let devices = vec![dev];
        let mut frames = Vec::new();

        // Baseline: s1 already DONE with cid-1
        let mut s1 = make_session("claude", "s1", STATUS_DONE, "turn 1", 3000.0);
        s1.completion_id = "claude:done:turn1".into();
        let mut s_cur = make_session("cursor", "cur2", "⏳待回复", "", 3000.0);
        s_cur.completion_id = String::new();
        let (q0, ev0) = engine.on_snapshot_with_attention(
            &make_snap(vec![s1.clone(), s_cur]),
            &HashMap::new(),
            &devices,
            3005.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q0, 0);
        assert!(ev0.is_empty());

        // Consecutive DONE -> DONE with NEW completion_id must push!
        // Cursor heuristic DONE with non-empty last_agent_msg but empty completion_id must NOT push!
        let mut s1_r2 = make_session("claude", "s1", STATUS_DONE, "turn 2", 3010.0);
        s1_r2.completion_id = "claude:done:turn2".into();
        let mut s_cur_done = make_session("cursor", "cur2", STATUS_DONE, "heuristic reply", 3010.0);
        s_cur_done.completion_id = String::new();
        let (q1, ev1) = engine.on_snapshot_with_attention(
            &make_snap(vec![s1_r2.clone(), s_cur_done]),
            &HashMap::new(),
            &devices,
            3011.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(
            q1, 1,
            "consecutive DONE->DONE with new completion_id must fire"
        );
        assert_eq!(ev1.len(), 1);
        assert_eq!(ev1[0].kind, KIND_COMPLETED);
        assert_eq!(ev1[0].completion_id, "claude:done:turn2");

        // Waiting transition on live session emits KIND_WAITING
        let mut att_map = HashMap::new();
        att_map.insert(
            "claude:s1".to_string(),
            corral_core::attention::AttentionRow {
                phase: "waiting".into(),
                activity_token: None,
                question_token: Some("q:ask-1".into()),
                seen_token: None,
                observed_at: 3020.0,
                updated_at: 3020.0,
            },
        );
        let (q_wait, ev_wait) = engine.on_snapshot_with_attention(
            &make_snap(vec![s1_r2.clone()]),
            &att_map,
            &devices,
            3020.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_wait, 1);
        assert_eq!(ev_wait.len(), 1);
        assert_eq!(ev_wait[0].kind, KIND_WAITING);

        // Retryable abort emits transient first, then escalates to aborted after 75s if unrecovered
        let mut s_err = make_session("codex", "s2", STATUS_ABORTED, "HTTP 429", 3030.0);
        s_err.completion_id = "codex:err:429".into();
        s_err.terminal_error_kind = Some("rate_limit".into());
        s_err.terminal_error_retryable = Some(true);
        let (q_tr, ev_tr) = engine.on_snapshot_with_attention(
            &make_snap(vec![s1_r2.clone(), s_err.clone()]),
            &att_map,
            &devices,
            3031.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_tr, 1);
        assert_eq!(ev_tr.len(), 1);
        assert_eq!(ev_tr[0].kind, KIND_TRANSIENT);

        // Ack prior frames so retry_due does not fire unrelated retries during settle check.
        for f in &frames {
            engine.on_push_receipt(
                &PushReceipt {
                    id: f.id.clone(),
                    ok: true,
                    code: "ok".into(),
                    status: 200,
                    reason: String::new(),
                    apns_id: "apns-ack".into(),
                },
                3032.0,
            );
        }

        // Still aborted at +40s (< 75s settle window): no escalation yet
        let (q_mid, ev_mid) = engine.on_snapshot_with_attention(
            &make_snap(vec![s1_r2.clone(), s_err.clone()]),
            &att_map,
            &devices,
            3071.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_mid, 0);
        assert!(ev_mid.is_empty());

        // Still aborted at +76s (>= 75s): escalates to KIND_ABORTED
        let (q_esc, ev_esc) = engine.on_snapshot_with_attention(
            &make_snap(vec![s1_r2, s_err]),
            &att_map,
            &devices,
            3107.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_esc, 1);
        assert_eq!(ev_esc.len(), 1);
        assert_eq!(ev_esc[0].kind, KIND_ABORTED);

        let _ = fs::remove_dir_all(dir);
    }
}
