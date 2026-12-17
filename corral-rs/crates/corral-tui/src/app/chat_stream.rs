//! Live assistant stream extraction from hosted tmux VT screens for Chat mode.
//!
//! Hosted runtimes (Pi, Antigravity, Claude, Codex, Cursor, OpenCode) generally flush
//! persisted transcript files only after a turn completes, whereas their tmux PTY
//! renders tokens immediately at 60Hz. This module extracts the active assistant reply
//! from `VtScreen::plain_lines()`, strips bottom TUI chrome/spinners, stitches long
//! replies that scroll past the top of the viewport, and deduplicates against already
//! persisted assistant messages.

use std::borrow::Cow;

/// Result of extracting an in-flight assistant reply from a live VT screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamExtractResult {
    /// Clean assistant text suitable for Markdown rendering in Chat mode.
    /// Empty when no new assistant tokens are visible or the reply is already persisted.
    pub text: String,
    /// True when the live screen displays a turn-completion footer (e.g. `✻ Worked for 15s`).
    pub turn_completed: bool,
    /// True when extracted text matched `last_persisted_assistant` and was suppressed as a duplicate.
    pub already_persisted: bool,
    /// Transient runtime working/thinking status stripped from the live screen
    /// (e.g. `Working... (8s · thinking with max effort)`), displayed pinned above the composer.
    pub working_status: Option<String>,
}

// Local Pi draws assistant text after a marker plus two spaces and indents
// its continuation rows by three cells. Tool headers have only one space.
// Do not treat arbitrary terminal lines after a user prompt as assistant text.
pub fn extract_pi_live_reply(
    lines: &[String],
    anchor: Option<&str>,
    previous: &str,
    persisted: Option<&str>,
) -> StreamExtractResult {
    let (body, completed, status) = split_screen(lines);
    let after_prompt = anchor.and_then(|prompt| find_after_anchor_prompt(body, prompt));
    let active = &body[after_prompt.unwrap_or(0)..];
    let marker = active.iter().rposition(|s| s.starts_with("⏺  "));
    let mut rows = Vec::new();
    let text = if let Some(start) = marker {
        let first = active[start]
            .trim_end()
            .trim_start_matches('⏺')
            .trim_start();
        rows.push(first.to_owned());
        append_pi_rows(&active[start + 1..], &mut rows);
        let candidate = rows.join("\n");
        // When the prompt scrolls away, don't pick up a previous turn above
        // a newly submitted prompt or resurrect a finished reply.
        if after_prompt.is_some() || !previous.is_empty() || (anchor.is_none() && status.is_some())
        {
            candidate
        } else {
            String::new()
        }
    } else if after_prompt.is_none() && !previous.is_empty() {
        append_pi_rows(active, &mut rows);
        stitch_scrolled_stream(previous, &rows)
    } else {
        String::new()
    };
    finalize_result(text, persisted, completed, status)
}

fn append_pi_rows(lines: &[String], rows: &mut Vec<String>) {
    for line in lines {
        if line.trim().is_empty() {
            rows.push(String::new());
        } else if let Some(rest) = line.strip_prefix("   ") {
            rows.push(rest.trim_end().to_owned());
        } else {
            break;
        }
    }
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
}

fn split_screen(screen_lines: &[String]) -> (&[String], bool, Option<String>) {
    // 1. Strip bottom input box + status bar chrome.
    let mut end = strip_bottom_chrome(screen_lines);

    // 2. Strip trailing transient footers, spinners, and keyboard hints above the divider.
    let mut turn_completed = false;
    let mut working_status: Option<String> = None;
    while end > 0 {
        let trimmed = screen_lines[end - 1].trim();
        if trimmed.is_empty() {
            end -= 1;
            continue;
        }
        if is_turn_completed_footer(trimmed) {
            turn_completed = true;
            end -= 1;
            continue;
        }
        if let Some(ws) = extract_working_status_line(trimmed) {
            if working_status.is_none() {
                working_status = Some(ws);
            }
            end -= 1;
            continue;
        }
        if is_transient_footer_line(trimmed) {
            end -= 1;
            continue;
        }
        break;
    }

    (&screen_lines[..end], turn_completed, working_status)
}

