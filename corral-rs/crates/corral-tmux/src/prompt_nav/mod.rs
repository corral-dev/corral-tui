//! Modular terminal prompt-navigation engine shared by `corral-tui` and `corral-remote`.
//!
//! Architecture:
//! - [`pane`]: runtime-agnostic tmux I/O, input locking, ANSI stripping, and screen settling.
//! - [`scrollback`]: universal normal-buffer (`alternate_on == 0`) wrapped-line matcher (Cursor,
//!   plain scrollback CLIs).
//! - [`layout`]: unified monotonic ordinal layout engine with bound narrowing for repeated prompts.
//! - [`scroll_engine`]: generic fullscreen galloping search + top-edge landing driven by
//!   [`scroll_engine::ScrollAdapter`].
//! - [`runtimes`]: thin per-runtime adapters (`antigravity`, `claude`, `codex`, `pi`, `opencode`)
//!   dispatched from a single registry (`runtimes::navigator_for`).

mod layout;
mod pane;
mod runtimes;
mod scroll_engine;
mod scrollback;

use std::sync::atomic::{AtomicBool, Ordering};

use crate::PaneState;

use self::pane::{compact_no_ws, PaneSession};
use self::runtimes::navigator_for;

pub use self::pane::{query_pane_height, query_pane_nav_info};
pub use self::runtimes::codex::{codex_backtrack_ready, codex_in_find_mode};
pub use self::runtimes::opencode::opencode_ready_for_timeline;
pub use self::runtimes::pi::{extract_pi_prompt_blocks, PiPromptBlock};
pub use self::scrollback::{
    find_prompt_candidates, normalize_whitespace_query, reconcile_wrapped_lines,
    select_prompt_line_with_occurrence, PromptTextMatch, TerminalTextLine,
};

/// Typed result for live terminal prompt navigation (`corral-tui` and `corral-remote`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptJumpResult {
    Found {
        history_offset: usize,
        raw_ansi: String,
        state: PaneState,
    },
    NotInTerminal,
    Failed(String),
}

/// Parameters for navigating to a prompt in a live hosted tmux pane.
#[derive(Clone, Debug)]
pub struct PromptJumpRequest<'a> {
    pub tmux_name: &'a str,
    pub runtime: &'a str,
    pub prompt_text: &'a str,
    pub pane_height: u16,
    pub occurrence: usize,
    pub total: usize,
    pub prompt_ordinal: Option<usize>,
    pub prompt_count: Option<usize>,
    pub prompt_texts: Option<&'a [String]>,
    pub allow_escape: bool,
}

/// Strips composer and footer chrome from a captured plain screen, leaving only the transcript area.
pub fn transcript_only_view(runtime: &str, screen: &str) -> String {
    navigator_for(runtime).transcript_view(screen)
}

/// Recognizes native startup banner at the top of the transcript area (ignoring tool-output quotes).
pub fn at_conversation_top(runtime: &str, plain_screen: &str) -> bool {
    navigator_for(runtime).at_conversation_top(plain_screen)
}

/// Extracts `(row_index, normalized_compact_text)` for plain-text prompt rows of `runtime`.
pub fn extract_prompt_rows(runtime: &str, plain_screen: &str) -> Vec<(usize, String)> {
    navigator_for(runtime).extract_prompt_rows(plain_screen)
}

/// Checks whether the target prompt text appears in the visible transcript area, handling both
/// whitespace-collapsed matching and whitespace-free matching across wrapped continuation lines.
pub fn screen_matches_prompt(runtime: &str, screen: &str, query: &str) -> bool {
    let norm_q = normalize_whitespace_query(query);
    let compact_q = compact_no_ws(&norm_q);
    let q_chars = compact_q.chars().count();
    if q_chars == 0 {
        return false;
    }
    if q_chars < 4 {
        let rows = extract_prompt_rows(runtime, screen);
        return rows.iter().any(|(_, cell)| cell == &compact_q);
    }
    let view = transcript_only_view(runtime, screen);
    let lines: Vec<TerminalTextLine<'_>> = view
        .lines()
        .map(|text| TerminalTextLine {
            text,
            wrapped: true,
        })
        .collect();
    if !find_prompt_candidates(&lines, query).is_empty() {
        return true;
    }
    let short_q: String = norm_q.chars().take(48).collect();
    if !short_q.is_empty()
        && short_q != norm_q
        && !find_prompt_candidates(&lines, &short_q).is_empty()
    {
        return true;
    }
    let compact_v = compact_no_ws(&view);
    if compact_v.contains(&compact_q) {
        return true;
    }
    let prefix: String = compact_q.chars().take(40).collect();
    prefix.chars().count() >= 4 && compact_v.contains(&prefix)
}

