//! Interactive question detection and native answering for remote clients
//! (`session.prompts` and `input.question`), with full parity to legacy Python
//! `corral.remote.questions`, `corral.remote.richmsg`, and Apple `PromptModels.swift`.
//!
//! Verified per-runtime native paths (see `docs/REMOTE_KNOWLEDGE_BASE.md`):
//! - Claude Code `AskUserQuestion`: hosted tmux picker keys (digits, multi-select
//!   checklist screen state, preview notes `n`, review tab `1`).
//! - Codex `request_user_input`: hosted tmux picker keys (digits, `Down`+`Enter`
//!   custom text, `Tab` note).
//! - Codex `request_user_input_async`: native `<send_user_message_question_reply>`
//!   envelope via hosted tmux paste + Enter; never falls back to plain chat.
//! - Antigravity `ask_question`: hosted tmux picker (`Up`/`Down`, `Space` XOR
//!   toggles, `Write-in...` paste, `Question cur/total:` tracking & `Left` rewind).
//! - OpenCode `question`: `opencode api GET/POST /api/session/<id>/form[/<id>/reply]`.
//! - Other runtimes (Cursor, Pi, Kimi): listed with `allow_custom=false`; answering
//!   returns `unavailable` without touching the terminal.

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::chat_projection::extract_question_meta;

const KEY_RUNTIMES: &[&str] = &["claude", "codex", "antigravity"];
const ANSWERABLE_RUNTIMES: &[&str] = &["claude", "codex", "antigravity", "opencode"];
const ASYNC_TOOL: &str = "request_user_input_async";
const ASYNC_OPEN: &str = "<send_user_message_question_reply>";
const ASYNC_CLOSE: &str = "</send_user_message_question_reply>";

const MAX_ANSWER_CHARS: usize = 4000;
const KEY_GAP: Duration = Duration::from_millis(300);
const PASTE_GAP: Duration = Duration::from_millis(450);
const SETTLE_TIMEOUT: Duration = Duration::from_millis(4000);
const SETTLE_POLL: Duration = Duration::from_millis(250);
const AG_PAGE_WAIT: Duration = Duration::from_millis(1500);
const AG_PAGE_POLL: Duration = Duration::from_millis(100);

const CLAUDE_PICKER_MARKERS: &[&str] = &["Enter to select", "Ready to submit your answers?"];
const CODEX_PICKER_MARKERS: &[&str] = &["to submit answer", "to submit all"];
const ANTIGRAVITY_PICKER_MARKERS: &[&str] = &[
    "enter Select · esc Skip",
    "enter Submit · esc Skip",
    "enter Submit All · esc Skip",
    "enter Write-in · esc Skip",
    "enter Submit · esc Back",
    "enter Submit All · esc Back",
];
const AG_WRITE_IN_MARKERS: &[&str] = &["enter Submit · esc Back", "enter Submit All · esc Back"];

#[derive(Clone, Debug)]
pub struct QuestionSession {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub cwd: String,
    pub path: String,
    pub pane: Option<String>,
    pub live: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryStep {
    Keys(Vec<String>),
    PasteText(String),
}

pub fn is_key_runtime(rt: &str) -> bool {
    KEY_RUNTIMES.contains(&rt)
}

pub fn is_answerable_runtime(rt: &str) -> bool {
    ANSWERABLE_RUNTIMES.contains(&rt)
}

/// Typed option metadata for an interactive prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPromptOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

/// Typed representation of a pending interactive question prompt shared across clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPrompt {
    pub id: String,
    pub request_id: String,
    pub question_id: String,
    pub name: String,
    pub prompt: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub options: Vec<PendingPromptOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "default_true")]
    pub allow_custom: bool,
    #[serde(default)]
    pub custom_needs_choice: bool,
    #[serde(default)]
    pub is_secret: bool,
    #[serde(default)]
    pub blocks_input: bool,
}

fn default_true() -> bool {
    true
}

/// Typed answer payload for a single question inside a pending prompt group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswerInput {
    pub question_id: String,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub text: String,
}

/// Parses wire JSON prompt entries (from `pending_prompts`) into typed `PendingPrompt` rows.
pub fn parse_pending_prompts(raw: &[Value]) -> Vec<PendingPrompt> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let get_str = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let id = get_str("id");
        let request_id = get_str("request_id");
        let question_id = get_str("question_id");
        if request_id.is_empty() || question_id.is_empty() {
            continue;
        }
        let name = get_str("name");
        let prompt = {
            let p = get_str("prompt");
            if p.is_empty() {
                get_str("summary")
            } else {
                p
            }
        };
        let header = get_str("header");
        let detail = get_str("detail");
        let mut options = Vec::new();
        if let Some(arr) = obj.get("option_details").and_then(Value::as_array) {
            for (idx, item) in arr.iter().enumerate() {
                let Some(o) = item.as_object() else {
                    continue;
                };
                let label = o
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if label.is_empty() {
                    continue;
                }
                let oid = o
                    .get("id")
                    .and_then(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| idx.to_string());
                let description = o
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let value = o.get("value").cloned();
                options.push(PendingPromptOption {
                    id: oid,
                    label,
                    description,
                    value,
                });
            }
        } else if let Some(arr) = obj.get("options").and_then(Value::as_array) {
            for (idx, item) in arr.iter().enumerate() {
                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                    options.push(PendingPromptOption {
                        id: idx.to_string(),
                        label: s.to_string(),
                        description: None,
                        value: None,
                    });
                }
            }
        }
        out.push(PendingPrompt {
            id,
            request_id,
            question_id,
            name,
            prompt,
            header,
            detail,
            options,
            multi_select: obj
                .get("multi_select")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            allow_custom: obj
                .get("allow_custom")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            custom_needs_choice: obj
                .get("custom_needs_choice")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_secret: obj
                .get("is_secret")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            blocks_input: obj
                .get("blocks_input")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    out
}

/// Typed wrapper around [`pending_prompts`] for in-process Rust clients such as `corral-tui`.
pub fn pending_prompts_typed(session: &QuestionSession, messages: &[Value]) -> Vec<PendingPrompt> {
    let raw = pending_prompts(session, messages);
    parse_pending_prompts(&raw)
}

/// Serializes typed answer inputs into the wire JSON array accepted by [`answer`].
pub fn answers_to_wire(answers: &[QuestionAnswerInput]) -> Value {
    json!(answers
        .iter()
        .map(|a| json!({
            "question_id": a.question_id,
            "selected": a.selected,
            "text": a.text,
        }))
        .collect::<Vec<_>>())
}

/// Strips ANSI CSI, OSC, and 2-byte ESC escape sequences from terminal screen captures.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    // CSI: ESC [ [0-9;?]* [A-Za-z]
                    i += 2;
                    while i < bytes.len()
                        && (bytes[i].is_ascii_digit() || matches!(bytes[i], b';' | b'?'))
                    {
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL or ESC \)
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
                }
                _ => {
                    i += 2;
                }
            }
            continue;
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_spaces(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn picker_markers_for(runtime: &str) -> &'static [&'static str] {
    match runtime {
        "claude" => CLAUDE_PICKER_MARKERS,
        "codex" => CODEX_PICKER_MARKERS,
        "antigravity" => ANTIGRAVITY_PICKER_MARKERS,
        _ => &[],
    }
}

/// Returns true when one footer line belongs to an open Claude, Codex, or Antigravity picker.
pub fn footer_shows_picker(line: &str) -> bool {
    let compact = collapse_spaces(line);
    CLAUDE_PICKER_MARKERS
        .iter()
        .chain(CODEX_PICKER_MARKERS.iter())
        .chain(ANTIGRAVITY_PICKER_MARKERS.iter())
        .any(|marker| line.contains(marker) || compact.contains(marker))
}

pub fn picker_visible(runtime: &str, screen: &str) -> bool {
    let compact = collapse_spaces(screen);
    picker_markers_for(runtime)
        .iter()
        .any(|marker| screen.contains(marker) || compact.contains(marker))
}

fn antigravity_write_in_open(screen: &str) -> bool {
    let compact = collapse_spaces(screen);
    AG_WRITE_IN_MARKERS
        .iter()
        .any(|marker| screen.contains(marker) || compact.contains(marker))
}

/// Parses `^\s*Question\s+(\d+)/(\d+):` on `line`, returning 0-based `(current, total)`.
fn parse_ag_question_header_line(line: &str) -> Option<(usize, usize)> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("Question")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let colon = rest.find(':')?;
    let frac = &rest[..colon];
    let (cur_s, total_s) = frac.split_once('/')?;
    if cur_s.is_empty()
        || total_s.is_empty()
        || !cur_s.bytes().all(|b| b.is_ascii_digit())
        || !total_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let cur = cur_s.parse::<usize>().ok()?;
    let total = total_s.parse::<usize>().ok()?;
    if cur >= 1 && cur <= total {
        Some((cur - 1, total))
    } else {
        None
    }
}

/// Returns 0-based `(current, total)` from the last `Question cur/total:` line on screen.
pub fn antigravity_question_index(screen: &str) -> Option<(usize, usize)> {
    let mut found = None;
    for line in screen.lines() {
        if let Some(pair) = parse_ag_question_header_line(line) {
            found = Some(pair);
        }
    }
    found
}