/// Extract the live streaming assistant reply from `screen_lines`.
///
/// - `anchor_prompt`: the user's sent prompt text (full text or first line) for this turn.
/// - `prev_streaming`: previously extracted streaming text, used to stitch long replies
///   after `anchor_prompt` scrolls off the top of the terminal viewport.
/// - `last_persisted_assistant`: text of the most recent persisted assistant message, used
///   to avoid re-rendering already persisted content and as an unanchored boundary fallback.
/// - `allow_unanchored`: whether to attempt extraction using `last_persisted_assistant` when
///   neither `anchor_prompt` nor `prev_streaming` is present (e.g. a turn initiated from
///   Terminal mode before switching to Chat mode).
pub fn extract_live_chat_stream(
    screen_lines: &[String],
    anchor_prompt: Option<&str>,
    prev_streaming: &str,
    last_persisted_assistant: Option<&str>,
    allow_unanchored: bool,
) -> StreamExtractResult {
    if screen_lines.is_empty() {
        return StreamExtractResult::default();
    }

    let (body, turn_completed, working_status) = split_screen(screen_lines);
    if body.is_empty() {
        return StreamExtractResult {
            text: String::new(),
            turn_completed,
            already_persisted: false,
            working_status,
        };
    }

    // 3. Locate the start of the active assistant reply.
    let raw_reply_lines: Option<Vec<String>> = if let Some(anchor) = anchor_prompt {
        if let Some(after_idx) = find_after_anchor_prompt(body, anchor) {
            Some(body[after_idx..].to_vec())
        } else if !prev_streaming.is_empty() {
            // Prompt scrolled off the top of the viewport; stitch onto prev_streaming.
            let cleaned_body = clean_extracted_lines(body);
            let stitched = stitch_scrolled_stream(prev_streaming, &cleaned_body);
            return finalize_result(
                stitched,
                last_persisted_assistant,
                turn_completed,
                working_status,
            );
        } else {
            None
        }
    } else if !prev_streaming.is_empty() {
        let cleaned_body = clean_extracted_lines(body);
        let stitched = stitch_scrolled_stream(prev_streaming, &cleaned_body);
        return finalize_result(
            stitched,
            last_persisted_assistant,
            turn_completed,
            working_status,
        );
    } else if allow_unanchored {
        find_after_last_persisted(body, last_persisted_assistant).map(|idx| body[idx..].to_vec())
    } else {
        None
    };

    let Some(raw_lines) = raw_reply_lines else {
        return StreamExtractResult {
            text: String::new(),
            turn_completed,
            already_persisted: false,
            working_status,
        };
    };

    let cleaned = clean_extracted_lines(&raw_lines);
    let text = cleaned.join("\n");
    finalize_result(
        text,
        last_persisted_assistant,
        turn_completed,
        working_status,
    )
}

fn finalize_result(
    text: String,
    last_persisted_assistant: Option<&str>,
    turn_completed: bool,
    working_status: Option<String>,
) -> StreamExtractResult {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return StreamExtractResult {
            text: String::new(),
            turn_completed,
            already_persisted: false,
            working_status,
        };
    }
    if let Some(persisted) = last_persisted_assistant {
        if is_already_persisted(trimmed, persisted) {
            return StreamExtractResult {
                text: String::new(),
                turn_completed,
                already_persisted: true,
                working_status,
            };
        }
    }
    StreamExtractResult {
        text: trimmed.to_string(),
        turn_completed,
        already_persisted: false,
        working_status,
    }
}

/// Close an unclosed fenced code block so partial Markdown renders cleanly mid-stream.
pub fn stabilize_streaming_markdown(text: &str) -> Cow<'_, str> {
    let mut fence_count = 0usize;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fence_count += 1;
        }
    }
    if fence_count % 2 == 1 {
        let mut owned = String::with_capacity(text.len() + 4);
        owned.push_str(text);
        owned.push_str("\n```");
        Cow::Owned(owned)
    } else {
        Cow::Borrowed(text)
    }
}

/// Fast 64-bit FNV-1a hash for chat render cache invalidation.
pub fn streaming_text_hash(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    if h == 0 {
        1
    } else {
        h
    }
}

