//! Live working-status & turn-completion detection from hosted tmux VT screens for Chat mode.
//!
//! Conversation content in Chat mode comes **strictly** from SeshKit structured activity via
//! `corral_core::chat_projection::project_activity()` (matching Mac/iOS Option A). This module
//! never scrapes terminal body lines into assistant message text, preventing internal reasoning
//! (`▸ Thought for ...`), tool stdout, banners, and runtime chrome from leaking into Chat mode.
//! Live VT frames supply only the transient `working_status` pill pinned above the composer and
//! turn-completion freshness triggers.

use std::borrow::Cow;

/// Transient status extracted strictly from the bottom chrome / footer strip of a live VT screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveStatusResult {
    /// Transient runtime working/thinking status stripped from the live screen
    /// (e.g. `Working... (8s · thinking with max effort)`), displayed pinned above the composer.
    pub working_status: Option<String>,
    /// True when the live screen displays a turn-completion footer (e.g. `✻ Worked for 15s`).
    pub turn_completed: bool,
}

/// Extract only transient `working_status` and `turn_completed` from the bottom footer area
/// of `screen_lines`. Never extracts conversation body text.
pub fn extract_live_working_status(screen_lines: &[String]) -> LiveStatusResult {
    if screen_lines.is_empty() {
        return LiveStatusResult::default();
    }
    let (_body, turn_completed, working_status) = split_screen(screen_lines);
    LiveStatusResult {
        working_status,
        turn_completed,
    }
}

fn split_screen(screen_lines: &[String]) -> (&[String], bool, Option<String>) {
    // 1. Strip bottom input box + status bar chrome.
    let mut end = strip_bottom_chrome(screen_lines);

    // 2. Inspect trailing transient footers, spinners, and keyboard hints above the divider.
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

/// Never use an answer from a previous user turn to suppress new tokens.
pub fn current_reply(messages: &[crate::infra::data::ConversationMessage]) -> Option<&str> {
    messages
        .iter()
        .rev()
        .take_while(|m| m.role != "user")
        .find(|m| !m.text.trim().is_empty())
        .map(|m| m.text.as_str())
}

/// Returns true when `extracted` (from a structured stream draft) is already represented in
/// `persisted` (from the on-disk transcript).
pub fn is_already_persisted(extracted: &str, persisted: &str) -> bool {
    let ext_norm = collapse_ws(extracted);
    let per_norm = collapse_ws(persisted);
    if ext_norm.is_empty() || per_norm.is_empty() {
        return false;
    }
    if ext_norm == per_norm || per_norm.contains(&ext_norm) {
        return true;
    }
    let ext_compact: String = ext_norm.chars().filter(|c| !c.is_whitespace()).collect();
    let per_compact: String = per_norm.chars().filter(|c| !c.is_whitespace()).collect();
    if !ext_compact.is_empty()
        && (per_compact == ext_compact
            || (ext_compact.chars().count() >= 4 && per_compact.contains(&ext_compact)))
    {
        return true;
    }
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

    #[test]
    fn extracts_working_status_and_turn_completion_without_body_scraping() {
        for glyph in ["◊", "◇", "⋄", "⠋", "•"] {
            let screen = lines(&[
                "❯ question",
                "▸ Thought for 8s, 556 tokens",
                "Internal reasoning that must never be scraped.",
                &format!("{glyph} Working… (7m 49s · ↓ 10k tokens)"),
                "────────────────────────────────────────",
                " > ",
                "────────────────────────────────────────",
            ]);
            let status = extract_live_working_status(&screen);
            assert_eq!(
                status.working_status.as_deref(),
                Some("Working… (7m 49s · ↓ 10k tokens)")
            );
            assert!(!status.turn_completed);
        }

        let completed = lines(&[
            " hello",
            "✻ Worked for 4s · done 3:15 PM",
            "────────────────────────────────────────",
            "",
            "────────────────────────────────────────",
            "Codes │ claude-sonnet │ 12%",
        ]);
        let status = extract_live_working_status(&completed);
        assert!(status.turn_completed);
        assert!(status.working_status.is_none());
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
    fn deduplicates_cjk_wrapped_and_truncated_snapshots_against_persisted() {
        let persisted =
            "在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档都可以。";
        let truncated = "在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档";
        assert!(is_already_persisted(truncated, persisted));
        assert!(is_already_persisted(
            "Use cargo test to verify changes.",
            "Use `cargo test` to **verify** changes."
        ));
    }
}