/// Parses `^\s*(>)?\s*(\d+)\.\s+(.*)$`.
fn parse_ag_row(line: &str) -> Option<(bool, usize, &str)> {
    let mut s = line.trim_start();
    let has_cursor = if let Some(after) = s.strip_prefix('>') {
        s = after.trim_start();
        true
    } else {
        false
    };
    let dot = s.find('.')?;
    let num_s = &s[..dot];
    if num_s.is_empty() || !num_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let after_dot = &s[dot + 1..];
    if !after_dot.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = after_dot.trim_start();
    let num = num_s.parse::<usize>().ok()?;
    Some((has_cursor, num, rest))
}

/// Parses `^\s*(>)?\s*(\d+)\.\s+\[([xX ])\]`.
fn parse_ag_multi_row(line: &str) -> Option<(bool, usize, bool)> {
    let (has_cursor, num, rest) = parse_ag_row(line)?;
    let inner = rest.strip_prefix('[')?;
    let mut chars = inner.chars();
    let mark = chars.next()?;
    if chars.next()? != ']' {
        return None;
    }
    if !matches!(mark, 'x' | 'X' | ' ') {
        return None;
    }
    Some((has_cursor, num, mark != ' '))
}

/// `(ticked option positions, cursor row, has_write_in)` of an open Antigravity picker.
/// Rows count from 0: `0..count-1` are options, `count` is `Write-in...` (or `✓ <preview>`).
pub fn antigravity_screen_state(
    screen: &str,
    count: usize,
    multi_select: bool,
) -> Option<(HashSet<usize>, usize, bool)> {
    let lines: Vec<&str> = screen.lines().collect();
    let header_idx = lines
        .iter()
        .rposition(|line| parse_ag_question_header_line(line).is_some());
    let tail: &[&str] = if let Some(idx) = header_idx {
        &lines[idx + 1..]
    } else {
        let start_idx = lines.iter().rposition(|line| {
            if multi_select {
                parse_ag_multi_row(line).is_some_and(|(_, num, _)| num == 1)
            } else {
                parse_ag_row(line).is_some_and(|(_, num, _)| num == 1)
            }
        })?;
        &lines[start_idx..]
    };

    let mut ticked = HashSet::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<usize> = None;
    let mut has_write_in = false;

    for line in tail {
        let stripped = line.trim();
        if stripped.starts_with("Your answer:")
            || line.contains("↑/↓ Navigate")
            || footer_shows_picker(line)
        {
            break;
        }
        if multi_select {
            if let Some((has_cur, num, checked)) = parse_ag_multi_row(line) {
                if num >= 1 && num <= count {
                    let row = num - 1;
                    seen.insert(row);
                    if checked {
                        ticked.insert(row);
                    }
                    if has_cur {
                        cursor = Some(row);
                    }
                }
            } else if let Some((has_cur, num, rest)) = parse_ag_row(line) {
                if num == count + 1 {
                    seen.insert(count);
                    has_write_in = rest.trim().starts_with('✓');
                    if has_cur {
                        cursor = Some(count);
                    }
                }
            }
        } else if let Some((has_cur, num, rest)) = parse_ag_row(line) {
            if num >= 1 && num <= count + 1 {
                let row = num - 1;
                seen.insert(row);
                if has_cur {
                    cursor = Some(row);
                }
                if row == count {
                    has_write_in = rest.trim().starts_with('✓');
                }
            }
        }
    }

    let cursor = cursor?;
    if seen.len() != count + 1 {
        return None;
    }
    Some((ticked, cursor, has_write_in))
}

/// Parses Claude multi-select row `^\s*(❯)?\s*(\d+)\.\s+\[(.)\]`.
fn parse_claude_check_row(line: &str) -> Option<(bool, usize, bool)> {
    let mut s = line.trim_start();
    let has_cursor = if let Some(after) = s.strip_prefix('❯') {
        s = after.trim_start();
        true
    } else {
        false
    };
    let dot = s.find('.')?;
    let num_s = &s[..dot];
    if num_s.is_empty() || !num_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let after_dot = &s[dot + 1..];
    if !after_dot.starts_with(char::is_whitespace) {
        return None;
    }
    let inner = after_dot.trim_start().strip_prefix('[')?;
    let mut chars = inner.chars();
    let mark = chars.next()?;
    if chars.next()? != ']' {
        return None;
    }
    let num = num_s.parse::<usize>().ok()?;
    Some((has_cursor, num, !mark.is_whitespace()))
}

fn parse_claude_submit_row(line: &str) -> Option<bool> {
    let mut s = line.trim();
    let has_cursor = if let Some(after) = s.strip_prefix('❯') {
        s = after.trim_start();
        true
    } else {
        false
    };
    if s == "Submit" {
        Some(has_cursor)
    } else {
        None
    }
}

fn parse_claude_chat_row(line: &str) -> Option<bool> {
    let mut s = line.trim_start();
    let has_cursor = if let Some(after) = s.strip_prefix('❯') {
        s = after.trim_start();
        true
    } else {
        false
    };
    let dot = s.find('.')?;
    let num_s = &s[..dot];
    if num_s.is_empty() || !num_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let rest = s[dot + 1..].trim_start();
    if rest.starts_with("Chat about this") {
        Some(has_cursor)
    } else {
        None
    }
}

/// `(ticked option positions, cursor row)` of an open Claude multi-select picker.
/// Rows count from 0: options `0..count-1`, `count` = Type something, `count + 1` = Submit,
/// `count + 2` = Chat about this.
pub fn claude_checklist(screen: &str, count: usize) -> Option<(HashSet<usize>, usize)> {
    let lines: Vec<&str> = screen.lines().collect();
    let start_idx = lines
        .iter()
        .rposition(|line| parse_claude_check_row(line).is_some_and(|(_, num, _)| num == 1))?;
    let mut ticked = HashSet::new();
    let mut cursor: Option<usize> = None;
    let mut rows: usize = 0;

    for line in &lines[start_idx..] {
        if let Some((has_cur, num, checked)) = parse_claude_check_row(line) {
            if num >= 1 {
                let row = num - 1;
                rows = rows.max(row + 1);
                if checked && row < count {
                    ticked.insert(row);
                }
                if has_cur {
                    cursor = Some(row);
                }
            }
        } else if let Some(has_cur) = parse_claude_submit_row(line) {
            if has_cur {
                cursor = Some(count + 1);
            }
        } else if let Some(has_cur) = parse_claude_chat_row(line) {
            if has_cur {
                cursor = Some(count + 2);
            }
        }
    }

    let cursor = cursor?;
    if rows != count + 1 {
        return None;
    }
    Some((ticked, cursor))
}

