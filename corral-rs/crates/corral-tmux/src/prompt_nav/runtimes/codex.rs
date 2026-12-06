//! Codex CLI fullscreen prompt-navigation adapter.
//!
//! - Fast path: native backtrack browsing (`C-Home` -> `Esc` -> `Esc` -> `Left × steps` -> `q`)
//!   when the composer is idle and empty (verified via SGR dim-placeholder inspection, supporting
//!   Codex 0.174+'s boxed `────` composer border).
//! - Fallback: delegates directly to the shared [`scroll_engine::navigate_by_scroll`] with
//!   Codex's column-0 `"› "` extractor and `(col 2, row 1)` pinned-header click.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::RuntimeNavigator;
use crate::prompt_nav::layout::VisiblePrompt;
use crate::prompt_nav::pane::{
    compact_no_ws, is_horizontal_divider, strip_ansi_sequences, strip_ellipsis_suffix, CaptureKind,
    CaptureMode, PaneSession, ScreenFrame,
};
use crate::prompt_nav::scroll_engine::{navigate_by_scroll, ScrollAdapter};
use crate::prompt_nav::{screen_matches_prompt, PromptJumpRequest, PromptJumpResult};

pub struct CodexNavigator;

pub static CODEX: CodexNavigator = CodexNavigator;