/// Jumps to a prompt inside a live hosted tmux pane using universal normal-buffer scrollback
/// matching or the registered fullscreen runtime adapter. Aborts promptly when `cancel` is set.
pub fn jump_to_prompt(req: &PromptJumpRequest<'_>, cancel: &AtomicBool) -> PromptJumpResult {
    if cancel.load(Ordering::Relaxed) {
        return PromptJumpResult::Failed("cancelled".into());
    }
    let query = normalize_whitespace_query(req.prompt_text);
    if query.is_empty() {
        return PromptJumpResult::NotInTerminal;
    }
    if req.total == 0 || req.occurrence >= req.total {
        return PromptJumpResult::Failed("invalid_occurrence".into());
    }

    let Some((is_alt, history_size, pane_width, _)) = query_pane_nav_info(req.tmux_name) else {
        return PromptJumpResult::Failed("tmux_unavailable".into());
    };
    if cancel.load(Ordering::Relaxed) {
        return PromptJumpResult::Failed("cancelled".into());
    }

    let pane = PaneSession::new(req.tmux_name, req.pane_height);
    if !is_alt {
        return scrollback::jump_in_scrollback(
            &pane,
            req,
            &query,
            history_size,
            pane_width,
            cancel,
        );
    }

    navigator_for(req.runtime).jump(&pane, req, &query, cancel)
}

/// Returns a live hosted session's viewport to the latest output (handling both tmux scrollback
/// and fullscreen alternate-screen Agent TUIs), aborting if `cancel` is set.
pub fn return_to_latest_cancellable(
    tmux_name: &str,
    runtime: &str,
    pane_height: u16,
    cancel: &AtomicBool,
) -> Option<(String, PaneState)> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let (is_alt, _, _, _) = query_pane_nav_info(tmux_name)?;
    let pane = PaneSession::new(tmux_name, pane_height);
    if is_alt {
        navigator_for(runtime).return_to_latest(&pane, cancel);
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    pane.capture_pane_raw(0)
}

#[cfg(test)]
mod tests {
    use super::layout::{build_prompt_specs, compute_layout, OrdinalBounds};
    use super::pane::ScreenFrame;
    use super::runtimes::antigravity::{self, ANTIGRAVITY};
    use super::scroll_engine::ScrollAdapter;
    use super::*;

    #[test]
    fn extract_prompt_rows_matches_col0_only_and_strips_ascii_and_unicode_ellipses() {
        let screen = "\
> 看下：The NeatMacApps organization has been flagged...
────────────────────────────────────────────────────────────
  > 这是助手回复里的引用块，不是用户提问
> 我没看到效果啊…
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
Corral │ Gemini 4 Neon │ High │ 180k/1.0M";

        let rows = extract_prompt_rows("antigravity", screen);
        assert_eq!(
            rows.len(),
            2,
            "indented blockquote must be ignored: {rows:?}"
        );
        assert_eq!(rows[0].0, 0);
        assert_eq!(rows[0].1, "看下：TheNeatMacAppsorganizationhasbeenflagged");
        assert_eq!(rows[1], (3, "我没看到效果啊".to_string()));
        assert!(antigravity::is_pinned_header(screen));
    }

    #[test]
    fn unified_layout_recognizes_prompt_zero_below_banner_and_narrows_repeats() {
        let prompts = vec![
            "第一轮问题".to_string(),
            "继续".to_string(),
            "第三轮问题".to_string(),
            "继续".to_string(),
        ];
        let specs = build_prompt_specs(&prompts);

        // Prompt 0 sitting at row 2 under a divider must yield owner = -1 and mapping {2 -> 0}.
        let screen_p0 =
            ScreenFrame::from_plain("\n────────────────────\n> 第一轮问题\n\n  回复内容\n".into());
        let vis0 = ANTIGRAVITY.extract_prompts(&screen_p0);
        let lay0 = compute_layout(&vis0, &specs, 0, OrdinalBounds::default(), false, true);
        assert_eq!(lay0.owner, Some(-1));
        assert_eq!(lay0.mapping.get(&2), Some(&0));

        // Repeated prompt "继续" narrowed by monotonic bounds [0, 1] resolves uniquely to ordinal 1.
        let screen_rep =
            ScreenFrame::from_plain("\n────────────────────\n> 继续\n\n  回复内容\n".into());
        let vis_rep = ANTIGRAVITY.extract_prompts(&screen_rep);
        let lay_unbounded =
            compute_layout(&vis_rep, &specs, 1, OrdinalBounds::default(), false, true);
        assert!(
            lay_unbounded.mapping.is_empty(),
            "unbounded repeated prompt must stay ambiguous"
        );
        let lay_bounded = compute_layout(
            &vis_rep,
            &specs,
            1,
            OrdinalBounds {
                min: Some(0),
                max: Some(1),
            },
            false,
            true,
        );
        assert_eq!(lay_bounded.mapping.get(&2), Some(&1));
    }