pub fn question_on_screen(questions: &[Value], screen: &str, runtime: &str) -> bool {
    let flat = strip_spaces(screen);
    let mut target_index = 0usize;
    if runtime == "antigravity" {
        if let Some((cur_idx, total)) = antigravity_question_index(screen) {
            if total != questions.len() || cur_idx >= questions.len() {
                return false;
            }
            target_index = cur_idx;
        }
    }
    let Some(first) = questions.get(target_index) else {
        return false;
    };
    let mut probes: Vec<String> = Vec::new();
    if let Some(p) = first.get("prompt").and_then(Value::as_str) {
        probes.push(p.to_string());
    }
    if let Some(first_opt) = first
        .get("option_details")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|o| o.get("label"))
        .and_then(Value::as_str)
    {
        probes.push(first_opt.to_string());
    }
    for probe in probes {
        let needle: String = strip_spaces(&probe).chars().take(24).collect();
        if !needle.is_empty() && flat.contains(&needle) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Prompt entry construction & listing (`session.prompts`)
// ---------------------------------------------------------------------------

/// Builds `session.prompts` wire rows from normalized per-question metadata
/// (1-to-1 parity with legacy Python `richmsg.prompt_entries`).
pub fn prompt_entries(
    request_id: &str,
    name: &str,
    questions: &[Value],
    detail: &str,
    allow_custom_override: Option<bool>,
) -> Vec<Value> {
    let multi = questions.len() > 1;
    let mut entries = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        let mut option_details: Vec<Value> = Vec::new();
        let mut option_labels: Vec<String> = Vec::new();
        if let Some(opts) = question.get("options").and_then(Value::as_array) {
            for (opt_idx, opt) in opts.iter().enumerate() {
                if let Some(obj) = opt.as_object() {
                    let label = obj
                        .get("label")
                        .or_else(|| obj.get("title"))
                        .or_else(|| obj.get("value"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if label.is_empty() {
                        continue;
                    }
                    let oid = obj
                        .get("id")
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| v.as_u64().map(|n| n.to_string()))
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| opt_idx.to_string());
                    let mut row = json!({
                        "id": oid,
                        "label": label,
                    });
                    if let Some(desc) = obj
                        .get("description")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        row["description"] = json!(desc);
                    }
                    if let Some(val) = obj.get("value") {
                        row["value"] = val.clone();
                    }
                    option_labels.push(label);
                    option_details.push(row);
                } else if let Some(s) = opt.as_str().filter(|s| !s.is_empty()) {
                    option_labels.push(s.to_string());
                    option_details.push(json!({
                        "id": opt_idx.to_string(),
                        "label": s,
                    }));
                }
            }
        }
        let prompt = question
            .get("prompt")
            .or_else(|| question.get("question"))
            .or_else(|| question.get("header"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(name);
        let custom = allow_custom_override.unwrap_or_else(|| {
            question
                .get("allow_custom")
                .or_else(|| question.get("allowCustom"))
                .or_else(|| question.get("custom"))
                .and_then(Value::as_bool)
                .unwrap_or(true)
        });
        let question_id = if name == ASYNC_TOOL {
            serde_json::to_string(&json!([ASYNC_TOOL, request_id, index]))
                .unwrap_or_else(|_| format!("{request_id}:{index}"))
        } else {
            question
                .get("id")
                .or_else(|| question.get("question_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| index.to_string())
        };
        let row_id = if multi {
            format!("{request_id}:{index}")
        } else {
            request_id.to_string()
        };
        let mut entry = json!({
            "id": row_id,
            "name": name,
            "summary": prompt,
            "prompt": prompt,
            "options": option_labels,
            "request_id": request_id,
            "question_id": question_id,
            "multi_select": question
                .get("multi_select")
                .or_else(|| question.get("multiSelect"))
                .or_else(|| question.get("is_multi_select"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            "allow_custom": custom,
            "custom_needs_choice": question
                .get("custom_needs_choice")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            "is_secret": question
                .get("is_secret")
                .or_else(|| question.get("isSecret"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            "option_details": option_details,
        });
        if let Some(header) = question
            .get("header")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            entry["header"] = json!(header);
        }
        if !detail.is_empty() && !multi {
            entry["detail"] = json!(detail);
        }
        entries.push(entry);
    }
    entries
}

fn prompt_entries_for_tool(tool: &Value) -> Vec<Value> {
    let base_id = tool
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("q-0");
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("AskUserQuestion");
    let summary = tool.get("summary").and_then(Value::as_str).unwrap_or("");
    let detail = tool.get("detail").and_then(Value::as_str).unwrap_or("");

    if let Some(meta) = tool
        .get("questions_meta")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        return prompt_entries(base_id, name, meta, detail, None);
    }
    if let Some(raw_input) = tool.get("input").filter(|v| !v.is_null()) {
        let meta = extract_question_meta("question", Some(raw_input));
        if !meta.is_empty() {
            return prompt_entries(base_id, name, &meta, detail, None);
        }
    }
    if let Some(groups) = tool
        .get("questions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let synthesized: Vec<Value> = groups
            .iter()
            .enumerate()
            .filter_map(|(idx, g)| {
                let obj = g.as_object()?;
                let q_summary = obj
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(summary);
                let opts: Vec<Value> = obj
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .enumerate()
                            .filter_map(|(oi, v)| {
                                v.as_str()
                                    .map(|l| json!({ "id": oi.to_string(), "label": l }))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some(json!({
                    "id": idx.to_string(),
                    "prompt": q_summary,
                    "options": opts,
                }))
            })
            .collect();
        if !synthesized.is_empty() {
            return prompt_entries(base_id, name, &synthesized, detail, None);
        }
    }

    let opts: Vec<Value> = tool
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(oi, v)| {
                    let label = v
                        .as_str()
                        .or_else(|| v.get("label").and_then(Value::as_str))?;
                    if label.is_empty() {
                        return None;
                    }
                    Some(json!({ "id": oi.to_string(), "label": label }))
                })
                .collect()
        })
        .unwrap_or_default();
    let prompt_text = if !summary.is_empty() {
        summary
    } else if !detail.is_empty() {
        detail
    } else {
        name
    };
    prompt_entries(
        base_id,
        name,
        &[json!({
            "id": "0",
            "prompt": prompt_text,
            "options": opts,
        })],
        detail,
        None,
    )
}

fn is_running_question_tool(tool: &Value) -> bool {
    tool.get("kind").and_then(Value::as_str) == Some("question")
        && matches!(
            tool.get("status").and_then(Value::as_str),
            Some("running" | "pending")
        )
}

fn message_supersedes_prompts(msg: &Value) -> bool {
    if msg
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.trim().is_empty())
    {
        return true;
    }
    if let Some(tools) = msg.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if !is_running_question_tool(tool) {
                return true;
            }
        }
    }
    false
}

fn retained_async_prompts(messages: &[Value]) -> Vec<Value> {
    let mut candidate: Option<&Value> = None;
    let mut candidate_seq: i64 = -1;
    for msg in messages {
        let seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);
        if let Some(tools) = msg.get("tools").and_then(Value::as_array) {
            for tool in tools {
                if is_running_question_tool(tool)
                    && tool.get("name").and_then(Value::as_str) == Some(ASYNC_TOOL)
                    && seq >= candidate_seq
                {
                    candidate = Some(tool);
                    candidate_seq = seq;
                }
            }
        }
    }
    let Some(tool) = candidate else {
        return Vec::new();
    };
    for msg in messages {
        let seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);
        if seq > candidate_seq
            && msg.get("role").and_then(Value::as_str) == Some("user")
            && msg
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.trim().is_empty())
        {
            return Vec::new();
        }
    }
    prompt_entries_for_tool(tool)
}

pub fn pending_prompts_from_messages(messages: &[Value]) -> Vec<Value> {
    let mut superseded = false;
    for msg in messages.iter().rev() {
        if let Some(tools) = msg.get("tools").and_then(Value::as_array) {
            let running: Vec<&Value> = tools
                .iter()
                .filter(|t| is_running_question_tool(t))
                .collect();
            if !running.is_empty() {
                let mut prompts = Vec::new();
                for tool in running {
                    prompts.extend(prompt_entries_for_tool(tool));
                }
                return prompts;
            }
        }
        if message_supersedes_prompts(msg) {
            superseded = true;
            break;
        }
    }
    if superseded {
        return retained_async_prompts(messages);
    }
    Vec::new()
}

/// Extracts pending interactive prompts from OpenCode form API, Codex async state,
/// or rich transcript messages.
pub fn pending_prompts(session: &QuestionSession, messages: &[Value]) -> Vec<Value> {
    let rt = session.runtime.to_ascii_lowercase();
    if rt == "opencode" {
        return opencode_pending_prompts(session);
    }
    if rt == "codex" && !session.path.trim().is_empty() {
        if let Some(current) = crate::attention_signals::codex_async_question_state(&session.path) {
            let mut normalized: Vec<Value> = Vec::with_capacity(current.questions.len());
            for q in &current.questions {
                let meta = extract_question_meta("question", Some(&json!({ "questions": [q] })));
                if let Some(first) = meta.into_iter().next() {
                    normalized.push(first);
                } else {
                    normalized.push(json!({}));
                }
            }
            let entries = prompt_entries(&current.request_id, ASYNC_TOOL, &normalized, "", None);
            let mut filtered: Vec<Value> = entries
                .into_iter()
                .enumerate()
                .filter(|(idx, _)| current.remaining.contains(idx))
                .map(|(_, mut entry)| {
                    entry["blocks_input"] = json!(false);
                    entry
                })
                .collect();
            if !filtered.is_empty() {
                return filtered;
            }
            filtered.clear();
        }
    }

    let mut prompts = pending_prompts_from_messages(messages);
    let answerable = is_answerable_runtime(&rt);
    let key_rt = is_key_runtime(&rt);
    for entry in &mut prompts {
        if !answerable {
            entry["allow_custom"] = json!(false);
        }
        let is_async = entry.get("name").and_then(Value::as_str) == Some(ASYNC_TOOL);
        entry["blocks_input"] = json!(key_rt && !is_async);
    }
    prompts
}

// ---------------------------------------------------------------------------
// OpenCode form API (`opencode api GET/POST /api/session/<id>/form`)
// ---------------------------------------------------------------------------

fn opencode_api(args: &[&str]) -> (i32, String) {
    let mut cmd = Command::new("opencode");
    crate::shell_env::apply_to_command(&mut cmd);
    match cmd.arg("api").args(args).output() {
        Ok(out) => {
            let code = out.status.code().unwrap_or(1);
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let text = if stdout.is_empty() {
                String::from_utf8_lossy(&out.stderr).trim().to_string()
            } else {
                stdout
            };
            (code, text)
        }
        Err(_) => (1, String::new()),
    }
}

fn opencode_forms(session_id: &str) -> Vec<Value> {
    let (code, out) = opencode_api(&["GET", &format!("/api/session/{session_id}/form")]);
    if code != 0 {
        return Vec::new();
    }
    serde_json::from_str::<Value>(&out)
        .ok()
        .and_then(|v| v.get("data").and_then(Value::as_array).cloned())
        .map(|arr| arr.into_iter().filter(Value::is_object).collect())
        .unwrap_or_default()
}

