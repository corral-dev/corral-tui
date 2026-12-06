//! Universal normal-buffer (`alternate_on == 0`) tmux scrollback prompt matcher.
//!
//! Handles CJK wide-glyph display widths, soft-wrap reconciliation between raw and `-J`
//! captures, and `(occurrence, total)` disambiguation preferring prompt-marker rows over
//! quoted assistant prose. Covers Cursor and any normal-buffer CLI without per-runtime hacks.

use std::sync::atomic::{AtomicBool, Ordering};
use unicode_width::UnicodeWidthChar;

use super::pane::{CaptureMode, PaneSession};
use super::{PromptJumpRequest, PromptJumpResult};

/// One physical terminal text row for normalized prompt-location matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalTextLine<'a> {
    pub text: &'a str,
    pub wrapped: bool,
}

/// Physical code-point coordinates of one normalized prompt occurrence (end-exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTextMatch {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
}

/// Collapses Unicode whitespace runs to a single ASCII space and trims both ends.
pub fn normalize_whitespace_query(prompt: &str) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut pending_space = false;
    for ch in prompt.chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

/// Finds every exact normalized occurrence of `prompt` in `lines` in stable physical order.
/// Soft-wrapped lines (`wrapped == true`) join directly without inserting whitespace; hard-broken
/// lines insert a whitespace separator; all Unicode whitespace runs collapse to one ASCII space.
pub fn find_prompt_candidates(
    lines: &[TerminalTextLine<'_>],
    prompt: &str,
) -> Vec<PromptTextMatch> {
    let query = normalize_whitespace_query(prompt);
    if query.is_empty() || lines.is_empty() {
        return Vec::new();
    }

    let mut projection = String::new();
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut ends: Vec<(usize, usize)> = vec![(0, 0)];

    let mut run_start: Option<(usize, usize)> = None;
    let mut run_end: Option<(usize, usize)> = None;

    let push_ws = |run_start: &mut Option<(usize, usize)>,
                   run_end: &mut Option<(usize, usize)>,
                   s: (usize, usize),
                   e: (usize, usize)| {
        if run_start.is_none() {
            *run_start = Some(s);
        }
        *run_end = Some(e);
    };

    let flush_ws = |projection: &mut String,
                    starts: &mut Vec<(usize, usize)>,
                    ends: &mut Vec<(usize, usize)>,
                    run_start: &mut Option<(usize, usize)>,
                    run_end: &mut Option<(usize, usize)>| {
        if let (Some(rs), Some(re)) = (*run_start, *run_end) {
            let byte_pos = projection.len();
            projection.push(' ');
            starts.resize(byte_pos + 1, rs);
            ends.resize(byte_pos + 2, re);
            *run_start = None;
            *run_end = None;
        }
    };

    let mut prev_char_len = 0usize;
    for (line_idx, line) in lines.iter().enumerate() {
        if line_idx > 0 && !line.wrapped {
            push_ws(
                &mut run_start,
                &mut run_end,
                (line_idx - 1, prev_char_len),
                (line_idx, 0),
            );
        }
        let mut char_col = 0usize;
        for ch in line.text.chars() {
            if ch.is_whitespace() {
                push_ws(
                    &mut run_start,
                    &mut run_end,
                    (line_idx, char_col),
                    (line_idx, char_col + 1),
                );
            } else {
                flush_ws(
                    &mut projection,
                    &mut starts,
                    &mut ends,
                    &mut run_start,
                    &mut run_end,
                );
                let byte_pos = projection.len();
                let ch_len = ch.len_utf8();
                projection.push(ch);
                starts.resize(byte_pos + ch_len, (line_idx, char_col));
                ends.resize(byte_pos + ch_len + 1, (line_idx, char_col + 1));
            }
            char_col += 1;
        }
        prev_char_len = char_col;
    }
    flush_ws(
        &mut projection,
        &mut starts,
        &mut ends,
        &mut run_start,
        &mut run_end,
    );

    let mut matches = Vec::new();
    let mut search_from = 0usize;
    let first_char_bytes = query.chars().next().map_or(1, char::len_utf8);
    while search_from <= projection.len() {
        let Some(rel) = projection[search_from..].find(&query) else {
            break;
        };
        let abs_start = search_from + rel;
        let abs_end = abs_start + query.len();
        let (start_line, start_column) = starts[abs_start];
        let (end_line, end_column) = ends[abs_end];
        matches.push(PromptTextMatch {
            start_line,
            start_column,
            end_line,
            end_column,
        });
        search_from = abs_start + first_char_bytes;
    }
    matches
}

/// Reconciles tmux physical rows (`capture-pane -p -S -`) with joined logical rows
/// (`capture-pane -p -J -S -`) at `cols` terminal width to determine `wrapped` flags.
pub fn reconcile_wrapped_lines<'a>(
    raw_lines: &'a [&'a str],
    joined_lines: &[&str],
    cols: usize,
) -> Vec<TerminalTextLine<'a>> {
    if cols == 0 || joined_lines.is_empty() {
        return raw_lines
            .iter()
            .map(|&text| TerminalTextLine {
                text,
                wrapped: false,
            })
            .collect();
    }

    let mut wrapped_flags = Vec::with_capacity(raw_lines.len());
    for logical in joined_lines {
        let mut width = 0usize;
        let mut is_wrapped = false;
        for ch in logical.chars() {
            let cw = ch.width().unwrap_or(0);
            if width + cw > cols && width > 0 {
                wrapped_flags.push(is_wrapped);
                is_wrapped = true;
                width = 0;
            }
            width += cw;
        }
        wrapped_flags.push(is_wrapped);
    }

    if wrapped_flags.len() == raw_lines.len() {
        raw_lines
            .iter()
            .zip(wrapped_flags)
            .map(|(&text, wrapped)| TerminalTextLine { text, wrapped })
            .collect()
    } else {
        raw_lines
            .iter()
            .enumerate()
            .map(|(i, &text)| TerminalTextLine {
                text,
                wrapped: wrapped_flags.get(i).copied().unwrap_or(false),
            })
            .collect()
    }
}

