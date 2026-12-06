//! Shared terminal prompt-navigation engine for both `corral-tui` and `corral-remote`.
//!
//! Handles:
//! - Normal-buffer tmux scrollback matching (soft-wrap reconciliation, CJK display width,
//!   occurrence/total disambiguation).
//! - Fullscreen alternate-screen navigation across all supported runtimes:
//!   - **Antigravity (`agy`)**, **Claude Code**, and **Codex scroll fallback**: column-0 prompt
//!     row extraction, monotonic ordinal layout with bound narrowing for repeated prompts,
//!     paced `PPage`/`NPage` galloping search, and strict `land()` top-edge alignment (pinned
//!     header click at `(col 3, row 1)` / `(col 2, row 1)` + `PageDown` / single SGR wheel
//!     ticks `64`/`65`).
//!   - **Pi (`pi`)**: SGR column-0 shaded-block extraction (`userMessageBg` tracked across lines
//!     from `capture-pane -p -e`), native `Ctrl+Home`/`Ctrl+End`/`Ctrl+Up`/`Ctrl+Down`
//!     (`scrollToPrompt` OSC 133;A boundaries) with direct row-0/1 landing, plus styled-block
//!     `PPage`/`NPage` + SGR wheel fallback.
//!   - **Codex backtrack browsing** (`C-Home` -> `Escape` -> `Escape` -> `Left × steps` -> `q`)
//!     when idle with an empty composer.
//!   - **OpenCode Timeline** (`C-g` -> `C-p` -> `"Jump to message"` -> `Enter` -> `Home` ->
//!     `Down × steps` -> `Escape`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::{
    capture_pane, get_or_open_channel, tmux_cmd_for_socket, tmux_quote, tmux_socket_name, PaneState,
};

fn socket_cmd(tmux_name: &str) -> std::process::Command {
    let sock = corral_core::paths::socket_for_session_name(tmux_name);
    tmux_cmd_for_socket(&sock)
}

fn pooled_channel(tmux_name: &str) -> Option<std::sync::Arc<crate::ControlChannel>> {
    let sock = corral_core::paths::socket_for_session_name(tmux_name);
    if sock == tmux_socket_name() {
        get_or_open_channel(tmux_name)
    } else {
        None
    }
}

fn acquire_pane_input_lock(tmux_name: &str) -> Option<seshctl_core::terminal::PaneInputLockGuard> {
    if tmux_name.is_empty() || tmux_name == "__demo_live__" {
        return None;
    }
    corral_core::control::bound_asc_backend(tmux_name)
        .acquire_pane_lock(tmux_name)
        .ok()
}