/// Find the cut index that strips the bottom TUI input box and status bar.
fn strip_bottom_chrome(lines: &[String]) -> usize {
    // Trim trailing completely blank lines first.
    let mut last_non_empty = lines.len();
    while last_non_empty > 0 && lines[last_non_empty - 1].trim().is_empty() {
        last_non_empty -= 1;
    }
    if last_non_empty == 0 {
        return 0;
    }

    // Look for a bottom horizontal divider within the bottom 8 raw lines (above status bar).
    let low_start = last_non_empty.saturating_sub(8);
    let bottom_div = (low_start..last_non_empty)
        .rev()
        .find(|&i| is_horizontal_rule(&lines[i]));

    if let Some(bdiv) = bottom_div {
        // Look up to 10 raw lines above `bdiv` for the top divider of the input box.
        let top_start = bdiv.saturating_sub(10);
        if let Some(tdiv) = (top_start..bdiv)
            .rev()
            .find(|&i| is_horizontal_rule(&lines[i]))
        {
            return tdiv;
        }
        return bdiv;
    }

    // Fallback when a runtime renders no horizontal rule: strip trailing status bar lines.
    let mut end = last_non_empty;
    while end > 0 && is_status_bar_line(lines[end - 1].trim()) {
        end -= 1;
    }
    end
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut rule_chars = 0usize;
    for ch in trimmed.chars() {
        if matches!(
            ch,
            '─' | '━' | '═' | '⎯' | '▔' | '▁' | '-' | '╭' | '╮' | '╰' | '╯' | '├' | '┤'
        ) {
            rule_chars += 1;
        } else if ch.is_whitespace() {
            continue;
        } else {
            return false;
        }
    }
    rule_chars >= 12
}

/// A new Pi process renders the selected model before it writes history.
pub fn pi_footer_model(lines: &[String]) -> Option<(&str, Option<&str>)> {
    let mut tail = lines.iter().rev().filter(|line| !line.trim().is_empty());
    let footer = tail.next()?.trim();
    if !tail.take(3).any(|line| is_horizontal_rule(line)) {
        return None;
    }
    let (stats, label) = footer.rsplit_once("  ")?;
    let stats = stats
        .trim_end()
        .strip_suffix(" (auto)")
        .unwrap_or(stats.trim_end());
    let token = stats.split_whitespace().next_back()?;
    let (ratio, capacity) = token.split_once("%/")?;
    if !ratio.parse::<f32>().is_ok_and(f32::is_finite)
        || !matches!(capacity.as_bytes().first(), Some(b'0'..=b'9'))
        || !capacity
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.')
    {
        return None;
    }
    let (model, effort) = match label.split_once(" • ") {
        Some((model, effort))
            if matches!(
                effort,
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
            ) =>
        {
            (model, Some(effort))
        }
        Some(_) => return None,
        None => (label, None),
    };
    if model.is_empty()
        || model.len() > 160
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b))
        || !model.bytes().any(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    Some((model, effort))
}

#[test]
fn pi_model_requires_the_exact_footer_not_an_assistant_reply() {
    let footer = "0.0%/272k (auto)                  gpt-5.4 • low".to_owned();
    let rule = "─".repeat(30);
    assert_eq!(
        pi_footer_model(&[rule.clone(), footer.clone()]),
        Some(("gpt-5.4", Some("low")))
    );
    assert_eq!(pi_footer_model(std::slice::from_ref(&footer)), None);
    assert_eq!(pi_footer_model(&[footer, rule]), None);
}

fn is_status_bar_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("esc to interrupt")
        || lower.contains("? for shortcuts")
        || lower.contains("bypass permissions")
        || lower.contains("shift+tab")
        || trimmed.contains(" │ ")
}

fn is_turn_completed_footer(trimmed: &str) -> bool {
    if trimmed.starts_with('✻') || trimmed.starts_with('✶') || trimmed.starts_with('✽') {
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("worked for ")
            || lower.contains("cooked for ")
            || lower.contains("brewed for ")
            || lower.contains("churned for ")
            || lower.contains("baked for ")
            || lower.contains("cogitated for ")
            || lower.contains("done ")
        {
            return true;
        }
    }
    false
}

/// Keep complete metrics through a terminal repaint, but never across turns.
pub fn reconcile_working_status(
    previous: &mut Option<String>,
    incoming: Option<String>,
    working: bool,
    completed: bool,
) {
    if completed {
        *previous = None;
        return;
    }
    let Some(next) = incoming else {
        if !working {
            *previous = None;
        }
        return;
    };
    if next.contains('(') && !next.ends_with(')') {
        return;
    }
    if working
        && !next.contains('(')
        && previous.as_deref().is_some_and(|old| {
            old.split_once('(').is_some_and(|(label, _)| {
                label
                    .trim_end_matches([' ', '.', '…'])
                    .eq_ignore_ascii_case(next.trim_end_matches([' ', '.', '…']))
            })
        })
    {
        return;
    }
    *previous = Some(next);
}