pub fn parse_opencode_forms_to_prompts(forms: &[Value]) -> Vec<Value> {
    for form in forms {
        let is_question = form
            .get("metadata")
            .and_then(|m| m.get("kind"))
            .and_then(Value::as_str)
            == Some("question");
        if !is_question {
            continue;
        }
        let req_id = form.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(fields) = form.get("fields").and_then(Value::as_array) else {
            continue;
        };
        let mut questions = Vec::new();
        let mut valid = true;
        for (idx, field) in fields.iter().enumerate() {
            let ftype = field.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(ftype, "string" | "multiselect") {
                valid = false;
                break;
            }
            let qid = field
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| idx.to_string());
            let prompt_text = field
                .get("description")
                .or_else(|| field.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let title = field.get("title").and_then(Value::as_str).unwrap_or("");
            let header = if title == prompt_text { "" } else { title };
            let allow_custom = field.get("custom").and_then(Value::as_bool) != Some(false);
            let mut options = Vec::new();
            if let Some(opts) = field.get("options").and_then(Value::as_array) {
                for (opt_idx, opt) in opts.iter().enumerate() {
                    let Some(label) = opt
                        .get("label")
                        .or_else(|| opt.get("value"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let mut row = json!({
                        "id": opt_idx.to_string(),
                        "label": label,
                    });
                    if let Some(val) = opt.get("value") {
                        row["value"] = val.clone();
                    }
                    if let Some(desc) = opt
                        .get("description")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        row["description"] = json!(desc);
                    }
                    options.push(row);
                }
            }
            questions.push(json!({
                "id": qid,
                "prompt": prompt_text,
                "header": header,
                "multi_select": ftype == "multiselect",
                "allow_custom": allow_custom,
                "options": options,
            }));
        }
        if valid && !questions.is_empty() {
            let mut out = prompt_entries(req_id, "question", &questions, "", None);
            for row in &mut out {
                row["blocks_input"] = json!(false);
            }
            return out;
        }
    }
    Vec::new()
}

fn opencode_pending_prompts(session: &QuestionSession) -> Vec<Value> {
    if session.id.trim().is_empty() || (!session.live && session.pane.is_none()) {
        return Vec::new();
    }
    let forms = opencode_forms(&session.id);
    parse_opencode_forms_to_prompts(&forms)
}

pub fn opencode_answer_payload(
    questions: &[Value],
    answers: &HashMap<String, (Vec<usize>, String)>,
) -> Value {
    let mut payload = serde_json::Map::new();
    for question in questions {
        let qid = question
            .get("question_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (picked, text) = answers
            .get(qid)
            .cloned()
            .unwrap_or_else(|| (Vec::new(), String::new()));
        let mut values: HashMap<usize, String> = HashMap::new();
        if let Some(details) = question.get("option_details").and_then(Value::as_array) {
            for (idx, opt) in details.iter().enumerate() {
                let oid = opt
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(idx);
                let val = opt
                    .get("value")
                    .and_then(Value::as_str)
                    .or_else(|| opt.get("label").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                values.insert(oid, val);
            }
        }
        let chosen: Vec<String> = picked
            .iter()
            .filter_map(|i| values.get(i).cloned())
            .collect();
        let multi = question
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let entry = if multi {
            let mut arr: Vec<Value> = chosen.into_iter().map(Value::String).collect();
            if !text.is_empty() {
                arr.push(Value::String(text));
            }
            Value::Array(arr)
        } else if !text.is_empty() {
            if let Some(first) = chosen.first() {
                Value::String(format!("{first} — {text}"))
            } else {
                Value::String(text)
            }
        } else {
            Value::String(chosen.into_iter().next().unwrap_or_default())
        };
        payload.insert(qid.to_string(), entry);
    }
    json!({ "answer": Value::Object(payload) })
}

// ---------------------------------------------------------------------------
// Validation & per-runtime keystroke / envelope planning
// ---------------------------------------------------------------------------

type ValidatedAnswers = HashMap<String, (Vec<usize>, String)>;

pub fn validated_answers(
    questions: &[Value],
    raw: &Value,
) -> Result<ValidatedAnswers, (&'static str, String)> {
    let Some(raw_arr) = raw.as_array() else {
        return Err(("unavailable", "invalid answers payload".to_string()));
    };
    let mut known: HashMap<&str, &Value> = HashMap::new();
    for q in questions {
        if let Some(qid) = q.get("question_id").and_then(Value::as_str) {
            known.insert(qid, q);
        }
    }
    let mut by_id: ValidatedAnswers = HashMap::new();
    for item in raw_arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let qid = obj.get("question_id").and_then(Value::as_str).unwrap_or("");
        let Some(&question) = known.get(qid) else {
            return Err((
                "stale",
                "question_id no longer matches active question".to_string(),
            ));
        };
        let option_details = question
            .get("option_details")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut valid_ids: HashMap<String, usize> = HashMap::new();
        for (idx, opt) in option_details.iter().enumerate() {
            if let Some(oid) = opt.get("id").and_then(Value::as_str) {
                if let Ok(parsed) = oid.parse::<usize>() {
                    valid_ids.insert(oid.to_string(), parsed);
                } else {
                    valid_ids.insert(oid.to_string(), idx);
                }
            }
        }
        if valid_ids.is_empty() {
            if let Some(opts) = question.get("options").and_then(Value::as_array) {
                for idx in 0..opts.len() {
                    valid_ids.insert(idx.to_string(), idx);
                }
            }
        }

        let mut selected: Vec<usize> = Vec::new();
        if let Some(sel_arr) = obj.get("selected").and_then(Value::as_array) {
            for sel in sel_arr {
                let sel_str = sel
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| sel.as_u64().map(|n| n.to_string()))
                    .unwrap_or_default();
                let Some(&pos) = valid_ids.get(&sel_str) else {
                    return Err((
                        "stale",
                        "selected option no longer matches active question".to_string(),
                    ));
                };
                selected.push(pos);
            }
        }
        selected.sort_unstable();
        selected.dedup();

        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.chars().count() > MAX_ANSWER_CHARS {
            return Err(("unavailable", "answer text is too long".to_string()));
        }
        let allow_custom = question
            .get("allow_custom")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !text.is_empty() && !allow_custom {
            return Err((
                "unavailable",
                "custom text answer is not allowed".to_string(),
            ));
        }
        let custom_needs_choice = question
            .get("custom_needs_choice")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !text.is_empty() && selected.is_empty() && custom_needs_choice {
            return Err((
                "unavailable",
                "this question requires selecting an option alongside notes".to_string(),
            ));
        }
        let multi_select = question
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if selected.len() > 1 && !multi_select {
            return Err((
                "unavailable",
                "multiple options selected for a single-choice question".to_string(),
            ));
        }
        by_id.insert(qid.to_string(), (selected, text));
    }

    for qid in known.keys() {
        let Some((picked, text)) = by_id.get(*qid) else {
            return Err((
                "unavailable",
                "every question requires an answer".to_string(),
            ));
        };
        if picked.is_empty() && text.is_empty() {
            return Err((
                "unavailable",
                "every question requires an answer".to_string(),
            ));
        }
    }
    Ok(by_id)
}

fn cursor_moves(start: usize, target: usize) -> Vec<DeliveryStep> {
    if start == target {
        return Vec::new();
    }
    let key = if target > start { "Down" } else { "Up" };
    let count = start.abs_diff(target);
    (0..count)
        .map(|_| DeliveryStep::Keys(vec![key.to_string()]))
        .collect()
}

fn option_labels_by_id(question: &Value) -> HashMap<usize, String> {
    let mut map = HashMap::new();
    if let Some(details) = question.get("option_details").and_then(Value::as_array) {
        for (idx, opt) in details.iter().enumerate() {
            let oid = opt
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(idx);
            let label = opt
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            map.insert(oid, label);
        }
    }
    if map.is_empty() {
        if let Some(opts) = question.get("options").and_then(Value::as_array) {
            for (idx, opt) in opts.iter().enumerate() {
                if let Some(s) = opt.as_str() {
                    map.insert(idx, s.to_string());
                }
            }
        }
    }
    map
}

fn option_count(question: &Value) -> usize {
    let details_len = question
        .get("option_details")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if details_len > 0 {
        details_len
    } else {
        question
            .get("options")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0)
    }
}

fn claude_multi_steps(
    count: usize,
    picked: &[usize],
    text: &str,
    checklist: (HashSet<usize>, usize),
) -> Vec<DeliveryStep> {
    let (ticked, mut cursor) = checklist;
    let picked_set: HashSet<usize> = picked.iter().copied().collect();
    let mut toggles: Vec<usize> = picked_set.symmetric_difference(&ticked).copied().collect();
    toggles.sort_unstable();
    let mut steps = Vec::new();
    if !toggles.is_empty() && cursor >= count {
        steps.extend(cursor_moves(cursor, 0));
        cursor = 0;
    }
    for row in toggles {
        steps.push(DeliveryStep::Keys(vec![(row + 1).to_string()]));
    }
    let target = if !text.is_empty() { count } else { count + 1 };
    steps.extend(cursor_moves(cursor, target));
    if !text.is_empty() {
        steps.push(DeliveryStep::PasteText(text.to_string()));
        steps.push(DeliveryStep::Keys(vec!["Down".to_string()]));
    }
    steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
    steps
}

fn claude_question_steps(
    question: &Value,
    picked: &[usize],
    text: &str,
    screen: &str,
) -> Vec<DeliveryStep> {
    let count = option_count(question);
    let labels = option_labels_by_id(question);
    let multi = question
        .get("multi_select")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if multi {
        let checklist = if screen.is_empty() {
            None
        } else {
            claude_checklist(screen, count)
        }
        .unwrap_or_else(|| (HashSet::new(), 0));
        return claude_multi_steps(count, picked, text, checklist);
    }
    let custom_needs_choice = question
        .get("custom_needs_choice")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if custom_needs_choice {
        let mut steps = vec![DeliveryStep::Keys(vec![(picked[0] + 1).to_string()])];
        if !text.is_empty() {
            steps.push(DeliveryStep::Keys(vec!["n".to_string()]));
            steps.push(DeliveryStep::PasteText(text.to_string()));
        }
        steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
        return steps;
    }
    if !text.is_empty() {
        let typed = if let Some(&first) = picked.first() {
            let label = labels.get(&first).map(String::as_str).unwrap_or("");
            format!("{label} — {text}")
        } else {
            text.to_string()
        };
        return vec![
            DeliveryStep::Keys(vec![(count + 1).to_string()]),
            DeliveryStep::PasteText(typed),
            DeliveryStep::Keys(vec!["Enter".to_string()]),
        ];
    }
    vec![DeliveryStep::Keys(vec![(picked[0] + 1).to_string()])]
}

