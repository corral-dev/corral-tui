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

pub use corral_core::notifications::{
    build_notification_event_fields, derive_completion_id, is_e2e_probe_snapshot_session,
    plain_text_preview, LocalNotificationEvent, ABORT_SETTLE_SECONDS, KIND_ABORTED,
    KIND_COCO_PROACTIVE, KIND_COMPLETED, KIND_QUOTA_RECOVERED, KIND_TRANSIENT, KIND_WAITING,
    NEW_SESSION_FRESHNESS_SECS, STATUS_ABORTED, STATUS_DONE,
};

const THROTTLE_SECONDS: f64 = 120.0;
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
    #[serde(default)]
    pub push_gateway_url: String,
    #[serde(default)]
    pub push_grant: String,
    pub notify_completed: bool,
    pub notify_aborted: bool,
    pub notify_transient: bool,
    #[serde(default)]
    pub notify_quota_recovered: bool,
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
            KIND_QUOTA_RECOVERED => self.notify_quota_recovered,
            KIND_COCO_PROACTIVE => true,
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
    #[serde(skip)]
    pub gateway_url: String,
    #[serde(skip)]
    pub grant: String,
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plaintext_b64: String,
}

#[derive(Clone, Debug)]
struct PendingAbortSettle {
    completion_id: String,
    first_seen: f64,
    transient_emitted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct QuotaUnavailableRecord {
    earliest_reset_unix: Option<f64>,
    blockers: std::collections::HashSet<String>,
    sampled_at_unix: Option<f64>,
}

#[derive(Default)]
struct PushState {
    initialized: bool,
    last_status: HashMap<String, String>,
    last_completion_id: HashMap<String, String>,
    last_waiting_token: HashMap<String, String>,
    /// Retryable aborts waiting `ABORT_SETTLE_SECONDS` before escalating to `aborted`.
    pending_aborts: HashMap<String, PendingAbortSettle>,
    /// Subswap quota-recovery baseline & unavailable accounts (`"{provider}/{id}"`).
    quota_initialized: bool,
    quota_unavailable: HashMap<String, QuotaUnavailableRecord>,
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

fn build_notification_event(
    session: &SnapshotSession,
    kind: &str,
    completion_id: &str,
    now: f64,
) -> LocalNotificationEvent {
    build_notification_event_fields(
        &session.key(),
        &session.display_title(),
        &session.source,
        &session.cwd_display,
        &session.last_agent_msg,
        kind,
        completion_id,
        now,
    )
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
        let quota_unavailable: HashMap<String, QuotaUnavailableRecord> =
            fs::read_to_string(state_dir.join("push-quota-unavailable.json"))
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
        Self {
            state_dir,
            inner: Mutex::new(PushState {
                initialized: false,
                last_status: HashMap::new(),
                last_completion_id: HashMap::new(),
                last_waiting_token: HashMap::new(),
                pending_aborts: HashMap::new(),
                quota_initialized: !quota_unavailable.is_empty(),
                quota_unavailable,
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
                if is_e2e_probe_snapshot_session(s) {
                    continue;
                }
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
        if session_key.is_empty() || is_e2e_probe_snapshot_session(session) {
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
        // Filter eligible unsent/unparked/non-inflight devices under one lock acquisition,
        // seal outside the lock, then batch-persist `push-pending.json` ONCE before sending
        // so multi-device emits avoid N sequential fsyncs while preserving persist-before-send.
        let targets: Vec<&PushDevice> = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            eligible
                .into_iter()
                .filter(|device| {
                    let device_id = device.device_key();
                    !Self::already_sent_locked(&state, &round_key, device_id)
                        && !Self::is_parked_locked(&state, &round_key, device_id)
                        && !Self::is_inflight_locked(&state, &round_key, device_id, None, now)
                })
                .collect()
        };
        if targets.is_empty() {
            return 0;
        }

        let mut prepared: Vec<(String, PendingPushEntry, PushFramePayload)> =
            Vec::with_capacity(targets.len());
        for device in targets {
            let sealed = match seal_fn(device, &plaintext) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!(
                        "[corral-push] failed sealing {kind} notification for device {}: {e}",
                        device.device_key()
                    );
                    continue;
                }
            };
            let push_id = new_push_id(&format!("{round_key}:{}", device.device_key()));
            let entry = PendingPushEntry {
                round: round_key.to_string(),
                device: device.device_key().to_string(),
                kind: kind.to_string(),
                session: session_key.clone(),
                completion: completion_id.to_string(),
                ts: now,
                attempts: 1,
                last_code: "queued".to_string(),
                status: 0,
                parked: false,
                plaintext_b64: if kind == KIND_QUOTA_RECOVERED {
                    BASE64_STD.encode(&plaintext)
                } else {
                    String::new()
                },
            };
            let frame = PushFramePayload {
                token: device.push_token.clone(),
                env: if device.push_env.trim().is_empty() {
                    "production".to_string()
                } else {
                    device.push_env.clone()
                },
                payload: BASE64_STD.encode(&sealed),
                id: push_id.clone(),
                gateway_url: device.push_gateway_url.clone(),
                grant: device.push_grant.clone(),
            };
            prepared.push((push_id, entry, frame));
        }
        if prepared.is_empty() {
            return 0;
        }

        // Persist all pending entries in a single atomic write BEFORE invoking any network send.
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for (push_id, entry, _) in &prepared {
                state.pending.insert(push_id.clone(), entry.clone());
            }
            self.persist_pending_locked(&mut state);
        }

        let mut queued = 0usize;
        let mut failed_ids: Vec<String> = Vec::new();
        for (push_id, _, frame) in prepared {
            if send_fn(frame).is_ok() {
                queued += 1;
            } else {
                failed_ids.push(push_id);
            }
        }
        if !failed_ids.is_empty() {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for push_id in failed_ids {
                if let Some(kept) = state.pending.get_mut(&push_id) {
                    kept.ts = now;
                    kept.last_code = "local_send".to_string();
                }
            }
            self.persist_pending_locked(&mut state);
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
        let sealed = match seal_fn(device, plaintext) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "[corral-push] failed sealing {kind} notification for device {}: {e}",
                    device.device_key()
                );
                return false;
            }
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
            plaintext_b64: if kind == KIND_QUOTA_RECOVERED
                || kind == KIND_COCO_PROACTIVE
                || completion_id.starts_with("planner:")
            {
                BASE64_STD.encode(plaintext)
            } else {
                String::new()
            },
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
            gateway_url: device.push_gateway_url.clone(),
            grant: device.push_grant.clone(),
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
            let stored_plaintext = if (entry.kind == KIND_QUOTA_RECOVERED
                || entry.kind == KIND_COCO_PROACTIVE
                || entry.completion.starts_with("planner:"))
                && !entry.plaintext_b64.is_empty()
            {
                BASE64_STD.decode(&entry.plaintext_b64).ok()
            } else {
                None
            };
            let session_opt = if stored_plaintext.is_some() {
                None
            } else {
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
                Some(session)
            };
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
            let Some(device) = devices.iter().find(|d| {
                d.device_key() == entry.device
                    && !d.push_token.trim().is_empty()
                    && d.allows(&entry.kind)
            }) else {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                state.pending.remove(&push_id);
                self.persist_pending_locked(&mut state);
                continue;
            };
            let plaintext = match (stored_plaintext, session_opt) {
                (Some(bytes), _) => bytes,
                (None, Some(session)) => render_notification_plaintext(session, &entry.kind, now),
                (None, None) => continue,
            };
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