/// Recognizes runtime working/thinking status lines such as
/// `• Working... (8s · thinking with max effort)`, `⠋ Streaming…`, or `Working (5s)`.
/// Returns the cleaned status text without the leading spinner/bullet glyph.
fn extract_working_status_line(trimmed: &str) -> Option<String> {
    if trimmed.is_empty() {
        return None;
    }
    // Spinner alphabets change between frames. Recognize the status text
    // after a symbol, rather than maintaining a partial list of animation frames.
    let first = trimmed.chars().next()?;
    let has_leading_glyph = !first.is_ascii() && !first.is_alphanumeric();
    let rest = if has_leading_glyph {
        trimmed[first.len_utf8()..]
            .trim_start_matches(['\u{fe0e}', '\u{fe0f}'])
            .trim_start()
    } else {
        trimmed
    };
    if rest.is_empty() {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    let is_status_prefix = [
        "working...",
        "working…",
        "working (",
        "thinking...",
        "thinking…",
        "thinking (",
        "streaming...",
        "streaming…",
        "streaming (",
        "reasoning...",
        "reasoning…",
        "reasoning (",
        "pondering...",
        "pondering…",
    ]
    .iter()
    .any(|p| lower.starts_with(p));
    let is_bare_with_glyph = has_leading_glyph
        && matches!(
            lower.as_str(),
            "working" | "thinking" | "streaming" | "reasoning" | "pondering"
        );
    if is_status_prefix || is_bare_with_glyph {
        Some(
            rest.trim_end_matches(['▍', '▎', '│', '|'])
                .trim_end()
                .to_string(),
        )
    } else {
        None
    }
}

fn is_transient_footer_line(trimmed: &str) -> bool {
    if extract_working_status_line(trimmed).is_some() {
        return true;
    }
    if let Some(first) = trimmed.chars().next() {
        if matches!(
            first,
            '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏'
        ) {
            return true;
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("esc to interrupt")
        || lower.contains("ctrl+c")
        || lower.contains("ctrl+o")
        || lower.contains("? for shortcuts")
        || lower.starts_with("∴ thinking")
        || lower == "thinking…"
        || lower == "thinking..."
        || lower == "working…"
        || lower == "working..."
        || is_status_bar_line(trimmed)
}

fn strip_prompt_sigils(s: &str) -> &str {
    let mut cur = s.trim();
    loop {
        let next = cur
            .strip_prefix('❯')
            .or_else(|| cur.strip_prefix('›'))
            .or_else(|| cur.strip_prefix('>'))
            .or_else(|| cur.strip_prefix('▎'))
            .or_else(|| cur.strip_prefix('│'))
            .map(str::trim_start);
        match next {
            Some(rest) if rest.len() < cur.len() => cur = rest,
            _ => return cur,
        }
    }
}

/// Search backward for `anchor_prompt` in `body` and return the index strictly after it
/// (skipping wrapped continuation lines of the prompt itself).
fn find_after_anchor_prompt(body: &[String], anchor_prompt: &str) -> Option<usize> {
    let first_line = anchor_prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let anchor_norm = collapse_ws(first_line);
    if anchor_norm.is_empty() {
        return None;
    }
    let full_norm = collapse_ws(anchor_prompt);

    let anchor_chars: Vec<char> = anchor_norm.chars().collect();
    let matched_idx = (0..body.len()).rev().find(|&i| {
        let line_clean = strip_prompt_sigils(&body[i]);
        let line_norm = collapse_ws(line_clean);
        if line_norm.is_empty() {
            return false;
        }
        if line_norm == anchor_norm {
            return true;
        }
        // Soft-wrapped long prompt: the rendered line is a substantial prefix of anchor_norm.
        let line_chars: Vec<char> = line_norm.chars().collect();
        if anchor_chars.len() >= 10
            && line_chars.len() >= 8
            && line_chars.len() < anchor_chars.len()
        {
            return anchor_norm.starts_with(&line_norm);
        }
        // Or anchor_norm is a substantial prefix of line_norm (e.g. timestamp suffix).
        if anchor_chars.len() >= 10 && line_chars.len() > anchor_chars.len() {
            return line_norm.starts_with(&anchor_norm);
        }
        false
    })?;

    // Advance past wrapped continuation lines of the prompt if any.
    let mut next_idx = matched_idx + 1;
    let first_matched = collapse_ws(strip_prompt_sigils(&body[matched_idx]));
    if full_norm.starts_with(&first_matched) && full_norm.len() > first_matched.len() {
        let mut consumed = first_matched.len();
        while next_idx < body.len() && consumed < full_norm.len() {
            let cont = collapse_ws(strip_prompt_sigils(&body[next_idx]));
            if cont.is_empty() {
                break;
            }
            let remaining = full_norm[consumed..].trim_start();
            if remaining.starts_with(&cont) {
                consumed = full_norm.len() - remaining.len() + cont.len();
                next_idx += 1;
            } else {
                break;
            }
        }
    }

    Some(next_idx)
}

fn find_after_last_persisted(
    body: &[String],
    last_persisted_assistant: Option<&str>,
) -> Option<usize> {
    let persisted = last_persisted_assistant?;
    let last_line = persisted
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.chars().count() >= 6)?;
    let needle = collapse_ws(last_line);
    let idx = (0..body.len()).rev().find(|&i| {
        let hay = collapse_ws(body[i].trim());
        !hay.is_empty() && (hay == needle || hay.ends_with(&needle) || needle.ends_with(&hay))
    })?;
    Some(idx + 1)
}

// A terminal tool card has no reliable closing delimiter. Stop at its header;
// let the structured transcript supply subsequent steps and replies.
fn before_tool_card(lines: &[String]) -> &[String] {
    let mut fence = None;
    for (i, line) in lines.iter().enumerate() {
        let s = line.trim();
        if let Some(marker) = ["```", "~~~"].into_iter().find(|m| s.starts_with(m)) {
            if fence == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker);
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        let next = lines.get(i + 1).map_or("", |l| l.trim_start());
        let tree = next.starts_with("└") || next.starts_with("├");
        let summary = tree
            && [
                "Reading ",
                "Running ",
                "Searching ",
                "Editing ",
                "Writing ",
                "Calling ",
            ]
            .iter()
            .any(|prefix| s.starts_with(prefix));
        let header = s
            .strip_prefix(['●', '⏺', '•', '◉', '○'])
            .map(str::trim_start);
        let tool_card = header.is_some_and(|h| {
            let tool = h.split([' ', '(', ':']).next().unwrap_or_default();
            let known = matches!(
                tool.to_ascii_lowercase().as_str(),
                "codemode"
                    | "bash"
                    | "read"
                    | "edit"
                    | "write"
                    | "grep"
                    | "find"
                    | "ls"
                    | "agent"
                    | "process"
                    | "multiedit"
                    | "glob"
                    | "webfetch"
                    | "websearch"
                    | "multi_tool_use.parallel"
                    | "get_subagent_result"
                    | "steer_subagent"
            );
            (known && (h == tool || h[tool.len()..].starts_with('(') || s.starts_with('●')))
                || (tree && (known || h.starts_with("Ran ") || h.starts_with("Explored")))
                || (s.starts_with('●') && tool.contains('_'))
        });
        if summary || tool_card || s.starts_with("└ $ ") || s.starts_with("└ ✓ ") {
            return &lines[..i];
        }
    }
    lines
}

/// Never use an answer from a previous user turn to suppress new tokens.
pub fn current_reply(messages: &[crate::infra::data::ConversationMessage]) -> Option<&str> {
    messages
        .iter()
        .rev()
        .take_while(|m| m.role != "user")
        .find(|m| !m.text.trim().is_empty())
        .map(|m| m.text.as_str())
}

fn clean_extracted_lines(raw_lines: &[String]) -> Vec<String> {
    let raw_lines = before_tool_card(raw_lines);
    let mut lines: Vec<String> = raw_lines.iter().map(|l| l.trim_end().to_string()).collect();

    // Trim leading blank lines, thinking headers (`∴ Thought for ...`), and working status lines.
    let mut start = 0usize;
    while start < lines.len() {
        let trimmed = lines[start].trim();
        if trimmed.is_empty()
            || is_thinking_header(trimmed)
            || extract_working_status_line(trimmed).is_some()
        {
            start += 1;
        } else {
            break;
        }
    }
    lines.drain(..start);

    // Trim trailing blank lines and transient working status lines.
    while lines
        .last()
        .is_some_and(|l| l.trim().is_empty() || extract_working_status_line(l.trim()).is_some())
    {
        lines.pop();
    }
    if lines.is_empty() {
        return lines;
    }

    // Strip runtime leading marker `⏺ ` on the first content line.
    let has_other_bullets = lines
        .iter()
        .skip(1)
        .any(|l| l.trim_start().starts_with("• "));
    if let Some(first) = lines.first_mut() {
        let trimmed_start = first.trim_start();
        if let Some(rest) = trimmed_start.strip_prefix('⏺') {
            *first = rest.trim_start().to_string();
        } else if let Some(rest) = trimmed_start.strip_prefix("• ") {
            // Only strip leading `• ` when it's a Codex-style turn marker (single paragraph,
            // not a bulleted list where subsequent lines also start with `• `).
            if !has_other_bullets && !first.starts_with("  ") {
                *first = rest.to_string();
            }
        }
    }

    // Dedent common 2-space indent when all non-empty lines after the first (or all lines)
    // share uniform indentation (typical of Pi / Antigravity).
    let non_empty_indents: Vec<usize> = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches(' ').len())
        .collect();
    if let Some(&min_indent) = non_empty_indents.iter().min() {
        if min_indent > 0 {
            let strip_n = min_indent.min(4);
            for line in &mut lines {
                if line.len() >= strip_n && line.as_bytes()[..strip_n].iter().all(|&b| b == b' ') {
                    line.drain(..strip_n);
                }
            }
        } else if lines.len() > 1 {
            // Pi often has line 0 stripped of `⏺  ` (indent 0) while continuation lines keep 2-3 spaces.
            let rest_min = lines
                .iter()
                .skip(1)
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.len() - l.trim_start_matches(' ').len())
                .min()
                .unwrap_or(0);
            if rest_min >= 2 {
                let strip_n = rest_min.min(3);
                for line in lines.iter_mut().skip(1) {
                    if line.len() >= strip_n
                        && line.as_bytes()[..strip_n].iter().all(|&b| b == b' ')
                    {
                        line.drain(..strip_n);
                    }
                }
            }
        }
    }

    // Final trim of empty edges.
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines
}

