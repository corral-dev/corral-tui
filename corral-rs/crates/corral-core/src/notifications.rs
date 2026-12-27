//! Shared session notification transition rules and plain-text preview projection.
//!
//! Single source of truth consumed by both `corral-daemon::push` (APNs + remote clients)
//! and `corral-tui` (top-right simulated floating notification banners).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::attention::AttentionRow;
use crate::snapshot::SnapshotSession;

pub const KIND_COMPLETED: &str = "completed";
pub const KIND_ABORTED: &str = "aborted";
pub const KIND_TRANSIENT: &str = "transient";
pub const KIND_WAITING: &str = "waiting";
pub const KIND_QUOTA_RECOVERED: &str = "quota_recovered";
pub const KIND_COCO_PROACTIVE: &str = "coco_proactive";

pub const STATUS_DONE: &str = "✅已完成";
pub const STATUS_ABORTED: &str = "⚠️已中断";

pub const NEW_SESSION_FRESHNESS_SECS: f64 = 300.0;
pub const ABORT_SETTLE_SECONDS: f64 = 75.0;

const MAX_EMITTED_ROUNDS: usize = 2048;

/// Local notification event emitted whenever a session completes, aborts, hits a
/// transient error, or starts waiting for user input. Forwarded to connected Mac/iOS
/// clients over the `sessions` Server Push channel and consumed by `corral-tui`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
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
}

/// Runtime-agnostic snapshot view of one session for transition tracking.
#[derive(Clone, Debug)]
pub struct NotificationObservation {
    pub key: String,
    pub runtime: String,
    pub title: String,
    pub cwd: String,
    pub status_tag: String,
    pub completion_id: String,
    pub terminal_error_retryable: Option<bool>,
    pub event_time: Option<f64>,
    pub effective_mtime: f64,
    pub loop_count: Option<u64>,
    pub live: bool,
    pub last_agent_msg: String,
    pub waiting_token: Option<String>,
}

impl NotificationObservation {
    pub fn from_snapshot(session: &SnapshotSession, attention: Option<&AttentionRow>) -> Self {
        let waiting_token = attention
            .filter(|r| r.phase == "waiting")
            .and_then(|r| r.question_token.as_ref())
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .map(ToString::to_string);
        Self {
            key: session.key(),
            runtime: session.source.clone(),
            title: session.display_title(),
            cwd: session.cwd_display.clone(),
            status_tag: session.status_tag.clone(),
            completion_id: session.completion_id.clone(),
            terminal_error_retryable: session.terminal_error_retryable,
            event_time: session.event_time,
            effective_mtime: session.effective_mtime(),
            loop_count: session.loop_count,
            live: session.live || session.keepalive_name.is_some(),
            last_agent_msg: session.last_agent_msg.clone(),
            waiting_token,
        }
    }

