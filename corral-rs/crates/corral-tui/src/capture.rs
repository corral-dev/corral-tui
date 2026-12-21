#[allow(unused_imports)]
use corral_tui::{app, core, infra, terminal, ui};

#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use app::action::{Action, Effect, SessionConvStamp};
#[allow(unused_imports)]
use app::state::{hit, AppState};
#[allow(unused_imports)]
use core::theme::{Palette, ThemeMode};
#[allow(unused_imports)]
use crossterm::event::{Event, EventStream, MouseEventKind};
#[allow(unused_imports)]
use futures::StreamExt;
#[allow(unused_imports)]
use infra::data::{self, SidebarLayoutDb};
#[allow(unused_imports)]
use infra::tmux::{self, TmuxStreamEvent};
#[allow(unused_imports)]
use infra::watcher::{CacheWatcher, WatchEvent};
#[allow(unused_imports)]
use ratatui::backend::TestBackend;
#[allow(unused_imports)]
use ratatui::Terminal;
#[allow(unused_imports)]
use std::collections::{HashMap, HashSet};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use terminal::proto::{self, PointerShape, PointerTracker};
#[allow(unused_imports)]
use terminal::TerminalSession;
#[allow(unused_imports)]
use tokio::sync::mpsc::{self, UnboundedSender};

pub(crate) const DEC_2026_BEGIN: &[u8] = b"\x1b[?2026h";
pub(crate) const DEC_2026_END: &[u8] = b"\x1b[?2026l";
pub(crate) const DEC_2026_MAX_HOLD: Duration = Duration::from_millis(50);

pub(crate) struct PaneCaptureSlot {
    pub(crate) in_flight: bool,
    pub(crate) dirty: bool,
    pub(crate) last_dispatched: Instant,
    pub(crate) gen: u64,
    pub(crate) sync_open: bool,
    pub(crate) sync_started_at: Option<Instant>,
    sync_tail: [u8; 8],
    sync_tail_len: usize,
}

impl PaneCaptureSlot {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            in_flight: false,
            dirty: false,
            last_dispatched: now - Duration::from_secs(5),
            gen: 0,
            sync_open: false,
            sync_started_at: None,
            sync_tail: [0; 8],
            sync_tail_len: 0,
        }
    }

    /// Observes raw `%output` bytes ONLY as a wakeup + DEC Mode 2026 frame-boundary signal.
    /// Never feeds raw bytes into a duplicate client-side VT emulator.
    pub(crate) fn observe_output(&mut self, bytes: &[u8], now: Instant) {
        self.dirty = true;
        if bytes.is_empty() {
            return;
        }
        let mut combined = Vec::with_capacity(self.sync_tail_len + bytes.len());
        combined.extend_from_slice(&self.sync_tail[..self.sync_tail_len]);
        combined.extend_from_slice(bytes);

        let last_begin = rfind_subslice(&combined, DEC_2026_BEGIN);
        let last_end = rfind_subslice(&combined, DEC_2026_END);
        match (last_begin, last_end) {
            (Some(b), Some(e)) => {
                if b > e {
                    self.sync_open = true;
                    self.sync_started_at.get_or_insert(now);
                } else {
                    self.sync_open = false;
                    self.sync_started_at = None;
                }
            }
            (Some(_), None) => {
                self.sync_open = true;
                self.sync_started_at.get_or_insert(now);
            }
            (None, Some(_)) => {
                self.sync_open = false;
                self.sync_started_at = None;
            }
            (None, None) => {}
        }

        let keep = combined.len().min(self.sync_tail.len());
        self.sync_tail[..keep].copy_from_slice(&combined[combined.len() - keep..]);
        self.sync_tail_len = keep;
    }
}

pub(crate) fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

#[derive(Default)]
pub(crate) struct PaneCaptureScheduler {
    pub(crate) slots: HashMap<String, PaneCaptureSlot>,
}

