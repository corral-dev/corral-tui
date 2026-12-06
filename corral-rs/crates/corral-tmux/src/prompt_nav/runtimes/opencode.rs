//! OpenCode fullscreen prompt-navigation adapter.
//!
//! - Uses OpenCode's native Timeline modal (`C-x g` fast path on 2.4.x+, falling back to `C-p` ->
//!   `"Jump to message"` on 2.0.x), filters live by the target prompt's first-line opening so
//!   arrival is exact even when DB history counts differ from Timeline entries, and steps `Down`
//!   for repeated prompts (`total > 1`).
//! - Extracts `"┃  "` / `"┃ "` prompt card rows so short prompts (< 4 chars, e.g. `"继续"`) pass
//!   strict [`screen_matches_prompt`] verification.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::RuntimeNavigator;
use crate::prompt_nav::pane::{compact_no_ws, strip_ellipsis_suffix, CaptureKind, PaneSession};
use crate::prompt_nav::{screen_matches_prompt, PromptJumpRequest, PromptJumpResult};

pub struct OpenCodeNavigator;

pub static OPENCODE: OpenCodeNavigator = OpenCodeNavigator;

fn has_open_dialog(plain_screen: &str) -> bool {
    plain_screen.lines().any(|line| {
        let trimmed = line.trim_end();
        if let Some(before_esc) = trimmed.strip_suffix("esc") {
            !before_esc.trim().is_empty() && before_esc.ends_with("  ")
        } else {
            false
        }
    })
}

/// Guard for OpenCode Timeline navigation: composer bottom edge `╹▀▀▀▀▀▀▀▀` visible and no open dialog.
pub fn opencode_ready_for_timeline(plain_screen: &str) -> bool {
    let has_composer = plain_screen.lines().any(|line| {
        let t = line.trim();
        t.starts_with('╹') && t.chars().skip(1).filter(|&c| c == '▀').count() >= 8
    });
    has_composer && !has_open_dialog(plain_screen)
}

fn close_dialog(pane: &PaneSession<'_>) {
    if let Some(frame) = pane.capture_frame(CaptureKind::Plain) {
        if has_open_dialog(&frame.plain) {
            pane.send_key("Escape");
        }
    }
}