    pub fn derived_completion_id(&self) -> String {
        derive_completion_id_fields(
            &self.runtime,
            &self.status_tag,
            &self.completion_id,
            &self.last_agent_msg,
            self.event_time,
            self.loop_count,
        )
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Returns the restart-stable, native-evidence-only `completion_id` for terminal sessions.
/// Prefers SeshKit's authoritative `native_completion_id`. Never incorporates `file_mtime`
/// or `size_bytes`. Returns empty string when native terminal evidence is insufficient
/// (e.g. Cursor heuristic DONE without an authoritative `completion_id`).
pub fn derive_completion_id_fields(
    source: &str,
    status_tag: &str,
    native_completion_id: &str,
    last_agent_msg: &str,
    event_time: Option<f64>,
    loop_count: Option<u64>,
) -> String {
    if status_tag != STATUS_DONE && status_tag != STATUS_ABORTED {
        return String::new();
    }
    let native = native_completion_id.trim();
    if !native.is_empty() {
        return native.to_string();
    }
    // Permanent weak-evidence safety gate: Cursor heuristic DONE with empty SeshKit
    // `completion_id` must never fabricate a completion identity.
    if source == "cursor" && status_tag == STATUS_DONE {
        return String::new();
    }
    let last_agent = last_agent_msg.trim();
    if last_agent.is_empty() && event_time.is_none() && loop_count.is_none() {
        return String::new();
    }
    let mut material = String::new();
    material.push_str(status_tag);
    material.push('|');
    if let Some(et) = event_time {
        if et.is_finite() && et > 0.0 {
            material.push_str(&format!("{:.3}", et));
        }
    }
    material.push('|');
    if let Some(lc) = loop_count {
        material.push_str(&lc.to_string());
    }
    material.push('|');
    material.push_str(last_agent);
    let digest = fnv1a_64(material.as_bytes());
    format!("{status_tag}:{digest:016x}")
}

/// Returns the restart-stable, native-evidence-only `completion_id` for a `SnapshotSession`.
pub fn derive_completion_id(session: &SnapshotSession) -> String {
    derive_completion_id_fields(
        &session.source,
        &session.status_tag,
        &session.completion_id,
        &session.last_agent_msg,
        session.event_time,
        session.loop_count,
    )
}

/// Replaces inline Markdown links `[label](url)` with `label` without regex dependencies.
fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_bracket) = rest.find('[') {
        out.push_str(&rest[..open_bracket]);
        let after_open = &rest[open_bracket + 1..];
        let Some(close_bracket) = after_open.find(']') else {
            out.push_str(&rest[open_bracket..]);
            return out;
        };
        let label = &after_open[..close_bracket];
        let after_close = &after_open[close_bracket + 1..];
        if let Some(after_paren) = after_close.strip_prefix('(') {
            if let Some(close_paren) = after_paren.find(')') {
                if !label.is_empty() && !label.contains('\n') {
                    out.push_str(label);
                    rest = &after_paren[close_paren + 1..];
                    continue;
                }
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

/// Strips Markdown formatting noise into a single-line plain-text preview bounded to `max_chars`.
pub fn plain_text_preview(raw: &str, max_chars: usize) -> String {
    let mut stripped = String::with_capacity(raw.len());
    for line in raw.lines() {
        let mut l = line.trim_start();
        // Skip fenced code block delimiter lines while keeping inner content readable.
        if l.starts_with("```") {
            let after_fence = l.trim_start_matches('`').trim();
            if after_fence.is_empty()
                || after_fence
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '#'))
            {
                stripped.push(' ');
                continue;
            }
        }
        // Strip leading heading (`# `) and blockquote (`> `) markers.
        let trimmed_hashes = l.trim_start_matches('#');
        if trimmed_hashes.len() < l.len() && trimmed_hashes.starts_with(' ') {
            l = trimmed_hashes.trim_start();
        }
        while let Some(after_q) = l.strip_prefix('>') {
            l = after_q.trim_start();
        }
        stripped.push_str(l);
        stripped.push(' ');
    }
    let no_links = strip_markdown_links(&stripped);
    let cleaned = no_links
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

#[allow(clippy::too_many_arguments)]
pub fn build_notification_event_fields(
    key: &str,
    title: &str,
    runtime: &str,
    cwd: &str,
    last_agent_msg: &str,
    kind: &str,
    completion_id: &str,
    now: f64,
) -> LocalNotificationEvent {
    let preview = plain_text_preview(last_agent_msg, 160);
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
        key: key.to_string(),
        title: title.to_string(),
        runtime: runtime.to_string(),
        cwd: cwd.to_string(),
        body,
        kind: kind.to_string(),
        completion_id: completion_id.to_string(),
        ts: now,
    }
}

/// Explicit E2E / automation probe markers that must never fire user-facing
/// notifications (APNs, desktop banners, or TUI toasts) even if a test runs inside
/// a normal workspace or before a runtime persists its `cwd`.
///
/// Suppresses notifications only; never hides sessions from listings.
pub fn is_e2e_probe_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.to_ascii_lowercase().contains("[corral-e2e]") {
        return true;
    }
    if trimmed.contains("RECALL_OK:") {
        return true;
    }
    for prefix in ["FULL6_", "INITPROMPT_", "ROUNDTRIP_"] {
        let mut rest = trimmed;
        while let Some(idx) = rest.find(prefix) {
            let after = &rest[idx + prefix.len()..];
            if after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                return true;
            }
            rest = after;
        }
    }
    false
}