fn is_thinking_header(trimmed: &str) -> bool {
    if trimmed.starts_with('∴') {
        let lower = trimmed.to_ascii_lowercase();
        return lower.contains("thought for") || lower.contains("thinking");
    }
    false
}

/// Stitch newly visible scrolled lines onto `prev_streaming` when the anchor prompt has
/// scrolled off the top of the VT viewport.
fn stitch_scrolled_stream(prev_streaming: &str, visible_lines: &[String]) -> String {
    if visible_lines.is_empty() {
        return prev_streaming.to_string();
    }
    let prev_lines: Vec<String> = prev_streaming.lines().map(ToString::to_string).collect();
    if prev_lines.is_empty() {
        return visible_lines.join("\n");
    }

    let max_overlap = prev_lines.len().min(visible_lines.len()).min(16);

    // Try matching a suffix of `prev_lines` against any window in `visible_lines`.
    // Allow the very last line of `prev_lines` to be a prefix of the matched visible line
    // (for mid-line token appends).
    for overlap in (1..=max_overlap).rev() {
        let prev_slice = &prev_lines[prev_lines.len() - overlap..];
        // Require at least one non-empty line in the overlap to avoid matching blank lines.
        if !prev_slice.iter().any(|l| !l.trim().is_empty()) {
            continue;
        }
        let max_start = visible_lines.len() - overlap;
        for vis_start in 0..=max_start {
            let mut matched = true;
            for k in 0..overlap {
                let p = prev_slice[k].trim();
                let v = visible_lines[vis_start + k].trim();
                if k + 1 == overlap {
                    if p != v && !((overlap > 1 || p.chars().count() >= 4) && v.starts_with(p)) {
                        matched = false;
                        break;
                    }
                } else if p != v {
                    matched = false;
                    break;
                }
            }
            if matched {
                let mut merged = prev_lines[..prev_lines.len() - overlap].to_vec();
                merged.extend_from_slice(&visible_lines[vis_start..]);
                return merged.join("\n");
            }
        }
    }

    // No overlap found — preserve previous text rather than jumping erratically.
    prev_streaming.to_string()
}