    #[test]
    fn extract_pi_prompt_blocks_tracks_cross_line_bg_and_ignores_diffs_and_jump_badge() {
        let styled = concat!(
            "\x1b[48;2;223;231;236m                                                      \x1b[38;2;150;160;164m┃\n",
            "\x1b[39m \x1b[38;2;59;63;65m第一轮：帮我排查一下登录超时\x1b[38;2;150;160;164m┃\n",
            "\x1b[39m \x1b[38;2;59;63;65m的问题\x1b[39m                                              \x1b[38;2;150;160;164m┃\n",
            "\x1b[39m                                                      \x1b[38;2;225;227;228m│\n",
            "\x1b[39m\x1b[49m     \x1b[38;5;15m\x1b[48;2;132;79;80m24 -diff line\x1b[49m\n",
            "\x1b[48;2;223;231;236m                                                      \x1b[38;2;225;227;228m│\n",
            "\x1b[39m \x1b[38;2;59;63;65m继续\x1b[39m                                                \x1b[38;2;225;227;228m│\n",
            "\x1b[39m                                                      \x1b[38;2;225;227;228m│\n",
            "\x1b[39m\x1b[49m  ... (12 more lines, \x1b[48;2;33;59;73m ↓ Jump to latest message · Ctrl+End \x1b[49m\n",
            "──────────────────────────────────────────────────────\n",
            " \n",
            "──────────────────────────────────────────────────────\n",
            "Codes │ gpt-6.2-sol\n"
        );

        let blocks = extract_pi_prompt_blocks(styled);
        assert_eq!(
            blocks.len(),
            2,
            "expected 2 Pi user blocks, got: {blocks:?}"
        );
        assert_eq!(blocks[0].start_row, 0);
        assert_eq!(blocks[0].text_row, 1);
        assert_eq!(blocks[0].compact_text, "第一轮：帮我排查一下登录超时的问题");
        assert_eq!(blocks[1].start_row, 5);
        assert_eq!(blocks[1].text_row, 6);
        assert_eq!(blocks[1].compact_text, "继续");
    }

    #[test]
    fn at_conversation_top_detects_antigravity_and_pi_banners() {
        let agy =
            "\n      ▄▀▀▄        Antigravity CLI 1.5.25\n     ▀▀▀▀▀▀       user@example.com\n";
        assert!(at_conversation_top("antigravity", agy));
        let pi = "  pi v1.8.0\n  model: test\n";
        assert!(at_conversation_top("pi", pi));
    }

    #[test]
    fn short_prompt_requires_col0_prompt_marker() {
        let prose_only = "  好，我现在帮你检查。\n──────────\n>\n──────────\n";
        assert!(!screen_matches_prompt("antigravity", prose_only, "好"));
        let with_marker = "> 好\n  我现在帮你检查。\n──────────\n>\n──────────\n";
        assert!(screen_matches_prompt("antigravity", with_marker, "好"));
    }

    #[test]
    fn codex_0174_boxed_composer_is_backtrack_ready_and_opencode_short_prompt_matches() {
        let codex_empty_boxed = concat!(
            "› 第9轮问题\n",
            "  回复内容\n",
            "────────────────────────────────────────\n",
            "› \x1b[2mAsk Codex to do anything\x1b[0m\n",
            "────────────────────────────────────────\n",
            "  ? for shortcuts\n",
        );
        assert!(codex_backtrack_ready(codex_empty_boxed));

        let codex_multiline_draft = concat!(
            "────────────────────────────────────────\n",
            "› \x1b[2mAsk Codex\x1b[0m\n",
            "second draft line\n",
            "────────────────────────────────────────\n",
        );
        assert!(!codex_backtrack_ready(codex_multiline_draft));

        let opencode_screen = "   tab +\n  ┃\n  ┃  继续\n  ┃\n   reply\n";
        assert!(screen_matches_prompt("opencode", opencode_screen, "继续"));
    }
}