/// Queries live `(alternate_on, history_size, pane_width, pane_height)` for a hosted pane.
pub fn query_pane_nav_info(tmux_name: &str) -> Option<(bool, usize, u16, u16)> {
    let fmt = "#{alternate_on}\t#{history_size}\t#{pane_width}\t#{pane_height}";
    let raw = if let Some(ch) = pooled_channel(tmux_name) {
        ch.request(
            &format!("display-message -t {} -p \"{fmt}\"", tmux_quote(tmux_name)),
            Duration::from_millis(400),
        )
        .ok()
    } else {
        None
    }
    .or_else(|| {
        let out = socket_cmd(tmux_name)
            .args(["display-message", "-t", tmux_name, "-p", fmt])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    let mut parts = raw.trim().split('\t');
    let alt = parts.next()? == "1";
    let hist = parts.next()?.parse().ok()?;
    let width = parts.next()?.parse().ok()?;
    let height = parts.next()?.parse().ok()?;
    Some((alt, hist, width, height))
}

/// Convenience helper returning just the current live pane height.
pub fn query_pane_height(tmux_name: &str) -> Option<u16> {
    query_pane_nav_info(tmux_name).map(|(_, _, _, h)| h)
}

#[derive(Clone, Copy)]
enum PlainCaptureMode {
    Visible,
    VisibleStyled,
    HistoryRaw,
    HistoryJoined,
}

fn capture_plain_screen_mode(tmux_name: &str, args_mode: PlainCaptureMode) -> Option<String> {
    let cmd = match args_mode {
        PlainCaptureMode::Visible => format!("capture-pane -t {} -p", tmux_quote(tmux_name)),
        PlainCaptureMode::VisibleStyled => {
            format!("capture-pane -t {} -p -e", tmux_quote(tmux_name))
        }
        PlainCaptureMode::HistoryRaw => {
            format!("capture-pane -t {} -p -S -", tmux_quote(tmux_name))
        }
        PlainCaptureMode::HistoryJoined => {
            format!("capture-pane -t {} -p -J -S -", tmux_quote(tmux_name))
        }
    };
    if let Some(ch) = pooled_channel(tmux_name) {
        if let Ok(s) = ch.request(&cmd, Duration::from_millis(600)) {
            return Some(s);
        }
    }
    let mut args = vec!["capture-pane", "-t", tmux_name, "-p"];
    match args_mode {
        PlainCaptureMode::Visible => {}
        PlainCaptureMode::VisibleStyled => args.push("-e"),
        PlainCaptureMode::HistoryRaw => {
            args.push("-S");
            args.push("-");
        }
        PlainCaptureMode::HistoryJoined => {
            args.push("-J");
            args.push("-S");
            args.push("-");
        }
    }
    let out = socket_cmd(tmux_name).args(&args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn capture_plain_screen(tmux_name: &str, full_history_joined: bool) -> Option<String> {
    capture_plain_screen_mode(
        tmux_name,
        if full_history_joined {
            PlainCaptureMode::HistoryJoined
        } else {
            PlainCaptureMode::Visible
        },
    )
}

fn send_key_name(tmux_name: &str, key_name: &str) {
    let _lock = acquire_pane_input_lock(tmux_name);
    if let Some(ch) = pooled_channel(tmux_name) {
        if ch.command(&format!(
            "send-keys -t {} {key_name}",
            tmux_quote(tmux_name)
        )) {
            return;
        }
    }
    let _ = socket_cmd(tmux_name)
        .args(["send-keys", "-t", tmux_name, key_name])
        .output();
}

fn send_key_burst(tmux_name: &str, key_name: &str, count: usize) {
    if count == 0 {
        return;
    }
    let _lock = acquire_pane_input_lock(tmux_name);
    let repeated = vec![key_name; count].join(" ");
    if let Some(ch) = pooled_channel(tmux_name) {
        if ch.command(&format!(
            "send-keys -t {} {repeated}",
            tmux_quote(tmux_name)
        )) {
            return;
        }
    }
    let mut args = vec!["send-keys", "-t", tmux_name];
    for _ in 0..count {
        args.push(key_name);
    }
    let _ = socket_cmd(tmux_name).args(&args).output();
}

fn send_literal_bytes(tmux_name: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    let _lock = acquire_pane_input_lock(tmux_name);
    if let Some(ch) = pooled_channel(tmux_name) {
        let target = tmux_quote(tmux_name);
        let mut ok = true;
        for chunk in text.as_bytes().chunks(256) {
            let mut cmd = String::with_capacity(20 + target.len() + chunk.len() * 3);
            let _ = write!(cmd, "send-keys -t {target} -H");
            for b in chunk {
                let _ = write!(cmd, " {b:02x}");
            }
            if !ch.command(&cmd) {
                ok = false;
                break;
            }
        }
        if ok {
            return;
        }
    }
    for chunk in text.as_bytes().chunks(256) {
        let mut args: Vec<String> = vec![
            "send-keys".into(),
            "-t".into(),
            tmux_name.into(),
            "-H".into(),
        ];
        for b in chunk {
            args.push(format!("{b:02x}"));
        }
        let _ = socket_cmd(tmux_name).args(&args).output();
    }
}

fn send_literal_burst(tmux_name: &str, seq: &str, count: usize) {
    if count == 0 || seq.is_empty() {
        return;
    }
    let repeated = seq.repeat(count);
    send_literal_bytes(tmux_name, &repeated);
}

fn is_horizontal_divider(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 10 && t.chars().all(|c| c == '─')
}

fn transcript_cut_index(runtime: &str, plain_lines: &[&str]) -> Option<usize> {
    match runtime {
        "claude" | "antigravity" | "pi" => {
            let seps: Vec<usize> = plain_lines
                .iter()
                .enumerate()
                .filter_map(|(i, l)| is_horizontal_divider(l).then_some(i))
                .collect();
            if runtime != "pi" {
                // When an extra bottom status/swarm bar adds a 3rd horizontal divider below
                // the composer, prefer the divider directly above the bottom-most composer row
                // (`>` / `❯`) that sits between two horizontal dividers.
                let composer_top_sep = seps.windows(2).rev().find_map(|pair| {
                    let (top, bot) = (pair[0], pair[1]);
                    let has_prompt_input = plain_lines[top + 1..bot].iter().any(|l| {
                        let t = l.trim_start();
                        t.starts_with('>') || t.starts_with('❯')
                    });
                    has_prompt_input.then_some(top)
                });
                if composer_top_sep.is_some() {
                    return composer_top_sep;
                }
            }
            (seps.len() >= 2).then(|| seps[seps.len() - 2])
        }
        "codex" => plain_lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.trim_start().starts_with('›').then_some(i))
            .next_back(),
        _ => None,
    }
}

/// Strips composer and footer chrome from a captured plain screen, leaving only the transcript area.
pub fn transcript_only_view(runtime: &str, screen: &str) -> String {
    let lines: Vec<&str> = screen.lines().collect();
    match transcript_cut_index(runtime, &lines) {
        Some(idx) => lines[..idx].join("\n"),
        None => screen.to_string(),
    }
}

fn transcript_line_count(runtime: &str, plain_screen: &str) -> usize {
    let lines: Vec<&str> = plain_screen.lines().collect();
    transcript_cut_index(runtime, &lines).unwrap_or(lines.len())
}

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

fn compact_no_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn strip_ellipsis_suffix(s: &str) -> &str {
    s.trim_end_matches('…')
        .strip_suffix("...")
        .unwrap_or_else(|| s.trim_end_matches('…'))
}

fn strip_pi_scrollbar_tail(line: &str) -> &str {
    line.trim_end().trim_end_matches(['│', '┃']).trim_end()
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

fn strip_ansi_sequences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            } else if i + 1 < bytes.len()
                && matches!(bytes[i + 1], b']' | b'P' | b'X' | b'^' | b'_')
            {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            } else {
                i += 2.min(bytes.len() - i);
                continue;
            }
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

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
    if row + 1 < plain_rows.len() && !plain_rows[row + 1].trim().is_empty() {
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

fn opencode_has_open_dialog(plain_screen: &str) -> bool {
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
    has_composer && !opencode_has_open_dialog(plain_screen)
}

/// Recognizes native startup banner at the top of the transcript area (ignoring tool-output quotes).
pub fn at_conversation_top(runtime: &str, plain_screen: &str) -> bool {
    let view = transcript_only_view(runtime, plain_screen);
    let top_lines: Vec<&str> = view.lines().take(6).collect();
    match runtime {
        "codex" => top_lines
            .iter()
            .any(|l| l.trim_start().starts_with(">_ OpenAI Codex (v")),
        "antigravity" => top_lines.iter().any(|l| l.contains("Antigravity CLI ")),
        "claude" => top_lines.iter().any(|l| {
            let t = l.trim_start_matches([' ', '╭', '─']);
            t.starts_with("Claude Code v")
        }),
        "pi" => top_lines.iter().any(|l| {
            let t = l.trim_start();
            t.starts_with("pi v") || t.contains("pi-coding-agent")
        }),
        _ => false,
    }
}

/// Extracts `(row_index, normalized_compact_text)` for column-0 prompt marker rows in a
/// fullscreen transcript (`claude`, `codex`, `antigravity`).
///
/// Matches strictly at column 0 (`line.starts_with(marker)`) so indented markdown blockquotes
/// inside assistant replies (`  > ...`) are never mistaken for user prompts. Strips both
/// Unicode `…` and ASCII `...` truncation suffixes used on pinned headers.
pub fn extract_prompt_rows(runtime: &str, plain_screen: &str) -> Vec<(usize, String)> {
    let marker = match runtime {
        "claude" => "❯ ",
        "codex" => "› ",
        "antigravity" => "> ",
        _ => return Vec::new(),
    };
    transcript_only_view(runtime, plain_screen)
        .lines()
        .enumerate()
        .filter_map(|(row, line)| {
            let rest = line.strip_prefix(marker)?;
            let compact = compact_no_ws(strip_ellipsis_suffix(rest.trim_end()));
            (!compact.is_empty()).then_some((row, compact))
        })
        .collect()
}

/// One visible shaded user-message block extracted from a styled Pi screen (`capture-pane -p -e`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiPromptBlock {
    /// First row of the shaded block (typically the top padding row).
    pub start_row: usize,
    /// First row containing non-empty prompt text inside the shaded block.
    pub text_row: usize,
    /// Last row of the shaded block (inclusive).
    pub end_row: usize,
    /// Whitespace-free joined text of all text lines in the block.
    pub compact_text: String,
}

fn update_sgr_bg(sgr_body: &str, active_bg: &mut Option<String>) {
    if sgr_body.is_empty() {
        *active_bg = None;
        return;
    }
    let mut parts = sgr_body.split(';').peekable();
    while let Some(tok) = parts.next() {
        let p: u32 = if tok.is_empty() {
            0
        } else {
            tok.parse().unwrap_or(u32::MAX)
        };
        match p {
            0 | 49 => *active_bg = None,
            40..=47 | 100..=107 => *active_bg = Some(p.to_string()),
            38 => {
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
            48 => {
                if let Some(&mode) = parts.peek() {
                    if mode == "5" {
                        let _ = parts.next();
                        if let Some(n) = parts.next() {
                            *active_bg = Some(format!("5;{n}"));
                        }
                    } else if mode == "2" {
                        let _ = parts.next();
                        let r = parts.next().unwrap_or("0");
                        let g = parts.next().unwrap_or("0");
                        let b = parts.next().unwrap_or("0");
                        *active_bg = Some(format!("2;{r};{g};{b}"));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Extracts visible user-prompt blocks from a styled Pi screen (`capture-pane -p -e`).
///
/// Pi (`UserMessageComponent`) renders every user message with a full-width `userMessageBg`
/// background starting at column 0 (1-row blank top padding, 1-space left-padded text lines,
/// 1-row blank bottom padding). `tmux capture-pane -e` omits redundant `\x1b[48;...` codes on
/// continuation lines when the background color carries over across rows, so this parser tracks
/// SGR background state across lines while ignoring indented diff backgrounds (`\x1b[49m     \x1b[48;...`)
/// and mid-line overlay badges (`↓ Jump to latest message`).
pub fn extract_pi_prompt_blocks(styled_screen: &str) -> Vec<PiPromptBlock> {
    let styled_lines: Vec<&str> = styled_screen.lines().collect();
    let plain_owned: Vec<String> = styled_lines
        .iter()
        .map(|l| strip_ansi_sequences(l))
        .collect();
    let plain_refs: Vec<&str> = plain_owned.iter().map(String::as_str).collect();
    let cut = transcript_cut_index("pi", &plain_refs).unwrap_or(styled_lines.len());

    let mut active_bg: Option<String> = None;
    let mut row_bgs: Vec<(usize, Option<String>, String)> = Vec::with_capacity(cut);

    for (row, &styled_line) in styled_lines[..cut].iter().enumerate() {
        let bytes = styled_line.as_bytes();
        let mut i = 0usize;
        let mut col0_bg: Option<Option<String>> = None;

        while i < bytes.len() {
            if bytes[i] == 0x1b {
                if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                    let start = i + 2;
                    let mut j = start;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'm' {
                        update_sgr_bg(&styled_line[start..j], &mut active_bg);
                    }
                    i = (j + 1).min(bytes.len());
                    continue;
                } else if i + 1 < bytes.len()
                    && matches!(bytes[i + 1], b']' | b'P' | b'X' | b'^' | b'_')
                {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                } else {
                    i += 2.min(bytes.len() - i);
                    continue;
                }
            }
            // First visible cell (column 0) determines whether this row has column-0 background.
            if col0_bg.is_none() {
                col0_bg = Some(active_bg.clone());
            }
            if let Some(ch) = styled_line[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        // A pure top/bottom padding row with trailing spaces trimmed by tmux has no visible chars
        // after its `\x1b[48;...` escape, so fall back to the line's final `active_bg`.
        let effective_bg = col0_bg.unwrap_or_else(|| active_bg.clone());
        let cleaned = strip_pi_scrollbar_tail(&plain_owned[row]).to_string();
        row_bgs.push((row, effective_bg, cleaned));
    }

    let mut blocks = Vec::new();
    let mut idx = 0usize;
    while idx < row_bgs.len() {
        let Some(ref bg) = row_bgs[idx].1 else {
            idx += 1;
            continue;
        };
        let start_row = row_bgs[idx].0;
        let bg_key = bg.clone();
        let mut end_row = start_row;
        let mut first_text_row: Option<usize> = None;
        let mut text_parts: Vec<String> = Vec::new();

        while idx < row_bgs.len() && row_bgs[idx].1.as_deref() == Some(bg_key.as_str()) {
            let (r, _, ref cleaned) = row_bgs[idx];
            end_row = r;
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() && !trimmed.contains("Jump to latest message") {
                if first_text_row.is_none() {
                    first_text_row = Some(r);
                }
                text_parts.push(trimmed.to_string());
            }
            idx += 1;
        }

        if let Some(t_row) = first_text_row {
            let joined = text_parts.join(" ");
            let compact = compact_no_ws(strip_ellipsis_suffix(&joined));
            if !compact.is_empty() {
                blocks.push(PiPromptBlock {
                    start_row,
                    text_row: t_row,
                    end_row,
                    compact_text: compact,
                });
            }
        }
    }
    blocks
}

/// Returns `true` when row 0 of an Antigravity screen is the pinned prompt header
/// (`> <prompt>` directly above a full-width `─` horizontal separator on row 1).
fn is_antigravity_pinned_header(plain_screen: &str) -> bool {
    let view = transcript_only_view("antigravity", plain_screen);
    let mut lines = view.lines();
    let Some(r0) = lines.next() else {
        return false;
    };
    let Some(r1) = lines.next() else {
        return false;
    };
    r0.starts_with("> ") && is_horizontal_divider(r1)
}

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

fn await_screen_change<F>(
    tmux_name: &str,
    timeout: Duration,
    cancel: &AtomicBool,
    pred: F,
) -> Result<String, PromptJumpResult>
where
    F: Fn(&str) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err(PromptJumpResult::Failed("cancelled".into()));
        }
        if let Some(screen) = capture_plain_screen(tmux_name, false) {
            if pred(&screen) {
                return Ok(screen);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(PromptJumpResult::Failed("screen_timeout".into()))
}

fn await_screen_settled_timed(
    tmux_name: &str,
    runtime: &str,
    before: Option<&str>,
    change_wait: Duration,
    quiet_window: Duration,
    cancel: &AtomicBool,
) -> Result<String, PromptJumpResult> {
    let mut screen = if let Some(prev) = before {
        let prev_view = transcript_only_view(runtime, prev);
        match await_screen_change(tmux_name, change_wait, cancel, |s| {
            transcript_only_view(runtime, s) != prev_view
        }) {
            Ok(s) => s,
            Err(PromptJumpResult::Failed(r)) if r == "cancelled" => {
                return Err(PromptJumpResult::Failed(r));
            }
            Err(_) => {
                return capture_plain_screen(tmux_name, false)
                    .ok_or_else(|| PromptJumpResult::Failed("capture_failed".into()));
            }
        }
    } else {
        capture_plain_screen(tmux_name, false)
            .ok_or_else(|| PromptJumpResult::Failed("capture_failed".into()))?
    };

    let mut view = transcript_only_view(runtime, &screen);
    let mut quiet_since = Instant::now();
    let max_deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < max_deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err(PromptJumpResult::Failed("cancelled".into()));
        }
        if quiet_since.elapsed() >= quiet_window {
            return Ok(screen);
        }
        thread::sleep(Duration::from_millis(20));
        if let Some(cur) = capture_plain_screen(tmux_name, false) {
            let cur_view = transcript_only_view(runtime, &cur);
            if cur_view != view {
                screen = cur;
                view = cur_view;
                quiet_since = Instant::now();
            }
        }
    }
    Ok(screen)
}

fn await_screen_settled(
    tmux_name: &str,
    runtime: &str,
    before: Option<&str>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, PromptJumpResult> {
    await_screen_settled_timed(
        tmux_name,
        runtime,
        before,
        timeout,
        Duration::from_millis(90),
        cancel,
    )
}

fn await_styled_screen_settled(
    tmux_name: &str,
    runtime: &str,
    before_plain: Option<&str>,
    change_wait: Duration,
    quiet_window: Duration,
    cancel: &AtomicBool,
) -> Result<(String, String), PromptJumpResult> {
    let deadline = Instant::now() + change_wait;
    let prev_view = before_plain.map(|p| transcript_only_view(runtime, p));
    let mut styled = capture_plain_screen_mode(tmux_name, PlainCaptureMode::VisibleStyled)
        .ok_or_else(|| PromptJumpResult::Failed("capture_failed".into()))?;
    let mut plain = strip_ansi_sequences(&styled);

    if let Some(ref pv) = prev_view {
        let mut changed = transcript_only_view(runtime, &plain) != *pv;
        while !changed && Instant::now() < deadline {
            if cancel.load(Ordering::Relaxed) {
                return Err(PromptJumpResult::Failed("cancelled".into()));
            }
            thread::sleep(Duration::from_millis(18));
            if let Some(s) = capture_plain_screen_mode(tmux_name, PlainCaptureMode::VisibleStyled) {
                let p = strip_ansi_sequences(&s);
                if transcript_only_view(runtime, &p) != *pv {
                    styled = s;
                    plain = p;
                    changed = true;
                }
            }
        }
        if !changed {
            return Ok((styled, plain));
        }
    }

    let mut view = transcript_only_view(runtime, &plain);
    let mut quiet_since = Instant::now();
    let max_deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < max_deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err(PromptJumpResult::Failed("cancelled".into()));
        }
        if quiet_since.elapsed() >= quiet_window {
            break;
        }
        thread::sleep(Duration::from_millis(18));
        if let Some(s) = capture_plain_screen_mode(tmux_name, PlainCaptureMode::VisibleStyled) {
            let p = strip_ansi_sequences(&s);
            let cur_view = transcript_only_view(runtime, &p);
            if cur_view != view {
                styled = s;
                plain = p;
                view = cur_view;
                quiet_since = Instant::now();
            }
        }
    }
    Ok((styled, plain))
}

/// Checks whether the target prompt text appears in the visible transcript area,
/// handling both normal whitespace-collapsed matching and whitespace-free matching
/// across indented wrapped continuation lines (used by Codex backtrack & OpenCode timeline).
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
    if prefix.chars().count() >= 4 && compact_v.contains(&prefix) {
        return true;
    }
    false
}

fn codex_footer_line(screen: &str) -> &str {
    screen
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
}

fn codex_close_modes(tmux_name: &str) {
    let deadline = Instant::now() + Duration::from_millis(1200);
    let mut last = String::new();
    let mut stable = 0usize;
    while Instant::now() < deadline {
        let screen = capture_plain_screen(tmux_name, false).unwrap_or_default();
        let footer = codex_footer_line(&screen);
        if footer.contains("Browsing") || codex_in_find_mode(&screen) {
            send_key_name(tmux_name, "Escape");
            last.clear();
            stable = 0;
        } else if footer.contains("esc again") {
            send_key_name(tmux_name, "C-End");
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
        thread::sleep(Duration::from_millis(35));
    }
    send_key_name(tmux_name, "C-End");
}

fn navigate_codex_backtrack(
    req: &PromptJumpRequest<'_>,
    query: &str,
    cancel: &AtomicBool,
) -> Option<PromptJumpResult> {
    if !req.allow_escape {
        return None;
    }
    let styled = capture_plain_screen_mode(req.tmux_name, PlainCaptureMode::VisibleStyled)?;
    if !codex_backtrack_ready(&styled) {
        return None;
    }
    if cancel.load(Ordering::Relaxed) {
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    send_key_name(req.tmux_name, "C-Home");
    let _ = await_screen_change(req.tmux_name, Duration::from_millis(1500), cancel, |s| {
        let f = codex_footer_line(s);
        !s.contains("Earlier messages") && !f.contains("Loading")
    });
    if cancel.load(Ordering::Relaxed) {
        codex_close_modes(req.tmux_name);
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    send_key_name(req.tmux_name, "Escape");
    if let Err(e) = await_screen_change(req.tmux_name, Duration::from_millis(800), cancel, |s| {
        codex_footer_line(s).contains("esc again")
    }) {
        codex_close_modes(req.tmux_name);
        return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled").then_some(e);
    }

    send_key_name(req.tmux_name, "Escape");
    if let Err(e) = await_screen_change(req.tmux_name, Duration::from_millis(1200), cancel, |s| {
        codex_footer_line(s).contains("Browsing")
    }) {
        codex_close_modes(req.tmux_name);
        return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled").then_some(e);
    }

    let mut landed = false;
    if let (Some(ord), Some(total_prompts)) = (req.prompt_ordinal, req.prompt_count) {
        if ord < total_prompts {
            let steps = (total_prompts - 1).saturating_sub(ord);
            let mut remaining = steps;
            while remaining > 0 {
                if cancel.load(Ordering::Relaxed) {
                    codex_close_modes(req.tmux_name);
                    return Some(PromptJumpResult::Failed("cancelled".into()));
                }
                let chunk = remaining.min(32);
                send_key_burst(req.tmux_name, "Left", chunk);
                remaining -= chunk;
                thread::sleep(Duration::from_millis(35));
            }
            if let Ok(screen) = await_screen_settled(
                req.tmux_name,
                "codex",
                None,
                Duration::from_millis(1200),
                cancel,
            ) {
                landed = screen_matches_prompt("codex", &screen, query);
            }
        }
    } else {
        for _ in 0..64 {
            if cancel.load(Ordering::Relaxed) {
                codex_close_modes(req.tmux_name);
                return Some(PromptJumpResult::Failed("cancelled".into()));
            }
            let before = capture_plain_screen(req.tmux_name, false);
            send_key_name(req.tmux_name, "Left");
            if let Ok(screen) = await_screen_settled(
                req.tmux_name,
                "codex",
                before.as_deref(),
                Duration::from_millis(600),
                cancel,
            ) {
                if screen_matches_prompt("codex", &screen, query) {
                    landed = true;
                    break;
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        codex_close_modes(req.tmux_name);
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    if landed {
        send_key_name(req.tmux_name, "q");
        let _ = await_screen_change(req.tmux_name, Duration::from_millis(1000), cancel, |s| {
            !codex_footer_line(s).contains("Browsing")
        });
        let _ = await_screen_settled(
            req.tmux_name,
            "codex",
            None,
            Duration::from_millis(400),
            cancel,
        );
        if let Some((raw_ansi, state)) = capture_pane(req.tmux_name, 0, req.pane_height) {
            return Some(PromptJumpResult::Found {
                history_offset: 0,
                raw_ansi,
                state,
            });
        }
        return Some(PromptJumpResult::Failed("capture_failed".into()));
    }

    codex_close_modes(req.tmux_name);
    None
}

fn navigate_opencode_timeline(
    req: &PromptJumpRequest<'_>,
    query: &str,
    cancel: &AtomicBool,
) -> Option<PromptJumpResult> {
    let initial = capture_plain_screen(req.tmux_name, false)?;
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

    let close_dialog = |tmux_name: &str| {
        if let Some(s) = capture_plain_screen(tmux_name, false) {
            if opencode_has_open_dialog(&s) {
                send_key_name(tmux_name, "Escape");
            }
        }
    };

    send_key_name(req.tmux_name, "C-g");
    thread::sleep(Duration::from_millis(120));
    if cancel.load(Ordering::Relaxed) {
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }

    send_key_name(req.tmux_name, "C-p");
    if let Err(e) = await_screen_change(req.tmux_name, Duration::from_millis(2500), cancel, |s| {
        s.contains("Commands") && s.contains("esc") && s.contains("Search")
    }) {
        close_dialog(req.tmux_name);
        return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled").then_some(e);
    }

    if cancel.load(Ordering::Relaxed) {
        close_dialog(req.tmux_name);
        return Some(PromptJumpResult::Failed("cancelled".into()));
    }
    send_literal_bytes(req.tmux_name, "Jump to message");
    if let Err(e) = await_screen_change(req.tmux_name, Duration::from_millis(2000), cancel, |s| {
        s.contains("Jump to message") && s.contains("Session")
    }) {
        close_dialog(req.tmux_name);
        return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled").then_some(e);
    }

    send_key_name(req.tmux_name, "Enter");
    if let Err(e) = await_screen_change(req.tmux_name, Duration::from_millis(2500), cancel, |s| {
        s.contains("Timeline") && s.contains("esc")
    }) {
        close_dialog(req.tmux_name);
        return matches!(e, PromptJumpResult::Failed(ref r) if r == "cancelled").then_some(e);
    }

    send_key_name(req.tmux_name, "Home");
    let _ = await_screen_settled(
        req.tmux_name,
        "opencode",
        None,
        Duration::from_millis(800),
        cancel,
    );

    let steps = (total_prompts - 1).saturating_sub(ord);
    let mut remaining = steps;
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            close_dialog(req.tmux_name);
            return Some(PromptJumpResult::Failed("cancelled".into()));
        }
        let chunk = remaining.min(32);
        send_key_burst(req.tmux_name, "Down", chunk);
        remaining -= chunk;
        thread::sleep(Duration::from_millis(35));
    }
    let _ = await_screen_settled(
        req.tmux_name,
        "opencode",
        None,
        Duration::from_millis(800),
        cancel,
    );

    send_key_name(req.tmux_name, "Escape");
    let screen =
        match await_screen_change(req.tmux_name, Duration::from_millis(2500), cancel, |s| {
            !opencode_has_open_dialog(s)
        }) {
            Ok(s) => s,
            Err(e) => {
                close_dialog(req.tmux_name);
                return Some(e);
            }
        };

    if screen_matches_prompt("opencode", &screen, query) {
        if let Some((raw_ansi, state)) = capture_pane(req.tmux_name, 0, req.pane_height) {
            return Some(PromptJumpResult::Found {
                history_offset: 0,
                raw_ansi,
                state,
            });
        }
        return Some(PromptJumpResult::Failed("capture_failed".into()));
    }
    Some(PromptJumpResult::NotInTerminal)
}

// ---------------------------------------------------------------------------
// Prompt cell matching & monotonic ordinal layout (shared across scroll + Pi)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct PromptSpec {
    compact: String,
    first_line_compact: String,
}

fn build_prompt_specs(prompt_texts: &[String]) -> Vec<PromptSpec> {
    prompt_texts
        .iter()
        .map(|p| {
            let first_line = p
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or(p.as_str());
            PromptSpec {
                compact: compact_no_ws(strip_ellipsis_suffix(p.trim_end())),
                first_line_compact: compact_no_ws(strip_ellipsis_suffix(first_line)),
            }
        })
        .collect()
}

fn matches_prompt_spec(cell: &str, spec: &PromptSpec) -> bool {
    if cell.is_empty() || spec.compact.is_empty() {
        return false;
    }
    let cell_chars = cell.chars().count();
    let want_chars = spec.compact.chars().count();
    cell == spec.compact
        || cell == spec.first_line_compact
        || (cell_chars >= 4 && spec.compact.starts_with(cell))
        || (want_chars >= 4 && cell.starts_with(&spec.compact))
        || (cell.starts_with('/') && cell.ends_with(&spec.compact))
}

#[derive(Clone, Debug)]
struct ScreenLayout {
    /// Owner prompt ordinal for the top of the viewport (`-1` when above prompt 0).
    owner: Option<isize>,
    /// Unambiguous mapping of `row -> prompt_ordinal` for visible prompt rows.
    /// Empty when multiple non-narrowed ordinal interpretations remain ambiguous.
    mapping: HashMap<usize, usize>,
    /// All candidate owner ordinals consistent with the visible prompt rows.
    options: Vec<isize>,
}

/// Computes monotonic ordinal layout for scroll-profile runtimes (`claude`, `codex`, `antigravity`),
/// where row 0 may hold a pinned header naming the prompt above the viewport.
///
/// `min_ord_bound` / `max_ord_bound` optionally narrow ambiguous repeated prompts when earlier
/// scroll positions already proved monotonic ordinal bounds on both sides.
fn compute_scroll_layout(
    runtime: &str,
    plain_screen: &str,
    specs: &[PromptSpec],
    near: isize,
    min_ord_bound: Option<isize>,
    max_ord_bound: Option<isize>,
) -> ScreenLayout {
    let rows = extract_prompt_rows(runtime, plain_screen);
    if specs.is_empty() {
        return ScreenLayout {
            owner: at_conversation_top(runtime, plain_screen).then_some(-1),
            mapping: HashMap::new(),
            options: Vec::new(),
        };
    }

    let known: Vec<(usize, String)> = rows
        .into_iter()
        .filter(|(_, cell)| specs.iter().any(|sp| matches_prompt_spec(cell, sp)))
        .collect();
    let below: Vec<&(usize, String)> = known.iter().filter(|(r, _)| *r > 0).collect();

    let follows = |start: usize| -> bool {
        below.iter().enumerate().all(|(k, (_, cell))| {
            start + k < specs.len() && matches_prompt_spec(cell, &specs[start + k])
        })
    };

    let mut options: Vec<isize> = Vec::new();
    let row0_is_known = known.first().is_some_and(|(r, _)| *r == 0);
    if row0_is_known {
        let top_cell = &known[0].1;
        for (h, spec) in specs.iter().enumerate() {
            if matches_prompt_spec(top_cell, spec) && follows(h + 1) {
                options.push(h as isize);
            }
        }
    }
    if options.is_empty() && !below.is_empty() {
        for v in 0..specs.len() {
            if follows(v) {
                options.push(v as isize - 1);
            }
        }
    }

    if options.is_empty() {
        return ScreenLayout {
            owner: at_conversation_top(runtime, plain_screen).then_some(-1),
            mapping: HashMap::new(),
            options,
        };
    }

    // Apply monotonic search bounds to narrow repeated prompts (e.g. multiple "继续").
    let narrowed: Vec<isize> = options
        .iter()
        .copied()
        .filter(|&o| {
            min_ord_bound.is_none_or(|lo| o >= lo) && max_ord_bound.is_none_or(|hi| o <= hi)
        })
        .collect();
    let effective = if narrowed.is_empty() {
        &options
    } else {
        &narrowed
    };

    let own = effective
        .iter()
        .copied()
        .min_by_key(|&o| (o - near).abs())
        .unwrap();

    let mut mapping = HashMap::new();
    if effective.len() == 1 {
        for (k, (r, _)) in below.iter().enumerate() {
            let ord = own + 1 + k as isize;
            if ord >= 0 && (ord as usize) < specs.len() {
                mapping.insert(*r, ord as usize);
            }
        }
        if row0_is_known && own >= 0 && (own as usize) < specs.len() {
            mapping.insert(0, own as usize);
        }
    }

    ScreenLayout {
        owner: Some(own),
        mapping,
        options: effective.clone(),
    }
}

/// Computes monotonic ordinal layout for Pi (`extract_pi_prompt_blocks`), where there is NO
/// pinned header at row 0 — every visible shaded block is a real prompt row in transcript order.
fn compute_pi_layout(
    blocks: &[PiPromptBlock],
    specs: &[PromptSpec],
    near: isize,
    min_ord_bound: Option<isize>,
    max_ord_bound: Option<isize>,
) -> ScreenLayout {
    if blocks.is_empty() || specs.is_empty() {
        return ScreenLayout {
            owner: None,
            mapping: HashMap::new(),
            options: Vec::new(),
        };
    }

    let known: Vec<&PiPromptBlock> = blocks
        .iter()
        .filter(|b| {
            specs
                .iter()
                .any(|sp| matches_prompt_spec(&b.compact_text, sp))
        })
        .collect();
    if known.is_empty() {
        return ScreenLayout {
            owner: None,
            mapping: HashMap::new(),
            options: Vec::new(),
        };
    }

    let mut options: Vec<isize> = Vec::new();
    for v in 0..specs.len() {
        let all_match = known.iter().enumerate().all(|(k, blk)| {
            v + k < specs.len() && matches_prompt_spec(&blk.compact_text, &specs[v + k])
        });
        if all_match {
            options.push(v as isize);
        }
    }

    if options.is_empty() {
        return ScreenLayout {
            owner: None,
            mapping: HashMap::new(),
            options,
        };
    }

    let narrowed: Vec<isize> = options
        .iter()
        .copied()
        .filter(|&o| {
            min_ord_bound.is_none_or(|lo| o >= lo) && max_ord_bound.is_none_or(|hi| o <= hi)
        })
        .collect();
    let effective = if narrowed.is_empty() {
        &options
    } else {
        &narrowed
    };

    let first_ord = effective
        .iter()
        .copied()
        .min_by_key(|&o| (o - near).abs())
        .unwrap();

    // If the first visible user block sits below row 2, rows above it belong to turn `first_ord - 1`.
    let owner_ord = if known[0].start_row <= 2 {
        first_ord
    } else {
        first_ord - 1
    };

    let mut mapping = HashMap::new();
    if effective.len() == 1 {
        for (k, blk) in known.iter().enumerate() {
            let ord = first_ord as usize + k;
            if ord < specs.len() {
                mapping.insert(blk.start_row, ord);
            }
        }
    }

    ScreenLayout {
        owner: Some(owner_ord),
        mapping,
        options: effective.clone(),
    }
}

// ---------------------------------------------------------------------------
// Dedicated fast native Pi navigator (`Ctrl+Home`/`Ctrl+End`/`Ctrl+Up`/`Ctrl+Down`
// + SGR column-0 user-block verification + PPage/NPage fallback)
// ---------------------------------------------------------------------------

const PI_CTRL_UP: &str = "\x1b[1;5A";
const PI_CTRL_DOWN: &str = "\x1b[1;5B";
const PI_CTRL_HOME: &str = "\x1b[1;5H";
const PI_CTRL_END: &str = "\x1b[1;5F";
const SGR_WHEEL_DOWN: &str = "\x1b[<65;3;3M";

#[derive(Clone, Copy, Default)]
struct OrdinalBounds {
    min: Option<isize>,
    max: Option<isize>,
}

fn finish_found(req: &PromptJumpRequest<'_>) -> PromptJumpResult {
    match capture_pane(req.tmux_name, 0, req.pane_height) {
        Some((raw_ansi, state)) => PromptJumpResult::Found {
            history_offset: 0,
            raw_ansi,
            state,
        },
        None => PromptJumpResult::Failed("capture_failed".into()),
    }
}

fn pi_land_visible_block(
    req: &PromptJumpRequest<'_>,
    specs: &[PromptSpec],
    target_ord: usize,
    mut styled: String,
    mut plain: String,
    bounds: OrdinalBounds,
    cancel: &AtomicBool,
) -> Result<PromptJumpResult, (String, String)> {
    let half = (transcript_line_count("pi", &plain) / 2).max(1);
    for _ in 0..(half * 2 + 12) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(PromptJumpResult::Failed("cancelled".into()));
        }
        let blocks = extract_pi_prompt_blocks(&styled);
        let lay = compute_pi_layout(&blocks, specs, target_ord as isize, bounds.min, bounds.max);
        let target_blk = lay
            .mapping
            .iter()
            .find_map(|(&start_row, &ord)| {
                (ord == target_ord)
                    .then(|| blocks.iter().find(|b| b.start_row == start_row))
                    .flatten()
            })
            .or_else(|| {
                // If uniquely matched at row 0..=1 by text when target prompt is unique in session.
                (req.total == 1)
                    .then(|| {
                        blocks
                            .iter()
                            .find(|b| matches_prompt_spec(&b.compact_text, &specs[target_ord]))
                    })
                    .flatten()
            });

        let Some(blk) = target_blk else {
            return Err((styled, plain));
        };
        if blk.start_row <= 1 {
            return Ok(finish_found(req));
        }

        // Scroll target block to row 0: try one `Ctrl+Down` if it's the next OSC133 stop,
        // else page/wheel down cleanly.
        let before_view = transcript_only_view("pi", &plain);
        if blk.start_row > half + 1 {
            send_key_name(req.tmux_name, "NPage");
        } else {
            send_literal_bytes(req.tmux_name, SGR_WHEEL_DOWN);
        }
        let Ok((next_styled, next_plain)) = await_styled_screen_settled(
            req.tmux_name,
            "pi",
            Some(&plain),
            Duration::from_millis(320),
            Duration::from_millis(55),
            cancel,
        ) else {
            return Ok(PromptJumpResult::Failed("cancelled".into()));
        };
        let moved = transcript_only_view("pi", &next_plain) != before_view;
        styled = next_styled;
        plain = next_plain;
        if !moved {
            // Conversation end reached while the target prompt block is visibly on screen.
            return Ok(finish_found(req));
        }
    }
    Err((styled, plain))
}

fn navigate_pi(req: &PromptJumpRequest<'_>, query: &str, cancel: &AtomicBool) -> PromptJumpResult {
    let Ok((mut styled, mut plain)) = await_styled_screen_settled(
        req.tmux_name,
        "pi",
        None,
        Duration::from_millis(120),
        Duration::from_millis(40),
        cancel,
    ) else {
        return PromptJumpResult::Failed("capture_failed".into());
    };

    let (Some(prompts), Some(target_ord)) = (req.prompt_texts, req.prompt_ordinal) else {
        return navigate_pi_by_text(req, query, styled, plain, cancel);
    };
    if target_ord >= prompts.len() {
        return PromptJumpResult::NotInTerminal;
    }
    let specs = build_prompt_specs(prompts);
    let total_prompts = specs.len();

    // 1. Check if target prompt is already visibly proven on screen right now.
    let init_blocks = extract_pi_prompt_blocks(&styled);
    let init_lay = compute_pi_layout(&init_blocks, &specs, target_ord as isize, None, None);
    let already_visible = init_lay.mapping.values().any(|&ord| ord == target_ord)
        || (req.total == 1
            && init_blocks
                .iter()
                .any(|b| matches_prompt_spec(&b.compact_text, &specs[target_ord])));
    if already_visible {
        match pi_land_visible_block(
            req,
            &specs,
            target_ord,
            styled,
            plain,
            OrdinalBounds::default(),
            cancel,
        ) {
            Ok(res) => return res,
            Err((s, p)) => {
                styled = s;
                plain = p;
            }
        }
    }

    let deadline = Instant::now() + Duration::from_secs(9);
    let mut moved_any = false;
    let initial_view = transcript_only_view("pi", &plain);

    // 2. Choose the fastest known anchor:
    //    - If target is in the first half (or prompt #0), jump directly to top via Ctrl+Home.
    //    - Otherwise jump directly to bottom via Ctrl+End and step upward via Ctrl+Up.
    let from_top = target_ord * 2 <= total_prompts;
    let mut cur_known_ord: Option<usize>;
    let mut min_bound: Option<isize> = None;
    let mut max_bound: Option<isize> = None;

    if from_top {
        send_literal_bytes(req.tmux_name, PI_CTRL_HOME);
        let Ok((s, p)) = await_styled_screen_settled(
            req.tmux_name,
            "pi",
            Some(&plain),
            Duration::from_millis(450),
            Duration::from_millis(55),
            cancel,
        ) else {
            return PromptJumpResult::Failed("cancelled".into());
        };
        if transcript_only_view("pi", &p) != initial_view {
            moved_any = true;
        }
        styled = s;
        plain = p;

        let blks = extract_pi_prompt_blocks(&styled);
        let lay = compute_pi_layout(&blks, &specs, 0, None, None);
        if let Some(first_blk) = blks.first() {
            if let Some(&ord) = lay.mapping.get(&first_blk.start_row) {
                cur_known_ord = Some(ord);
                min_bound = Some(ord as isize);
                if ord > target_ord {
                    // Oldest rendered prompt at the very top of Pi is already newer than target.
                    if moved_any {
                        send_literal_bytes(req.tmux_name, PI_CTRL_END);
                    }
                    return PromptJumpResult::NotInTerminal;
                }
            } else if matches_prompt_spec(&first_blk.compact_text, &specs[0]) {
                cur_known_ord = Some(0);
                min_bound = Some(0);
            } else {
                cur_known_ord = None;
            }
        } else {
            cur_known_ord = None;
        }
    } else {
        // Ensure we start from the live bottom so Ctrl+Up sweeps monotonically backward.
        if plain.contains("Jump to latest message")
            || init_lay.owner.is_some_and(|o| o < target_ord as isize)
        {
            send_literal_bytes(req.tmux_name, PI_CTRL_END);
            let Ok((s, p)) = await_styled_screen_settled(
                req.tmux_name,
                "pi",
                Some(&plain),
                Duration::from_millis(450),
                Duration::from_millis(55),
                cancel,
            ) else {
                return PromptJumpResult::Failed("cancelled".into());
            };
            if transcript_only_view("pi", &p) != initial_view {
                moved_any = true;
            }
            styled = s;
            plain = p;
        }
        cur_known_ord = Some(total_prompts);
        max_bound = Some(total_prompts as isize);
    }

    // 3. Step through Pi's native OSC 133;A prompt boundaries (`Ctrl+Down` / `Ctrl+Up`).
    //    Each press jumps an entire user or assistant message and lands it at row 0.
    let mut dir: isize = if from_top { 1 } else { -1 };
    let mut stuck = 0usize;
    let mut prev_top_sig: Option<(usize, String)> = None;
    let mut ctrl_prompt_worked = false;

    for _ in 0..96 {
        if cancel.load(Ordering::Relaxed) {
            return PromptJumpResult::Failed("cancelled".into());
        }
        if Instant::now() >= deadline {
            if moved_any {
                send_literal_bytes(req.tmux_name, PI_CTRL_END);
            }
            return PromptJumpResult::Failed("timeout".into());
        }

        let blks = extract_pi_prompt_blocks(&styled);
        let near = cur_known_ord
            .map(|o| o as isize)
            .unwrap_or(target_ord as isize);
        let lay = compute_pi_layout(&blks, &specs, near, min_bound, max_bound);

        // Update tracked ordinal whenever we land on a newly seen top user prompt block.
        if let Some(top_blk) = blks.first().filter(|b| b.start_row <= 1) {
            if let Some(&mapped_ord) = lay.mapping.get(&top_blk.start_row) {
                cur_known_ord = Some(mapped_ord);
                if dir > 0 {
                    min_bound = Some(mapped_ord as isize);
                } else {
                    max_bound = Some(mapped_ord as isize);
                }
            } else {
                // Ambiguous repeated prompt at row 0..=1: advance/decrement ordinal by 1 if we
                // stepped onto a distinct prompt block matching the expected next ordinal.
                let sig = (top_blk.start_row, top_blk.compact_text.clone());
                if prev_top_sig.as_ref() != Some(&sig) {
                    if let Some(prev_o) = cur_known_ord {
                        let candidate = if dir > 0 {
                            (prev_o + 1).min(total_prompts.saturating_sub(1))
                        } else {
                            prev_o.saturating_sub(1)
                        };
                        if matches_prompt_spec(&top_blk.compact_text, &specs[candidate]) {
                            cur_known_ord = Some(candidate);
                        }
                    }
                }
            }
            prev_top_sig = Some((top_blk.start_row, top_blk.compact_text.clone()));
        } else {
            prev_top_sig = None;
        }

        // Check if target is landed at row 0..=1 right now!
        if let Some(top_blk) = blks.first().filter(|b| b.start_row <= 1) {
            let exact_mapped = lay.mapping.get(&top_blk.start_row) == Some(&target_ord);
            let tracked_match = cur_known_ord == Some(target_ord)
                && matches_prompt_spec(&top_blk.compact_text, &specs[target_ord]);
            let unique_match =
                req.total == 1 && matches_prompt_spec(&top_blk.compact_text, &specs[target_ord]);
            if exact_mapped || tracked_match || unique_match {
                return finish_found(req);
            }
        }

        // Check if target is visibly proven lower on screen -> land it at top!
        if lay.mapping.values().any(|&ord| ord == target_ord)
            || (req.total == 1
                && blks
                    .iter()
                    .any(|b| matches_prompt_spec(&b.compact_text, &specs[target_ord])))
        {
            match pi_land_visible_block(
                req,
                &specs,
                target_ord,
                styled,
                plain,
                OrdinalBounds {
                    min: min_bound,
                    max: max_bound,
                },
                cancel,
            ) {
                Ok(res) => return res,
                Err((s, p)) => {
                    styled = s;
                    plain = p;
                    continue;
                }
            }
        }

        // Determine direction and burst size.
        let mut burst = 1usize;
        if let Some(o) = cur_known_ord {
            if o < target_ord {
                dir = 1;
                let dist = target_ord - o;
                // Only burst when target prompt is unique (so we never skip over identical copies
                // without counting them) and distance >= 3 turns.
                if req.total == 1 && dist >= 3 {
                    burst = (dist - 1).min(8);
                }
            } else if o > target_ord {
                dir = -1;
                let dist = o - target_ord;
                if req.total == 1 && dist >= 3 {
                    burst = (dist - 1).min(8);
                }
            } else {
                // `o == target_ord` but the user prompt block isn't at top (we're inside its reply).
                dir = -1;
            }
        } else if let Some(own) = lay.owner {
            if own < target_ord as isize {
                dir = 1;
            } else {
                dir = -1;
            }
        }

        let seq = if dir > 0 { PI_CTRL_DOWN } else { PI_CTRL_UP };
        let before_view = transcript_only_view("pi", &plain);
        send_literal_burst(req.tmux_name, seq, burst);
        let wait = if burst > 1 {
            Duration::from_millis(550)
        } else {
            Duration::from_millis(280)
        };
        let Ok((next_styled, next_plain)) = await_styled_screen_settled(
            req.tmux_name,
            "pi",
            Some(&plain),
            wait,
            Duration::from_millis(50),
            cancel,
        ) else {
            return PromptJumpResult::Failed("cancelled".into());
        };
        let moved = transcript_only_view("pi", &next_plain) != before_view;
        styled = next_styled;
        plain = next_plain;

        if moved {
            moved_any = true;
            ctrl_prompt_worked = true;
            stuck = 0;
        } else {
            stuck += 1;
            // If Ctrl+Up/Down never moved the screen at all, fall back to PPage/NPage scroll
            // (covers older Pi builds without `scrollToPrompt` or a 1-screen short session).
            if !ctrl_prompt_worked {
                return navigate_pi_scroll_fallback(req, &specs, target_ord, styled, plain, cancel);
            }
            if stuck >= 2 {
                // Hit top or bottom boundary cleanly.
                if dir < 0 {
                    // At top: check if target is visible or older than oldest rendered prompt.
                    let blks = extract_pi_prompt_blocks(&styled);
                    if blks
                        .iter()
                        .any(|b| matches_prompt_spec(&b.compact_text, &specs[target_ord]))
                        && (req.total == 1 || cur_known_ord == Some(target_ord))
                    {
                        return finish_found(req);
                    }
                    if moved_any {
                        send_literal_bytes(req.tmux_name, PI_CTRL_END);
                    }
                    return PromptJumpResult::NotInTerminal;
                } else {
                    // Hit bottom: if target is visibly on screen (last turn), we've landed!
                    let blks = extract_pi_prompt_blocks(&styled);
                    let lay =
                        compute_pi_layout(&blks, &specs, target_ord as isize, min_bound, max_bound);
                    if lay.mapping.values().any(|&ord| ord == target_ord)
                        || (req.total == 1
                            && blks
                                .iter()
                                .any(|b| matches_prompt_spec(&b.compact_text, &specs[target_ord])))
                    {
                        return finish_found(req);
                    }
                    // Try sweeping back up once in case we overshot near bottom.
                    if cur_known_ord.is_none_or(|o| o > target_ord) {
                        dir = -1;
                        stuck = 0;
                        continue;
                    }
                    if moved_any {
                        send_literal_bytes(req.tmux_name, PI_CTRL_END);
                    }
                    return PromptJumpResult::NotInTerminal;
                }
            }
        }
    }

    if moved_any {
        send_literal_bytes(req.tmux_name, PI_CTRL_END);
    }
    PromptJumpResult::NotInTerminal
}

fn navigate_pi_scroll_fallback(
    req: &PromptJumpRequest<'_>,
    specs: &[PromptSpec],
    target_ord: usize,
    mut styled: String,
    mut plain: String,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    let deadline = Instant::now() + Duration::from_secs(7);
    let mut scan_dir: isize = -1;
    let mut hit_top = false;
    let mut hit_bottom = false;
    let mut stuck = 0usize;

    for _ in 0..48 {
        if cancel.load(Ordering::Relaxed) {
            return PromptJumpResult::Failed("cancelled".into());
        }
        if Instant::now() >= deadline {
            return PromptJumpResult::Failed("timeout".into());
        }
        let blks = extract_pi_prompt_blocks(&styled);
        let lay = compute_pi_layout(&blks, specs, target_ord as isize, None, None);
        if lay.mapping.values().any(|&ord| ord == target_ord)
            || (req.total == 1
                && blks
                    .iter()
                    .any(|b| matches_prompt_spec(&b.compact_text, &specs[target_ord])))
        {
            match pi_land_visible_block(
                req,
                specs,
                target_ord,
                styled,
                plain,
                OrdinalBounds::default(),
                cancel,
            ) {
                Ok(res) => return res,
                Err((_, p)) => {
                    plain = p;
                }
            }
        }
        if let Some(own) = lay.owner {
            scan_dir = if own > target_ord as isize { -1 } else { 1 };
        }
        let key = if scan_dir < 0 { "PPage" } else { "NPage" };
        let before_view = transcript_only_view("pi", &plain);
        send_key_name(req.tmux_name, key);
        let Ok((s, p)) = await_styled_screen_settled(
            req.tmux_name,
            "pi",
            Some(&plain),
            Duration::from_millis(450),
            Duration::from_millis(60),
            cancel,
        ) else {
            return PromptJumpResult::Failed("cancelled".into());
        };
        let moved = transcript_only_view("pi", &p) != before_view;
        styled = s;
        plain = p;
        if !moved {
            stuck += 1;
            if stuck >= 2 {
                if scan_dir < 0 {
                    hit_top = true;
                    if !hit_bottom {
                        scan_dir = 1;
                        stuck = 0;
                        continue;
                    }
                } else {
                    hit_bottom = true;
                    if !hit_top {
                        scan_dir = -1;
                        stuck = 0;
                        continue;
                    }
                }
                return PromptJumpResult::NotInTerminal;
            }
        } else {
            stuck = 0;
        }
    }
    PromptJumpResult::NotInTerminal
}

fn navigate_pi_by_text(
    req: &PromptJumpRequest<'_>,
    query: &str,
    styled: String,
    plain: String,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    let single = vec![query.to_string()];
    let specs = build_prompt_specs(&single);
    navigate_pi_scroll_fallback(req, &specs, 0, styled, plain, cancel)
}

// ---------------------------------------------------------------------------
// Fullscreen scroll navigator (Antigravity, Claude Code, Codex fallback)
// Faithful port of proven pre-cutover `_navigate_by_scroll` + `land()`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ScrollProfile {
    runtime: &'static str,
    header_column: u16,
    max_top_row: usize,
    bottom_key: Option<&'static str>,
    scrolled_hints: &'static [&'static str],
}

fn scroll_profile_for(runtime: &str) -> ScrollProfile {
    match runtime {
        "claude" => ScrollProfile {
            runtime: "claude",
            header_column: 3,
            max_top_row: 0,
            bottom_key: Some("C-End"),
            scrolled_hints: &["Jump to bottom", "new message"],
        },
        "codex" => ScrollProfile {
            runtime: "codex",
            header_column: 2,
            max_top_row: 0,
            bottom_key: None,
            scrolled_hints: &[],
        },
        "antigravity" => ScrollProfile {
            runtime: "antigravity",
            header_column: 3,
            max_top_row: 2,
            bottom_key: None,
            scrolled_hints: &[],
        },
        _ => ScrollProfile {
            runtime: "other",
            header_column: 3,
            max_top_row: 1,
            bottom_key: None,
            scrolled_hints: &[],
        },
    }
}

const PAGE_BURST_MAX: usize = 32;

fn restore_scroll_bottom(tmux_name: &str, profile: ScrollProfile) {
    if let Some(key) = profile.bottom_key {
        send_key_name(tmux_name, key);
        return;
    }
    for _ in 0..20 {
        let before = capture_plain_screen(tmux_name, false).unwrap_or_default();
        let before_view = transcript_only_view(profile.runtime, &before);
        send_key_burst(tmux_name, "NPage", PAGE_BURST_MAX);
        thread::sleep(Duration::from_millis(80));
        let after = capture_plain_screen(tmux_name, false).unwrap_or_default();
        if transcript_only_view(profile.runtime, &after) == before_view {
            break;
        }
    }
}

fn scroll_page_burst(
    tmux_name: &str,
    profile: ScrollProfile,
    delta: isize,
    mut screen: String,
    cancel: &AtomicBool,
) -> Result<(String, bool), PromptJumpResult> {
    let key = if delta < 0 { "PPage" } else { "NPage" };
    let mut remaining = delta.unsigned_abs();
    let mut moved = false;
    let mut wait = Duration::from_millis(1200);

    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(PromptJumpResult::Failed("cancelled".into()));
        }
        let count = remaining.min(PAGE_BURST_MAX);
        let before_view = transcript_only_view(profile.runtime, &screen);
        let started = Instant::now();
        send_key_burst(tmux_name, key, count);
        let next = await_screen_settled_timed(
            tmux_name,
            profile.runtime,
            Some(&screen),
            wait,
            Duration::from_millis(110),
            cancel,
        )?;
        let next_view = transcript_only_view(profile.runtime, &next);
        screen = next;
        if next_view == before_view {
            break;
        }
        moved = true;
        remaining -= count;
        let elapsed = started.elapsed();
        wait = (elapsed * 2).clamp(Duration::from_millis(450), Duration::from_millis(1500));
    }
    Ok((screen, moved))
}

fn scroll_wheel_tick(
    tmux_name: &str,
    profile: ScrollProfile,
    button: u8,
    screen: &str,
    cancel: &AtomicBool,
) -> Result<String, PromptJumpResult> {
    if cancel.load(Ordering::Relaxed) {
        return Err(PromptJumpResult::Failed("cancelled".into()));
    }
    let seq = format!("\x1b[<{button};3;3M");
    send_literal_bytes(tmux_name, &seq);
    let prev_view = transcript_only_view(profile.runtime, screen);
    match await_screen_change(tmux_name, Duration::from_millis(320), cancel, |s| {
        transcript_only_view(profile.runtime, s) != prev_view
    }) {
        Ok(s) => Ok(s),
        Err(PromptJumpResult::Failed(r)) if r == "cancelled" => Err(PromptJumpResult::Failed(r)),
        Err(_) => Ok(capture_plain_screen(tmux_name, false).unwrap_or_else(|| screen.to_string())),
    }
}

fn click_pinned_header(
    tmux_name: &str,
    profile: ScrollProfile,
    screen: &str,
    cancel: &AtomicBool,
) -> Result<String, PromptJumpResult> {
    if cancel.load(Ordering::Relaxed) {
        return Err(PromptJumpResult::Failed("cancelled".into()));
    }
    let click_seq = format!(
        "\x1b[<0;{};1M\x1b[<0;{};1m",
        profile.header_column, profile.header_column
    );
    send_literal_bytes(tmux_name, &click_seq);
    let mut clicked = await_screen_settled_timed(
        tmux_name,
        profile.runtime,
        Some(screen),
        Duration::from_millis(600),
        Duration::from_millis(100),
        cancel,
    )?;
    if extract_prompt_rows(profile.runtime, &clicked).is_empty() {
        clicked = await_screen_settled_timed(
            tmux_name,
            profile.runtime,
            Some(&clicked),
            Duration::from_millis(500),
            Duration::from_millis(100),
            cancel,
        )?;
    }
    Ok(clicked)
}

enum LandOutcome {
    Landed,
    /// A pinned-header click jumped to another viewport; caller should resume search from `screen`.
    Relocated(String),
    Failed(PromptJumpResult),
}

struct ScrollLandCtx<'a> {
    req: &'a PromptJumpRequest<'a>,
    profile: ScrollProfile,
    specs: &'a [PromptSpec],
    target_ord: usize,
    bounds: OrdinalBounds,
    cancel: &'a AtomicBool,
}

fn scroll_land(
    ctx: &ScrollLandCtx<'_>,
    mut screen: String,
    mut own: Option<isize>,
    clicks_enabled: &mut bool,
) -> LandOutcome {
    let req = ctx.req;
    let profile = ctx.profile;
    let specs = ctx.specs;
    let target_ord = ctx.target_ord;
    let min_bound = ctx.bounds.min;
    let max_bound = ctx.bounds.max;
    let cancel = ctx.cancel;
    let target_i = target_ord as isize;
    let half = (transcript_line_count(profile.runtime, &screen) / 2).max(1);
    let max_iters = half * 2 + 16;

    for _ in 0..max_iters {
        if cancel.load(Ordering::Relaxed) {
            return LandOutcome::Failed(PromptJumpResult::Failed("cancelled".into()));
        }
        let rows = extract_prompt_rows(profile.runtime, &screen);
        let lay = compute_scroll_layout(
            profile.runtime,
            &screen,
            specs,
            own.unwrap_or(target_i),
            min_bound,
            max_bound,
        );
        own = lay.owner;

        let target_row_below = lay
            .mapping
            .iter()
            .find_map(|(&r, &ord)| (ord == target_ord && r > 0).then_some(r))
            .or_else(|| {
                (req.total == 1)
                    .then(|| {
                        rows.iter().find_map(|(r, cell)| {
                            (*r > 0 && matches_prompt_spec(cell, &specs[target_ord])).then_some(*r)
                        })
                    })
                    .flatten()
            });

        let row0_matches_target = rows
            .first()
            .is_some_and(|(r, cell)| *r == 0 && matches_prompt_spec(cell, &specs[target_ord]));
        let row0_is_pinned = if profile.runtime == "antigravity" {
            is_antigravity_pinned_header(&screen)
        } else {
            row0_matches_target
        };

        // 1. Check if the real target prompt row is ALREADY landed cleanly at the top edge!
        if profile.runtime == "antigravity" {
            if let Some(r) = target_row_below {
                if r <= profile.max_top_row {
                    let view = transcript_only_view("antigravity", &screen);
                    let above_ok = view
                        .lines()
                        .take(r)
                        .all(|l| l.trim().is_empty() || is_horizontal_divider(l));
                    if above_ok {
                        return LandOutcome::Landed;
                    }
                }
            }
            if row0_matches_target && !row0_is_pinned && (own == Some(target_i) || req.total == 1) {
                return LandOutcome::Landed;
            }
        } else if !*clicks_enabled {
            if let Some(r) = target_row_below {
                if r <= 1 {
                    return LandOutcome::Landed;
                }
            }
            if row0_matches_target && (own == Some(target_i) || req.total == 1) {
                return LandOutcome::Landed;
            }
        }

        // 2. If `own == Some(target)` and row 0 is the clickable pinned header for target:
        if own == Some(target_i) && row0_matches_target && *clicks_enabled {
            let clicked = match click_pinned_header(req.tmux_name, profile, &screen, cancel) {
                Ok(s) => s,
                Err(e) => return LandOutcome::Failed(e),
            };
            let clicked_view = transcript_only_view(profile.runtime, &clicked);
            let prev_view = transcript_only_view(profile.runtime, &screen);
            if clicked_view == prev_view {
                // Clicking row 0 did not move: row 0 was already the real prompt row at top!
                if !is_antigravity_pinned_header(&clicked) {
                    return LandOutcome::Landed;
                }
                // On antigravity if a header click did not move (rare), disable clicks and wheel up.
                *clicks_enabled = false;
                continue;
            }
            let rows_after = extract_prompt_rows(profile.runtime, &clicked);
            let landed_top = rows_after.first().is_some_and(|(r, cell)| {
                *r <= profile.max_top_row
                    && matches_prompt_spec(cell, &specs[target_ord])
                    && !(profile.runtime == "antigravity"
                        && *r == 0
                        && is_antigravity_pinned_header(&clicked))
            });
            if landed_top {
                return LandOutcome::Landed;
            }
            // Header click jumped elsewhere (e.g. Claude mis-measured compacted rows): disable
            // header clicks for this attempt and resume search from `clicked`.
            *clicks_enabled = false;
            return LandOutcome::Relocated(clicked);
        }

        // 3. If `own == Some(target)` (inside target's turn, below its prompt row):
        if own == Some(target_i) {
            if !*clicks_enabled {
                let before_view = transcript_only_view(profile.runtime, &screen);
                let next = match scroll_page_burst(req.tmux_name, profile, -1, screen, cancel) {
                    Ok((s, moved)) => {
                        if !moved && transcript_only_view(profile.runtime, &s) == before_view {
                            return LandOutcome::Failed(PromptJumpResult::Failed(
                                "land_pageup_stuck".into(),
                            ));
                        }
                        s
                    }
                    Err(e) => return LandOutcome::Failed(e),
                };
                screen = next;
            } else {
                let before_view = transcript_only_view(profile.runtime, &screen);
                let next = match scroll_wheel_tick(req.tmux_name, profile, 64, &screen, cancel) {
                    Ok(s) => s,
                    Err(e) => return LandOutcome::Failed(e),
                };
                if transcript_only_view(profile.runtime, &next) == before_view {
                    return LandOutcome::Failed(PromptJumpResult::Failed(
                        "land_wheel_up_stuck".into(),
                    ));
                }
                screen = next;
            }
            continue;
        }

        // 4. If target prompt row is visible below the top (`r > max_top_row`), scroll it up to top!
        if let Some(r) = target_row_below {
            let before_view = transcript_only_view(profile.runtime, &screen);
            let next = if r > half + 1 {
                match scroll_page_burst(req.tmux_name, profile, 1, screen, cancel) {
                    Ok((s, _)) => s,
                    Err(e) => return LandOutcome::Failed(e),
                }
            } else {
                match scroll_wheel_tick(req.tmux_name, profile, 65, &screen, cancel) {
                    Ok(s) => s,
                    Err(e) => return LandOutcome::Failed(e),
                }
            };
            if transcript_only_view(profile.runtime, &next) == before_view {
                // Bottom of conversation reached while target prompt row is visibly on screen.
                return LandOutcome::Landed;
            }
            screen = next;
            continue;
        }

        // 5. Target row not visible on screen during `land()`: adjust one wheel step if bracketed.
        if let Some(o) = own {
            if o > target_i {
                let before_view = transcript_only_view(profile.runtime, &screen);
                let next = match scroll_wheel_tick(req.tmux_name, profile, 64, &screen, cancel) {
                    Ok(s) => s,
                    Err(e) => return LandOutcome::Failed(e),
                };
                if transcript_only_view(profile.runtime, &next) == before_view {
                    return LandOutcome::Failed(PromptJumpResult::Failed(
                        "land_overshoot_stuck".into(),
                    ));
                }
                screen = next;
                continue;
            }
            if o < target_i {
                let before_view = transcript_only_view(profile.runtime, &screen);
                let next = match scroll_wheel_tick(req.tmux_name, profile, 65, &screen, cancel) {
                    Ok(s) => s,
                    Err(e) => return LandOutcome::Failed(e),
                };
                if transcript_only_view(profile.runtime, &next) == before_view {
                    return LandOutcome::Failed(PromptJumpResult::Failed(
                        "land_below_header_stuck".into(),
                    ));
                }
                screen = next;
                continue;
            }
        }
        return LandOutcome::Failed(PromptJumpResult::Failed("land_owner_lost".into()));
    }

    LandOutcome::Failed(PromptJumpResult::Failed("land_budget_exhausted".into()))
}

fn scroll_navigate_with_ordinals(
    req: &PromptJumpRequest<'_>,
    profile: ScrollProfile,
    prompts: &[String],
    target_ord: usize,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    if target_ord >= prompts.len() {
        return PromptJumpResult::NotInTerminal;
    }
    let specs = build_prompt_specs(prompts);
    let target_i = target_ord as isize;
    let Some(initial) = capture_plain_screen(req.tmux_name, false) else {
        return PromptJumpResult::Failed("capture_failed".into());
    };
    let initial_view = transcript_only_view(profile.runtime, &initial);
    if initial_view.trim().is_empty() {
        return PromptJumpResult::Failed("transcript_area_empty".into());
    }

    let mut screen = initial;
    let mut clicks_enabled = true;
    let mut moved_any = false;
    let mut min_bound: Option<isize> = None;
    let mut max_bound: Option<isize> = None;

    let maybe_restore = |moved: bool, cancelled: bool| {
        if moved && !cancelled {
            restore_scroll_bottom(req.tmux_name, profile);
        }
    };

    // 1. Check current screen first: if target is already visible or pinned at row 0, land it!
    let init_lay = compute_scroll_layout(
        profile.runtime,
        &screen,
        &specs,
        (specs.len().saturating_sub(1)) as isize,
        None,
        None,
    );
    let init_rows = extract_prompt_rows(profile.runtime, &screen);
    let init_target_visible = init_lay.mapping.values().any(|&o| o == target_ord)
        || (req.total == 1
            && init_rows
                .iter()
                .any(|(_, cell)| matches_prompt_spec(cell, &specs[target_ord])));

    if init_target_visible || init_lay.owner == Some(target_i) {
        let land_ctx = ScrollLandCtx {
            req,
            profile,
            specs: &specs,
            target_ord,
            bounds: OrdinalBounds {
                min: min_bound,
                max: max_bound,
            },
            cancel,
        };
        match scroll_land(&land_ctx, screen, init_lay.owner, &mut clicks_enabled) {
            LandOutcome::Landed => return finish_found(req),
            LandOutcome::Relocated(s) => {
                moved_any = true;
                screen = s;
            }
            LandOutcome::Failed(PromptJumpResult::Failed(r)) if r == "cancelled" => {
                return PromptJumpResult::Failed(r);
            }
            LandOutcome::Failed(_) => {
                screen = capture_plain_screen(req.tmux_name, false).unwrap_or_default();
                moved_any = transcript_only_view(profile.runtime, &screen) != initial_view;
            }
        }
    }

    // 2. For Claude scrolled above target, return to live bottom first for monotonic upward search.
    if let Some(bottom_key) = profile.bottom_key {
        let scrolled = profile.scrolled_hints.iter().any(|h| screen.contains(h));
        let cur_lay = compute_scroll_layout(profile.runtime, &screen, &specs, target_i, None, None);
        if scrolled && cur_lay.owner.is_none_or(|o| o < target_i) {
            if cancel.load(Ordering::Relaxed) {
                return PromptJumpResult::Failed("cancelled".into());
            }
            send_key_name(req.tmux_name, bottom_key);
            if let Ok(s) = await_screen_settled(
                req.tmux_name,
                profile.runtime,
                Some(&screen),
                Duration::from_millis(800),
                cancel,
            ) {
                moved_any = true;
                screen = s;
            }
        }
    }

    // 3. Leave live follow with 1 PageUp so the pinned prompt header appears.
    let (next_screen, first_moved) =
        match scroll_page_burst(req.tmux_name, profile, -1, screen, cancel) {
            Ok(pair) => pair,
            Err(e) => return e,
        };
    if first_moved {
        moved_any = true;
    }
    screen = next_screen;

    let mut position: isize = -1;
    let mut own = compute_scroll_layout(
        profile.runtime,
        &screen,
        &specs,
        (specs.len().saturating_sub(1)) as isize,
        min_bound,
        max_bound,
    )
    .owner;
    let mut above: Option<isize> = None;
    let mut below: Option<isize> = None;
    let mut oldest: Option<isize> = own.filter(|&o| o >= 0);
    let mut step: isize = 1;
    let deadline = Instant::now() + Duration::from_secs(12);

    for _ in 0..44 {
        if cancel.load(Ordering::Relaxed) {
            return PromptJumpResult::Failed("cancelled".into());
        }
        if Instant::now() >= deadline {
            maybe_restore(moved_any, false);
            return PromptJumpResult::Failed("timeout".into());
        }

        let lay = compute_scroll_layout(
            profile.runtime,
            &screen,
            &specs,
            own.unwrap_or(target_i),
            min_bound,
            max_bound,
        );
        own = lay.owner;
        let rows = extract_prompt_rows(profile.runtime, &screen);
        let target_visible = lay.mapping.values().any(|&o| o == target_ord)
            || (req.total == 1
                && rows
                    .iter()
                    .any(|(_, cell)| matches_prompt_spec(cell, &specs[target_ord])));

        if own == Some(target_i) || target_visible {
            let land_ctx = ScrollLandCtx {
                req,
                profile,
                specs: &specs,
                target_ord,
                bounds: OrdinalBounds {
                    min: min_bound,
                    max: max_bound,
                },
                cancel,
            };
            match scroll_land(&land_ctx, screen, own, &mut clicks_enabled) {
                LandOutcome::Landed => return finish_found(req),
                LandOutcome::Relocated(lost) => {
                    screen = lost;
                    position = 0;
                    above = None;
                    below = None;
                    step = 1;
                    own = compute_scroll_layout(
                        profile.runtime,
                        &screen,
                        &specs,
                        target_i,
                        min_bound,
                        max_bound,
                    )
                    .owner;
                    continue;
                }
                LandOutcome::Failed(res) => {
                    let is_cancel = matches!(&res, PromptJumpResult::Failed(r) if r == "cancelled");
                    maybe_restore(moved_any, is_cancel);
                    return res;
                }
            }
        }

        let delta: isize = match own {
            None => {
                if let Some(b) = below {
                    ((b - position) / 2).min(-1)
                } else {
                    let d = -step;
                    step = (step * 2).min(16);
                    d
                }
            }
            Some(o) if o > target_i => {
                above = Some(position);
                if lay.options.len() == 1 {
                    max_bound = Some(max_bound.map_or(o, |prev| prev.min(o)));
                }
                if let Some(b) = below {
                    ((b - position) / 2).min(-1)
                } else {
                    let d = -step;
                    step = (step * 2).min(16);
                    d
                }
            }
            Some(o) => {
                // `o < target_i`
                below = Some(position);
                if lay.options.len() == 1 {
                    min_bound = Some(min_bound.map_or(o, |prev| prev.max(o)));
                }
                if let Some(a) = above {
                    ((a - position) / 2).max(1)
                } else {
                    let d = step;
                    step = (step * 2).min(16);
                    d
                }
            }
        };

        if let (Some(a), Some(b)) = (above, below) {
            if a - b <= 1 {
                maybe_restore(moved_any, false);
                return PromptJumpResult::Failed("target_unrecognized_in_bracket".into());
            }
        }

        let (next_screen, moved) =
            match scroll_page_burst(req.tmux_name, profile, delta, screen, cancel) {
                Ok(pair) => pair,
                Err(e) => return e,
            };
        if moved {
            moved_any = true;
        }
        screen = next_screen;
        position += delta;

        let new_lay = compute_scroll_layout(
            profile.runtime,
            &screen,
            &specs,
            own.unwrap_or(target_i),
            min_bound,
            max_bound,
        );
        own = new_lay.owner;
        if let Some(o) = own.filter(|&o| o >= 0) {
            oldest = Some(oldest.map_or(o, |prev| prev.min(o)));
        }

        if at_conversation_top(profile.runtime, &screen) || (!moved && delta < 0) {
            if own.is_none_or(|o| o > target_i) {
                maybe_restore(moved_any, false);
                if oldest.is_none_or(|o| o > target_i) {
                    return PromptJumpResult::NotInTerminal;
                }
                return PromptJumpResult::Failed("top_without_target".into());
            }
            // Started above target or hit top edge with `own <= target`: restart bounds from top.
            position = 0;
            above = None;
            below = Some(0);
            step = 1;
        } else if !moved {
            maybe_restore(moved_any, false);
            return PromptJumpResult::Failed("no_movement".into());
        }
    }

    maybe_restore(moved_any, false);
    PromptJumpResult::Failed("scroll_budget_exhausted".into())
}

/// Legacy text-only fallback when callers omit `prompt_texts`/`prompt_ordinal`.
fn scroll_navigate_by_text(
    req: &PromptJumpRequest<'_>,
    profile: ScrollProfile,
    query: &str,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    let single = vec![query.to_string()];
    scroll_navigate_with_ordinals(req, profile, &single, 0, cancel)
}

/// Jumps to a prompt inside a live hosted tmux pane using runtime-specific navigation
/// and normalized wrapped-line coordinate matching with `(occurrence, total)` support.
/// Aborts promptly when `cancel` is set.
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

    if !is_alt {
        let Some(raw) = capture_plain_screen_mode(req.tmux_name, PlainCaptureMode::HistoryRaw)
        else {
            return PromptJumpResult::Failed("capture_failed".into());
        };
        let joined = capture_plain_screen_mode(req.tmux_name, PlainCaptureMode::HistoryJoined)
            .unwrap_or_else(|| raw.clone());
        if cancel.load(Ordering::Relaxed) {
            return PromptJumpResult::Failed("cancelled".into());
        }
        let raw_lines: Vec<&str> = raw.lines().collect();
        let joined_lines: Vec<&str> = joined.lines().collect();
        let wrapped_lines = reconcile_wrapped_lines(&raw_lines, &joined_lines, pane_width as usize);

        let line_idx =
            select_prompt_line_with_occurrence(&wrapped_lines, &query, req.occurrence, req.total)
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
        return match capture_pane(req.tmux_name, history_offset, req.pane_height) {
            Some((raw_ansi, state)) => PromptJumpResult::Found {
                history_offset,
                raw_ansi,
                state,
            },
            None => PromptJumpResult::Failed("capture_failed".into()),
        };
    }

    match req.runtime {
        "pi" => navigate_pi(req, &query, cancel),
        "codex" => {
            if let Some(res) = navigate_codex_backtrack(req, &query, cancel) {
                return res;
            }
            let profile = scroll_profile_for("codex");
            match (req.prompt_texts, req.prompt_ordinal) {
                (Some(prompts), Some(ord)) => {
                    scroll_navigate_with_ordinals(req, profile, prompts, ord, cancel)
                }
                _ => scroll_navigate_by_text(req, profile, &query, cancel),
            }
        }
        "opencode" => {
            if let Some(res) = navigate_opencode_timeline(req, &query, cancel) {
                return res;
            }
            PromptJumpResult::Failed("opencode_unavailable".into())
        }
        other => {
            let profile = scroll_profile_for(other);
            match (req.prompt_texts, req.prompt_ordinal) {
                (Some(prompts), Some(ord)) => {
                    scroll_navigate_with_ordinals(req, profile, prompts, ord, cancel)
                }
                _ => scroll_navigate_by_text(req, profile, &query, cancel),
            }
        }
    }
}

/// Returns a live hosted session's viewport to the latest output (handling both
/// tmux scrollback and fullscreen alternate-screen Agent TUIs), aborting if `cancel` is set.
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
    if is_alt {
        match runtime {
            "antigravity" => {
                let mut prev = transcript_only_view(
                    runtime,
                    &capture_plain_screen(tmux_name, false).unwrap_or_default(),
                );
                for _ in 0..16 {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    send_key_burst(tmux_name, "NPage", 12);
                    thread::sleep(Duration::from_millis(70));
                    let cur = transcript_only_view(
                        runtime,
                        &capture_plain_screen(tmux_name, false).unwrap_or_default(),
                    );
                    if cur == prev {
                        break;
                    }
                    prev = cur;
                }
            }
            "pi" => {
                send_literal_bytes(tmux_name, PI_CTRL_END);
                thread::sleep(Duration::from_millis(80));
            }
            "opencode" => {
                if let Some(s) = capture_plain_screen(tmux_name, false) {
                    if opencode_has_open_dialog(&s) {
                        send_key_name(tmux_name, "Escape");
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                send_key_name(tmux_name, "C-M-g");
                thread::sleep(Duration::from_millis(80));
            }
            "codex" => {
                codex_close_modes(tmux_name);
                thread::sleep(Duration::from_millis(60));
            }
            "claude" => {
                if let Some(s) = capture_plain_screen(tmux_name, false) {
                    if s.lines()
                        .last()
                        .is_some_and(|l| l.trim_start().starts_with("Showing detailed transcript"))
                    {
                        send_key_name(tmux_name, "C-o");
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                send_key_name(tmux_name, "C-End");
                thread::sleep(Duration::from_millis(80));
            }
            _ => {
                send_key_name(tmux_name, "C-End");
                thread::sleep(Duration::from_millis(80));
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    capture_pane(tmux_name, 0, pane_height)
}

#[cfg(test)]
mod tests {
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
        assert!(is_antigravity_pinned_header(screen));
    }

    #[test]
    fn scroll_layout_recognizes_prompt_zero_below_banner_and_narrows_repeats() {
        let prompts = vec![
            "第一轮问题".to_string(),
            "继续".to_string(),
            "第三轮问题".to_string(),
            "继续".to_string(),
        ];
        let specs = build_prompt_specs(&prompts);

        // Prompt 0 sitting at row 2 under a divider must yield owner = -1 and mapping {2 -> 0}.
        let screen_p0 = "\n────────────────────\n> 第一轮问题\n\n  回复内容\n";
        let lay0 = compute_scroll_layout("antigravity", screen_p0, &specs, 0, None, None);
        assert_eq!(lay0.owner, Some(-1));
        assert_eq!(lay0.mapping.get(&2), Some(&0));

        // Repeated prompt "继续" narrowed by monotonic bounds [0, 2] resolves uniquely to ordinal 1.
        let screen_rep = "\n────────────────────\n> 继续\n\n  回复内容\n";
        let lay_unbounded = compute_scroll_layout("antigravity", screen_rep, &specs, 1, None, None);
        assert!(
            lay_unbounded.mapping.is_empty(),
            "unbounded repeated prompt must stay ambiguous"
        );
        let lay_bounded =
            compute_scroll_layout("antigravity", screen_rep, &specs, 1, Some(0), Some(1));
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
}