fn claude_needs_review(questions: &[Value]) -> bool {
    questions.len() > 1
        || questions.iter().any(|q| {
            q.get("multi_select")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
}

fn antigravity_question_steps(
    question: &Value,
    picked: &[usize],
    raw_text: &str,
    screen: &str,
) -> Vec<DeliveryStep> {
    let count = option_count(question);
    let text = raw_text.replace("\r\n", "\n").replace('\r', "\n");
    let multi = question
        .get("multi_select")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = if screen.is_empty() {
        None
    } else {
        antigravity_screen_state(screen, count, multi)
    };
    let (ticked, mut cursor, has_write_in) =
        state.clone().unwrap_or_else(|| (HashSet::new(), 0, false));

    if multi {
        let picked_set: HashSet<usize> = picked.iter().copied().collect();
        let mut toggles: Vec<usize> = picked_set.symmetric_difference(&ticked).copied().collect();
        toggles.sort_unstable();
        let mut steps = Vec::new();
        for row in toggles {
            steps.extend(cursor_moves(cursor, row));
            steps.push(DeliveryStep::Keys(vec!["Space".to_string()]));
            cursor = row;
        }
        if !text.is_empty() {
            steps.extend(cursor_moves(cursor, count));
            steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
            if has_write_in {
                steps.push(DeliveryStep::Keys(vec!["C-e".to_string()]));
                steps.push(DeliveryStep::Keys(vec!["C-u".to_string()]));
            }
            steps.push(DeliveryStep::PasteText(text));
            steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
            return steps;
        }
        if has_write_in {
            steps.extend(cursor_moves(cursor, count));
            steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
            steps.push(DeliveryStep::Keys(vec!["C-e".to_string()]));
            steps.push(DeliveryStep::Keys(vec!["C-u".to_string()]));
            steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
            return steps;
        }
        if cursor >= count && count > 0 {
            steps.extend(cursor_moves(cursor, count - 1));
        }
        steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
        return steps;
    }

    if !text.is_empty() {
        let labels = option_labels_by_id(question);
        let typed = if let Some(&first) = picked.first() {
            let label = labels.get(&first).map(String::as_str).unwrap_or("");
            format!("{label} — {text}")
        } else {
            text
        };
        let mut steps = cursor_moves(cursor, count);
        steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
        if has_write_in {
            steps.push(DeliveryStep::Keys(vec!["C-e".to_string()]));
            steps.push(DeliveryStep::Keys(vec!["C-u".to_string()]));
        }
        steps.push(DeliveryStep::PasteText(typed));
        steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
        return steps;
    }

    let target = picked[0];
    if !screen.is_empty() && state.is_none() && target < 9 {
        return vec![DeliveryStep::Keys(vec![(target + 1).to_string()])];
    }
    let mut steps = cursor_moves(cursor, target);
    steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
    steps
}

/// Computes pure terminal keystroke/paste steps for one picker across all questions.
pub fn key_plan(
    runtime: &str,
    questions: &[Value],
    answers: &ValidatedAnswers,
) -> Vec<DeliveryStep> {
    let mut steps = Vec::new();
    for question in questions {
        let qid = question
            .get("question_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some((picked, text)) = answers.get(qid) else {
            continue;
        };
        match runtime {
            "claude" => {
                steps.extend(claude_question_steps(question, picked, text, ""));
            }
            "antigravity" => {
                steps.extend(antigravity_question_steps(question, picked, text, ""));
            }
            "codex" => {
                let count = option_count(question);
                if !picked.is_empty() && !text.is_empty() {
                    steps.extend(cursor_moves(0, picked[0]));
                    steps.push(DeliveryStep::Keys(vec!["Tab".to_string()]));
                    steps.push(DeliveryStep::PasteText(text.clone()));
                    steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
                } else if !text.is_empty() {
                    steps.extend(cursor_moves(0, count));
                    steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
                    steps.push(DeliveryStep::PasteText(text.clone()));
                    steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
                } else if let Some(&first) = picked.first() {
                    steps.push(DeliveryStep::Keys(vec![(first + 1).to_string()]));
                }
            }
            _ => {}
        }
    }
    if runtime == "claude" && claude_needs_review(questions) {
        steps.push(DeliveryStep::Keys(vec!["1".to_string()]));
    }
    steps
}

/// Builds the Codex 0.159.2 native `<send_user_message_question_reply>` envelope.
pub fn async_envelope(questions: &[Value], answers: &ValidatedAnswers) -> String {
    let mut replies: Vec<Value> = Vec::new();
    for question in questions {
        let qid = question
            .get("question_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (picked, text) = answers
            .get(qid)
            .cloned()
            .unwrap_or_else(|| (Vec::new(), String::new()));
        let mut ans = text.trim().to_string();
        if ans.is_empty() {
            if let Some(&first) = picked.first() {
                let labels = option_labels_by_id(question);
                ans = labels.get(&first).cloned().unwrap_or_default();
            }
        }
        replies.push(json!({
            "questionItemId": qid,
            "question": question.get("prompt").and_then(Value::as_str).unwrap_or(""),
            "answer": ans,
        }));
    }
    let body = serde_json::to_string(&replies).unwrap_or_else(|_| "[]".to_string());
    format!("{ASYNC_OPEN}\n{body}\n{ASYNC_CLOSE}")
}

// ---------------------------------------------------------------------------
// Delivery execution (`input.question`)
// ---------------------------------------------------------------------------

pub trait PaneDriver {
    fn capture_text(&mut self, pane: &str) -> String;
    fn send_key(&mut self, pane: &str, key: &str) -> bool;
    fn paste_text(&mut self, pane: &str, text: &str) -> bool;
    fn sleep(&mut self, duration: Duration);
}

struct TmuxPaneDriver;

impl PaneDriver for TmuxPaneDriver {
    fn capture_text(&mut self, pane: &str) -> String {
        let socket = crate::paths::socket_for_session_name(pane);
        let mut cmd = Command::new(crate::paths::resolve_tmux_bin());
        cmd.args(["-L", &socket, "capture-pane", "-p", "-t", pane]);
        let raw = cmd
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        strip_ansi(&raw)
    }

    fn send_key(&mut self, pane: &str, key: &str) -> bool {
        let backend = crate::control::bound_asc_backend(pane);
        backend.send_keys(pane, &[key]).is_ok()
    }

    fn paste_text(&mut self, pane: &str, text: &str) -> bool {
        let backend = crate::control::bound_asc_backend(pane);
        backend.paste_text(pane, text).is_ok()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

fn outcome_json(status: &str, detail: Option<&str>) -> Value {
    let mut obj = json!({
        "ok": status == "delivered",
        "status": status,
    });
    if let Some(d) = detail.filter(|s| !s.is_empty()) {
        obj["detail"] = json!(d);
    }
    obj
}

fn answer_opencode(
    session: &QuestionSession,
    form_id: &str,
    questions: &[Value],
    answers: &ValidatedAnswers,
) -> Value {
    if session.id.trim().is_empty() {
        return outcome_json("unavailable", Some("missing OpenCode session id"));
    }
    let still_open = opencode_forms(&session.id)
        .iter()
        .any(|f| f.get("id").and_then(Value::as_str) == Some(form_id));
    if !still_open {
        return outcome_json("stale", Some("question is no longer active"));
    }
    let body = opencode_answer_payload(questions, answers).to_string();
    let path = format!("/api/session/{}/form/{form_id}/reply", session.id);
    let (code, out) = opencode_api(&["POST", &path, "-d", &body]);
    if code != 0 {
        let settled = out.contains("Settled") || out.contains("NotFound");
        return if settled {
            outcome_json("stale", Some("question was already answered"))
        } else {
            outcome_json(
                "unavailable",
                Some(if out.is_empty() {
                    "failed to submit answer to OpenCode"
                } else {
                    &out
                }),
            )
        };
    }
    outcome_json("delivered", None)
}

fn answer_async<D: PaneDriver>(
    driver: &mut D,
    pane: &str,
    questions: &[Value],
    answers: &ValidatedAnswers,
) -> Value {
    let envelope = async_envelope(questions, answers);
    if !driver.paste_text(pane, &envelope) {
        return outcome_json("unavailable", Some("question pane is unavailable"));
    }
    driver.sleep(PASTE_GAP);
    if !driver.send_key(pane, "Enter") {
        return outcome_json(
            "unavailable",
            Some("answer partially delivered; check terminal"),
        );
    }
    outcome_json("delivered", None)
}

fn send_steps<D: PaneDriver>(
    driver: &mut D,
    pane: &str,
    steps: &[DeliveryStep],
    sent_any: &mut bool,
) -> Result<(), Value> {
    for step in steps {
        match step {
            DeliveryStep::Keys(keys) => {
                for key in keys {
                    if !driver.send_key(pane, key) {
                        let msg = if *sent_any {
                            "answer partially delivered; check terminal"
                        } else {
                            "question picker is not available"
                        };
                        return Err(outcome_json("unavailable", Some(msg)));
                    }
                    *sent_any = true;
                    driver.sleep(KEY_GAP);
                }
            }
            DeliveryStep::PasteText(text) => {
                if !driver.paste_text(pane, text) {
                    let msg = if *sent_any {
                        "answer partially delivered; check terminal"
                    } else {
                        "question picker is not available"
                    };
                    return Err(outcome_json("unavailable", Some(msg)));
                }
                *sent_any = true;
                driver.sleep(PASTE_GAP);
            }
        }
    }
    Ok(())
}

fn answer_with_keys<D: PaneDriver>(
    driver: &mut D,
    runtime: &str,
    pane: &str,
    questions: &[Value],
    answers: &ValidatedAnswers,
) -> Value {
    let mut screen = driver.capture_text(pane);
    if !picker_visible(runtime, &screen) || !question_on_screen(questions, &screen, runtime) {
        return outcome_json(
            "unavailable",
            Some("question picker is not currently visible on screen"),
        );
    }

    let mut sent_any = false;
    match runtime {
        "claude" => {
            for (index, question) in questions.iter().enumerate() {
                if index > 0 {
                    screen = driver.capture_text(pane);
                }
                let qid = question
                    .get("question_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some((picked, text)) = answers.get(qid) else {
                    continue;
                };
                let steps = claude_question_steps(question, picked, text, &screen);
                if let Err(err) = send_steps(driver, pane, &steps, &mut sent_any) {
                    return err;
                }
            }
            if claude_needs_review(questions) {
                if let Err(err) = send_steps(
                    driver,
                    pane,
                    &[DeliveryStep::Keys(vec!["1".to_string()])],
                    &mut sent_any,
                ) {
                    return err;
                }
            }
        }
        "antigravity" => {
            if antigravity_write_in_open(&screen) {
                if let Err(err) = send_steps(
                    driver,
                    pane,
                    &[DeliveryStep::Keys(vec!["Escape".to_string()])],
                    &mut sent_any,
                ) {
                    return err;
                }
                screen = driver.capture_text(pane);
            }
            if let Some((cur, _)) = antigravity_question_index(&screen) {
                if cur > 0 {
                    let rewinds: Vec<DeliveryStep> = (0..cur)
                        .map(|_| DeliveryStep::Keys(vec!["Left".to_string()]))
                        .collect();
                    if let Err(err) = send_steps(driver, pane, &rewinds, &mut sent_any) {
                        return err;
                    }
                    let deadline = Instant::now() + AG_PAGE_WAIT;
                    screen = driver.capture_text(pane);
                    while let Some((now_idx, _)) = antigravity_question_index(&screen) {
                        if now_idx == 0 {
                            break;
                        }
                        if Instant::now() >= deadline {
                            return outcome_json(
                                "unavailable",
                                Some("answer partially delivered; check terminal"),
                            );
                        }
                        driver.sleep(AG_PAGE_POLL);
                        screen = driver.capture_text(pane);
                    }
                }
            }
            for (index, question) in questions.iter().enumerate() {
                if index > 0 {
                    let deadline = Instant::now() + AG_PAGE_WAIT;
                    screen = driver.capture_text(pane);
                    while let Some((now_idx, _)) = antigravity_question_index(&screen) {
                        if now_idx == index {
                            break;
                        }
                        if Instant::now() >= deadline {
                            return outcome_json(
                                "unavailable",
                                Some("answer partially delivered; check terminal"),
                            );
                        }
                        driver.sleep(AG_PAGE_POLL);
                        screen = driver.capture_text(pane);
                    }
                    if antigravity_write_in_open(&screen) {
                        if let Err(err) = send_steps(
                            driver,
                            pane,
                            &[DeliveryStep::Keys(vec!["Escape".to_string()])],
                            &mut sent_any,
                        ) {
                            return err;
                        }
                        screen = driver.capture_text(pane);
                    }
                }
                let qid = question
                    .get("question_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some((picked, text)) = answers.get(qid) else {
                    continue;
                };
                let steps = antigravity_question_steps(question, picked, text, &screen);
                if let Err(err) = send_steps(driver, pane, &steps, &mut sent_any) {
                    return err;
                }
            }
        }
        _ => {
            let steps = key_plan(runtime, questions, answers);
            if let Err(err) = send_steps(driver, pane, &steps, &mut sent_any) {
                return err;
            }
        }
    }

    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        if !picker_visible(runtime, &driver.capture_text(pane)) {
            return outcome_json("delivered", None);
        }
        if Instant::now() >= deadline {
            return outcome_json(
                "unavailable",
                Some("answer may not have settled; check terminal"),
            );
        }
        driver.sleep(SETTLE_POLL);
    }
}

/// Answers a pending interactive prompt using an injectable `PaneDriver` (for unit tests).
pub fn answer_with_driver<D: PaneDriver>(
    driver: &mut D,
    session: &QuestionSession,
    prompts: &[Value],
    request_id: &str,
    raw_answers: &Value,
) -> Value {
    let rt = session.runtime.to_ascii_lowercase();
    let req_id = request_id.trim();
    let questions: Vec<Value> = prompts
        .iter()
        .filter(|p| p.get("request_id").and_then(Value::as_str) == Some(req_id))
        .cloned()
        .collect();
    if req_id.is_empty() || questions.is_empty() {
        return outcome_json(
            "stale",
            Some("prompt request_id no longer matches active question"),
        );
    }

    let answers = match validated_answers(&questions, raw_answers) {
        Ok(a) => a,
        Err((status, detail)) => return outcome_json(status, Some(&detail)),
    };

    if rt == "opencode" {
        return answer_opencode(session, req_id, &questions, &answers);
    }

    let Some(pane) = session.pane.as_deref().filter(|s| !s.is_empty()) else {
        return outcome_json("unavailable", Some("session is not hosted in tmux"));
    };

    if rt == "codex"
        && questions
            .iter()
            .all(|q| q.get("name").and_then(Value::as_str) == Some(ASYNC_TOOL))
    {
        return answer_async(driver, pane, &questions, &answers);
    }

    if is_key_runtime(&rt) {
        return answer_with_keys(driver, &rt, pane, &questions, &answers);
    }

    outcome_json(
        "unavailable",
        Some("this runtime does not support remote question answering"),
    )
}

/// Answers a pending interactive prompt via OpenCode API, Codex async envelope,
/// or hosted tmux picker keystrokes.
pub fn answer(
    session: &QuestionSession,
    prompts: &[Value],
    request_id: &str,
    answers: &Value,
) -> Value {
    let mut driver = TmuxPaneDriver;
    answer_with_driver(&mut driver, session, prompts, request_id, answers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_projection::{
        load_session_conversation_from_info, project_activity, MAX_OUTPUT_CHARS,
    };

    fn project_activity_events(
        runtime: &str,
        events: &[Value],
        include_tool_bodies: bool,
    ) -> Vec<Value> {
        project_activity(runtime, events, MAX_OUTPUT_CHARS)
            .into_iter()
            .map(|m| m.to_wire_value(include_tool_bodies))
            .collect()
    }

    fn load_session_rich_messages(
        info: &seshkit_core::models::SessionInfo,
        include_tool_bodies: bool,
    ) -> Result<(Vec<Value>, String), String> {
        let loaded = load_session_conversation_from_info(info, MAX_OUTPUT_CHARS)?;
        let messages = loaded
            .messages
            .into_iter()
            .map(|m| m.to_wire_value(include_tool_bodies))
            .collect();
        Ok((messages, loaded.revision))
    }

    fn sample_session(runtime: &str, pane: Option<&str>) -> QuestionSession {
        QuestionSession {
            key: format!("{runtime}:abc"),
            runtime: runtime.into(),
            id: "abc".into(),
            cwd: "/tmp".into(),
            path: String::new(),
            pane: pane.map(str::to_string),
            live: true,
        }
    }

    struct FakeDriver {
        screens: Vec<String>,
        screen_idx: usize,
        actions: Vec<(String, String)>,
    }

    impl FakeDriver {
        fn new(screens: Vec<&str>) -> Self {
            Self {
                screens: screens.into_iter().map(str::to_string).collect(),
                screen_idx: 0,
                actions: Vec::new(),
            }
        }
    }

    impl PaneDriver for FakeDriver {
        fn capture_text(&mut self, _pane: &str) -> String {
            let idx = self.screen_idx.min(self.screens.len().saturating_sub(1));
            let s = self.screens.get(idx).cloned().unwrap_or_default();
            if self.screen_idx + 1 < self.screens.len() {
                self.screen_idx += 1;
            }
            strip_ansi(&s)
        }

        fn send_key(&mut self, _pane: &str, key: &str) -> bool {
            self.actions.push(("key".into(), key.into()));
            true
        }

        fn paste_text(&mut self, _pane: &str, text: &str) -> bool {
            self.actions.push(("paste".into(), text.into()));
            true
        }

        fn sleep(&mut self, _duration: Duration) {}
    }

    #[test]
    fn antigravity_two_question_projection_and_prompt_listing_and_answer() {
        let events = vec![
            json!({
                "type": "assistant_message",
                "message_id": "step-1",
                "text": "请确认下面两个决策后我立即执行："
            }),
            json!({
                "type": "tool_call",
                "message_id": "step-1",
                "call_id": "call-ag-1",
                "name": "ask_question",
                "raw_input": {
                    "questions": [
                        {
                            "question": "怎么处理 project.yml？",
                            "is_multi_select": false,
                            "options": ["(Recommended) 保留两个 target", "合并为单个 target"]
                        },
                        {
                            "question": "relay 改动一起提交吗？",
                            "is_multi_select": true,
                            "options": ["一起提交", "跳过 relay"]
                        }
                    ]
                }
            }),
        ];
        let msgs = project_activity_events("antigravity", &events, true);
        let prompts = pending_prompts(&sample_session("antigravity", Some("corral-ag")), &msgs);
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0]["id"], "call-ag-1:0");
        assert_eq!(prompts[0]["request_id"], "call-ag-1");
        assert_eq!(prompts[0]["question_id"], "0");
        assert_eq!(prompts[0]["blocks_input"], true);
        assert_eq!(prompts[0]["multi_select"], false);
        assert_eq!(prompts[0]["option_details"][0]["id"], "0");
        assert_eq!(prompts[0]["option_details"][1]["id"], "1");
        assert_eq!(prompts[1]["id"], "call-ag-1:1");
        assert_eq!(prompts[1]["question_id"], "1");
        assert_eq!(prompts[1]["multi_select"], true);

        // Summary wire (include_bodies = false) must NOT leak questions_meta.
        let summary_msgs = project_activity_events("antigravity", &events, false);
        assert!(summary_msgs[0]["tools"][0].get("questions_meta").is_none());
        assert_eq!(summary_msgs[0]["tools"][0]["kind"], "question");

        let screen_q1 = "\
Question 1/2: 怎么处理 project.yml？
> 1. (Recommended) 保留两个 target
  2. 合并为单个 target
  3. Write-in...
↑/↓ Navigate · enter Select · esc Skip";
        let screen_q2 = "\
Question 2/2: relay 改动一起提交吗？
> 1. [ ] 一起提交
  2. [ ] 跳过 relay
  3. Write-in...
↑/↓ Navigate · space Toggle · enter Submit All · esc Skip";
        let screen_done = "Agent continuing...";
        let mut driver = FakeDriver::new(vec![screen_q1, screen_q2, screen_done]);

        let resp = answer_with_driver(
            &mut driver,
            &sample_session("antigravity", Some("corral-ag")),
            &prompts,
            "call-ag-1",
            &json!([
                { "question_id": "0", "selected": ["1"], "text": "" },
                { "question_id": "1", "selected": ["0"], "text": "" }
            ]),
        );
        assert_eq!(resp["status"], "delivered");
        assert_eq!(
            driver.actions,
            vec![
                ("key".into(), "Down".into()),
                ("key".into(), "Enter".into()),
                ("key".into(), "Space".into()),
                ("key".into(), "Enter".into()),
            ]
        );
    }

    #[test]
    fn detects_structured_claude_questions_and_answers_with_preview_and_review() {
        let events = vec![json!({
            "type": "tool_call",
            "message_id": "m1",
            "call_id": "toolu_123",
            "name": "AskUserQuestion",
            "raw_input": {
                "questions": [{
                    "header": "Target",
                    "question": "Which environment?",
                    "multiSelect": false,
                    "options": [
                        {"label": "Staging", "description": "Safe test env", "preview": "# Staging"},
                        {"label": "Production", "description": "Live traffic"}
                    ]
                }]
            }
        })];
        let msgs = project_activity_events("claude", &events, true);
        let prompts = pending_prompts(&sample_session("claude", Some("corral-cc")), &msgs);
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["request_id"], "toolu_123");
        assert_eq!(prompts[0]["header"], "Target");
        assert_eq!(prompts[0]["options"], json!(["Staging", "Production"]));
        assert_eq!(prompts[0]["option_details"][0]["id"], "0");
        assert_eq!(
            prompts[0]["option_details"][0]["description"],
            "Safe test env"
        );
        assert_eq!(prompts[0]["custom_needs_choice"], true);
        assert_eq!(prompts[0]["blocks_input"], true);

        // Text without choice must be rejected on preview questions.
        let mut driver = FakeDriver::new(vec![]);
        let rejected = answer_with_driver(
            &mut driver,
            &sample_session("claude", Some("corral-cc")),
            &prompts,
            "toolu_123",
            &json!([{ "question_id": "0", "selected": [], "text": "only note" }]),
        );
        assert_eq!(rejected["status"], "unavailable");

        // Choice + note uses digit + `n` + paste + Enter.
        let screen = "Which environment?\n❯ 1. Staging\n  2. Production\nEnter to select";
        let mut driver = FakeDriver::new(vec![screen, "Done"]);
        let ok = answer_with_driver(
            &mut driver,
            &sample_session("claude", Some("corral-cc")),
            &prompts,
            "toolu_123",
            &json!([{ "question_id": "0", "selected": ["0"], "text": "dry run first" }]),
        );
        assert_eq!(ok["status"], "delivered");
        assert_eq!(
            driver.actions,
            vec![
                ("key".into(), "1".into()),
                ("key".into(), "n".into()),
                ("paste".into(), "dry run first".into()),
                ("key".into(), "Enter".into()),
            ]
        );
    }

    #[test]
    fn codex_async_question_survives_accepted_and_commentary_and_answers_with_envelope() {
        let events = vec![
            json!({
                "type": "tool_call",
                "call_id": "call_async_1",
                "name": "request_user_input_async",
                "raw_input": {
                    "questions": [{
                        "title": "Keep legacy flag?",
                        "options": ["Yes", "No"]
                    }]
                }
            }),
            json!({
                "type": "tool_result",
                "call_id": "call_async_1",
                "raw_output": "{\"accepted\":true}"
            }),
            json!({
                "type": "assistant_message",
                "text": "Continuing other checks while you decide..."
            }),
        ];
        let msgs = project_activity_events("codex", &events, true);
        let prompts = pending_prompts(&sample_session("codex", Some("corral-cx")), &msgs);
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["blocks_input"], false);
        assert_eq!(
            prompts[0]["question_id"],
            r#"["request_user_input_async","call_async_1",0]"#
        );

        let mut driver = FakeDriver::new(vec![]);
        let resp = answer_with_driver(
            &mut driver,
            &sample_session("codex", Some("corral-cx")),
            &prompts,
            "call_async_1",
            &json!([{
                "question_id": r#"["request_user_input_async","call_async_1",0]"#,
                "selected": ["1"],
                "text": ""
            }]),
        );
        assert_eq!(resp["status"], "delivered");
        assert_eq!(driver.actions.len(), 2);
        assert_eq!(driver.actions[0].0, "paste");
        assert!(driver.actions[0].1.starts_with(ASYNC_OPEN));
        assert!(driver.actions[0].1.contains("\"answer\":\"No\""));
        assert_eq!(driver.actions[1], ("key".into(), "Enter".into()));

        // Native reply envelope settles the async question and stays hidden from user bubbles.
        let mut settled_events = events.clone();
        settled_events.push(json!({
            "type": "user_message",
            "text": driver.actions[0].1.clone(),
        }));
        let settled_msgs = project_activity_events("codex", &settled_events, true);
        assert!(settled_msgs.iter().all(|m| m["role"] != "user"));
        let after = pending_prompts(&sample_session("codex", Some("corral-cx")), &settled_msgs);
        assert!(after.is_empty());
    }

    #[test]
    fn stale_request_id_and_unknown_option_rejected() {
        let prompts = prompt_entries(
            "toolu_1",
            "AskUserQuestion",
            &[json!({
                "id": "0",
                "prompt": "Continue?",
                "options": [
                    {"id": "0", "label": "Yes"},
                    {"id": "1", "label": "No"}
                ]
            })],
            "",
            None,
        );
        let mut driver = FakeDriver::new(vec![]);
        let resp = answer_with_driver(
            &mut driver,
            &sample_session("claude", Some("p")),
            &prompts,
            "toolu_old",
            &json!([{ "question_id": "0", "selected": ["0"], "text": "" }]),
        );
        assert_eq!(resp["status"], "stale");

        let bad_opt = answer_with_driver(
            &mut driver,
            &sample_session("claude", Some("p")),
            &prompts,
            "toolu_1",
            &json!([{ "question_id": "0", "selected": ["9"], "text": "" }]),
        );
        assert_eq!(bad_opt["status"], "stale");
    }

    #[test]
    fn footer_and_opencode_form_parsing() {
        assert!(footer_shows_picker("↑/↓ to navigate · Enter to select"));
        assert!(footer_shows_picker("enter Select · esc Skip"));
        assert!(!footer_shows_picker("Ready for input"));

        let forms = vec![json!({
            "id": "form-1",
            "metadata": { "kind": "question" },
            "fields": [{
                "key": "target",
                "type": "string",
                "title": "Deploy",
                "description": "Which cluster?",
                "custom": true,
                "options": [
                    {"label": "Primary", "value": "prod-a", "description": "Default"}
                ]
            }]
        })];
        let rows = parse_opencode_forms_to_prompts(&forms);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["request_id"], "form-1");
        assert_eq!(rows[0]["question_id"], "target");
        assert_eq!(rows[0]["option_details"][0]["id"], "0");
        assert_eq!(rows[0]["option_details"][0]["value"], "prod-a");

        let mut ans = HashMap::new();
        ans.insert("target".to_string(), (vec![0], String::new()));
        assert_eq!(
            opencode_answer_payload(&rows, &ans),
            json!({ "answer": { "target": "prod-a" } })
        );
    }

    #[test]
    fn claude_checklist_and_antigravity_screen_state_parsing() {
        let claude_screen = "\
❯ 1. [✔] Alpha
  2. [ ] Beta
  3. [ ] Type something
  Submit
  4. Chat about this";
        let (ticked, cursor) = claude_checklist(claude_screen, 2).unwrap();
        assert_eq!(ticked, HashSet::from([0]));
        assert_eq!(cursor, 0);

        let ag_screen = "\
Question 2/3: Pick flags
  1. [x] Fast
> 2. [ ] Safe
  3. ✓ custom note
↑/↓ Navigate · space Toggle · enter Submit · esc Skip";
        assert_eq!(antigravity_question_index(ag_screen), Some((1, 3)));
        let (ag_ticked, ag_cur, has_wi) = antigravity_screen_state(ag_screen, 2, true).unwrap();
        assert_eq!(ag_ticked, HashSet::from([0]));
        assert_eq!(ag_cur, 1);
        assert!(has_wi);
    }

    #[test]
    fn real_seshkit_activity_roundtrip_antigravity_claude_codex() {
        use seshkit_core::models::SessionInfo;

        let make_info = |source: &str, id: &str, path: &std::path::Path| SessionInfo {
            source: source.into(),
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            path: path.to_string_lossy().into_owned(),
            cwd: "/tmp".into(),
            cwd_display: "/tmp".into(),
            mtime: 1.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(1.0),
            file_mtime: 1.0,
            size_bytes: 100,
            size_kb: 0.1,
            native_title: None,
            fallback_title: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: true,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            loop_count: None,
        };

        let dir = std::env::temp_dir().join(format!("corral-q-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Antigravity transcript_full.jsonl with two-question ask_question.
        let ag_path = dir.join("ag_transcript_full.jsonl");
        let ag_jsonl = concat!(
            r#"{"type":"USER_INPUT","step_index":0,"created_at":"2026-12-13T10:00:00Z","content":"check status"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","step_index":1,"created_at":"2026-12-13T10:00:01Z","response":"请确认下面两个决策后我立即执行：","tool_calls":[{"id":"ag-q-1","name":"ask_question","args":{"questions":[{"question":"Target strategy?","is_multi_select":false,"options":["Keep both","Merge one"]},{"question":"Include relay?","is_multi_select":true,"options":["Yes","Skip"]}]}}]}"#,
            "\n"
        );
        std::fs::write(&ag_path, ag_jsonl).unwrap();
        let ag_info = make_info("antigravity", "ag-test-1", &ag_path);
        let (ag_msgs, _) = load_session_rich_messages(&ag_info, true).unwrap();
        let ag_qs = QuestionSession {
            key: ag_info.key(),
            runtime: "antigravity".into(),
            id: ag_info.id.clone(),
            cwd: ag_info.cwd.clone(),
            path: ag_info.path.clone(),
            pane: Some("corral-ag".into()),
            live: true,
        };
        let ag_prompts = pending_prompts(&ag_qs, &ag_msgs);
        assert_eq!(ag_prompts.len(), 2, "ag_msgs={ag_msgs:?}");
        assert_eq!(ag_prompts[0]["prompt"], "Target strategy?");
        assert_eq!(ag_prompts[0]["option_details"][0]["id"], "0");
        assert_eq!(ag_prompts[0]["blocks_input"], true);
        assert_eq!(ag_prompts[1]["multi_select"], true);

        // 2. Claude JSONL with AskUserQuestion.
        let cc_path = dir.join("claude.jsonl");
        let cc_jsonl = concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-13T10:00:00Z","message":{"role":"user","content":"deploy?"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-12-13T10:00:01Z","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"tu_1","name":"AskUserQuestion","input":{"questions":[{"header":"Env","question":"Pick env","multiSelect":false,"options":[{"label":"Dev","description":"Local"},{"label":"Prod","description":"Live"}]}]}}]}}"#,
            "\n"
        );
        std::fs::write(&cc_path, cc_jsonl).unwrap();
        let cc_info = make_info("claude", "cc-test-1", &cc_path);
        let (cc_msgs, _) = load_session_rich_messages(&cc_info, true).unwrap();
        let cc_qs = QuestionSession {
            key: cc_info.key(),
            runtime: "claude".into(),
            id: cc_info.id.clone(),
            cwd: cc_info.cwd.clone(),
            path: cc_info.path.clone(),
            pane: Some("corral-cc".into()),
            live: true,
        };
        let cc_prompts = pending_prompts(&cc_qs, &cc_msgs);
        assert_eq!(cc_prompts.len(), 1, "cc_msgs={cc_msgs:?}");
        assert_eq!(cc_prompts[0]["request_id"], "tu_1");
        assert_eq!(cc_prompts[0]["header"], "Env");
        assert_eq!(cc_prompts[0]["option_details"][1]["id"], "1");
        assert_eq!(cc_prompts[0]["option_details"][1]["description"], "Live");

        // 3. Codex JSONL with request_user_input_async + accepted + commentary (must stay pending)
        //    and then native reply envelope (must settle to 0).
        let cx_path = dir.join("codex.jsonl");
        let cx_jsonl_open = concat!(
            r#"{"type":"event_msg","timestamp":"2026-12-13T10:00:00Z","payload":{"type":"task_started","turn_id":"t1"}}"#,
            "\n",
            r#"{"type":"response_item","timestamp":"2026-12-13T10:00:01Z","payload":{"type":"function_call","call_id":"call_cx_async","name":"request_user_input_async","arguments":"{\"questions\":[{\"title\":\"Keep flag?\",\"options\":[\"Yes\",\"No\"]}]}"}}"#,
            "\n",
            r#"{"type":"response_item","timestamp":"2026-12-13T10:00:02Z","payload":{"type":"function_call_output","call_id":"call_cx_async","output":"{\"accepted\":true}"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-13T10:00:03Z","payload":{"type":"agent_message","message":"Still checking logs..."}}"#,
            "\n"
        );
        std::fs::write(&cx_path, cx_jsonl_open).unwrap();
        let cx_info = make_info("codex", "cx-test-1", &cx_path);
        let (cx_msgs, _) = load_session_rich_messages(&cx_info, true).unwrap();
        let cx_qs = QuestionSession {
            key: cx_info.key(),
            runtime: "codex".into(),
            id: cx_info.id.clone(),
            cwd: cx_info.cwd.clone(),
            path: cx_info.path.clone(),
            pane: Some("corral-cx".into()),
            live: true,
        };
        let cx_prompts = pending_prompts(&cx_qs, &cx_msgs);
        assert_eq!(cx_prompts.len(), 1, "cx_msgs={cx_msgs:?}");
        assert_eq!(cx_prompts[0]["blocks_input"], false);
        assert_eq!(
            cx_prompts[0]["question_id"],
            r#"["request_user_input_async","call_cx_async",0]"#
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_prompts_and_answers_wire_roundtrip_for_four_question_antigravity() {
        let events = vec![
            json!({
                "type": "assistant_message",
                "message_id": "step-ag-4",
                "text": "请确认以下选项："
            }),
            json!({
                "type": "tool_call",
                "message_id": "step-ag-4",
                "call_id": "call-ag-4",
                "name": "ask_question",
                "raw_input": {
                    "questions": [
                        {
                            "question": "边界 1：如何处理 Coco 改动？",
                            "is_multi_select": false,
                            "options": ["(Recommended) 保持原样", "先暂存"]
                        },
                        {
                            "question": "边界 2：是否同时更新远端？",
                            "is_multi_select": false,
                            "options": ["是", "否"]
                        },
                        {
                            "question": "边界 3：支持哪些运行时？",
                            "is_multi_select": true,
                            "options": ["Claude Code", "Codex", "Antigravity", "OpenCode"]
                        },
                        {
                            "question": "边界 4：只读运行时提示方式？",
                            "is_multi_select": false,
                            "options": ["显示 TUI 提示", "隐藏按钮"]
                        }
                    ]
                }
            }),
        ];
        let msgs = project_activity_events("antigravity", &events, true);
        let typed = pending_prompts_typed(&sample_session("antigravity", Some("corral-ag")), &msgs);
        assert_eq!(typed.len(), 4);
        assert_eq!(typed[0].request_id, "call-ag-4");
        assert!(typed[0].blocks_input);
        assert!(!typed[0].multi_select);
        assert_eq!(typed[0].options.len(), 2);
        assert!(typed[2].multi_select);
        assert_eq!(typed[2].options.len(), 4);
        assert_eq!(typed[3].question_id, "3");

        let wire = answers_to_wire(&[
            QuestionAnswerInput {
                question_id: "0".into(),
                selected: vec!["0".into()],
                text: String::new(),
            },
            QuestionAnswerInput {
                question_id: "1".into(),
                selected: vec!["0".into()],
                text: String::new(),
            },
            QuestionAnswerInput {
                question_id: "2".into(),
                selected: vec!["0".into(), "2".into()],
                text: String::new(),
            },
            QuestionAnswerInput {
                question_id: "3".into(),
                selected: vec![],
                text: "custom note".into(),
            },
        ]);
        assert_eq!(wire.as_array().unwrap().len(), 4);
        assert_eq!(wire[2]["selected"], json!(["0", "2"]));
        assert_eq!(wire[3]["text"], "custom note");

        // Non-answerable runtime (Cursor) sets allow_custom=false and blocks_input=false.
        let cursor_typed = pending_prompts_typed(&sample_session("cursor", None), &msgs);
        assert_eq!(cursor_typed.len(), 4);
        assert!(!cursor_typed[0].allow_custom);
        assert!(!cursor_typed[0].blocks_input);
    }
}