fn visible_after_chevron_all_dim(styled_line: &str) -> bool {
    let mut dim = false;
    let mut after_chevron = false;
    let bytes = styled_line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let start = i + 2;
            let mut j = start;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'm' {
                let body = &styled_line[start..j];
                let mut parts = body.split(';').peekable();
                while let Some(tok) = parts.next() {
                    let p: u32 = if tok.is_empty() {
                        0
                    } else {
                        tok.parse().unwrap_or(u32::MAX)
                    };
                    match p {
                        0 | 22 => dim = false,
                        2 => dim = true,
                        38 | 48 => {
                            if let Some(&mode) = parts.peek() {
                                if mode == "5" {
                                    let _ = parts.next();
                                    let _ = parts.next();
                                } else if mode == "2" {
                                    let _ = parts.next();
                                    let _ = parts.next();
                                    let _ = parts.next();
                                    let _ = parts.next();
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            i = (j + 1).min(bytes.len());
            continue;
        }
        if let Some(ch) = styled_line[i..].chars().next() {
            if !after_chevron {
                if ch == '›' {
                    after_chevron = true;
                }
            } else if !ch.is_whitespace() && !dim {
                return false;
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    after_chevron
}

fn contains_braille_spinner(s: &str) -> bool {
    s.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
}

fn footer_line(screen: &str) -> &str {
    screen
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
}

/// Detects whether Codex currently has its Find prompt open.
pub fn codex_in_find_mode(plain_screen: &str) -> bool {
    let lines: Vec<&str> = plain_screen
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(&last) = lines.last() else {
        return false;
    };
    if last.starts_with("Find ·") && last.ends_with("esc latest") {
        return true;
    }
    lines.len() >= 2
        && lines[lines.len() - 2].starts_with("Find:")
        && last.contains("full transcript")
        && last.ends_with("esc cancel")
}

/// Guard for Codex backtrack browsing: composer must be idle and empty (only dim placeholder,
/// no multi-line draft, no active spinner or interrupt/queue/Find/Browsing hints).
pub fn codex_backtrack_ready(styled_screen: &str) -> bool {
    let styled_rows: Vec<&str> = styled_screen.lines().collect();
    let plain_rows: Vec<String> = styled_rows
        .iter()
        .map(|l| strip_ansi_sequences(l))
        .collect();
    let Some(row) = plain_rows
        .iter()
        .rposition(|l| l.trim_start().starts_with('›'))
    else {
        return false;
    };
    if !visible_after_chevron_all_dim(styled_rows[row]) {
        return false;
    }
    if row + 1 < plain_rows.len()
        && !plain_rows[row + 1].trim().is_empty()
        && !is_horizontal_divider(&plain_rows[row + 1])
    {
        return false;
    }
    let footer = plain_rows[row + 1..].join("\n").to_lowercase();
    if contains_braille_spinner(&footer)
        || footer.contains("interrupt")
        || footer.contains("tab to queue")
        || footer.contains("find")
        || footer.contains("browsing")
        || footer.contains("esc again")
    {
        return false;
    }
    let above_start = row.saturating_sub(3);
    let above = plain_rows[above_start..row].join("\n").to_lowercase();
    if contains_braille_spinner(&above) || (above.contains("esc") && above.contains("interrupt")) {
        return false;
    }
    let plain_full = plain_rows.join("\n");
    !codex_in_find_mode(&plain_full)
}

fn close_modes(pane: &PaneSession<'_>) {
    let deadline = Instant::now() + Duration::from_millis(1200);
    let mut last = String::new();
    let mut stable = 0usize;
    while Instant::now() < deadline {
        let screen = pane
            .capture_frame(CaptureKind::Plain)
            .map(|f| f.plain)
            .unwrap_or_default();
        let footer = footer_line(&screen);
        if footer.contains("Browsing") || codex_in_find_mode(&screen) {
            pane.send_key("Escape");
            last.clear();
            stable = 0;
        } else if footer.contains("esc again") {
            pane.send_key("C-End");
            last.clear();
            stable = 0;
        } else if screen == last {
            stable += 1;
            if stable >= 2 {
                break;
            }
        } else {
            stable = 0;
            last = screen;
        }
        thread::sleep(Duration::from_millis(5));
    }
    pane.send_key("C-End");
}

fn navigate_backtrack(
    pane: &PaneSession<'_>,
    req: &PromptJumpRequest<'_>,
    query: &str,
    cancel: &AtomicBool,
) -> Option<PromptJumpResult> {
    if !req.allow_escape {
        return None;
    }
    let styled = pane.capture_raw(CaptureMode::VisibleStyled)?;
    if !codex_backtrack_ready(&styled) {
        return None;
    }
    if cancel.load(Ordering::Relaxed) {
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    let styled_plain = crate::prompt_nav::pane::strip_ansi_sequences(&styled);
    if styled_plain.contains("Earlier messages") || footer_line(&styled_plain).contains("Loading") {
        pane.send_key("C-Home");
        let _ = pane.wait_until(
            CaptureKind::Plain,
            Duration::from_millis(1500),
            cancel,
            |s| {
                let f = footer_line(s);
                !s.contains("Earlier messages") && !f.contains("Loading")
            },
        );
    }
    if cancel.load(Ordering::Relaxed) {
        close_modes(pane);
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    // Ultra-fast 1-shot Backtrack burst when ordinal is known:
    // Send `Esc Esc` + `remaining * Left` + `q` in ONE PTY write so Codex
    // jumps and exits Browsing in a single render (~15-40ms)!
    if let (Some(ord), Some(total_prompts)) = (req.prompt_ordinal, req.prompt_count) {
        if ord < total_prompts {
            let initial_view = CODEX.transcript_view(&styled_plain);
            let already_matched = screen_matches_prompt("codex", &styled_plain, query);
            let remaining = (total_prompts - 1).saturating_sub(ord);
            let mut seq = String::with_capacity(3 + remaining * 3);
            seq.push_str("\x1b\x1b");
            for _ in 0..remaining {
                seq.push_str("\x1b[D");
            }
            seq.push('q');
            pane.send_bytes(&seq);
            let wait_pred = |p: &str| {
                if footer_line(p).contains("Browsing") {
                    return false;
                }
                if !screen_matches_prompt("codex", p, query) {
                    return false;
                }
                // For repeated prompts (or when the previous screen already matched `query`),
                // require the transcript view to actually change before accepting arrival.
                if already_matched || req.total > 1 {
                    CODEX.transcript_view(p) != initial_view
                } else {
                    true
                }
            };
            if let Ok(frame) = pane.wait_until(
                CaptureKind::Plain,
                Duration::from_millis(250),
                cancel,
                wait_pred,
            ) {
                if !footer_line(&frame.plain).contains("Browsing")
                    && screen_matches_prompt("codex", &frame.plain, query)
                {
                    return Some(pane.capture_final(0));
                }
            }
            // Fallback to interactive backtrack if 1-shot didn't land cleanly
            close_modes(pane);
        }
    }

    pane.send_bytes("\x1b\x1b");
    if let Err(e) = pane.wait_until(
        CaptureKind::Plain,
        Duration::from_millis(1200),
        cancel,
        |s| footer_line(s).contains("Browsing"),
    ) {
        close_modes(pane);
        return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled").then_some(e);
    }

    let mut landed = false;
    if let (Some(ord), Some(total_prompts)) = (req.prompt_ordinal, req.prompt_count) {
        if ord < total_prompts {
            let mut remaining = (total_prompts - 1).saturating_sub(ord);
            while remaining > 0 {
                if cancel.load(Ordering::Relaxed) {
                    close_modes(pane);
                    return Some(PromptJumpResult::Failed("cancelled".into()));
                }
                let chunk = remaining.min(32);
                pane.send_key_burst("Left", chunk);
                remaining -= chunk;
            }
            if let Ok(frame) = pane.wait_until(
                CaptureKind::Plain,
                Duration::from_millis(600),
                cancel,
                |p| screen_matches_prompt("codex", p, query),
            ) {
                landed = screen_matches_prompt("codex", &frame.plain, query);
            }
        }
    } else {
        for _ in 0..64 {
            if cancel.load(Ordering::Relaxed) {
                close_modes(pane);
                return Some(PromptJumpResult::Failed("cancelled".into()));
            }
            let before = pane
                .capture_frame(CaptureKind::Plain)
                .map(|f| CODEX.transcript_view(&f.plain));
            pane.send_key("Left");
            if let Ok(frame) = pane.wait_settled(
                CaptureKind::Plain,
                before.as_deref(),
                Duration::from_millis(600),
                Duration::from_millis(12),
                cancel,
                |p| CODEX.transcript_view(p),
            ) {
                if screen_matches_prompt("codex", &frame.plain, query) {
                    landed = true;
                    break;
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        close_modes(pane);
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    if landed {
        pane.send_key("q");
        let _ = pane.wait_until(
            CaptureKind::Plain,
            Duration::from_millis(1000),
            cancel,
            |s| !footer_line(s).contains("Browsing"),
        );
        return Some(pane.capture_final(0));
    }

    close_modes(pane);
    None
}

impl ScrollAdapter for CodexNavigator {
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
        Some(2)
    }

    fn max_top_row(&self) -> usize {
        1
    }

    fn is_landed_at_top(&self, frame: &ScreenFrame, prompt: &VisiblePrompt) -> bool {
        prompt.start_row > 0
            && prompt.start_row <= 1
            && self
                .transcript_view(&frame.plain)
                .lines()
                .take(prompt.start_row)
                .all(|l| l.trim().is_empty() || is_horizontal_divider(l))
    }
}

impl RuntimeNavigator for CodexNavigator {
    fn transcript_view(&self, plain_screen: &str) -> String {
        let lines: Vec<&str> = plain_screen.lines().collect();
        let Some(idx) = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.trim_start().starts_with('›').then_some(i))
            .next_back()
        else {
            return plain_screen.to_string();
        };
        let cut = if idx > 0 && is_horizontal_divider(lines[idx - 1]) {
            idx - 1
        } else {
            idx
        };
        lines[..cut].join("\n")
    }

    fn at_conversation_top(&self, plain_screen: &str) -> bool {
        self.transcript_view(plain_screen)
            .lines()
            .take(6)
            .any(|l| l.trim_start().starts_with(">_ OpenAI Codex (v"))
    }

    fn extract_prompt_rows(&self, plain_screen: &str) -> Vec<(usize, String)> {
        self.transcript_view(plain_screen)
            .lines()
            .enumerate()
            .filter_map(|(row, line)| {
                let rest = line
                    .strip_prefix("› ")
                    .or_else(|| line.strip_prefix("›\u{00a0}"))?;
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
        if let Some(res) = navigate_backtrack(pane, req, query, cancel) {
            return res;
        }
        navigate_by_scroll(self, pane, req, query, cancel)
    }

    fn return_to_latest(&self, pane: &PaneSession<'_>, _cancel: &AtomicBool) {
        close_modes(pane);
        thread::sleep(Duration::from_millis(60));
    }
}