/// Returns true when a session should never emit user-facing notifications because its
/// workspace carries an ephemeral E2E marker or its text carries an explicit E2E probe token.
pub fn is_e2e_probe_session_fields(
    cwd: &str,
    title: &str,
    first_user_msg: &str,
    last_agent_msg: &str,
) -> bool {
    crate::scanner::has_ephemeral_cwd_marker(cwd)
        || is_e2e_probe_text(title)
        || is_e2e_probe_text(first_user_msg)
        || is_e2e_probe_text(last_agent_msg)
}

/// Convenience wrapper over `SnapshotSession` checking both raw `cwd` and `cwd_display`
/// plus title, first user message, and last agent reply.
pub fn is_e2e_probe_snapshot_session(session: &SnapshotSession) -> bool {
    is_e2e_probe_session_fields(
        &session.cwd,
        &session.display_title(),
        &session.first_user_msg,
        &session.last_agent_msg,
    ) || crate::scanner::has_ephemeral_cwd_marker(&session.cwd_display)
}

/// Deterministic in-memory tracker matching `PushEngine` transition parity.
#[derive(Default)]
pub struct NotificationTransitionTracker {
    initialized: bool,
    last_status: HashMap<String, String>,
    last_completion_id: HashMap<String, String>,
    last_waiting_token: HashMap<String, String>,
    pending_aborts: HashMap<String, PendingAbortSettle>,
    emitted_rounds: HashSet<String>,
}