fn line_has_prompt_marker(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("❯ ") || t.starts_with("› ") || t.starts_with("> ")
}

/// Picks the target physical line index respecting `(occurrence, total)` duplicate counts.
/// Prefers prompt-marker lines when assistant output quotes the same prompt text.
pub fn select_prompt_line_with_occurrence(
    lines: &[TerminalTextLine<'_>],
    prompt: &str,
    occurrence: usize,
    total: usize,
) -> Option<usize> {
    if total == 0 || occurrence >= total {
        return None;
    }
    let candidates = find_prompt_candidates(lines, prompt);
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == total {
        return Some(candidates[occurrence].start_line);
    }
    let marker_only: Vec<&PromptTextMatch> = candidates
        .iter()
        .filter(|m| {
            let mut row = m.start_line;
            while row > 0 && lines[row].wrapped {
                row -= 1;
            }
            lines
                .get(row)
                .is_some_and(|l| line_has_prompt_marker(l.text))
        })
        .collect();
    if marker_only.len() == total {
        return Some(marker_only[occurrence].start_line);
    }
    if total == 1 {
        if marker_only.len() == 1 {
            return Some(marker_only[0].start_line);
        }
        return candidates.last().map(|m| m.start_line);
    }
    None
}

/// Locates `req` inside a normal-buffer tmux scrollback (`alternate_on == 0`).
pub fn jump_in_scrollback(
    pane: &PaneSession<'_>,
    req: &PromptJumpRequest<'_>,
    query: &str,
    history_size: usize,
    pane_width: u16,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    let Some(raw) = pane.capture_raw(CaptureMode::HistoryRaw) else {
        return PromptJumpResult::Failed("capture_failed".into());
    };
    let joined = pane
        .capture_raw(CaptureMode::HistoryJoined)
        .unwrap_or_else(|| raw.clone());
    if cancel.load(Ordering::Relaxed) {
        return PromptJumpResult::Failed("cancelled".into());
    }

    let raw_lines: Vec<&str> = raw.lines().collect();
    let joined_lines: Vec<&str> = joined.lines().collect();
    let wrapped_lines = reconcile_wrapped_lines(&raw_lines, &joined_lines, pane_width as usize);

    let line_idx =
        select_prompt_line_with_occurrence(&wrapped_lines, query, req.occurrence, req.total)
            .or_else(|| {
                if req.total == 1 {
                    let first = req
                        .prompt_text
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())?;
                    select_prompt_line_with_occurrence(&wrapped_lines, first, 0, 1)
                } else {
                    None
                }
            });

    let Some(match_idx) = line_idx else {
        return PromptJumpResult::NotInTerminal;
    };
    let history_offset = history_size.saturating_sub(match_idx);
    pane.capture_final(history_offset)
}
