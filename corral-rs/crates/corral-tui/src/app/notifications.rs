//! Top-right simulated floating notification banners for `corral-tui`.
//!
//! Consumes `corral_core::notifications::NotificationTransitionTracker` so trigger
//! semantics, Cursor weak-evidence suppression, 75s retryable abort settle windows,
//! and Markdown-stripped previews stay 100% consistent with iOS (`PushEngine`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use corral_core::notifications::{
    LocalNotificationEvent, NotificationObservation, NotificationTransitionTracker, KIND_ABORTED,
    KIND_COMPLETED, KIND_WAITING,
};

use crate::infra::data::SessionItem;

pub const TOAST_ENTER_DURATION: Duration = Duration::from_millis(160);
pub const TOAST_DWELL_DURATION: Duration = Duration::from_secs(12);
pub const TOAST_COLLAPSE_DURATION: Duration = Duration::from_millis(200);
pub const TOAST_HOVER_RESUME_MIN: Duration = Duration::from_millis(1500);
pub const MAX_VISIBLE_TOASTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotificationKind {
    Completed,
    Waiting,
    Aborted,
}

impl NotificationKind {
    /// Maps daemon/core wire kinds to TUI banner kinds.
    /// `transient` stays suppressed by default to match iOS (`notify_transient = false`).
    pub fn from_wire_kind(kind: &str) -> Option<Self> {
        match kind {
            KIND_COMPLETED => Some(Self::Completed),
            KIND_WAITING => Some(Self::Waiting),
            KIND_ABORTED => Some(Self::Aborted),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationToastPhase {
    Entering {
        started_at: Instant,
        hover_intent: bool,
    },
    Visible {
        entered_at: Instant,
        remaining: Duration,
        hovered: bool,
    },
    Collapsing {
        started_at: Instant,
    },
}

#[derive(Clone, Debug)]
pub struct NotificationToast {
    pub id: u64,
    pub session_key: String,
    pub kind: NotificationKind,
    pub runtime: String,
    pub title: String,
    pub body: String,
    pub phase: NotificationToastPhase,
}

#[inline]
fn ease_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    1.0 - inv * inv * inv
}

#[inline]
fn ease_in_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * t
}

impl NotificationToast {
    pub fn width_fraction(&self, now: Instant) -> f64 {
        match self.phase {
            NotificationToastPhase::Entering { started_at, .. } => {
                let t = now.saturating_duration_since(started_at).as_secs_f64()
                    / TOAST_ENTER_DURATION.as_secs_f64();
                if t >= 1.0 {
                    1.0
                } else {
                    0.15 + 0.85 * ease_out_cubic(t)
                }
            }
            NotificationToastPhase::Visible { .. } => 1.0,
            NotificationToastPhase::Collapsing { started_at } => {
                let t = now.saturating_duration_since(started_at).as_secs_f64()
                    / TOAST_COLLAPSE_DURATION.as_secs_f64();
                if t >= 1.0 {
                    0.0
                } else {
                    1.0 - ease_in_cubic(t)
                }
            }
        }
    }

    pub fn is_hovered(&self) -> bool {
        match self.phase {
            NotificationToastPhase::Entering { hover_intent, .. } => hover_intent,
            NotificationToastPhase::Visible { hovered, .. } => hovered,
            NotificationToastPhase::Collapsing { .. } => false,
        }
    }

    pub fn is_collapsing(&self) -> bool {
        matches!(self.phase, NotificationToastPhase::Collapsing { .. })
    }

    pub fn is_animating(&self) -> bool {
        matches!(
            self.phase,
            NotificationToastPhase::Entering { .. } | NotificationToastPhase::Collapsing { .. }
        )
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match self.phase {
            NotificationToastPhase::Visible {
                entered_at,
                remaining,
                hovered: false,
            } => Some(entered_at + remaining),
            _ => None,
        }
    }