    /// Returns true when at least one tracked unavailable Subswap account has reached or passed
    /// its scheduled `reset_at` timestamp, signaling that a bounded live refresh probe should run.
    pub fn needs_live_quota_refresh(&self, now: f64) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .quota_unavailable
            .values()
            .any(|r| r.earliest_reset_unix.is_some_and(|t| now >= t))
    }

    /// Evaluates a `HostQuotaResponse` (`{ available, snapshot: { accounts: [...] } }`)
    /// from the Subswap plugin. First valid snapshot establishes baseline without notifying;
    /// subsequent snapshots fire `KIND_QUOTA_RECOVERED` strictly when a previously unavailable
    /// account is freshly observed as available again.
    pub fn on_quotas_snapshot<S, F>(
        &self,
        payload: &serde_json::Value,
        devices: &[PushDevice],
        now: f64,
        mut seal_fn: S,
        mut send_fn: F,
    ) -> (usize, Vec<LocalNotificationEvent>)
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        if payload
            .get("available")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return (0, Vec::new());
        }
        let Some(accounts) = payload
            .pointer("/snapshot/accounts")
            .and_then(serde_json::Value::as_array)
        else {
            return (0, Vec::new());
        };

        let parsed_accounts: Vec<EvaluatedQuotaAccount> = accounts
            .iter()
            .filter_map(|acc| evaluate_quota_account(acc, now))
            .collect();

        let mut recovered_events: Vec<LocalNotificationEvent> = Vec::new();
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let prior_records = state.quota_unavailable.clone();
            let initialized = state.quota_initialized;
            state.quota_initialized = true;
            let present_ids: std::collections::HashSet<&str> = parsed_accounts
                .iter()
                .map(|a| a.composite_id.as_str())
                .collect();
            // Prune accounts deleted from Subswap only when snapshot has real account rows.
            if !parsed_accounts.is_empty() {
                state
                    .quota_unavailable
                    .retain(|k, _| present_ids.contains(k.as_str()));
            }

            for acc in parsed_accounts {
                if !acc.authoritative_observation {
                    continue;
                }
                if acc.is_unavailable {
                    let record = state.quota_unavailable.entry(acc.composite_id).or_default();
                    if record.sampled_at_unix.is_some_and(|prior| {
                        acc.cached_at_unix.is_none_or(|current| current < prior)
                    }) {
                        continue;
                    }
                    record.sampled_at_unix = acc.cached_at_unix;
                    record.earliest_reset_unix = acc.earliest_exhausted_reset;
                    record.blockers.extend(acc.blockers);
                } else if let Some(previous) = initialized
                    .then(|| state.quota_unavailable.get(&acc.composite_id))
                    .flatten()
                {
                    // A persisted blocker must be replaced by a newer genuine sample,
                    // not by a stale or out-of-order response after restarting the host.
                    if previous.sampled_at_unix.is_some_and(|prior| {
                        !acc.fresh_for_recovery
                            || acc.cached_at_unix.is_none_or(|current| current <= prior)
                    }) {
                        continue;
                    }
                    // An omitted serial window cannot prove that its limit cleared.
                    if !previous.blockers.is_subset(&acc.observed) {
                        continue;
                    }
                    // Only declare recovery when no gating window is sitting on an unrefreshed
                    // past `reset_at` timestamp (passing wall-clock reset alone never proves recovery).
                    if acc.has_unrefreshed_due_reset {
                        continue;
                    }
                    state.quota_unavailable.remove(&acc.composite_id);
                    let obs_anchor = acc.cached_at_unix.unwrap_or(now).round() as i64;
                    let recovery_id = format!("quota:{}:{obs_anchor}", acc.composite_id);
                    recovered_events.push(LocalNotificationEvent {
                        key: format!("quotas:{}:{}", acc.provider, acc.account_id),
                        title: format!("{} · {}", acc.provider_display, acc.display_label),
                        runtime: acc.provider_display,
                        cwd: String::new(),
                        body: acc.remaining_summary,
                        kind: KIND_QUOTA_RECOVERED.to_string(),
                        completion_id: recovery_id,
                        ts: now,
                    });
                }
            }
            if state.quota_unavailable != prior_records {
                // Unversioned snapshots can be used within a process but do not have
                // enough evidence to infer a recovery across host lifetimes.
                let observed: BTreeMap<_, _> = state
                    .quota_unavailable
                    .iter()
                    .filter(|(_, record)| record.sampled_at_unix.is_some())
                    .collect();
                if let Ok(bytes) = serde_json::to_vec(&observed) {
                    let _ = atomic_write_0600(
                        &self.state_dir.join("push-quota-unavailable.json"),
                        &bytes,
                    );
                }
            }
        }

        let mut queued = 0usize;
        for ev in &recovered_events {
            queued += self.emit_custom_event(ev, devices, now, &mut seal_fn, &mut send_fn);
        }
        (queued, recovered_events)
    }

    /// Emits a proactive Coco notification (`KIND_COCO_PROACTIVE`) sealed E2E for
    /// paired devices, deduplicated by `(key, completion_id, kind)`.
    pub fn emit_coco_proactive<S, F>(
        &self,
        ev: &LocalNotificationEvent,
        devices: &[PushDevice],
        now: f64,
        mut seal_fn: S,
        mut send_fn: F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        self.emit_custom_event(ev, devices, now, &mut seal_fn, &mut send_fn)
    }

    /// Emits a Corral Planner milestone notification (`completed`, `waiting` gate, or
    /// `aborted` blocked/conflict) sealed E2E for paired devices, preserving retry plaintext
    /// and deduplicating by `(key, completion_id, kind)`.
    pub fn emit_planner_event<S, F>(
        &self,
        ev: &LocalNotificationEvent,
        devices: &[PushDevice],
        now: f64,
        mut seal_fn: S,
        mut send_fn: F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        self.emit_custom_event(ev, devices, now, &mut seal_fn, &mut send_fn)
    }

    fn emit_custom_event<S, F>(
        &self,
        ev: &LocalNotificationEvent,
        devices: &[PushDevice],
        now: f64,
        seal_fn: &mut S,
        send_fn: &mut F,
    ) -> usize
    where
        S: FnMut(&PushDevice, &[u8]) -> Result<Vec<u8>>,
        F: FnMut(PushFramePayload) -> Result<()>,
    {
        if ev.key.is_empty() {
            return 0;
        }
        let eligible: Vec<&PushDevice> = devices
            .iter()
            .filter(|d| !d.push_token.trim().is_empty() && d.allows(&ev.kind))
            .collect();
        if eligible.is_empty() {
            return 0;
        }
        let round_key = round_key_for(&ev.key, &ev.completion_id, &ev.kind, &ev.kind);
        let throttle_key = format!("{}:{}", ev.key, ev.kind);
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

        let plaintext = serde_json::to_vec(&json!({
            "key": ev.key,
            "title": ev.title,
            "runtime": ev.runtime,
            "cwd": ev.cwd,
            "body": ev.body,
            "kind": ev.kind,
            "ts": ev.ts,
        }))
        .unwrap_or_default();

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
                &ev.kind,
                &round_key,
                &ev.key,
                &ev.completion_id,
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
}