/// Returns true when `extracted` (from a live VT screen) is already represented in
/// `persisted` (from the on-disk transcript), accounting for terminal soft-wrapping
/// (especially CJK wraps where newlines split words without spaces), stale truncated
/// streaming snapshots, and rendered vs raw Markdown syntax differences.
pub fn is_already_persisted(extracted: &str, persisted: &str) -> bool {
    let ext_norm = collapse_ws(extracted);
    let per_norm = collapse_ws(persisted);
    if ext_norm.is_empty() || per_norm.is_empty() {
        return false;
    }
    if ext_norm == per_norm || per_norm.contains(&ext_norm) {
        return true;
    }
    // Whitespace-free comparison handles CJK line wraps (`写文档\n都可以。` vs `写文档都可以。`)
    // and partial/truncated streaming snapshots (`写文档` vs `写文档都可以。`).
    let ext_compact: String = ext_norm.chars().filter(|c| !c.is_whitespace()).collect();
    let per_compact: String = per_norm.chars().filter(|c| !c.is_whitespace()).collect();
    if !ext_compact.is_empty()
        && (per_compact == ext_compact
            || (ext_compact.chars().count() >= 4 && per_compact.contains(&ext_compact)))
    {
        return true;
    }
    // Markdown-stripped comparison handles terminals that strip `**`, `` ` ``, `#`, etc.
    let strip_md = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '`' | '*' | '_' | '#' | '>'))
            .collect()
    };
    let ext_md = strip_md(&ext_norm);
    let per_md = strip_md(&per_norm);
    ext_md.chars().count() >= 8 && (per_md == ext_md || per_md.contains(&ext_md))
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn pi_tool_frame_never_repeats_markdown_or_exposes_tool_payload() {
        let screen = lines(&[
            "❯ 不要特殊样式",
            " 抱歉，我误解了范围。@文件 和 /skill 都按普通正文显示。",
            " 补全照常用。",
            "",
            " ● codemode",
            "   let b=load('b');",
            "   └ ✓ edit { args }",
            "   ==> text 1/5 <==",
            "   Successfully replaced 1 block",
        ]);
        let persisted = "抱歉，我误解了范围。`@文件` 和 `/skill` 都按普通正文显示。补全照常用。";
        let res =
            extract_live_chat_stream(&screen, Some("不要特殊样式"), "", Some(persisted), false);
        assert!(res.already_persisted && res.text.is_empty(), "{res:?}");
        let live = extract_live_chat_stream(&screen, Some("不要特殊样式"), "", None, false);
        assert!(live.text.ends_with("补全照常用。"), "{live:?}");
        let scrolled =
            extract_live_chat_stream(&screen[2..], Some("不要特殊样式"), &live.text, None, false);
        assert_eq!(scrolled.text, live.text);
    }

    #[test]
    fn tool_boundaries_preserve_markdown_and_ordinary_bullets() {
        let body = lines(&[
            "• Read the instructions",
            "• Write a test",
            "```text",
            "● codemode",
            "```",
        ]);
        assert_eq!(before_tool_card(&body), body);
        for header in ["● codemode", "⏺ Bash(ls)", "● read src/lib.rs"] {
            let frame = lines(&["Answer", header, "private tool output"]);
            assert_eq!(before_tool_card(&frame), &frame[..1]);
        }
    }

    #[test]
    fn pi_working_and_tool_summary_are_not_reply_text() {
        for glyph in ["◊", "◇", "⋄", "⠋", "•"] {
            let screen = lines(&[
                "❯ question",
                "Reading 1 file, running 1 shell command…",
                "  └ $ rg -n secret",
                "      more arguments",
                "",
                &format!("{glyph} Working… (7m 49s · ↓ 10k tokens)"),
            ]);
            let result = extract_live_chat_stream(&screen, Some("question"), "", None, false);
            assert_eq!(result.text, "");
            assert_eq!(
                result.working_status.as_deref(),
                Some("Working… (7m 49s · ↓ 10k tokens)")
            );
        }
    }

    #[test]
    fn extracts_pi_live_stream_and_strips_chrome() {
        let screen = lines(&[
            " 写一篇几百字的小作文看看你的水平",
            " ∴ Thought for 10s",
            "⏺  夏末的风总带着一丝若有若无的桂花香。",
            "   傍晚时分，街角的路灯次第亮起。",
            "⠋ Streaming…",
            "────────────────────────────────────────",
            "",
            "────────────────────────────────────────",
            "Codes │ deepseek-v4.1-flash · max │ 24%",
        ]);
        let res = extract_live_chat_stream(
            &screen,
            Some("写一篇几百字的小作文看看你的水平"),
            "",
            None,
            false,
        );
        assert!(!res.turn_completed);
        assert_eq!(
            res.text,
            "夏末的风总带着一丝若有若无的桂花香。\n傍晚时分，街角的路灯次第亮起。"
        );
    }

    #[test]
    fn detects_pi_turn_completed_footer() {
        let screen = lines(&[
            " hello",
            "⏺  Hi there!",
            "✻ Worked for 4s · done 3:15 PM",
            "────────────────────────────────────────",
            "",
            "────────────────────────────────────────",
            "Codes │ claude-sonnet │ 12%",
        ]);
        let res = extract_live_chat_stream(&screen, Some("hello"), "", None, false);
        assert!(res.turn_completed);
        assert_eq!(res.text, "Hi there!");
    }

    #[test]
    fn extracts_antigravity_indented_stream() {
        let screen = lines(&[
            "  > 检查台湾节点状态",
            "  已将台湾节点切换到备用线路。",
            "  • 延迟：42ms",
            "  • 丢包率：0%",
            "────────────────────────────────────────",
            " > ",
            "────────────────────────────────────────",
            "Codes │ Gemini 4 Neon │ Medium",
        ]);
        let res = extract_live_chat_stream(&screen, Some("检查台湾节点状态"), "", None, false);
        assert_eq!(
            res.text,
            "已将台湾节点切换到备用线路。\n• 延迟：42ms\n• 丢包率：0%"
        );
    }

    #[test]
    fn extracts_claude_and_codex_prompts() {
        let claude = lines(&[
            "❯ explain ownership",
            "⏺ Rust ownership ensures memory safety without GC.",
            "  Each value has a single owner.",
            "────────────────────────────────────────",
            "❯ ",
            "────────────────────────────────────────",
            "  bypass permissions on · esc to interrupt",
        ]);
        let res = extract_live_chat_stream(&claude, Some("explain ownership"), "", None, false);
        assert_eq!(
            res.text,
            "Rust ownership ensures memory safety without GC.\nEach value has a single owner."
        );

        let codex = lines(&[
            "› list files",
            "• Found 3 Rust crates in the workspace.",
            "────────────────────────────────────────",
            "› ",
            "────────────────────────────────────────",
            "? for shortcuts",
        ]);
        let res2 = extract_live_chat_stream(&codex, Some("list files"), "", None, false);
        assert_eq!(res2.text, "Found 3 Rust crates in the workspace.");
    }

    #[test]
    fn stitches_long_scrolled_reply_and_mid_line_tokens() {
        let prev = "Line 1\nLine 2\nLine 3 partial";
        let screen = lines(&[
            "Line 2",
            "Line 3 partial completed!",
            "Line 4 new paragraph",
            "────────────────────────────────────────",
            "",
            "────────────────────────────────────────",
            "Codes │ model",
        ]);
        let res =
            extract_live_chat_stream(&screen, Some("prompt scrolled off top"), prev, None, false);
        assert_eq!(
            res.text,
            "Line 1\nLine 2\nLine 3 partial completed!\nLine 4 new paragraph"
        );
    }

    #[test]
    fn deduplicates_against_persisted_assistant_text() {
        let screen = lines(&[
            "❯ ping",
            "⏺ Pong!",
            "────────────────────────────────────────",
            "❯ ",
            "────────────────────────────────────────",
        ]);
        let res = extract_live_chat_stream(&screen, Some("ping"), "", Some("Pong!"), false);
        assert!(res.text.is_empty());
    }

    #[test]
    fn stabilizes_unclosed_code_fence() {
        let open = "Here is code:\n```rust\nfn main() {";
        let stabilized = stabilize_streaming_markdown(open);
        assert!(stabilized.ends_with("\n```"));

        let closed = "```rust\nfn main() {}\n```";
        assert!(matches!(
            stabilize_streaming_markdown(closed),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn strips_pi_working_indicator_and_captures_working_status() {
        let screen = lines(&[
            " 你好",
            "• Working... (8s · thinking with max effort)",
            "────────────────────────────────────────",
            "",
            "────────────────────────────────────────",
            "Codes │ glm-5 · max │ 12%",
        ]);
        let res = extract_live_chat_stream(&screen, Some("你好"), "", None, false);
        assert!(
            res.text.is_empty(),
            "working status line must never leak into chat_streaming_text: {:?}",
            res.text
        );
        assert_eq!(
            res.working_status.as_deref(),
            Some("Working... (8s · thinking with max effort)")
        );
        assert!(!res.turn_completed);
    }

    #[test]
    fn deduplicates_cjk_wrapped_and_truncated_snapshots_against_persisted() {
        let persisted =
            "在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档都可以。";
        // Case 1: soft-wrapped across two terminal lines (no spaces in CJK)
        let wrapped_screen = lines(&[
            " 在吗",
            "⏺  在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档",
            "   都可以。",
            "────────────────────────────────────────",
            "",
            "────────────────────────────────────────",
        ]);
        let res1 =
            extract_live_chat_stream(&wrapped_screen, Some("在吗"), "", Some(persisted), false);
        assert!(res1.text.is_empty());
        assert!(res1.already_persisted);

        // Case 2: truncated stale streaming snapshot
        let truncated = "在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档";
        assert!(is_already_persisted(truncated, persisted));

        // Case 3: markdown markers stripped on terminal screen
        assert!(is_already_persisted(
            "Use cargo test to verify changes.",
            "Use `cargo test` to **verify** changes."
        ));
    }
}