    pub fn set_hovered(&mut self, hovered: bool, now: Instant) -> bool {
        match &mut self.phase {
            NotificationToastPhase::Entering { hover_intent, .. } => {
                if *hover_intent == hovered {
                    return false;
                }
                *hover_intent = hovered;
                true
            }
            NotificationToastPhase::Visible {
                entered_at,
                remaining,
                hovered: cur_hovered,
            } => {
                if *cur_hovered == hovered {
                    return false;
                }
                if hovered {
                    let elapsed = now.saturating_duration_since(*entered_at);
                    *remaining = remaining.saturating_sub(elapsed);
                    *entered_at = now;
                    *cur_hovered = true;
                } else {
                    *entered_at = now;
                    *remaining = (*remaining).max(TOAST_HOVER_RESUME_MIN);
                    *cur_hovered = false;
                }
                true
            }
            NotificationToastPhase::Collapsing { .. } => false,
        }
    }
}

fn observations_from_sessions(
    sessions: &HashMap<String, SessionItem>,
) -> Vec<NotificationObservation> {
    sessions
        .values()
        .filter(|s| s.runtime != "shell")
        .map(|s| NotificationObservation {
            key: s.key.clone(),
            runtime: s.runtime.clone(),
            title: s.title.clone(),
            cwd: s.cwd.clone(),
            status_tag: s.status_tag.clone(),
            completion_id: s.completion_id.clone(),
            terminal_error_retryable: s.terminal_error_retryable,
            event_time: s.event_time,
            effective_mtime: s.mtime,
            loop_count: s.loop_count,
            live: s.live,
            last_agent_msg: s.last_agent_msg.clone(),
            waiting_token: s.question_token.clone(),
        })
        .collect()
}

pub struct NotificationCenter {
    tracker: NotificationTransitionTracker,
    pub toasts: Vec<NotificationToast>,
    next_id: u64,
}

impl Default for NotificationCenter {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationCenter {
    pub fn new() -> Self {
        Self {
            tracker: NotificationTransitionTracker::new(),
            toasts: Vec::new(),
            next_id: 1,
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.tracker.is_initialized()
    }

    pub fn seed_baseline(&mut self, sessions: &HashMap<String, SessionItem>) {
        let obs = observations_from_sessions(sessions);
        self.tracker.seed_baseline(&obs);
    }

    pub fn observe_workspace(
        &mut self,
        sessions: &HashMap<String, SessionItem>,
        now_unix: f64,
        now_mono: Instant,
    ) -> bool {
        let obs = observations_from_sessions(sessions);
        let events = self.tracker.observe(&obs, now_unix, true);
        let mut changed = false;
        for ev in events {
            if self.push_event(ev, now_mono) {
                changed = true;
            }
        }
        changed
    }

    pub fn poll_settled_aborts(
        &mut self,
        sessions: &HashMap<String, SessionItem>,
        now_unix: f64,
        now_mono: Instant,
    ) -> bool {
        let obs = observations_from_sessions(sessions);
        let events = self.tracker.poll_settled_aborts(&obs, now_unix, true);
        let mut changed = false;
        for ev in events {
            if self.push_event(ev, now_mono) {
                changed = true;
            }
        }
        changed
    }

    pub fn push_coco_proactive(&mut self, text: String, is_zh: bool) -> bool {
        let preview: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let body = if preview.is_empty() {
            if is_zh {
                "有一条新消息".to_string()
            } else {
                "New message from Coco".to_string()
            }
        } else {
            preview
        };
        let ev = LocalNotificationEvent {
            key: corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY.to_string(),
            title: "Coco".to_string(),
            runtime: "coco".to_string(),
            cwd: String::new(),
            body,
            kind: KIND_COMPLETED.to_string(),
            completion_id: format!("coco-toast-{}", self.next_id),
            ts: 0.0,
        };
        self.push_event(ev, Instant::now())
    }

    pub fn push_event(&mut self, ev: LocalNotificationEvent, now_mono: Instant) -> bool {
        let Some(kind) = NotificationKind::from_wire_kind(&ev.kind) else {
            return false;
        };
        if let Some(pos) = self
            .toasts
            .iter()
            .position(|t| !t.is_collapsing() && t.session_key == ev.key && t.kind == kind)
        {
            let mut toast = self.toasts.remove(pos);
            let hovered = toast.is_hovered();
            toast.runtime = ev.runtime;
            toast.title = ev.title;
            toast.body = ev.body;
            toast.phase = match toast.phase {
                NotificationToastPhase::Entering { started_at, .. } => {
                    NotificationToastPhase::Entering {
                        started_at,
                        hover_intent: hovered,
                    }
                }
                _ => NotificationToastPhase::Visible {
                    entered_at: now_mono,
                    remaining: TOAST_DWELL_DURATION,
                    hovered,
                },
            };
            self.toasts.insert(0, toast);
            return true;
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.toasts.insert(
            0,
            NotificationToast {
                id,
                session_key: ev.key,
                kind,
                runtime: ev.runtime,
                title: ev.title,
                body: ev.body,
                phase: NotificationToastPhase::Entering {
                    started_at: now_mono,
                    hover_intent: false,
                },
            },
        );

        let mut active_seen = 0usize;
        for toast in &mut self.toasts {
            if !toast.is_collapsing() {
                active_seen += 1;
                if active_seen > MAX_VISIBLE_TOASTS {
                    toast.phase = NotificationToastPhase::Collapsing {
                        started_at: now_mono,
                    };
                }
            }
        }
        true
    }

    pub fn migrate_key(&mut self, old_key: &str, new_key: &str) {
        self.tracker.migrate_key(old_key, new_key);
        for toast in &mut self.toasts {
            if toast.session_key == old_key {
                toast.session_key = new_key.to_string();
            }
        }
    }

    pub fn dismiss_toast(&mut self, id: u64, now_mono: Instant) -> bool {
        let Some(toast) = self.toasts.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if toast.is_collapsing() {
            return false;
        }
        toast.phase = NotificationToastPhase::Collapsing {
            started_at: now_mono,
        };
        true
    }

    pub fn take_toast_session_key(&mut self, id: u64) -> Option<String> {
        let pos = self.toasts.iter().position(|t| t.id == id)?;
        Some(self.toasts.remove(pos).session_key)
    }

    pub fn update_hover(&mut self, hovered_id: Option<u64>, now_mono: Instant) -> bool {
        let mut changed = false;
        for toast in &mut self.toasts {
            let should_hover = hovered_id == Some(toast.id);
            if toast.set_hovered(should_hover, now_mono) {
                changed = true;
            }
        }
        changed
    }

    pub fn advance(&mut self, now_mono: Instant) -> bool {
        let mut changed = false;
        let before_len = self.toasts.len();
        for toast in &mut self.toasts {
            match toast.phase {
                NotificationToastPhase::Entering {
                    started_at,
                    hover_intent,
                } => {
                    if now_mono.saturating_duration_since(started_at) >= TOAST_ENTER_DURATION {
                        toast.phase = NotificationToastPhase::Visible {
                            entered_at: started_at + TOAST_ENTER_DURATION,
                            remaining: TOAST_DWELL_DURATION,
                            hovered: hover_intent,
                        };
                        changed = true;
                    } else {
                        changed = true;
                    }
                }
                NotificationToastPhase::Visible {
                    entered_at,
                    remaining,
                    hovered: false,
                } => {
                    if now_mono.saturating_duration_since(entered_at) >= remaining {
                        toast.phase = NotificationToastPhase::Collapsing {
                            started_at: now_mono,
                        };
                        changed = true;
                    }
                }
                NotificationToastPhase::Visible { hovered: true, .. } => {}
                NotificationToastPhase::Collapsing { .. } => {
                    changed = true;
                }
            }
        }
        self.toasts.retain(|t| match t.phase {
            NotificationToastPhase::Collapsing { started_at } => {
                now_mono.saturating_duration_since(started_at) < TOAST_COLLAPSE_DURATION
            }
            _ => true,
        });
        if self.toasts.len() != before_len {
            changed = true;
        }
        changed
    }

    pub fn has_animation(&self) -> bool {
        self.toasts.iter().any(NotificationToast::is_animating)
    }

    pub fn next_deadline(&self, now_unix: f64, now_mono: Instant) -> Option<Instant> {
        let mut earliest = self
            .toasts
            .iter()
            .filter_map(NotificationToast::next_deadline)
            .min();
        if let Some(settle_unix) = self.tracker.next_abort_settle_deadline() {
            let delta = (settle_unix - now_unix).max(0.0);
            let settle_mono = now_mono + Duration::from_secs_f64(delta);
            earliest = Some(match earliest {
                Some(cur) => cur.min(settle_mono),
                None => settle_mono,
            });
        }
        earliest
    }
}