impl PaneCaptureScheduler {
    pub(crate) fn observe_output(
        &mut self,
        app: &AppState,
        tmux_name: &str,
        bytes: &[u8],
        now: Instant,
    ) {
        let is_open_live = app.panes.iter().any(|p| {
            p.tmux_name.as_deref() == Some(tmux_name)
                && tmux_name != "__demo_live__"
                && p.history_offset == 0
        });
        if !is_open_live {
            return;
        }
        let slot = self
            .slots
            .entry(tmux_name.to_string())
            .or_insert_with(|| PaneCaptureSlot::new(now));
        slot.observe_output(bytes, now);
    }

    pub(crate) fn next_gen(&mut self, tmux_name: &str) -> u64 {
        let now = Instant::now();
        let slot = self
            .slots
            .entry(tmux_name.to_string())
            .or_insert_with(|| PaneCaptureSlot::new(now));
        slot.gen = slot.gen.wrapping_add(1).max(1);
        slot.gen
    }

    pub(crate) fn mark_finished(&mut self, tmux_name: &str) {
        if let Some(slot) = self.slots.get_mut(tmux_name) {
            slot.in_flight = false;
        }
    }

    pub(crate) fn mark_all_open_dirty(&mut self, app: &AppState, now: Instant) {
        for p in &app.panes {
            if let Some(ref tname) = p.tmux_name {
                if tname != "__demo_live__" && p.history_offset == 0 {
                    let slot = self
                        .slots
                        .entry(tname.clone())
                        .or_insert_with(|| PaneCaptureSlot::new(now));
                    slot.dirty = true;
                }
            }
        }
    }

    pub(crate) fn flush_due(
        &mut self,
        app: &AppState,
        last_input_at: Instant,
        tx: &UnboundedSender<Action>,
        deadline: &mut Option<tokio::time::Instant>,
    ) {
        if app.is_demo {
            return;
        }
        if self.slots.len() > 8 {
            let live_names: HashSet<&str> = app
                .panes
                .iter()
                .filter_map(|p| p.tmux_name.as_deref())
                .collect();
            self.slots.retain(|k, _| live_names.contains(k.as_str()));
        }

        let now = Instant::now();
        let now_tokio = tokio::time::Instant::now();
        let mut next_wake: Option<Duration> = None;

        for (i, p) in app.panes.iter().enumerate() {
            let Some(ref tname) = p.tmux_name else {
                continue;
            };
            if tname == "__demo_live__" || p.history_offset > 0 {
                continue;
            }
            let Some(slot) = self.slots.get_mut(tname) else {
                continue;
            };
            if !slot.dirty || slot.in_flight {
                continue;
            }
            if slot.sync_open {
                let held = slot
                    .sync_started_at
                    .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                if held < DEC_2026_MAX_HOLD {
                    let rem = DEC_2026_MAX_HOLD
                        .saturating_sub(held)
                        .min(Duration::from_millis(12));
                    next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
                    continue;
                }
                slot.sync_open = false;
                slot.sync_started_at = None;
            }

            let budget = if !app.window_focused {
                Duration::from_millis(1000)
            } else if last_input_at.elapsed() < Duration::from_millis(500) {
                Duration::from_millis(8)
            } else if i == app.active_pane_idx {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(64)
            };

            let since_last = now.saturating_duration_since(slot.last_dispatched);
            if since_last < budget {
                let rem = budget.saturating_sub(since_last);
                next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
                continue;
            }

            slot.in_flight = true;
            slot.dirty = false;
            slot.last_dispatched = now;
            slot.gen = slot.gen.wrapping_add(1).max(1);
            let gen = slot.gen;
            let name = tname.clone();
            let height = app.hits.pane_rects.get(i).map(|r| r.height).unwrap_or(28);
            let tx_c = tx.clone();
            tokio::task::spawn_blocking(move || {
                if let Some((raw_ansi, state)) = tmux::capture_pane(&name, 0, height) {
                    let _ = tx_c.send(Action::LiveSnapshot {
                        tmux_name: name,
                        raw_ansi,
                        state,
                        history_offset: 0,
                        gen,
                    });
                } else {
                    let _ = tx_c.send(Action::LiveCaptureFailed { tmux_name: name });
                }
            });
        }

        if let Some(wait) = next_wake {
            let target = now_tokio + wait;
            *deadline = Some(match *deadline {
                Some(existing) if existing < target => existing,
                _ => target,
            });
        }
    }
}