fn navigate_timeline(
    pane: &PaneSession<'_>,
    req: &PromptJumpRequest<'_>,
    query: &str,
    cancel: &AtomicBool,
) -> Option<PromptJumpResult> {
    let initial = pane.capture_frame(CaptureKind::Plain)?.plain;
    if !opencode_ready_for_timeline(&initial) {
        return None;
    }
    let (ord, total_prompts) = match (req.prompt_ordinal, req.prompt_count) {
        (Some(o), Some(t)) if o < t => (o, t),
        _ => return None,
    };
    if cancel.load(Ordering::Relaxed) {
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    let is_timeline_dialog = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.contains("timeline") && lower.contains("esc")
    };
    let is_commands_dialog = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.contains("commands") && lower.contains("search") && lower.contains("esc")
    };

    // Fast path (OpenCode 2.4.x+): `ctrl+x g` opens "Search timeline" directly.
    pane.send_key("C-x");
    thread::sleep(Duration::from_millis(5));
    pane.send_key("g");
    match pane.wait_until(
        CaptureKind::Plain,
        Duration::from_millis(800),
        cancel,
        is_timeline_dialog,
    ) {
        Ok(_) => {}
        Err(PromptJumpResult::Failed(ref r)) if r == "cancelled" => {
            close_dialog(pane);
            return Some(PromptJumpResult::Failed("cancelled".into()));
        }
        Err(_) => {
            // Fallback path (OpenCode 2.0.x or custom keybind): command palette -> "Jump to message".
            pane.send_key("C-p");
            if let Err(e) = pane.wait_until(
                CaptureKind::Plain,
                Duration::from_millis(2500),
                cancel,
                is_commands_dialog,
            ) {
                close_dialog(pane);
                return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled")
                    .then_some(e);
            }

            if cancel.load(Ordering::Relaxed) {
                close_dialog(pane);
                return Some(PromptJumpResult::Failed("cancelled".into()));
            }
            pane.send_bytes("Jump to message");
            if let Err(e) = pane.wait_until(
                CaptureKind::Plain,
                Duration::from_millis(2000),
                cancel,
                |s| s.contains("Jump to message") && s.contains("Session"),
            ) {
                close_dialog(pane);
                return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled")
                    .then_some(e);
            }

            pane.send_key("Enter");
            if let Err(e) = pane.wait_until(
                CaptureKind::Plain,
                Duration::from_millis(2500),
                cancel,
                is_timeline_dialog,
            ) {
                close_dialog(pane);
                return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled")
                    .then_some(e);
            }
        }
    }

    let filter_prefix: String = req
        .prompt_text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(query)
        .chars()
        .take(32)
        .collect();
    if !filter_prefix.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            close_dialog(pane);
            return Some(PromptJumpResult::Failed("cancelled".into()));
        }
        let before_filter = pane.capture_frame(CaptureKind::Plain).map(|f| f.plain);
        pane.send_bytes(&filter_prefix);
        let probe: String = filter_prefix.chars().take(12).collect();
        let _ = pane.wait_until(
            CaptureKind::Plain,
            Duration::from_millis(900),
            cancel,
            |s| s.contains(&probe) && before_filter.as_deref() != Some(s),
        );
        let _ = pane.wait_settled(
            CaptureKind::Plain,
            None,
            Duration::from_millis(250),
            Duration::from_millis(15),
            cancel,
            |p| p.to_string(),
        );
        if req.total > 1 {
            pane.send_key("Home");
            let rep_steps = req.total.saturating_sub(1).saturating_sub(req.occurrence);
            if rep_steps > 0 {
                let before_move = pane.capture_frame(CaptureKind::Plain).map(|f| f.plain);
                pane.send_key_burst("Down", rep_steps.min(32));
                let _ = pane.wait_settled(
                    CaptureKind::Plain,
                    before_move.as_deref(),
                    Duration::from_millis(500),
                    Duration::from_millis(15),
                    cancel,
                    |p| p.to_string(),
                );
            }
        }
    } else {
        pane.send_key("Home");
        let _ = pane.wait_settled(
            CaptureKind::Plain,
            None,
            Duration::from_millis(600),
            Duration::from_millis(15),
            cancel,
            |p| p.to_string(),
        );

        let mut remaining = (total_prompts - 1).saturating_sub(ord);
        while remaining > 0 {
            if cancel.load(Ordering::Relaxed) {
                close_dialog(pane);
                return Some(PromptJumpResult::Failed("cancelled".into()));
            }
            let chunk = remaining.min(32);
            pane.send_key_burst("Down", chunk);
            remaining -= chunk;
            thread::sleep(Duration::from_millis(5));
        }
        let _ = pane.wait_settled(
            CaptureKind::Plain,
            None,
            Duration::from_millis(600),
            Duration::from_millis(15),
            cancel,
            |p| p.to_string(),
        );
    }

    pane.send_key("Escape");
    let frame = match pane.wait_until(
        CaptureKind::Plain,
        Duration::from_millis(2500),
        cancel,
        |s| !has_open_dialog(s),
    ) {
        Ok(f) => f,
        Err(e) => {
            close_dialog(pane);
            return Some(e);
        }
    };

    if screen_matches_prompt("opencode", &frame.plain, query) {
        return Some(pane.capture_final(0));
    }
    Some(PromptJumpResult::NotInTerminal)
}

impl RuntimeNavigator for OpenCodeNavigator {
    fn transcript_view(&self, plain_screen: &str) -> String {
        plain_screen.to_string()
    }

    fn at_conversation_top(&self, _plain_screen: &str) -> bool {
        false
    }

    fn extract_prompt_rows(&self, plain_screen: &str) -> Vec<(usize, String)> {
        plain_screen
            .lines()
            .enumerate()
            .filter_map(|(row, line)| {
                let t = line.trim_start();
                let rest = t.strip_prefix("┃  ").or_else(|| t.strip_prefix("┃ "))?;
                let compact = compact_no_ws(strip_ellipsis_suffix(rest.trim_end()));
                (!compact.is_empty()).then_some((row, compact))
            })
            .collect()
    }

    fn jump(
        &self,
        pane: &PaneSession<'_>,
        req: &PromptJumpRequest<'_>,
        query: &str,
        cancel: &AtomicBool,
    ) -> PromptJumpResult {
        navigate_timeline(pane, req, query, cancel)
            .unwrap_or_else(|| PromptJumpResult::Failed("opencode_unavailable".into()))
    }

    fn return_to_latest(&self, pane: &PaneSession<'_>, cancel: &AtomicBool) {
        if let Some(frame) = pane.capture_frame(CaptureKind::Plain) {
            if has_open_dialog(&frame.plain) {
                pane.send_key("Escape");
                thread::sleep(Duration::from_millis(50));
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        pane.send_key("C-M-g");
        thread::sleep(Duration::from_millis(80));
    }
}