impl NotificationTransitionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Seeds the startup baseline without emitting any notifications.
    /// Leaves the tracker uninitialized when `sessions` is empty so cold-start
    /// empty snapshots wait for the first non-empty reload.
    pub fn seed_baseline(&mut self, sessions: &[NotificationObservation]) {
        if sessions.is_empty() {
            return;
        }
        self.last_status.clear();
        self.last_completion_id.clear();
        self.last_waiting_token.clear();
        self.pending_aborts.clear();
        for s in sessions {
            let cid = s.derived_completion_id();
            self.last_status.insert(s.key.clone(), s.status_tag.clone());
            if !cid.is_empty() {
                self.last_completion_id.insert(s.key.clone(), cid.clone());
                let kind = if s.status_tag == STATUS_ABORTED {
                    KIND_ABORTED
                } else {
                    KIND_COMPLETED
                };
                self.record_round(&s.key, &cid, kind);
            }
            if s.live {
                if let Some(ref qt) = s.waiting_token {
                    let trimmed = qt.trim();
                    if !trimmed.is_empty() {
                        self.last_waiting_token
                            .insert(s.key.clone(), trimmed.to_string());
                        self.record_round(&s.key, trimmed, KIND_WAITING);
                    }
                }
            }
        }
        self.initialized = true;
    }

    fn record_round(&mut self, key: &str, token: &str, kind: &str) -> bool {
        if self.emitted_rounds.len() >= MAX_EMITTED_ROUNDS {
            self.emitted_rounds.clear();
        }
        let round_key = format!("{key}\0{token}\0{kind}");
        self.emitted_rounds.insert(round_key)
    }

    /// Observes a fresh batch of sessions and returns newly triggered notification events.
    pub fn observe(
        &mut self,
        sessions: &[NotificationObservation],
        now: f64,
        dedupe_rounds: bool,
    ) -> Vec<LocalNotificationEvent> {
        if !self.initialized {
            self.seed_baseline(sessions);
            return Vec::new();
        }

        let mut events = Vec::new();
        for s in sessions {
            if is_e2e_probe_session_fields(&s.cwd, &s.title, "", &s.last_agent_msg) {
                continue;
            }
            let prev = self.last_status.insert(s.key.clone(), s.status_tag.clone());
            let cid = s.derived_completion_id();
            let prev_cid = if !cid.is_empty() {
                self.last_completion_id.insert(s.key.clone(), cid.clone())
            } else {
                self.last_completion_id.get(&s.key).cloned()
            };
            let is_fresh_new =
                prev.is_none() && (now - s.effective_mtime).abs() <= NEW_SESSION_FRESHNESS_SECS;

            if s.status_tag != STATUS_ABORTED {
                self.pending_aborts.remove(&s.key);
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
                if !cid.is_empty()
                    && (!dedupe_rounds || self.record_round(&s.key, &cid, KIND_COMPLETED))
                {
                    events.push(build_notification_event_fields(
                        &s.key,
                        &s.title,
                        &s.runtime,
                        &s.cwd,
                        &s.last_agent_msg,
                        KIND_COMPLETED,
                        &cid,
                        now,
                    ));
                }
            } else if became_aborted {
                if s.terminal_error_retryable == Some(true) {
                    self.pending_aborts.insert(
                        s.key.clone(),
                        PendingAbortSettle {
                            completion_id: cid.clone(),
                            first_seen: now,
                        },
                    );
                    let token = if cid.is_empty() {
                        s.status_tag.as_str()
                    } else {
                        cid.as_str()
                    };
                    if !dedupe_rounds || self.record_round(&s.key, token, KIND_TRANSIENT) {
                        events.push(build_notification_event_fields(
                            &s.key,
                            &s.title,
                            &s.runtime,
                            &s.cwd,
                            &s.last_agent_msg,
                            KIND_TRANSIENT,
                            &cid,
                            now,
                        ));
                    }
                } else {
                    let token = if cid.is_empty() {
                        s.status_tag.as_str()
                    } else {
                        cid.as_str()
                    };
                    if !dedupe_rounds || self.record_round(&s.key, token, KIND_ABORTED) {
                        events.push(build_notification_event_fields(
                            &s.key,
                            &s.title,
                            &s.runtime,
                            &s.cwd,
                            &s.last_agent_msg,
                            KIND_ABORTED,
                            &cid,
                            now,
                        ));
                    }
                }
            } else if s.status_tag == STATUS_ABORTED {
                let settled = self.pending_aborts.get(&s.key).is_some_and(|pa| {
                    pa.completion_id == cid && (now - pa.first_seen) >= ABORT_SETTLE_SECONDS
                });
                if settled {
                    if let Some(pa) = self.pending_aborts.remove(&s.key) {
                        let token = if pa.completion_id.is_empty() {
                            s.status_tag.as_str()
                        } else {
                            pa.completion_id.as_str()
                        };
                        if !dedupe_rounds || self.record_round(&s.key, token, KIND_ABORTED) {
                            events.push(build_notification_event_fields(
                                &s.key,
                                &s.title,
                                &s.runtime,
                                &s.cwd,
                                &s.last_agent_msg,
                                KIND_ABORTED,
                                &pa.completion_id,
                                now,
                            ));
                        }
                    }
                }
            }

            if s.live {
                if let Some(ref qt) = s.waiting_token {
                    let trimmed = qt.trim();
                    if !trimmed.is_empty()
                        && self.last_waiting_token.get(&s.key).map(String::as_str) != Some(trimmed)
                    {
                        self.last_waiting_token
                            .insert(s.key.clone(), trimmed.to_string());
                        if !dedupe_rounds || self.record_round(&s.key, trimmed, KIND_WAITING) {
                            events.push(build_notification_event_fields(
                                &s.key,
                                &s.title,
                                &s.runtime,
                                &s.cwd,
                                &s.last_agent_msg,
                                KIND_WAITING,
                                trimmed,
                                now,
                            ));
                        }
                    }
                } else {
                    self.last_waiting_token.remove(&s.key);
                }
            } else {
                self.last_waiting_token.remove(&s.key);
            }
        }
        events
    }

    /// Escalates any retryable abort whose 75s settle window has elapsed without recovery.
    pub fn poll_settled_aborts(
        &mut self,
        sessions: &[NotificationObservation],
        now: f64,
        dedupe_rounds: bool,
    ) -> Vec<LocalNotificationEvent> {
        if self.pending_aborts.is_empty() {
            return Vec::new();
        }
        let mut by_key: HashMap<&str, &NotificationObservation> =
            HashMap::with_capacity(sessions.len());
        for s in sessions {
            by_key.insert(s.key.as_str(), s);
        }
        let due_keys: Vec<String> = self
            .pending_aborts
            .iter()
            .filter(|(_, pa)| (now - pa.first_seen) >= ABORT_SETTLE_SECONDS)
            .map(|(k, _)| k.clone())
            .collect();
        let mut events = Vec::new();
        for key in due_keys {
            let Some(pa) = self.pending_aborts.remove(&key) else {
                continue;
            };
            let Some(s) = by_key.get(key.as_str()) else {
                continue;
            };
            if s.status_tag != STATUS_ABORTED {
                continue;
            }
            if is_e2e_probe_session_fields(&s.cwd, &s.title, "", &s.last_agent_msg) {
                continue;
            }
            let cid = s.derived_completion_id();
            if cid != pa.completion_id {
                continue;
            }
            let token = if pa.completion_id.is_empty() {
                s.status_tag.as_str()
            } else {
                pa.completion_id.as_str()
            };
            if !dedupe_rounds || self.record_round(&s.key, token, KIND_ABORTED) {
                events.push(build_notification_event_fields(
                    &s.key,
                    &s.title,
                    &s.runtime,
                    &s.cwd,
                    &s.last_agent_msg,
                    KIND_ABORTED,
                    &pa.completion_id,
                    now,
                ));
            }
        }
        events
    }

    /// Returns the earliest Unix timestamp when a staged retryable abort settles.
    pub fn next_abort_settle_deadline(&self) -> Option<f64> {
        self.pending_aborts
            .values()
            .map(|pa| pa.first_seen + ABORT_SETTLE_SECONDS)
            .reduce(f64::min)
    }

    /// Migrates provisional session tracking state to its canonical session key in place.
    pub fn migrate_key(&mut self, old_key: &str, new_key: &str) {
        if old_key == new_key {
            return;
        }
        if let Some(v) = self.last_status.remove(old_key) {
            self.last_status.entry(new_key.to_string()).or_insert(v);
        }
        if let Some(v) = self.last_completion_id.remove(old_key) {
            self.last_completion_id
                .entry(new_key.to_string())
                .or_insert(v);
        }
        if let Some(v) = self.last_waiting_token.remove(old_key) {
            self.last_waiting_token
                .entry(new_key.to_string())
                .or_insert(v);
        }
        if let Some(v) = self.pending_aborts.remove(old_key) {
            self.pending_aborts.entry(new_key.to_string()).or_insert(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn obs(
        key: &str,
        runtime: &str,
        status: &str,
        cid: &str,
        retryable: Option<bool>,
        mtime: f64,
        live: bool,
        waiting_token: Option<&str>,
    ) -> NotificationObservation {
        NotificationObservation {
            key: key.to_string(),
            runtime: runtime.to_string(),
            title: "Test Session".to_string(),
            cwd: "/tmp/proj".to_string(),
            status_tag: status.to_string(),
            completion_id: cid.to_string(),
            terminal_error_retryable: retryable,
            event_time: Some(mtime),
            effective_mtime: mtime,
            loop_count: Some(1),
            live,
            last_agent_msg: "Done **shipping** [PR](https://example.com)".to_string(),
            waiting_token: waiting_token.map(ToString::to_string),
        }
    }

    #[test]
    fn empty_cold_start_delays_baseline_and_suppresses_history() {
        let mut tracker = NotificationTransitionTracker::new();
        assert!(tracker.observe(&[], 1000.0, true).is_empty());
        assert!(!tracker.is_initialized());

        let initial = vec![obs(
            "claude:1",
            "claude",
            STATUS_DONE,
            "c1",
            None,
            900.0,
            false,
            None,
        )];
        assert!(tracker.observe(&initial, 1000.0, true).is_empty());
        assert!(tracker.is_initialized());

        // Same DONE state with same completion_id emits nothing.
        assert!(tracker.observe(&initial, 1005.0, true).is_empty());

        // Consecutive DONE -> DONE with new completion_id emits completed.
        let next = vec![obs(
            "claude:1",
            "claude",
            STATUS_DONE,
            "c2",
            None,
            1010.0,
            false,
            None,
        )];
        let evs = tracker.observe(&next, 1010.0, true);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind, KIND_COMPLETED);
        assert_eq!(evs[0].completion_id, "c2");
        assert_eq!(evs[0].body, "Done shipping PR");

        // Re-observing c2 or oscillating back to c1 stays deduped when dedupe_rounds = true.
        assert!(tracker.observe(&initial, 1011.0, true).is_empty());
        assert!(tracker.observe(&next, 1012.0, true).is_empty());
    }

    #[test]
    fn cursor_weak_evidence_done_is_suppressed() {
        let cid =
            derive_completion_id_fields("cursor", STATUS_DONE, "", "hello", Some(100.0), Some(1));
        assert!(cid.is_empty());

        let mut tracker = NotificationTransitionTracker::new();
        let start = vec![obs(
            "cursor:1",
            "cursor",
            "⏳执行中",
            "",
            None,
            100.0,
            true,
            None,
        )];
        tracker.seed_baseline(&start);
        let weak_done = vec![obs(
            "cursor:1",
            "cursor",
            STATUS_DONE,
            "",
            None,
            105.0,
            false,
            None,
        )];
        assert!(tracker.observe(&weak_done, 105.0, true).is_empty());
    }

    #[test]
    fn retryable_abort_settles_after_75s_and_cancels_on_recovery() {
        let mut tracker = NotificationTransitionTracker::new();
        tracker.seed_baseline(&[obs(
            "codex:1",
            "codex",
            "⏳执行中",
            "",
            None,
            100.0,
            true,
            None,
        )]);

        let retry_abort = vec![obs(
            "codex:1",
            "codex",
            STATUS_ABORTED,
            "a1",
            Some(true),
            200.0,
            true,
            None,
        )];
        let evs = tracker.observe(&retry_abort, 200.0, true);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind, KIND_TRANSIENT);
        assert_eq!(tracker.next_abort_settle_deadline(), Some(275.0));

        // Before 75s: no abort escalation.
        assert!(tracker
            .poll_settled_aborts(&retry_abort, 274.0, true)
            .is_empty());

        // After 75s: escalates to aborted.
        let esc = tracker.poll_settled_aborts(&retry_abort, 275.0, true);
        assert_eq!(esc.len(), 1);
        assert_eq!(esc[0].kind, KIND_ABORTED);
        assert_eq!(tracker.next_abort_settle_deadline(), None);

        // Recovery before 75s cancels staged abort.
        let retry_abort_2 = vec![obs(
            "codex:1",
            "codex",
            STATUS_ABORTED,
            "a2",
            Some(true),
            300.0,
            true,
            None,
        )];
        let evs2 = tracker.observe(&retry_abort_2, 300.0, true);
        assert_eq!(evs2[0].kind, KIND_TRANSIENT);
        let recovered = vec![obs(
            "codex:1",
            "codex",
            "⏳执行中",
            "",
            None,
            320.0,
            true,
            None,
        )];
        assert!(tracker.observe(&recovered, 320.0, true).is_empty());
        assert_eq!(tracker.next_abort_settle_deadline(), None);
        assert!(tracker
            .poll_settled_aborts(&retry_abort_2, 400.0, true)
            .is_empty());
    }

    #[test]
    fn non_retryable_abort_and_waiting_emit_immediately() {
        let mut tracker = NotificationTransitionTracker::new();
        tracker.seed_baseline(&[obs("pi:1", "pi", "⏳执行中", "", None, 100.0, true, None)]);

        let waiting = vec![obs(
            "pi:1",
            "pi",
            "⏳执行中",
            "",
            None,
            110.0,
            true,
            Some("q1"),
        )];
        let ev_w = tracker.observe(&waiting, 110.0, true);
        assert_eq!(ev_w.len(), 1);
        assert_eq!(ev_w[0].kind, KIND_WAITING);

        // Same question token does not re-emit.
        assert!(tracker.observe(&waiting, 111.0, true).is_empty());

        let hard_abort = vec![obs(
            "pi:1",
            "pi",
            STATUS_ABORTED,
            "err1",
            Some(false),
            120.0,
            false,
            None,
        )];
        let ev_a = tracker.observe(&hard_abort, 120.0, true);
        assert_eq!(ev_a.len(), 1);
        assert_eq!(ev_a[0].kind, KIND_ABORTED);
    }

    #[test]
    fn plain_text_preview_strips_markdown_and_truncates() {
        let raw = "# Summary\n> Quoted\n```rust\nfn main() {}\n```\nSee **bold** `code` and [docs](https://example.com).";
        assert_eq!(
            plain_text_preview(raw, 160),
            "Summary Quoted fn main() {} See bold code and docs."
        );
        assert_eq!(plain_text_preview("abcdef", 5), "abcd…");
    }

    #[test]
    fn migrate_key_preserves_tracking_state() {
        let mut tracker = NotificationTransitionTracker::new();
        tracker.seed_baseline(&[obs(
            "antigravity:prov",
            "antigravity",
            "⏳执行中",
            "",
            None,
            100.0,
            true,
            None,
        )]);
        tracker.migrate_key("antigravity:prov", "antigravity:canon");

        let done = vec![obs(
            "antigravity:canon",
            "antigravity",
            STATUS_DONE,
            "c1",
            None,
            110.0,
            false,
            None,
        )];
        let ev = tracker.observe(&done, 110.0, true);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].key, "antigravity:canon");
        assert_eq!(ev[0].kind, KIND_COMPLETED);
    }

    #[test]
    fn e2e_probe_sessions_are_suppressed_without_affecting_normal_sessions() {
        assert!(is_e2e_probe_text("[corral-e2e] smoke check"));
        assert!(is_e2e_probe_text("FULL6_CLAUDE"));
        assert!(is_e2e_probe_text("RECALL_OK: FULL6_CLAUDE"));
        assert!(is_e2e_probe_text("Reply with ONLY: INITPROMPT_CODEX"));
        assert!(is_e2e_probe_text("ROUNDTRIP_OPENCODE"));
        assert!(!is_e2e_probe_text(
            "Fix login timeout and add regression test"
        ));
        assert!(!is_e2e_probe_text("Recall the previous design decision"));

        let mut tracker = NotificationTransitionTracker::new();
        tracker.seed_baseline(&[obs(
            "claude:normal",
            "claude",
            "⏳执行中",
            "",
            None,
            100.0,
            true,
            None,
        )]);

        let mut probe_by_text = obs(
            "claude:probe-text",
            "claude",
            STATUS_DONE,
            "c-probe-1",
            None,
            110.0,
            false,
            None,
        );
        probe_by_text.title = "FULL6_CLAUDE".to_string();
        probe_by_text.last_agent_msg = "RECALL_OK: FULL6_CLAUDE".to_string();

        let mut probe_by_cwd = obs(
            "codex:probe-cwd",
            "codex",
            STATUS_DONE,
            "c-probe-2",
            None,
            110.0,
            false,
            None,
        );
        probe_by_cwd.cwd = "/tmp/corral-e2e-suite-123/codex".to_string();

        let normal_done = obs(
            "claude:normal",
            "claude",
            STATUS_DONE,
            "c-normal-1",
            None,
            110.0,
            false,
            None,
        );

        let ev = tracker.observe(&[probe_by_text, probe_by_cwd, normal_done], 110.0, true);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].key, "claude:normal");
    }
}
