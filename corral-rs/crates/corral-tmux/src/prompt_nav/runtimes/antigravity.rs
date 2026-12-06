//! Antigravity CLI (`agy`) fullscreen prompt-navigation adapter.
//!
//! - Composer bordered by two `─` dividers (ignoring extra swarm/status dividers below).
//! - User prompts rendered at column 0 with `"> "` prefix (ignoring indented markdown `  > `).
//! - Pinned header at row 0 sits directly above a full-width `─` divider on row 1 and is
//!   clickable at column 3 (`\x1b[<0;3;1M\x1b[<0;3;1m`).
//! - `C-End` does not scroll `agy`, so returning to latest uses bounded `NPage` bursts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::RuntimeNavigator;
use crate::prompt_nav::layout::VisiblePrompt;
use crate::prompt_nav::pane::{
    compact_no_ws, cut_above_bordered_composer, is_horizontal_divider, strip_ellipsis_suffix,
    CaptureKind, PaneSession, ScreenFrame,
};
use crate::prompt_nav::scroll_engine::{navigate_by_scroll, ScrollAdapter};
use crate::prompt_nav::{PromptJumpRequest, PromptJumpResult};

pub struct AntigravityNavigator;

pub static ANTIGRAVITY: AntigravityNavigator = AntigravityNavigator;

/// Returns `true` when row 0 is Antigravity's pinned prompt header (`> <prompt>` above a
/// full-width `─` divider on row 1).
pub fn is_pinned_header(plain_screen: &str) -> bool {
    let view = ANTIGRAVITY.transcript_view(plain_screen);
    let mut lines = view.lines();
    let Some(r0) = lines.next() else {
        return false;
    };
    let Some(r1) = lines.next() else {
        return false;
    };
    r0.starts_with("> ") && is_horizontal_divider(r1)
}

impl ScrollAdapter for AntigravityNavigator {
    fn extract_prompts(&self, frame: &ScreenFrame) -> Vec<VisiblePrompt> {
        let pinned = is_pinned_header(&frame.plain);
        self.extract_prompt_rows(&frame.plain)
            .into_iter()
            .map(|(row, compact_text)| VisiblePrompt {
                start_row: row,
                text_row: row,
                compact_text,
                is_pinned_header: row == 0 && pinned,
            })
            .collect()
    }

    fn header_click_column(&self) -> Option<u16> {
        Some(3)
    }

    fn max_top_row(&self) -> usize {
        2
    }

    fn is_landed_at_top(&self, frame: &ScreenFrame, prompt: &VisiblePrompt) -> bool {
        if prompt.is_pinned_header {
            return false;
        }
        if prompt.start_row == 0 {
            return true;
        }
        if prompt.start_row <= 2 {
            let view = self.transcript_view(&frame.plain);
            return view
                .lines()
                .take(prompt.start_row)
                .all(|l| l.trim().is_empty() || is_horizontal_divider(l));
        }
        false
    }
}

impl RuntimeNavigator for AntigravityNavigator {
    fn transcript_view(&self, plain_screen: &str) -> String {
        let lines: Vec<&str> = plain_screen.lines().collect();
        match cut_above_bordered_composer(&lines, true) {
            Some(idx) => lines[..idx].join("\n"),
            None => plain_screen.to_string(),
        }
    }

    fn at_conversation_top(&self, plain_screen: &str) -> bool {
        self.transcript_view(plain_screen)
            .lines()
            .take(6)
            .any(|l| l.contains("Antigravity CLI "))
    }

    fn extract_prompt_rows(&self, plain_screen: &str) -> Vec<(usize, String)> {
        self.transcript_view(plain_screen)
            .lines()
            .enumerate()
            .filter_map(|(row, line)| {
                let rest = line.strip_prefix("> ")?;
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
        navigate_by_scroll(self, pane, req, query, cancel)
    }

    fn return_to_latest(&self, pane: &PaneSession<'_>, cancel: &AtomicBool) {
        let mut prev = pane
            .capture_frame(CaptureKind::Plain)
            .map(|f| self.transcript_view(&f.plain))
            .unwrap_or_default();
        for _ in 0..16 {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            pane.send_key_burst("NPage", 12);
            thread::sleep(Duration::from_millis(70));
            let cur = pane
                .capture_frame(CaptureKind::Plain)
                .map(|f| self.transcript_view(&f.plain))
                .unwrap_or_default();
            if cur == prev {
                break;
            }
            prev = cur;
        }
    }
}