struct EvaluatedQuotaAccount {
    composite_id: String,
    provider: String,
    provider_display: String,
    account_id: String,
    display_label: String,
    cached_at_unix: Option<f64>,
    authoritative_observation: bool,
    fresh_for_recovery: bool,
    is_unavailable: bool,
    has_unrefreshed_due_reset: bool,
    earliest_exhausted_reset: Option<f64>,
    blockers: std::collections::HashSet<String>,
    observed: std::collections::HashSet<String>,
    remaining_summary: String,
}

fn parse_rfc3339_unix(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    Some(dt.timestamp_millis() as f64 / 1000.0)
}

fn quota_duration_seconds(window: &str) -> Option<u64> {
    match window {
        "five_hour" => Some(18_000),
        "seven_day" => Some(604_800),
        "month" => Some(2_592_000),
        _ => {
            let unit = window.chars().last()?;
            let num_str = &window[..window.len().saturating_sub(unit.len_utf8())];
            let val: u64 = num_str.parse().ok()?;
            if val == 0 {
                return None;
            }
            let mult = match unit {
                'd' => 86_400,
                'h' => 3_600,
                'm' => 60,
                's' => 1,
                _ => return None,
            };
            val.checked_mul(mult)
        }
    }
}

fn quota_pool_components(window: &str) -> Option<(String, String)> {
    if quota_duration_seconds(window).is_some() {
        return None;
    }
    for known in ["five_hour", "seven_day", "month"] {
        let suffix = format!("_{known}");
        if let Some(prefix) = window.strip_suffix(&suffix) {
            if !prefix.is_empty() {
                return Some((prefix.to_ascii_lowercase(), known.to_string()));
            }
        }
    }
    let idx = window.rfind('_')?;
    let prefix = &window[..idx];
    let token = &window[idx + 1..];
    if !prefix.is_empty() && quota_duration_seconds(token).is_some() {
        Some((prefix.to_ascii_lowercase(), token.to_string()))
    } else {
        None
    }
}

