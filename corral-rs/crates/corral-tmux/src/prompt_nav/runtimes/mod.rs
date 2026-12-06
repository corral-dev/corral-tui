//! Per-runtime navigation adapters and single dispatch registry.
//!
//! Each runtime owns ONLY its UI-specific conventions (composer chrome stripping, prompt row/block
//! extraction, top-edge banner/landing rules, and optional native jump shortcuts). All shared tmux
//! I/O, ordinal layout alignment, scrollback matching, and fullscreen galloping scroll live in the
//! runtime-agnostic core modules.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod opencode;
pub mod pi;

use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use super::layout::VisiblePrompt;
use super::pane::{PaneSession, ScreenFrame};
use super::scroll_engine::{navigate_by_scroll, ScrollAdapter};
use super::{PromptJumpRequest, PromptJumpResult};

/// Unified interface implemented by every fullscreen runtime adapter.
pub trait RuntimeNavigator: Sync {
    /// Strips composer/footer chrome from a plain capture, returning only transcript rows.
    fn transcript_view(&self, plain_screen: &str) -> String;

    /// Returns `true` when the runtime's native startup banner sits at the top of the transcript.
    fn at_conversation_top(&self, plain_screen: &str) -> bool;

    /// Extracts `(row_index, normalized_compact_text)` for plain-text prompt markers.
    fn extract_prompt_rows(&self, plain_screen: &str) -> Vec<(usize, String)>;

    /// Jumps to `req` inside a live fullscreen alternate-screen pane.
    fn jump(
        &self,
        pane: &PaneSession<'_>,
        req: &PromptJumpRequest<'_>,
        query: &str,
        cancel: &AtomicBool,
    ) -> PromptJumpResult;

    /// Returns a live fullscreen pane to its latest output.
    fn return_to_latest(&self, pane: &PaneSession<'_>, cancel: &AtomicBool);
}

/// Fallback navigator for unrecognized fullscreen runtimes.
pub struct GenericScrollNavigator;

pub static GENERIC: GenericScrollNavigator = GenericScrollNavigator;

impl ScrollAdapter for GenericScrollNavigator {
    fn extract_prompts(&self, _frame: &ScreenFrame) -> Vec<VisiblePrompt> {
        Vec::new()
    }

    fn header_click_column(&self) -> Option<u16> {
        Some(3)
    }

    fn max_top_row(&self) -> usize {
        1
    }

    fn is_landed_at_top(&self, _frame: &ScreenFrame, prompt: &VisiblePrompt) -> bool {
        prompt.start_row <= 1
    }
}

impl RuntimeNavigator for GenericScrollNavigator {
    fn transcript_view(&self, plain_screen: &str) -> String {
        plain_screen.to_string()
    }

    fn at_conversation_top(&self, _plain_screen: &str) -> bool {
        false
    }

    fn extract_prompt_rows(&self, _plain_screen: &str) -> Vec<(usize, String)> {
        Vec::new()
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

    fn return_to_latest(&self, pane: &PaneSession<'_>, _cancel: &AtomicBool) {
        pane.send_key("C-End");
        thread::sleep(Duration::from_millis(80));
    }
}

/// Single runtime-name dispatch registry for the entire `prompt_nav` subsystem.
pub fn navigator_for(runtime: &str) -> &'static dyn RuntimeNavigator {
    match runtime {
        "antigravity" => &antigravity::ANTIGRAVITY,
        "claude" => &claude::CLAUDE,
        "codex" => &codex::CODEX,
        "pi" => &pi::PI,
        "opencode" => &opencode::OPENCODE,
        _ => &GENERIC,
    }
}
