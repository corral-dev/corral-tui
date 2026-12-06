//! Claude Code fullscreen prompt-navigation adapter.
//!
//! - User prompts rendered at column 0 with `"❯ "` or `"❯\u{00a0}"` (NBSP).
//! - Real landed prompt at row 0 is followed by a blank row 1, whereas the pinned header overlays
//!   row 0 directly above non-blank reply text and is clickable at column 3.
//! - Paces wheel ticks near row 0 (`70ms`) so Claude's wheel acceleration does not skip past row 0
//!   straight into a headerless live bottom.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::RuntimeNavigator;
use crate::prompt_nav::layout::VisiblePrompt;
use crate::prompt_nav::pane::{
    compact_no_ws, cut_above_bordered_composer, strip_ellipsis_suffix, CaptureKind, PaneSession,
    ScreenFrame,
};
use crate::prompt_nav::scroll_engine::{navigate_by_scroll, ScrollAdapter};
use crate::prompt_nav::{PromptJumpRequest, PromptJumpResult};

pub struct ClaudeNavigator;

pub static CLAUDE: ClaudeNavigator = ClaudeNavigator;

impl ScrollAdapter for ClaudeNavigator {
    fn extract_prompts(&self, frame: &ScreenFrame) -> Vec<VisiblePrompt> {
        self.extract_prompt_rows(&frame.plain)
            .into_iter()
            .map(|(row, compact_text)| VisiblePrompt {
                start_row: row,
                text_row: row,
                compact_text,
                is_pinned_header: false,
            })
            .collect()
    }

    fn header_click_column(&self) -> Option<u16> {
        Some(3)
    }

    fn max_top_row(&self) -> usize {
        0
    }

    fn is_landed_at_top(&self, frame: &ScreenFrame, prompt: &VisiblePrompt) -> bool {
        prompt.start_row == 0
            && self
                .transcript_view(&frame.plain)
                .lines()
                .nth(1)
                .is_some_and(|l| l.trim().is_empty())
    }

    fn bottom_return_key(&self) -> Option<&'static str> {
        Some("C-End")
    }

    fn scrolled_hints(&self) -> &'static [&'static str] {
        &["Jump to bottom", "new message"]
    }

    fn wheel_pace_near_top(&self) -> Option<Duration> {
        Some(Duration::from_millis(25))
    }
}

impl RuntimeNavigator for ClaudeNavigator {
    fn transcript_view(&self, plain_screen: &str) -> String {
        let lines: Vec<&str> = plain_screen.lines().collect();
        match cut_above_bordered_composer(&lines, true) {
            Some(idx) => lines[..idx].join("\n"),
            None => plain_screen.to_string(),
        }
    }

    fn at_conversation_top(&self, plain_screen: &str) -> bool {
        self.transcript_view(plain_screen).lines().take(6).any(|l| {
            let t = l.trim_start_matches([' ', '╭', '─']);
            t.starts_with("Claude Code v")
        })
    }

    fn extract_prompt_rows(&self, plain_screen: &str) -> Vec<(usize, String)> {
        self.transcript_view(plain_screen)
            .lines()
            .enumerate()
            .filter_map(|(row, line)| {
                let rest = line
                    .strip_prefix("❯ ")
                    .or_else(|| line.strip_prefix("❯\u{00a0}"))?;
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
        if let Some(frame) = pane.capture_frame(CaptureKind::Plain) {
            if frame
                .plain
                .lines()
                .last()
                .is_some_and(|l| l.trim_start().starts_with("Showing detailed transcript"))
            {
                pane.send_key("C-o");
                thread::sleep(Duration::from_millis(50));
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        pane.send_key("C-End");
        thread::sleep(Duration::from_millis(80));
    }
}