fn quota_pool_key(window: &str, note: Option<&str>) -> Option<String> {
    if window == "reset_credits" {
        return None;
    }
    if let Some((pk, _)) = quota_pool_components(window) {
        return Some(pk);
    }
    if let Some(raw) = note.map(str::trim) {
        if let Some((group, _)) = raw.split_once(" · ") {
            let g = group.trim();
            if !g.is_empty() {
                return Some(g.to_ascii_lowercase());
            }
        }
    }
    None
}

fn short_quota_window_label(window: &str) -> String {
    let token = quota_pool_components(window)
        .map(|(_, tok)| tok)
        .unwrap_or_else(|| window.to_string());
    match token.as_str() {
        "five_hour" => "5h".to_string(),
        "seven_day" => "7d".to_string(),
        "month" => "30d".to_string(),
        "first_party_models" => "1st".to_string(),
        "api" => "API".to_string(),
        "credits" => "Credits".to_string(),
        _ => token,
    }
}

fn provider_display_name(provider: &str, explicit: Option<&str>) -> String {
    if let Some(exp) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((first, _)) = exp.split_once(" / ") {
            return first.trim().to_string();
        }
        return exp.to_string();
    }
    match provider {
        "antigravity" => "Antigravity".to_string(),
        "claude" => "Claude".to_string(),
        "codex" => "Codex".to_string(),
        "cursor" => "Cursor".to_string(),
        "opencode" => "OpenCode".to_string(),
        "pi" => "Pi".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Subswap".to_string(),
            }
        }
    }
}

fn evaluate_quota_account(acc: &serde_json::Value, now: f64) -> Option<EvaluatedQuotaAccount> {
    let provider = acc.get("provider")?.as_str()?.trim().to_ascii_lowercase();
    let account_id = acc.get("id")?.as_str()?.trim().to_string();
    if provider.is_empty() || account_id.is_empty() {
        return None;
    }
    let provider_display = provider_display_name(
        &provider,
        acc.get("provider_display_name")
            .and_then(serde_json::Value::as_str),
    );
    let display_label = acc
        .get("display_label")
        .or_else(|| acc.get("name"))
        .or_else(|| acc.get("email"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&account_id)
        .to_string();

    let fetch_state = acc
        .get("fetch_state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("ready");
    let has_error = acc
        .get("error")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|e| !e.trim().is_empty());
    let cached_at_unix =
        parse_rfc3339_unix(acc.get("cached_at").and_then(serde_json::Value::as_str));

    #[derive(Clone)]
    struct ParsedQuota {
        window: String,
        pool_key: String,
        known: bool,
        exhausted: bool,
        remaining_pct: Option<i64>,
        reset_unix: Option<f64>,
    }

    let mut gating = Vec::new();
    if let Some(arr) = acc.get("quotas").and_then(serde_json::Value::as_array) {
        for q in arr {
            let Some(window) = q.get("window").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if window == "reset_credits" {
                continue;
            }
            let status = q
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let usage = q.get("used").and_then(serde_json::Value::as_i64);
            let used = usage.unwrap_or(0);
            let limit = q
                .get("limit")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let note = q.get("note").and_then(serde_json::Value::as_str);
            let known = limit > 0
                && (status == "exhausted"
                    || (!matches!(status, "" | "unknown" | "failed" | "error")
                        && usage.is_some_and(|v| v >= 0)));
            let exhausted = known && (status == "exhausted" || used >= limit);
            let remaining_pct = if known {
                let frac = (1.0 - (used as f64 / limit as f64)).clamp(0.0, 1.0);
                Some((frac * 100.0).round() as i64)
            } else {
                None
            };
            let reset_unix =
                parse_rfc3339_unix(q.get("reset_at").and_then(serde_json::Value::as_str));
            let pool_key = quota_pool_key(window, note).unwrap_or_default();
            gating.push(ParsedQuota {
                window: window.to_string(),
                pool_key,
                known,
                exhausted,
                remaining_pct,
                reset_unix,
            });
        }
    }

    // A serial pool is blocked by one exhausted window, but every window
    // must be known to prove availability. Parallel pools need one open path.
    let mut pools: HashMap<&str, Vec<&ParsedQuota>> = HashMap::new();
    for q in &gating {
        pools.entry(q.pool_key.as_str()).or_default().push(q);
    }
    let named_parallel = pools.keys().filter(|k| !k.is_empty()).count() >= 2;
    let (blocked, available) = if provider == "cursor" {
        (
            gating.iter().all(|q| q.exhausted),
            gating.iter().any(|q| q.known && !q.exhausted),
        )
    } else if named_parallel {
        (
            pools
                .values()
                .all(|group| group.iter().any(|q| q.exhausted)),
            pools
                .values()
                .any(|group| group.iter().all(|q| q.known && !q.exhausted)),
        )
    } else {
        (
            gating.iter().any(|q| q.exhausted),
            gating.iter().all(|q| q.known && !q.exhausted),
        )
    };
    let authoritative_observation = !matches!(fetch_state, "failed" | "unknown")
        && !has_error
        && !gating.is_empty()
        && (blocked || available);
    let is_unavailable = blocked && authoritative_observation;

    let has_unrefreshed_due_reset = gating.iter().any(|q| {
        q.reset_unix
            .is_some_and(|r| now >= r && cached_at_unix.is_none_or(|c| c < r))
    });

    let earliest_exhausted_reset = gating
        .iter()
        .filter(|q| q.exhausted)
        .filter_map(|q| q.reset_unix)
        .reduce(f64::min);

    let mut summary_parts = Vec::new();
    for q in gating.iter().filter(|q| q.known).take(4) {
        if let Some(rem) = q.remaining_pct {
            let prefix = if !q.pool_key.is_empty() {
                format!("{} {}", q.pool_key, short_quota_window_label(&q.window))
            } else {
                short_quota_window_label(&q.window)
            };
            summary_parts.push(format!("{prefix} {rem}%"));
        }
    }
    let remaining_summary = summary_parts.join(" · ");

    Some(EvaluatedQuotaAccount {
        composite_id: format!("{provider}/{account_id}"),
        blockers: gating
            .iter()
            .filter(|q| provider != "cursor" && !named_parallel && q.exhausted)
            .map(|q| q.window.clone())
            .collect(),
        observed: gating
            .iter()
            .filter(|q| q.known)
            .map(|q| q.window.clone())
            .collect(),
        provider,
        provider_display,
        account_id,
        display_label,
        cached_at_unix,
        authoritative_observation,
        fresh_for_recovery: fetch_state == "ready",
        is_unavailable,
        has_unrefreshed_due_reset,
        earliest_exhausted_reset,
        remaining_summary,
    })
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
            push_gateway_url: String::new(),
            push_grant: String::new(),
            notify_completed: completed,
            notify_aborted: aborted,
            notify_transient: false,
            notify_quota_recovered: false,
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

    #[test]
    fn missing_serial_window_is_not_recovery() {
        let dir = temp_dir("serial-incomplete");
        let engine = PushEngine::open(dir.clone());
        for (i, status) in ["exhausted", "missing", "unknown", "ok"]
            .into_iter()
            .enumerate()
        {
            let mut quotas = vec![json!({"window":"week","status":"ok","used":1,"limit":100})];
            if status != "missing" {
                quotas.push(json!({"window":"day","status":status,"used":5,"limit":100}));
            }
            let snapshot = json!({"available":true,"snapshot":{"accounts":[
                {"id":"a","provider":"codex","quotas":quotas}
            ]}});
            let (_, events) = engine.on_quotas_snapshot(
                &snapshot,
                &[],
                1000.0 + i as f64,
                |_, _| panic!("seal"),
                |_| panic!("send"),
            );
            assert_eq!(events.len(), usize::from(status == "ok"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quota_unknown_does_not_recover_and_retry_respects_current_registration() {
        let dir = temp_dir("quota-incomplete");
        let engine = PushEngine::open(dir.clone());
        let mut devices = [
            test_device("off", true, true),
            test_device("no-token", true, true),
        ];
        for d in &mut devices {
            d.notify_quota_recovered = true;
        }
        let snapshot = |status: &str| {
            json!({
                "available": true, "snapshot": {"accounts": [{
                    "provider": "cursor", "id": "a", "quotas": [
                        {"window":"a","status":"exhausted","used":100,"limit":100},
                        {"window":"b","status":status,"used":10,"limit":100}
                    ]
                }]}
            })
        };
        for (i, status) in ["exhausted", "unknown", "ok"].into_iter().enumerate() {
            let (count, events) = engine.on_quotas_snapshot(
                &snapshot(status),
                &devices,
                1000.0 + i as f64,
                |_, pt| Ok(pt.to_vec()),
                |_| Ok(()),
            );
            assert_eq!((count, events.len()), if i == 2 { (2, 1) } else { (0, 0) });
        }
        assert_eq!(engine.pending_count(), 2);
        devices[0].notify_quota_recovered = false;
        devices[1].push_token.clear();
        engine.retry_due(
            &[],
            &devices,
            3000.0,
            &mut |_, _| panic!("sealed"),
            &mut |_| panic!("sent"),
        );
        assert_eq!(engine.pending_count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn subswap_quota_recovery_baseline_pool_rules_reset_due_and_device_preference() {
        let dir = temp_dir("quota-recovery");
        let engine = PushEngine::open(dir.clone());
        let mut dev_opted_in = test_device("iphone-quota-on", true, true);
        dev_opted_in.notify_quota_recovered = true;
        let dev_opted_out = test_device("iphone-quota-off", true, true);
        let devices = vec![dev_opted_in, dev_opted_out];
        let mut frames = Vec::new();

        // T=1000 (2026-12-12T13:00:00Z = 1797080400):
        // Baseline has codex exhausted (resets at 13:10:00Z = 1797081000) and antigravity
        // only 1 of 2 named pools exhausted (so antigravity is STILL AVAILABLE).
        let t0 = 1_797_080_400.0;
        let snap0 = json!({
            "available": true,
            "snapshot": {
                "accounts": [
                    {
                        "id": "dev@example.com",
                        "provider": "codex",
                        "fetch_state": "ready",
                        "cached_at": "2026-12-12T12:59:00Z",
                        "quotas": [
                            { "window": "five_hour", "used": 100, "limit": 100, "status": "exhausted", "reset_at": "2026-12-12T13:10:00Z" },
                            { "window": "seven_day", "used": 20, "limit": 100, "status": "ok", "reset_at": "2026-12-19T00:00:00Z" }
                        ]
                    },
                    {
                        "id": "multi@example.com",
                        "provider": "antigravity",
                        "fetch_state": "ready",
                        "cached_at": "2026-12-12T12:59:00Z",
                        "quotas": [
                            { "window": "gemini_5h", "used": 100, "limit": 100, "status": "exhausted", "note": "Gemini · 5h" },
                            { "window": "claude_5h", "used": 40, "limit": 100, "status": "ok", "note": "Claude/GPT · 5h" }
                        ]
                    }
                ]
            }
        });
        let (q0, ev0) = engine.on_quotas_snapshot(
            &snap0,
            &devices,
            t0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q0, 0, "baseline must never emit historical notifications");
        assert!(ev0.is_empty());
        assert!(!engine.needs_live_quota_refresh(t0));

        // T=13:11:00Z (past 13:10:00Z reset_at), BEFORE live refresh:
        // needs_live_quota_refresh must be true, and even if status flipped without updating cached_at,
        // unrefreshed due reset must block false recovery.
        let t1 = 1_797_081_060.0;
        assert!(engine.needs_live_quota_refresh(t1));
        let stale_unprobed = json!({
            "available": true,
            "snapshot": {
                "accounts": [
                    {
                        "id": "dev@example.com",
                        "provider": "codex",
                        "fetch_state": "stale",
                        "cached_at": "2026-12-12T12:59:00Z",
                        "quotas": [
                            { "window": "five_hour", "used": 0, "limit": 100, "status": "ok", "reset_at": "2026-12-12T13:10:00Z" },
                            { "window": "seven_day", "used": 20, "limit": 100, "status": "ok", "reset_at": "2026-12-19T00:00:00Z" }
                        ]
                    }
                ]
            }
        });
        let (q_stale, ev_stale) = engine.on_quotas_snapshot(
            &stale_unprobed,
            &devices,
            t1,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(
            q_stale, 0,
            "cached_at older than reset_at must not fire recovery"
        );
        assert!(ev_stale.is_empty());

        // Fresh observation after reset (cached_at = 13:11:05Z, new reset_at = 18:11:05Z):
        // Fires KIND_QUOTA_RECOVERED ONLY to iphone-quota-on (1 APNs frame + 1 LocalNotificationEvent)!
        let fresh_recovered = json!({
            "available": true,
            "snapshot": {
                "accounts": [
                    {
                        "id": "dev@example.com",
                        "provider": "codex",
                        "fetch_state": "ready",
                        "cached_at": "2026-12-12T13:11:05Z",
                        "quotas": [
                            { "window": "five_hour", "used": 0, "limit": 100, "status": "ok", "reset_at": "2026-12-12T18:11:05Z" },
                            { "window": "seven_day", "used": 20, "limit": 100, "status": "ok", "reset_at": "2026-12-19T00:00:00Z" }
                        ]
                    }
                ]
            }
        });
        let (q2, ev2) = engine.on_quotas_snapshot(
            &fresh_recovered,
            &devices,
            t1 + 5.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q2, 1);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].token, "tok-iphone-quota-on");
        assert_eq!(ev2.len(), 1);
        assert_eq!(ev2[0].kind, KIND_QUOTA_RECOVERED);
        assert_eq!(ev2[0].key, "quotas:codex:dev@example.com");
        assert_eq!(ev2[0].title, "Codex · dev@example.com");
        assert!(ev2[0].body.contains("5h 100%"));
        assert!(!engine.needs_live_quota_refresh(t1 + 5.0));

        // Repeated polling of the recovered snapshot must NOT re-fire.
        let (q_dup, ev_dup) = engine.on_quotas_snapshot(
            &fresh_recovered,
            &devices,
            t1 + 25.0,
            |_, pt| Ok(pt.to_vec()),
            |f| {
                frames.push(f);
                Ok(())
            },
        );
        assert_eq!(q_dup, 0);
        assert!(ev_dup.is_empty());

        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn quota_recovery_survives_restart_with_auto_swap_off() {
        let dir = temp_dir("quota-restart");
        let mut dev = test_device("enabled", true, true);
        dev.notify_quota_recovered = true;
        let devices = [dev];
        let snapshot = |sample: &str, fetch_state: &str, short: i64, week: i64| {
            json!({
                "available": true,
                "snapshot": {
                    "auto_swap": {"enabled":false},
                    "accounts": [{
                        "provider": "codex", "id": "synthetic",
                        "fetch_state": fetch_state, "cached_at": sample,
                        "quotas": [
                            {"window":"five_hour","status":"ok","used":short,"limit":100},
                            {"window":"seven_day","status":"ok","used":week,"limit":100}
                        ]
                    }]
                }
            })
        };
        let run = |engine: &PushEngine, snap| {
            engine.on_quotas_snapshot(
                &snap,
                &devices,
                1_797_087_600.0,
                |_, p| Ok(p.to_vec()),
                |_| Ok(()),
            )
        };
        let engine = PushEngine::open(dir.clone());
        assert_eq!(
            run(&engine, snapshot("2026-12-12T13:00:00Z", "ready", 100, 100)).0,
            0
        );
        drop(engine);
        let engine = PushEngine::open(dir.clone());
        // A single reset does not restore access when the weekly window is exhausted.
        assert_eq!(
            run(&engine, snapshot("2026-12-12T13:05:00Z", "ready", 0, 100)).0,
            0
        );
        assert_eq!(
            run(&engine, snapshot("2026-12-12T13:04:00Z", "ready", 0, 0)).0,
            0
        );
        assert_eq!(
            run(&engine, snapshot("2026-12-12T13:06:00Z", "stale", 0, 0)).0,
            0
        );
        drop(engine);
        let engine = PushEngine::open(dir.clone());
        let restored = snapshot("2026-12-12T13:07:00Z", "ready", 0, 0);
        let (sent, events) = run(&engine, restored.clone());
        assert_eq!(sent, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, KIND_QUOTA_RECOVERED);
        assert_eq!(events[0].key, "quotas:codex:synthetic");
        assert_eq!(events[0].body, "5h 100% · 7d 100%");
        eprintln!(
            "synthetic event: {} | {} | {} | queued={sent}",
            events[0].kind, events[0].title, events[0].body
        );
        drop(engine);
        let engine = PushEngine::open(dir.clone());
        assert!(
            run(&engine, restored).1.is_empty(),
            "restart must not replay recovery"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn emit_coco_proactive_seals_and_deduplicates() {
        let dir = temp_dir("coco-proactive-push");
        let engine = PushEngine::open(dir.clone());
        let dev = PushDevice {
            id: "iphone-coco".to_string(),
            public_key: "pk".to_string(),
            push_token: "tok-1".to_string(),
            push_env: "production".to_string(),
            push_gateway_url: String::new(),
            push_grant: String::new(),
            notify_completed: false,
            notify_aborted: false,
            notify_transient: false,
            notify_quota_recovered: false,
        };
        let ev = LocalNotificationEvent {
            key: "coco:main".to_string(),
            title: "Coco".to_string(),
            runtime: "coco".to_string(),
            cwd: "codex:sess-1".to_string(),
            body: "Your reminder is due".to_string(),
            kind: KIND_COCO_PROACTIVE.to_string(),
            completion_id: "matter_due:mtr_1:1000".to_string(),
            ts: 1000.0,
        };
        let mut sent_frames = 0usize;
        let q1 = engine.emit_coco_proactive(
            &ev,
            std::slice::from_ref(&dev),
            1000.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent_frames += 1;
                Ok(())
            },
        );
        assert_eq!(q1, 1);
        assert_eq!(sent_frames, 1);

        let q2 = engine.emit_coco_proactive(
            &ev,
            &[dev],
            1005.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent_frames += 1;
                Ok(())
            },
        );
        assert_eq!(q2, 0);
        assert_eq!(sent_frames, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn emit_planner_event_seals_retries_and_deduplicates() {
        let dir = temp_dir("planner-push");
        let engine = PushEngine::open(dir.clone());
        let dev = PushDevice {
            id: "iphone-plan".to_string(),
            public_key: "pk".to_string(),
            push_token: "tok-plan".to_string(),
            push_env: "production".to_string(),
            push_gateway_url: String::new(),
            push_grant: String::new(),
            notify_completed: true,
            notify_aborted: true,
            notify_transient: false,
            notify_quota_recovered: false,
        };
        let ev = LocalNotificationEvent {
            key: "antigravity:init1234".to_string(),
            title: "Plan: Build Auth".to_string(),
            runtime: "antigravity".to_string(),
            cwd: String::new(),
            body: "Gate 'Review' (gate-1) awaiting human approval".to_string(),
            kind: KIND_WAITING.to_string(),
            completion_id: "planner:plan-1:gate:gate-1:1000".to_string(),
            ts: 1000.0,
        };
        let mut sent_frames = 0usize;
        let q1 = engine.emit_planner_event(
            &ev,
            std::slice::from_ref(&dev),
            1000.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent_frames += 1;
                Ok(())
            },
        );
        assert_eq!(q1, 1);
        assert_eq!(sent_frames, 1);

        // Duplicate emission of the same dedupe_key is suppressed.
        let q2 = engine.emit_planner_event(
            &ev,
            &[dev],
            1005.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent_frames += 1;
                Ok(())
            },
        );
        assert_eq!(q2, 0);
        assert_eq!(sent_frames, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn e2e_probe_and_ephemeral_cwd_sessions_never_emit_apns_or_local_events() {
        let dir = temp_dir("e2e-probe-suppress");
        let engine = PushEngine::open(dir.clone());
        let dev = test_device("iphone-e2e", true, true);

        // Baseline snapshot with one normal running session.
        let base_normal = make_session("claude", "normal-1", "⏳执行中", "", 1000.0);
        let snap0 = make_snap(vec![base_normal]);

        let att = HashMap::new();
        let mut sent = 0usize;
        let (q0, ev0) = engine.on_snapshot_with_attention(
            &snap0,
            &att,
            std::slice::from_ref(&dev),
            1000.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent += 1;
                Ok(())
            },
        );
        assert_eq!(q0, 0);
        assert!(ev0.is_empty());

        // Next snapshot: two E2E probe sessions (one by FULL6 text, one by corral-e2e cwd)
        // plus the normal session completing. Only the normal session may notify.
        let mut probe_text = make_session(
            "claude",
            "probe-full6",
            STATUS_DONE,
            "RECALL_OK: FULL6_CLAUDE",
            1005.0,
        );
        probe_text.first_user_msg = "Remember FULL6_CLAUDE. Reply with ONLY: FULL6_CLAUDE".into();
        probe_text.completion_id = "cid-probe-1".into();

        let mut probe_cwd = make_session("codex", "probe-cwd", STATUS_DONE, "Done.", 1005.0);
        probe_cwd.cwd = "/tmp/corral-e2e-suite-42/codex".into();
        probe_cwd.cwd_display = probe_cwd.cwd.clone();
        probe_cwd.completion_id = "cid-probe-2".into();

        let mut done_normal = make_session("claude", "normal-1", STATUS_DONE, "All fixed.", 1005.0);
        done_normal.completion_id = "cid-normal-1".into();

        let snap1 = make_snap(vec![probe_text.clone(), probe_cwd, done_normal]);

        let (q1, ev1) = engine.on_snapshot_with_attention(
            &snap1,
            &att,
            std::slice::from_ref(&dev),
            1005.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent += 1;
                Ok(())
            },
        );
        assert_eq!(q1, 1);
        assert_eq!(sent, 1);
        assert_eq!(ev1.len(), 1);
        assert_eq!(ev1[0].key, "claude:normal-1");

        // Explicit `on_waiting` must also suppress probe sessions.
        let q_wait = engine.on_waiting(
            &probe_text,
            std::slice::from_ref(&dev),
            1006.0,
            |_, pt| Ok(pt.to_vec()),
            |_| {
                sent += 1;
                Ok(())
            },
        );
        assert_eq!(q_wait, 0);
        assert_eq!(sent, 1);

        let _ = fs::remove_dir_all(dir);
    }
}
