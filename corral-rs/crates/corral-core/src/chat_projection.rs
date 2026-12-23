//! Shared product projection of SeshKit activity. Clients adapt these typed
//! messages to their own wire format or renderer without parsing events again.
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_TEXT_CHARS: usize = 40_000;
const MAX_DETAIL_CHARS: usize = 4_000;
pub const MAX_OUTPUT_CHARS: usize = 2_000;

/// Normalizes CR-LF (`\r\n`) and bare CR (`\r`, emitted by macOS terminal
/// bracketed paste) into `\n` without allocating when already clean.
pub fn normalize_chat_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

const IMAGE_EXTS_LONGEST_FIRST: &[&str] = &[
    "jpeg", "webp", "heic", "heif", "tiff", "png", "jpg", "gif", "bmp", "tif",
];

fn match_image_ext(tail: &str) -> Option<usize> {
    let bytes = tail.as_bytes();
    for &ext in IMAGE_EXTS_LONGEST_FIRST {
        if bytes.len() >= ext.len() && bytes[..ext.len()].eq_ignore_ascii_case(ext.as_bytes()) {
            return Some(ext.len());
        }
    }
    None
}

fn is_path_prefix_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'+' | b'_' | b'~' | b'/' | b'-')
}

fn is_remote_upload_token(token: &str) -> bool {
    let body = token.strip_prefix('~').unwrap_or(token);
    if !body.starts_with('/') {
        return false;
    }
    let Some((_prefix, tail)) = body.rsplit_once("/corral/remote/uploads/") else {
        return false;
    };
    if tail.contains('/') || tail.len() < 15 {
        return false;
    }
    let bytes = tail.as_bytes();
    bytes[..13].iter().all(u8::is_ascii_digit)
        && bytes[13] == b'-'
        && bytes[14..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn split_leading_remote_uploads(text: &str) -> (Vec<String>, &str) {
    if !text.contains("/corral/remote/uploads/") {
        return (Vec::new(), text);
    }
    let mut rest = text.trim_start();
    let mut uploads = Vec::new();
    while !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        if !is_remote_upload_token(token) {
            break;
        }
        uploads.push(token.to_string());
        rest = rest[end..].trim_start();
    }
    (uploads, rest)
}

fn find_corral_paste_span_end(rest: &str, after_marker: usize) -> Option<usize> {
    let tail = &rest[after_marker..];
    let id_len = tail
        .bytes()
        .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_')
        .count();
    if id_len == 0 {
        return None;
    }
    let after_id = &tail[id_len..];
    if let Some(after_dot) = after_id.strip_prefix('.') {
        let ext_len = match_image_ext(after_dot)?;
        return Some(after_marker + id_len + 1 + ext_len);
    }
    if let Some(after_dash) = after_id.strip_prefix('-') {
        let token_len = after_dash
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(after_dash.len());
        let candidate = &after_dash[..token_len];
        if candidate.is_empty() {
            return None;
        }
        if let Some((stem, ext)) = candidate.rsplit_once('.') {
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 12
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Some(after_marker + id_len + 1 + candidate.len());
            }
        }
        let ascii_len = candidate
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            .count();
        if ascii_len > 0 {
            return Some(after_marker + id_len + 1 + ascii_len);
        }
    }
    None
}

fn find_user_uploaded_span_end(rest: &str, after_marker: usize) -> Option<usize> {
    let tail = &rest[after_marker..];
    let token_len = tail
        .bytes()
        .take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        .count();
    if token_len == 0 {
        return None;
    }
    let token = &tail[..token_len];
    let (stem, ext) = token.rsplit_once('.')?;
    if stem.is_empty() || match_image_ext(ext) != Some(ext.len()) {
        return None;
    }
    Some(after_marker + token_len)
}

fn find_path_prefix_start(
    rest: &str,
    m_start: usize,
    allow_dot_before_marker: bool,
) -> Option<usize> {
    let bytes = rest.as_bytes();
    let dir_end = if allow_dot_before_marker && m_start >= 1 && bytes[m_start - 1] == b'.' {
        m_start - 1
    } else {
        m_start
    };
    if dir_end == 0 || bytes[dir_end - 1] != b'/' {
        return None;
    }
    let mut run_start = dir_end;
    while run_start > 0 && is_path_prefix_byte(bytes[run_start - 1]) {
        run_start -= 1;
    }
    let prefix = &rest[run_start..dir_end];
    if prefix.starts_with('/') || prefix.starts_with("~/") || prefix.starts_with("./") {
        Some(run_start)
    } else {
        None
    }
}

/// Strips Corral host-pasted image/file paths (`/.corral-pastes/paste-…`,
/// `/corral-pastes/paste-…`), Antigravity native uploads (`/.user_uploaded/…`),
/// and leading remote upload tokens (`/corral/remote/uploads/…`), matching
/// Apple's `HostPasteAttachment.body(_:)` contract.
///
/// Preserves `\n` line breaks in user prose and leaves unrelated paths untouched.
pub fn strip_corral_attachment_paths(text: &str) -> (Vec<String>, String) {
    let normalized = normalize_chat_line_endings(text);
    let (mut attachments, rest) = split_leading_remote_uploads(&normalized);

    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (marker, allow_dot) in [("corral-pastes/paste-", true), (".user_uploaded/", false)] {
        let mut search_from = 0usize;
        while let Some(rel) = rest[search_from..].find(marker) {
            let m_start = search_from + rel;
            let after_marker = m_start + marker.len();
            if let Some(span_start) = find_path_prefix_start(rest, m_start, allow_dot) {
                let span_end = if allow_dot {
                    find_corral_paste_span_end(rest, after_marker)
                } else {
                    find_user_uploaded_span_end(rest, after_marker)
                };
                if let Some(span_end) = span_end {
                    spans.push((span_start, span_end));
                    search_from = span_end;
                    continue;
                }
            }
            search_from = after_marker;
        }
    }

    if spans.is_empty() {
        return (attachments, rest.trim().to_string());
    }

    spans.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        if merged.last().is_some_and(|&(_, prev_e)| s < prev_e) {
            continue;
        }
        attachments.push(rest[s..e].to_string());
        merged.push((s, e));
    }

    let mut raw_body = String::with_capacity(rest.len());
    let mut cursor = 0usize;
    for (s, e) in merged {
        raw_body.push_str(&rest[cursor..s]);
        cursor = e;
    }
    raw_body.push_str(&rest[cursor..]);

    let mut tidied = String::with_capacity(raw_body.len());
    let mut pending_space = false;
    for ch in raw_body.chars() {
        if ch.is_whitespace() {
            if ch == '\n' {
                tidied.push('\n');
                pending_space = false;
            } else {
                pending_space = !tidied.is_empty() && !tidied.ends_with('\n');
            }
            continue;
        }
        if pending_space {
            tidied.push(' ');
            pending_space = false;
        }
        tidied.push(ch);
    }
    (attachments, tidied.trim().to_string())
}

fn collapsed_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Canonical whitespace-collapsed, attachment-stripped key for optimistic echo matching.
pub fn echo_identity_key(text: &str) -> String {
    let (_, body) = strip_corral_attachment_paths(text);
    collapsed_whitespace(&body)
}

/// Returns `true` when an optimistic client user bubble represents the same user
/// turn as a persisted transcript message.
///
/// Tolerates terminal/runtime transformations across all 6 active runtimes:
/// - `\r` / `\r\n` vs `\n` line endings (bracketed paste)
/// - tab → spaces and whitespace normalization
/// - attachment path rewriting (`.corral-pastes/` ↔ `.user_uploaded/` ↔ native media block)
/// - `MAX_TEXT_CHARS` (40,000) projection clipping (`…` suffix)
pub fn user_echo_matches_persisted(optimistic_text: &str, persisted_text: &str) -> bool {
    let opt_norm = normalize_chat_line_endings(optimistic_text);
    let per_norm = normalize_chat_line_endings(persisted_text);
    let (opt_att, opt_body) = strip_corral_attachment_paths(&opt_norm);
    let (per_att, per_body) = strip_corral_attachment_paths(&per_norm);
    let opt_key = collapsed_whitespace(&opt_body);
    let per_key = collapsed_whitespace(&per_body);

    if !opt_key.is_empty() || !per_key.is_empty() {
        if opt_key == per_key {
            return true;
        }
        if let Some(prefix) = per_norm.trim().strip_suffix('…') {
            if prefix.chars().count() >= MAX_TEXT_CHARS.saturating_sub(256) {
                let (_, per_prefix_body) = strip_corral_attachment_paths(prefix);
                let per_prefix_key = collapsed_whitespace(&per_prefix_body);
                if !per_prefix_key.is_empty() && opt_key.starts_with(&per_prefix_key) {
                    return true;
                }
            }
        }
        return false;
    }

    !opt_att.is_empty() && !per_att.is_empty()
}

/// Returns indices of optimistic user messages not yet confirmed by any persisted
/// user message strictly after each optimistic message's `after_user_count` watermark.
///
/// Each persisted user message claims at most one optimistic bubble (1-to-1), so
/// repeated identical prompts remain distinct while single sends never duplicate.
pub fn unconfirmed_optimistic_indices<F, G>(
    persisted_users: &[F],
    optimistic: &[(usize, G)],
) -> Vec<usize>
where
    F: AsRef<str>,
    G: AsRef<str>,
{
    let mut claimed = vec![false; persisted_users.len()];
    let mut remaining = Vec::new();
    for (opt_idx, (after_users, opt_text)) in optimistic.iter().enumerate() {
        let matched = persisted_users
            .iter()
            .enumerate()
            .skip(*after_users)
            .find(|&(u_idx, u_text)| {
                !claimed[u_idx] && user_echo_matches_persisted(opt_text.as_ref(), u_text.as_ref())
            })
            .map(|(u_idx, _)| u_idx);
        if let Some(u_idx) = matched {
            claimed[u_idx] = true;
        } else {
            remaining.push(opt_idx);
        }
    }
    remaining
}

const PHONE_INJECTED_USER_PREFIXES: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<user_info>",
    "<turn_aborted>",
    "<subagent_notification>",
    "<user_action>",
    "<task-notification>",
    "<local-command",
    "<command-name>",
    "<command-message>",
    "<system-reminder>",
];

const PHONE_INJECTED_USER_MARKERS: &[&str] = &[
    "Briefly inform the user about the task result",
    "Implement the plan as specified, it is attached for your reference",
    "Do NOT edit the plan file itself",
    "To-do's from the plan have already been created",
    "【本轮回复契约】",
];

const NOISE_COMMAND_PREFIXES: &[&str] =
    &["export ", "set -", "cd ", "#", "source ", "unset ", "PATH="];

fn clip_chars(s: &str, limit: usize) -> String {
    let normalized = normalize_chat_line_endings(s);
    let trimmed = normalized.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(limit).collect();
    out.push('…');
    out
}

fn is_phone_injected_user(text: &str) -> bool {
    let stripped = text.trim_start();
    if PHONE_INJECTED_USER_PREFIXES
        .iter()
        .any(|p| stripped.starts_with(p))
    {
        return true;
    }
    PHONE_INJECTED_USER_MARKERS
        .iter()
        .any(|m| stripped.contains(m))
}

fn is_official_claude_model(model: Option<&str>) -> bool {
    let Some(raw) = model else {
        return false;
    };
    let name = raw.trim().to_lowercase();
    !name.is_empty()
        && (name.starts_with("claude-")
            || name.contains("anthropic.claude")
            || name.contains("/claude-"))
}

fn value_to_compact_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn first_line_preview(s: &str, max_chars: usize) -> String {
    let first = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    clip_chars(first, max_chars)
}

fn command_summary(s: &str, max_chars: usize) -> String {
    let meaningful = s
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !NOISE_COMMAND_PREFIXES.iter().any(|p| line.starts_with(p))
                && *line != "&&"
                && *line != "||"
        })
        .or_else(|| s.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("");
    clip_chars(meaningful, max_chars)
}

fn basename_of(path_str: &str) -> String {
    let trimmed = path_str.trim().trim_end_matches('/');
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

fn summarize_tool_input(name: &str, input: Option<&Value>) -> (String, String) {
    let Some(val) = input else {
        return (name.to_string(), String::new());
    };
    let detail = clip_chars(&value_to_compact_string(val), MAX_DETAIL_CHARS);
    if let Some(s) = val.as_str() {
        let preview = first_line_preview(s, 120);
        let summary = if preview.is_empty() {
            name.to_string()
        } else {
            format!("{name}: {preview}")
        };
        return (summary, detail);
    }
    if let Some(obj) = val.as_object() {
        for k in [
            "file_path",
            "path",
            "filePath",
            "notebook_path",
            "Path",
            "TargetFile",
            "AbsolutePath",
            "DirectoryPath",
            "SearchPath",
            "Uri",
        ] {
            if let Some(s) = obj
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return (format!("{name} {}", basename_of(s)), detail);
            }
        }
        for k in ["cmd", "command", "script", "CommandLine", "Command"] {
            if let Some(s) = obj
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let sum = command_summary(s, 160);
                if !sum.is_empty() {
                    return (sum, detail);
                }
            }
        }
        for k in ["pattern", "query", "q", "search_term", "Query"] {
            if let Some(s) = obj
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return (format!("{name} {}", first_line_preview(s, 100)), detail);
            }
        }
        for k in [
            "prompt",
            "instruction",
            "description",
            "question",
            "Prompt",
            "Summary",
        ] {
            if let Some(s) = obj
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return (format!("{name} {}", first_line_preview(s, 100)), detail);
            }
        }
    }
    (name.to_string(), detail)
}

fn option_label(item: &Value) -> String {
    if let Some(s) = item.as_str() {
        return clip_chars(s, 80);
    }
    if let Some(obj) = item.as_object() {
        for k in ["label", "title", "text", "name"] {
            if let Some(s) = obj.get(k).and_then(Value::as_str) {
                let c = clip_chars(s, 80);
                if !c.is_empty() {
                    return c;
                }
            }
        }
    }
    String::new()
}

fn parse_tool_input_object(input: Option<&Value>) -> Option<serde_json::Map<String, Value>> {
    let val = input?;
    if let Some(obj) = val.as_object() {
        return Some(obj.clone());
    }
    if let Some(s) = val.as_str() {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(s) {
            return Some(obj);
        }
    }
    None
}

fn extract_question_fields(kind: &str, input: Option<&Value>) -> (Vec<String>, Vec<Value>) {
    if kind != "question" {
        return (Vec::new(), Vec::new());
    }
    let Some(obj) = parse_tool_input_object(input) else {
        return (Vec::new(), Vec::new());
    };
    let mut groups: Vec<Value> = Vec::new();
    if let Some(raw_q) = obj.get("questions").and_then(Value::as_array) {
        for item in raw_q {
            let Some(qobj) = item.as_object() else {
                continue;
            };
            let title = qobj
                .get("question")
                .or_else(|| qobj.get("prompt"))
                .or_else(|| qobj.get("title"))
                .or_else(|| qobj.get("header"))
                .and_then(Value::as_str)
                .map(|s| clip_chars(s, 200))
                .unwrap_or_default();
            let labels: Vec<String> = qobj
                .get("options")
                .or_else(|| qobj.get("choices"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(option_label)
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if !title.is_empty() || !labels.is_empty() {
                groups.push(json!({ "summary": title, "options": labels }));
            }
        }
    } else {
        let title = obj
            .get("question")
            .or_else(|| obj.get("prompt"))
            .or_else(|| obj.get("title"))
            .and_then(Value::as_str)
            .map(|s| clip_chars(s, 200))
            .unwrap_or_default();
        for k in ["options", "choices"] {
            if let Some(arr) = obj.get(k).and_then(Value::as_array) {
                let labels: Vec<String> = arr
                    .iter()
                    .map(option_label)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !labels.is_empty() {
                    groups.push(json!({ "summary": title, "options": labels }));
                    break;
                }
            }
        }
    }
    if groups.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if groups.len() == 1 {
        let opts = groups[0]
            .get("options")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        return (opts, Vec::new());
    }
    (Vec::new(), groups)
}

/// Extracts native per-question metadata (matching legacy Python `richmsg._question_meta`).
/// Option `id` values are native 0-based positions (`"0"`, `"1"`, ...) for keystroke ordering.
pub fn extract_question_meta(kind: &str, input: Option<&Value>) -> Vec<Value> {
    if kind != "question" {
        return Vec::new();
    }
    let Some(obj) = parse_tool_input_object(input) else {
        return Vec::new();
    };
    let items: Vec<serde_json::Map<String, Value>> =
        match obj.get("questions").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() && arr[0].is_object() => {
                arr.iter().filter_map(|v| v.as_object().cloned()).collect()
            }
            _ => vec![obj],
        };
    let mut meta = Vec::new();
    for item in items {
        let prompt = item
            .get("question")
            .or_else(|| item.get("prompt"))
            .or_else(|| item.get("title"))
            .or_else(|| item.get("header"))
            .and_then(Value::as_str)
            .map(|s| clip_chars(s, 1000))
            .unwrap_or_default();
        let raw_header = item
            .get("header")
            .and_then(Value::as_str)
            .map(|s| clip_chars(s, 80))
            .unwrap_or_default();
        let header = if raw_header == prompt {
            String::new()
        } else {
            raw_header
        };
        let nested = item
            .get("options")
            .and_then(Value::as_array)
            .or_else(|| item.get("choices").and_then(Value::as_array));
        let mut options = Vec::new();
        let mut has_preview = false;
        if let Some(arr) = nested {
            for (index, entry) in arr.iter().enumerate() {
                let label = option_label(entry);
                if label.is_empty() {
                    continue;
                }
                let mut opt = json!({
                    "id": index.to_string(),
                    "label": label,
                });
                if let Some(eobj) = entry.as_object() {
                    if let Some(desc) = eobj
                        .get("description")
                        .and_then(Value::as_str)
                        .map(|s| clip_chars(s, 300))
                        .filter(|s| !s.is_empty())
                    {
                        opt["description"] = json!(desc);
                    }
                    if eobj
                        .get("preview")
                        .or_else(|| eobj.get("markdown"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        has_preview = true;
                    }
                }
                options.push(opt);
            }
        }
        if prompt.is_empty() && options.is_empty() {
            continue;
        }
        let multi_select = item
            .get("multiSelect")
            .or_else(|| item.get("multi_select"))
            .or_else(|| item.get("is_multi_select"))
            .or_else(|| item.get("multiple"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_custom = item
            .get("allowCustom")
            .or_else(|| item.get("allow_custom"))
            .or_else(|| item.get("custom"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let is_secret = item
            .get("isSecret")
            .or_else(|| item.get("is_secret"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let custom_needs_choice = item
            .get("custom_needs_choice")
            .and_then(Value::as_bool)
            .unwrap_or(has_preview);
        let qid = item
            .get("id")
            .or_else(|| item.get("question_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| meta.len().to_string());
        meta.push(json!({
            "id": qid,
            "prompt": prompt,
            "header": header,
            "multi_select": multi_select,
            "allow_custom": allow_custom,
            "is_secret": is_secret,
            "custom_needs_choice": custom_needs_choice,
            "options": options,
        }));
    }
    meta
}

fn is_codex_async_acceptance_receipt(val: Option<&Value>) -> bool {
    let Some(v) = val else {
        return false;
    };
    let parsed: Option<Value> = if let Some(s) = v.as_str() {
        serde_json::from_str::<Value>(s).ok()
    } else {
        Some(v.clone())
    };
    let Some(obj) = parsed.as_ref().and_then(Value::as_object) else {
        return false;
    };
    obj.get("accepted").and_then(Value::as_bool) == Some(true) && obj.get("answers").is_none()
}

fn parse_codex_question_item_id(raw: &str) -> Option<(String, usize)> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
            if arr.len() == 3 && arr[0].as_str() == Some("request_user_input_async") {
                let cid = arr[1].as_str()?.trim();
                let idx = arr[2]
                    .as_u64()
                    .map(|n| n as usize)
                    .or_else(|| arr[2].as_str().and_then(|s| s.parse::<usize>().ok()))?;
                if !cid.is_empty() {
                    return Some((cid.to_string(), idx));
                }
            }
        }
    }
    if let Some((cid, idx_str)) = trimmed.rsplit_once(':') {
        if !cid.is_empty() {
            if let Ok(idx) = idx_str.parse::<usize>() {
                return Some((cid.to_string(), idx));
            }
        }
    }
    None
}

/// Strips recognized Codex `<send_user_message_question_reply>` JSON envelopes from
/// `raw_text` (before any display clipping) and returns `(remaining_visible_text, settled_pairs)`.
fn strip_codex_async_reply_envelopes(raw_text: &str) -> (String, Vec<(String, usize)>) {
    const OPEN: &str = "<send_user_message_question_reply>";
    const CLOSE: &str = "</send_user_message_question_reply>";
    if !raw_text.contains(OPEN) {
        return (raw_text.to_string(), Vec::new());
    }
    let mut visible = String::new();
    let mut settled = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = raw_text[cursor..].find(OPEN) {
        let start = cursor + rel_start;
        visible.push_str(&raw_text[cursor..start]);
        let body_start = start + OPEN.len();
        let Some(rel_end) = raw_text[body_start..].find(CLOSE) else {
            visible.push_str(&raw_text[start..]);
            cursor = raw_text.len();
            break;
        };
        let body_end = body_start + rel_end;
        let body = raw_text[body_start..body_end].trim();
        let mut recognized = false;
        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(body) {
            if !items.is_empty()
                && items.iter().all(|item| {
                    item.get("questionItemId").and_then(Value::as_str).is_some()
                        && item.get("question").and_then(Value::as_str).is_some()
                        && item.get("answer").and_then(Value::as_str).is_some()
                })
            {
                recognized = true;
                for item in &items {
                    if let Some(qid) = item.get("questionItemId").and_then(Value::as_str) {
                        if let Some(pair) = parse_codex_question_item_id(qid) {
                            settled.push(pair);
                        }
                    }
                }
            }
        }
        if !recognized {
            visible.push_str(&raw_text[start..body_end + CLOSE.len()]);
        }
        cursor = body_end + CLOSE.len();
    }
    if cursor < raw_text.len() {
        visible.push_str(&raw_text[cursor..]);
    }
    (visible, settled)
}

fn looks_failed(output: &str) -> bool {
    let lower = output.trim_start().to_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("traceback ")
        || lower.starts_with("fatal:")
        || lower.contains("exit code: 1")
}

pub struct ProjectedTool {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub summary: String,
    pub detail: String,
    pub status: String,
    pub output: String,
    pub options: Vec<String>,
    pub questions: Vec<Value>,
    pub questions_meta: Vec<Value>,
}

pub struct ProjectedMessage {
    pub seq: usize,
    pub role: &'static str,
    pub text: String,
    pub ts: Option<f64>,
    pub tools: Vec<ProjectedTool>,
    /// 1-based turn ordinal derived from SeshKit `turns` (or user-delimited fallback).
    pub turn_id: Option<usize>,
    /// Optional turn-collapse phase: `"commentary"` | `"final"` | `"final_inferred"`.
    pub phase: Option<&'static str>,
    /// Elapsed seconds from turn start to final reply (only on final messages when >= 1.0s).
    pub turn_duration_s: Option<f64>,
}

impl ProjectedTool {
    /// Converts this projected tool call into the shared Apple/remote wire JSON shape.
    pub fn to_wire_value(&self, include_bodies: bool) -> Value {
        let has_detail = !self.detail.is_empty() || !self.output.is_empty();
        let mut obj = json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "summary": self.summary,
            "has_detail": has_detail,
        });
        if self.kind == "question" {
            obj["status"] = json!(self.status);
            if !self.options.is_empty() {
                obj["options"] = json!(self.options);
            }
            if !self.questions.is_empty() {
                obj["questions"] = json!(self.questions);
            }
            if !self.detail.is_empty() {
                obj["detail"] = json!(self.detail);
            }
        }
        if include_bodies {
            if !self.detail.is_empty() {
                obj["detail"] = json!(self.detail);
            }
            if !self.output.is_empty() {
                obj["output"] = json!(self.output);
            }
            if !self.questions_meta.is_empty() {
                obj["questions_meta"] = json!(self.questions_meta);
            }
        }
        obj
    }
}

impl ProjectedMessage {
    /// Converts this projected message into the shared Apple/remote wire JSON shape.
    pub fn to_wire_value(&self, include_bodies: bool) -> Value {
        let mut obj = json!({
            "seq": self.seq,
            "role": self.role,
        });
        if !self.text.is_empty() {
            obj["text"] = json!(self.text);
        }
        if let Some(ts) = self.ts {
            obj["ts"] = json!(ts);
        }
        if let Some(turn_id) = self.turn_id {
            obj["turn_id"] = json!(turn_id);
        }
        if let Some(phase) = self.phase {
            obj["phase"] = json!(phase);
        }
        if let Some(dur) = self.turn_duration_s {
            obj["turn_duration_s"] = json!(dur);
        }
        if !self.tools.is_empty() {
            const MAX_WIRE_TOOLS: usize = 32;
            if !include_bodies && self.tools.len() > MAX_WIRE_TOOLS {
                let head = MAX_WIRE_TOOLS - 8;
                let total = self.tools.len();
                let mut tools: Vec<Value> = Vec::with_capacity(MAX_WIRE_TOOLS);
                for t in &self.tools[..head] {
                    tools.push(t.to_wire_value(false));
                }
                for t in &self.tools[total - 8..] {
                    tools.push(t.to_wire_value(false));
                }
                obj["tools"] = json!(tools);
                obj["tools_truncated"] = json!(total - MAX_WIRE_TOOLS);
            } else {
                let tools: Vec<Value> = self
                    .tools
                    .iter()
                    .map(|t| t.to_wire_value(include_bodies))
                    .collect();
                obj["tools"] = json!(tools);
            }
        }
        obj
    }
}

/// Loaded conversation transcript and optional activity revision.
pub struct LoadedConversation {
    pub messages: Vec<ProjectedMessage>,
    pub revision: String,
}

fn file_meta_sig(path: &Path) -> u64 {
    let Ok(m) = std::fs::metadata(path) else {
        return 0;
    };
    let nanos = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mix = nanos ^ m.len().wrapping_mul(0x9e37_79b9_7f4a_7c15);
    if mix == 0 {
        1
    } else {
        mix
    }
}

/// Resolves Antigravity's companion SQLite DB (`<root>/conversations/<cid>.db`)
/// from a brain artifact path (`<root>/brain/<cid>/...`).
pub fn antigravity_companion_db(path: &Path) -> Option<PathBuf> {
    let item = path.parent()?.parent()?.parent()?;
    let brain = item.parent()?;
    if brain.file_name()? != "brain" {
        return None;
    }
    let mut name = item.file_name()?.to_os_string();
    name.push(".db");
    Some(brain.parent()?.join("conversations").join(name))
}

/// Fast backing-file freshness fingerprint for an open conversation transcript.
///
/// Includes SQLite `-wal`/`-shm` sidecars (Cursor) and Antigravity's companion
/// `conversations/<cid>.db` (+ `-wal`). Returns `0` for shared-DB runtimes (`opencode`)
/// so writes from unrelated sessions never falsely invalidate an open OpenCode pane.
pub fn conversation_file_fingerprint(runtime: &str, path_str: &str) -> u64 {
    if runtime == "opencode" || path_str.is_empty() {
        return 0;
    }
    let path = Path::new(path_str);
    let main_sig = file_meta_sig(path);
    let wal_sig = file_meta_sig(Path::new(&format!("{path_str}-wal")));
    let shm_sig = file_meta_sig(Path::new(&format!("{path_str}-shm")));
    let (comp_sig, comp_wal_sig) = if let Some(db) = antigravity_companion_db(path) {
        let db_raw = db.to_string_lossy();
        (
            file_meta_sig(&db),
            file_meta_sig(Path::new(&format!("{db_raw}-wal"))),
        )
    } else {
        (0, 0)
    };
    if main_sig == 0 && wal_sig == 0 && comp_sig == 0 && comp_wal_sig == 0 {
        return 0;
    }
    let combined = main_sig
        ^ wal_sig.rotate_left(13)
        ^ shm_sig.rotate_left(27)
        ^ comp_sig.rotate_left(39)
        ^ comp_wal_sig.rotate_left(51);
    if combined == 0 {
        1
    } else {
        combined
    }
}

fn mix_u64(hash: &mut u64, val: u64) {
    *hash ^= val;
    *hash = hash.wrapping_mul(0x0100_0000_01b3);
}

fn opencode_session_fingerprint(session_id: &str, path_str: &str) -> u64 {
    if session_id.is_empty() || path_str.is_empty() {
        return 0;
    }
    let path = Path::new(path_str);
    if !path.is_file() {
        return 0;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = rusqlite::Connection::open_with_flags(path, flags) else {
        return 0;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(50));
    let has_table = |name: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
            [name],
            |_| Ok(()),
        )
        .is_ok()
    };

    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut found = false;

    if has_table("session_v2") {
        if let Ok(tu) = conn.query_row(
            "SELECT COALESCE(time_updated, 0) FROM session_v2 WHERE id = ?1 LIMIT 1",
            [session_id],
            |r| r.get::<_, i64>(0),
        ) {
            found = true;
            mix_u64(&mut h, 0x02);
            mix_u64(&mut h, tu as u64);
        }
    }
    if found {
        if has_table("session_message") {
            if let Ok((cnt, max_tu)) = conn.query_row(
                "SELECT COUNT(*), COALESCE(MAX(time_updated), 0) FROM session_message WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            ) {
                mix_u64(&mut h, 0x10);
                mix_u64(&mut h, cnt as u64);
                mix_u64(&mut h, max_tu as u64);
            }
        }
        if has_table("session_part") {
            if let Ok((cnt, max_tu)) = conn.query_row(
                "SELECT COUNT(*), COALESCE(MAX(time_updated), 0) FROM session_part WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            ) {
                mix_u64(&mut h, 0x20);
                mix_u64(&mut h, cnt as u64);
                mix_u64(&mut h, max_tu as u64);
            }
        }
    } else {
        // v1 fallback (`session` / `message` / `part`)
        if has_table("session") {
            if let Ok(tu) = conn.query_row(
                "SELECT COALESCE(time_updated, 0) FROM session WHERE id = ?1 LIMIT 1",
                [session_id],
                |r| r.get::<_, i64>(0),
            ) {
                found = true;
                mix_u64(&mut h, 0x01);
                mix_u64(&mut h, tu as u64);
            }
        }
        if has_table("message") {
            if let Ok((cnt, max_tu)) = conn.query_row(
                "SELECT COUNT(*), COALESCE(MAX(time_updated), 0) FROM message WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            ) {
                if cnt > 0 {
                    found = true;
                }
                mix_u64(&mut h, 0x11);
                mix_u64(&mut h, cnt as u64);
                mix_u64(&mut h, max_tu as u64);
            }
        }
        if has_table("part") {
            if let Ok((cnt, max_tu)) = conn.query_row(
                "SELECT COUNT(*), COALESCE(MAX(time_updated), 0) FROM part WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            ) {
                if cnt > 0 {
                    found = true;
                }
                mix_u64(&mut h, 0x21);
                mix_u64(&mut h, cnt as u64);
                mix_u64(&mut h, max_tu as u64);
            }
        }
    }

    if !found {
        return 0;
    }
    if h == 0 {
        1
    } else {
        h
    }
}

/// Per-session freshness fingerprint for an open conversation transcript.
///
/// For shared-DB `opencode` sessions, executes an indexed read-only metadata query
/// scoped to `session_id` (covering `session_v2`, `session_message`, and `session_part`
/// or v1 equivalents) so writes to unrelated sessions never invalidate an open pane
/// while writes to this session's messages or parts invalidate immediately.
/// For all other runtimes, delegates to `conversation_file_fingerprint`.
pub fn conversation_session_fingerprint(runtime: &str, session_id: &str, path_str: &str) -> u64 {
    if runtime == "opencode" {
        opencode_session_fingerprint(session_id, path_str)
    } else {
        conversation_file_fingerprint(runtime, path_str)
    }
}

/// Loads conversation messages for a resolved `SessionInfo` via `seshkit_core::activity::read_activity`
/// (falling back to `seshkit_core::transcript::load_events` only when `read_activity` fails).
pub fn load_session_conversation_from_info(
    info: &seshkit_core::models::SessionInfo,
    output_limit: usize,
) -> Result<LoadedConversation, String> {
    if let Ok(snap) =
        seshkit_core::activity::read_activity(&info.source, &info.id, Path::new(&info.path))
    {
        if let Ok(val) = serde_json::to_value(&snap) {
            let revision = val
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let events = val
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let turns = val
                .get("turns")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            return Ok(LoadedConversation {
                messages: project_activity_with_turns(&info.source, events, turns, output_limit),
                revision,
            });
        }
    }
    let events = seshkit_core::transcript::load_events(info).map_err(|e| e.message)?;
    Ok(LoadedConversation {
        messages: project_transcript(&events),
        revision: String::new(),
    })
}

/// Loads conversation messages in-process by `(runtime, session_id, path)`.
///
/// Primary path is `seshkit_core::activity::read_activity` so tool-call capsules and
/// thinking filtering match Mac/iPhone exactly; whenever `read_activity` returns a
/// non-empty `events` array it never falls through to `read_history`.
pub fn load_session_conversation(
    runtime: &str,
    session_id: &str,
    path: &str,
    output_limit: usize,
) -> Option<LoadedConversation> {
    if !path.is_empty() {
        if let Ok(snap) =
            seshkit_core::activity::read_activity(runtime, session_id, Path::new(path))
        {
            if let Ok(val) = serde_json::to_value(&snap) {
                let revision = val
                    .get("revision")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(events) = val.get("events").and_then(Value::as_array) {
                    let turns = val
                        .get("turns")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let projected =
                        project_activity_with_turns(runtime, events, turns, output_limit);
                    if !projected.is_empty() || !events.is_empty() {
                        return Some(LoadedConversation {
                            messages: projected,
                            revision,
                        });
                    }
                }
            }
        }
        if let Ok(msgs) = seshkit_core::commands::read_history(runtime, session_id, path, false) {
            let mut seq = 0usize;
            let out: Vec<ProjectedMessage> = msgs
                .into_iter()
                .filter(|m| !m.text.trim().is_empty())
                .map(|m| {
                    seq += 1;
                    let role = match m.role {
                        "user" => "user",
                        _ => "assistant",
                    };
                    ProjectedMessage {
                        seq,
                        role,
                        text: m.text,
                        ts: m.timestamp,
                        tools: Vec::new(),
                        turn_id: None,
                        phase: None,
                        turn_duration_s: None,
                    }
                })
                .collect();
            if !out.is_empty() {
                return Some(LoadedConversation {
                    messages: out,
                    revision: String::new(),
                });
            }
        }
    }

    let opts = seshkit_core::parsers::ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home: crate::paths::home_dir(),
    };
    let sref = format!("{runtime}:{session_id}");
    let info = seshkit_core::commands::resolve_ref(&sref, &opts).ok()?;
    load_session_conversation_from_info(&info, output_limit).ok()
}

fn typed_group_key(ev: &Value, runtime: &str) -> String {
    if matches!(runtime, "pi" | "antigravity") {
        if let Some(mid) = ev
            .get("message_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return mid.to_string();
        }
    }
    if let Some(rec) = ev
        .get("evidence")
        .and_then(|e| e.get("record"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return rec.to_string();
    }
    ev.get("message_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
#[test]
fn chat_activity_keeps_tool_details_out_of_visible_assistant_text() {
    let events = [
        json!({"type":"user_message","message_id":"u","text":"prompt"}),
        json!({"type":"assistant_message","message_id":"a","text":"Only once."}),
        json!({"type":"tool_call","message_id":"a","name":"codemode","call_id":"c","input":"private code"}),
        json!({"type":"tool_result","call_id":"c","output":"private output"}),
    ];
    for runtime in ["pi", "codex", "claude", "opencode", "cursor", "antigravity"] {
        let messages = project_activity(runtime, &events, MAX_OUTPUT_CHARS);
        assert_eq!(messages.len(), 2, "{runtime}");
        assert_eq!(messages[1].text, "Only once.");
        let tool = &messages[1].tools[0];
        assert_eq!(tool.name, "codemode");
        assert!(tool.detail.contains("private code"));
        assert!(tool.output.contains("private output"));
    }
}

#[derive(Default, Clone, Copy)]
struct MessagePhaseMeta {
    turn_id: Option<usize>,
    saw_final_phase: bool,
    saw_commentary_phase: bool,
    saw_terminal_stop: bool,
    saw_tool_stop: bool,
    saw_error: bool,
}

#[derive(Clone, Copy)]
struct TurnInfo<'a> {
    ordinal: usize,
    start_seq: usize,
    end_seq: usize,
    status: &'a str,
    origin: &'a str,
}

fn parse_turn_infos(turns: &[Value]) -> Vec<TurnInfo<'_>> {
    turns
        .iter()
        .enumerate()
        .filter_map(|(idx, t)| {
            let start_seq = t.get("start_seq").and_then(Value::as_u64)? as usize;
            let end_seq = t.get("end_seq").and_then(Value::as_u64)? as usize;
            if start_seq == 0 || end_seq < start_seq {
                return None;
            }
            let outcome = t.get("outcome");
            let status = outcome
                .and_then(|o| o.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let origin = outcome
                .and_then(|o| o.get("evidence"))
                .and_then(|e| e.get("origin"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Some(TurnInfo {
                ordinal: idx + 1,
                start_seq,
                end_seq,
                status,
                origin,
            })
        })
        .collect()
}

fn turn_for_event_seq<'a>(infos: &'a [TurnInfo<'a>], ev_seq: usize) -> Option<&'a TurnInfo<'a>> {
    infos
        .iter()
        .find(|t| ev_seq >= t.start_seq && ev_seq <= t.end_seq)
}

fn is_terminal_stop_reason(sr: &str) -> bool {
    matches!(sr, "end_turn" | "stop_sequence" | "stop" | "DONE")
}

fn is_tool_stop_reason(sr: &str) -> bool {
    matches!(sr, "tool_use" | "toolUse" | "tool-calls" | "tool_calls")
}

fn classify_turn_phases(
    runtime: &str,
    messages: &mut [ProjectedMessage],
    meta: &[MessagePhaseMeta],
    turn_infos: &[TurnInfo<'_>],
) {
    if messages.is_empty() {
        return;
    }
    let has_native_turns = !turn_infos.is_empty();
    let mut assigned_turn: Vec<usize> = Vec::with_capacity(messages.len());
    if has_native_turns {
        let mut fallback = 0usize;
        for (i, msg) in messages.iter().enumerate() {
            let tid = meta[i].turn_id.unwrap_or_else(|| {
                if msg.role == "user" || fallback == 0 {
                    fallback = fallback.max(turn_infos.len()) + 1;
                }
                fallback
            });
            assigned_turn.push(tid);
        }
    } else {
        let mut cur = 0usize;
        for msg in messages.iter() {
            if msg.role == "user" || cur == 0 {
                cur += 1;
            }
            assigned_turn.push(cur);
        }
    }
    for (i, msg) in messages.iter_mut().enumerate() {
        msg.turn_id = Some(assigned_turn[i]);
    }

    // Collect contiguous ranges belonging to each turn ordinal.
    let mut ranges: Vec<(usize, usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < messages.len() {
        let tid = assigned_turn[start];
        let mut end = start + 1;
        while end < messages.len() && assigned_turn[end] == tid {
            end += 1;
        }
        ranges.push((tid, start, end));
        start = end;
    }
    let last_range_idx = ranges.len().saturating_sub(1);

    for (r_idx, &(tid, r_start, r_end)) in ranges.iter().enumerate() {
        let native_turn = turn_infos.iter().find(|t| t.ordinal == tid);
        let (outcome_status, outcome_origin) = if let Some(t) = native_turn {
            (t.status, t.origin)
        } else if r_idx < last_range_idx {
            let any_err = (r_start..r_end).any(|i| meta[i].saw_error);
            if any_err {
                ("failed", "inferred")
            } else {
                ("completed", "inferred")
            }
        } else {
            ("in_progress", "inferred")
        };

        // Hard non-collapse guards.
        if matches!(
            outcome_status,
            "failed" | "interrupted" | "rejected" | "awaiting_input"
        ) {
            continue;
        }
        let has_running_tool =
            (r_start..r_end).any(|i| messages[i].tools.iter().any(|t| t.status == "running"));
        if has_running_tool {
            continue;
        }

        let asst_indices: Vec<usize> = (r_start..r_end)
            .filter(|&i| messages[i].role == "assistant")
            .collect();
        if asst_indices.is_empty() {
            continue;
        }
        let last_asst = *asst_indices.last().unwrap();

        // Rule A: Explicit Codex `final_answer` phase.
        let rule_a_idx = asst_indices
            .iter()
            .copied()
            .rev()
            .find(|&i| {
                meta[i].saw_final_phase
                    && !messages[i].text.trim().is_empty()
                    && messages[i].tools.is_empty()
                    && !meta[i].saw_error
            })
            .filter(|&candidate| {
                !asst_indices
                    .iter()
                    .copied()
                    .filter(|&j| j > candidate)
                    .any(|j| !messages[j].tools.is_empty() || meta[j].saw_tool_stop)
            });

        let mut inferred_cursor_tail = false;
        let final_idx = if let Some(idx) = rule_a_idx {
            Some(idx)
        } else if outcome_status == "completed" || meta[last_asst].saw_terminal_stop {
            let lm = &messages[last_asst];
            let lmeta = meta[last_asst];
            if !lm.text.trim().is_empty()
                && lm.tools.is_empty()
                && !lmeta.saw_error
                && !lmeta.saw_tool_stop
                && !lmeta.saw_commentary_phase
            {
                if runtime == "cursor"
                    && r_idx == last_range_idx
                    && outcome_origin == "inferred"
                    && !lmeta.saw_terminal_stop
                {
                    inferred_cursor_tail = true;
                }
                Some(last_asst)
            } else {
                None
            }
        } else {
            None
        };

        let Some(final_idx) = final_idx else {
            continue;
        };

        for &i in &asst_indices {
            if i < final_idx {
                messages[i].phase = Some("commentary");
            }
        }
        messages[final_idx].phase = Some(if inferred_cursor_tail {
            "final_inferred"
        } else {
            "final"
        });

        let turn_first_ts = (r_start..r_end)
            .find(|&i| messages[i].role == "user" && messages[i].ts.is_some_and(|t| t > 0.0))
            .and_then(|i| messages[i].ts)
            .or_else(|| {
                (r_start..=final_idx)
                    .filter_map(|i| messages[i].ts.filter(|&t| t > 0.0))
                    .next()
            });
        if let (Some(t0), Some(t1)) = (turn_first_ts, messages[final_idx].ts) {
            let delta = t1 - t0;
            if delta.is_finite() && (1.0..86_400.0 * 7.0).contains(&delta) {
                messages[final_idx].turn_duration_s = Some(delta);
            }
        }
    }
}

pub fn project_activity(
    runtime: &str,
    events: &[Value],
    output_limit: usize,
) -> Vec<ProjectedMessage> {
    project_activity_with_turns(runtime, events, &[], output_limit)
}

pub fn project_activity_with_turns(
    runtime: &str,
    events: &[Value],
    turns: &[Value],
    output_limit: usize,
) -> Vec<ProjectedMessage> {
    let turn_infos = parse_turn_infos(turns);
    let mut messages: Vec<ProjectedMessage> = Vec::new();
    let mut meta: Vec<MessagePhaseMeta> = Vec::new();
    let mut groups: HashMap<String, usize> = HashMap::new();
    let mut call_index: HashMap<String, (usize, usize)> = HashMap::new();
    let mut async_remaining: HashMap<String, HashSet<usize>> = HashMap::new();
    let mut seq: usize = 0;

    let get_or_create_host = |messages: &mut Vec<ProjectedMessage>,
                              meta: &mut Vec<MessagePhaseMeta>,
                              groups: &mut HashMap<String, usize>,
                              seq: &mut usize,
                              key: &str,
                              role: &'static str,
                              ts: Option<f64>,
                              turn_id: Option<usize>|
     -> usize {
        if !key.is_empty() {
            if let Some(&idx) = groups.get(key) {
                if messages[idx].role == role {
                    if meta[idx].turn_id.is_none() {
                        meta[idx].turn_id = turn_id;
                    }
                    return idx;
                }
            }
        }
        *seq += 1;
        let idx = messages.len();
        messages.push(ProjectedMessage {
            seq: *seq,
            role,
            text: String::new(),
            ts,
            tools: Vec::new(),
            turn_id,
            phase: None,
            turn_duration_s: None,
        });
        meta.push(MessagePhaseMeta {
            turn_id,
            ..MessagePhaseMeta::default()
        });
        if !key.is_empty() {
            groups.insert(key.to_string(), idx);
        }
        idx
    };

    for (idx, ev) in events.iter().enumerate() {
        let ev_seq = ev
            .get("seq")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(idx + 1);
        let ev_turn_id = turn_for_event_seq(&turn_infos, ev_seq).map(|t| t.ordinal);
        let mut etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let mut is_official_thinking = false;
        if etype == "thinking" {
            if runtime == "claude" {
                let model = ev
                    .get("usage")
                    .and_then(|u| u.get("model"))
                    .and_then(Value::as_str);
                if !is_official_claude_model(model) {
                    continue;
                }
                is_official_thinking = true;
                etype = "assistant_message";
            } else {
                // Non-Claude runtimes never expose thinking as reply text or fake tools.
                continue;
            }
        }

        // OpenCode pre-filter: hide error-only assistant turns (matching richmsg.py::_co_filter_events).
        if runtime == "opencode" && etype == "assistant_message" {
            if let Some(err_msg) = ev
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
            {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                if text == err_msg {
                    continue;
                }
            }
        }

        let ts = ev.get("ts").and_then(Value::as_f64);
        let raw_key = typed_group_key(ev, runtime);
        let key = if is_official_thinking && !raw_key.is_empty() {
            format!("{raw_key}#thinking")
        } else {
            raw_key
        };

        match etype {
            "user_message" => {
                if ev.get("origin").and_then(Value::as_str) == Some("injected") {
                    continue;
                }
                let raw_text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let effective_text = if runtime == "codex" {
                    let (visible, settled) = strip_codex_async_reply_envelopes(raw_text);
                    for (cid, q_idx) in settled {
                        if let Some(rem) = async_remaining.get_mut(&cid) {
                            rem.remove(&q_idx);
                            if rem.is_empty() {
                                async_remaining.remove(&cid);
                                if let Some(&(h_idx, t_idx)) = call_index.get(&cid) {
                                    if let Some(t) =
                                        messages.get_mut(h_idx).and_then(|m| m.tools.get_mut(t_idx))
                                    {
                                        t.status = "ok".to_string();
                                    }
                                }
                            }
                        }
                    }
                    visible
                } else {
                    raw_text.to_string()
                };
                let clipped = clip_chars(&effective_text, MAX_TEXT_CHARS);
                if clipped.is_empty() || is_phone_injected_user(&clipped) {
                    continue;
                }
                if runtime == "codex" && !async_remaining.is_empty() {
                    for cid in async_remaining.keys() {
                        if let Some(&(h_idx, t_idx)) = call_index.get(cid) {
                            if let Some(t) =
                                messages.get_mut(h_idx).and_then(|m| m.tools.get_mut(t_idx))
                            {
                                t.status = "ok".to_string();
                            }
                        }
                    }
                    async_remaining.clear();
                }
                seq += 1;
                let msg_idx = messages.len();
                messages.push(ProjectedMessage {
                    seq,
                    role: "user",
                    text: clipped,
                    ts,
                    tools: Vec::new(),
                    turn_id: ev_turn_id,
                    phase: None,
                    turn_duration_s: None,
                });
                meta.push(MessagePhaseMeta {
                    turn_id: ev_turn_id,
                    ..MessagePhaseMeta::default()
                });
                if !key.is_empty() {
                    groups.insert(key, msg_idx);
                }
            }
            "assistant_message" => {
                let raw_text = ev.get("text").and_then(Value::as_str).unwrap_or("").trim();
                if raw_text.is_empty() {
                    continue;
                }
                let clipped = clip_chars(raw_text, MAX_TEXT_CHARS);
                // Adjacent-repeat dedup for Codex and error cards.
                if let Some(last) = messages.last() {
                    if last.role == "assistant"
                        && last.text == clipped
                        && (runtime == "codex" || ev.get("error").is_some_and(|e| !e.is_null()))
                    {
                        if let Some(lm) = meta.last_mut() {
                            if ev.get("phase").and_then(Value::as_str) == Some("final_answer") {
                                lm.saw_final_phase = true;
                            }
                            if let Some(sr) = ev.get("stop_reason").and_then(Value::as_str) {
                                if is_terminal_stop_reason(sr) {
                                    lm.saw_terminal_stop = true;
                                }
                                if is_tool_stop_reason(sr) {
                                    lm.saw_tool_stop = true;
                                }
                            }
                        }
                        continue;
                    }
                }
                let host_idx = get_or_create_host(
                    &mut messages,
                    &mut meta,
                    &mut groups,
                    &mut seq,
                    &key,
                    "assistant",
                    ts,
                    ev_turn_id,
                );
                let host = &mut messages[host_idx];
                if host.text.is_empty() {
                    host.text = clipped;
                } else {
                    let combined = format!("{}\n\n{}", host.text, raw_text);
                    host.text = clip_chars(&combined, MAX_TEXT_CHARS);
                }
                if host.ts.is_none() {
                    host.ts = ts;
                }
                let hm = &mut meta[host_idx];
                if is_official_thinking {
                    hm.saw_commentary_phase = true;
                }
                match ev.get("phase").and_then(Value::as_str) {
                    Some("final_answer") => hm.saw_final_phase = true,
                    Some("commentary") => hm.saw_commentary_phase = true,
                    _ => {}
                }
                if let Some(sr) = ev.get("stop_reason").and_then(Value::as_str) {
                    if is_terminal_stop_reason(sr) {
                        hm.saw_terminal_stop = true;
                    }
                    if is_tool_stop_reason(sr) {
                        hm.saw_tool_stop = true;
                    }
                }
                if ev.get("error").is_some_and(|e| !e.is_null()) {
                    hm.saw_error = true;
                }
            }
            "tool_call" => {
                let name = ev
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool")
                    .to_string();
                let call_id = ev
                    .get("call_id")
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call-{idx}"));
                let mut kind = seshkit_core::transcript::classify_tool(&name).to_string();
                if kind != "question"
                    && ev
                        .get("interaction")
                        .and_then(|i| i.get("purpose"))
                        .and_then(Value::as_str)
                        == Some("question")
                {
                    kind = "question".to_string();
                }
                let raw_input = ev.get("raw_input").or_else(|| ev.get("input"));
                let (summary, detail) = summarize_tool_input(&name, raw_input);
                let (options, questions) = extract_question_fields(&kind, raw_input);
                let questions_meta = extract_question_meta(&kind, raw_input);
                if runtime == "codex" && name == "request_user_input_async" {
                    let q_count = questions_meta.len().max(1);
                    async_remaining.insert(call_id.clone(), (0..q_count).collect());
                }
                let tool = ProjectedTool {
                    id: call_id.clone(),
                    name,
                    kind,
                    summary,
                    detail,
                    status: "running".to_string(),
                    output: String::new(),
                    options,
                    questions,
                    questions_meta,
                };
                let host_idx = if runtime == "codex"
                    && messages.last().is_some_and(|m| m.role == "assistant")
                    && !meta[messages.len() - 1].saw_final_phase
                {
                    messages.len() - 1
                } else {
                    get_or_create_host(
                        &mut messages,
                        &mut meta,
                        &mut groups,
                        &mut seq,
                        &key,
                        "assistant",
                        ts,
                        ev_turn_id,
                    )
                };
                if let Some(sr) = ev.get("stop_reason").and_then(Value::as_str) {
                    if is_tool_stop_reason(sr) {
                        meta[host_idx].saw_tool_stop = true;
                    }
                }
                let tool_idx = messages[host_idx].tools.len();
                messages[host_idx].tools.push(tool);
                call_index.insert(call_id, (host_idx, tool_idx));
            }
            "tool_result" => {
                let cid = ev
                    .get("call_id")
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(&(host_idx, tool_idx)) = call_index.get(cid) else {
                    continue;
                };
                let raw_out_val = ev.get("raw_output").or_else(|| ev.get("output"));
                let raw_out = raw_out_val
                    .map(value_to_compact_string)
                    .or_else(|| ev.get("text").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                let clipped_out = clip_chars(&raw_out, output_limit);
                let native_err = ev
                    .get("result")
                    .map(|r| {
                        let is_err = r.get("status").and_then(Value::as_str) == Some("error");
                        let is_native = r
                            .get("evidence")
                            .and_then(|e| e.get("origin"))
                            .and_then(Value::as_str)
                            == Some("native");
                        is_err && is_native
                    })
                    .unwrap_or(false);
                let status = if native_err || looks_failed(&clipped_out) {
                    "error"
                } else {
                    "ok"
                };
                if let Some(tool) = messages
                    .get_mut(host_idx)
                    .and_then(|m| m.tools.get_mut(tool_idx))
                {
                    tool.output = clipped_out;
                    if tool.name == "request_user_input_async"
                        && status == "ok"
                        && is_codex_async_acceptance_receipt(raw_out_val)
                    {
                        // Codex async `{"accepted": true}` acknowledges panel display;
                        // the question remains pending until answered or turn-ended.
                    } else {
                        tool.status = status.to_string();
                        async_remaining.remove(cid);
                    }
                }
            }
            "lifecycle" if runtime == "codex" => {
                let lc_kind = ev.get("lifecycle").and_then(Value::as_str).unwrap_or("");
                let lc_text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let has_outcome = ev.get("outcome").is_some_and(|v| !v.is_null());
                if (lc_kind == "turn_end"
                    || matches!(lc_text, "task_complete" | "turn_aborted")
                    || has_outcome)
                    && !async_remaining.is_empty()
                {
                    let is_err =
                        ev.get("error").is_some_and(|v| !v.is_null()) || lc_text == "turn_aborted";
                    let settled_status = if is_err { "error" } else { "ok" };
                    for cid in async_remaining.keys() {
                        if let Some(&(h_idx, t_idx)) = call_index.get(cid) {
                            if let Some(t) =
                                messages.get_mut(h_idx).and_then(|m| m.tools.get_mut(t_idx))
                            {
                                t.status = settled_status.to_string();
                            }
                        }
                    }
                    async_remaining.clear();
                }
            }
            "lifecycle" if matches!(runtime, "pi" | "antigravity") => {
                let err_msg = ev
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if err_msg.is_empty() {
                    continue;
                }
                let has_existing_content = !key.is_empty()
                    && groups.get(&key).is_some_and(|&i| {
                        !messages[i].text.is_empty() || !messages[i].tools.is_empty()
                    });
                if has_existing_content {
                    continue;
                }
                let host_idx = get_or_create_host(
                    &mut messages,
                    &mut meta,
                    &mut groups,
                    &mut seq,
                    &key,
                    "assistant",
                    ts,
                    ev_turn_id,
                );
                messages[host_idx].text = clip_chars(err_msg, MAX_TEXT_CHARS);
                meta[host_idx].saw_error = true;
            }
            _ => {}
        }
    }

    classify_turn_phases(runtime, &mut messages, &meta, &turn_infos);
    messages
}

/// Fallback for runtimes without an activity feed.
pub fn project_transcript(
    events: &[seshkit_core::transcript::TranscriptEvent],
) -> Vec<ProjectedMessage> {
    let mut messages: Vec<ProjectedMessage> = Vec::new();
    let mut call_index: HashMap<String, (usize, usize)> = HashMap::new();
    let mut seq: usize = 0;

    let ensure_tool_only_assistant =
        |messages: &mut Vec<ProjectedMessage>, seq: &mut usize, ts: Option<f64>| -> usize {
            if let Some(last) = messages.last() {
                if last.role == "assistant" && last.text.is_empty() {
                    return messages.len() - 1;
                }
            }
            *seq += 1;
            messages.push(ProjectedMessage {
                seq: *seq,
                role: "assistant",
                text: String::new(),
                ts,
                tools: Vec::new(),
                turn_id: None,
                phase: None,
                turn_duration_s: None,
            });
            messages.len() - 1
        };

    for (idx, ev) in events.iter().enumerate() {
        match ev.event_type {
            "user_message" => {
                let Some(text) = ev.text.as_deref() else {
                    continue;
                };
                let clipped = clip_chars(text, MAX_TEXT_CHARS);
                if clipped.is_empty() || is_phone_injected_user(&clipped) {
                    continue;
                }
                seq += 1;
                messages.push(ProjectedMessage {
                    seq,
                    role: "user",
                    text: clipped,
                    ts: ev.ts,
                    tools: Vec::new(),
                    turn_id: None,
                    phase: None,
                    turn_duration_s: None,
                });
            }
            "assistant_message" => {
                let Some(text) = ev.text.as_deref() else {
                    continue;
                };
                let clipped = clip_chars(text, MAX_TEXT_CHARS);
                if clipped.is_empty() {
                    continue;
                }
                seq += 1;
                messages.push(ProjectedMessage {
                    seq,
                    role: "assistant",
                    text: clipped,
                    ts: ev.ts,
                    tools: Vec::new(),
                    turn_id: None,
                    phase: None,
                    turn_duration_s: None,
                });
            }
            "tool_call" => {
                let msg_idx = ensure_tool_only_assistant(&mut messages, &mut seq, ev.ts);
                let call_id = ev
                    .id
                    .clone()
                    .or_else(|| ev.call_id.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("call-{idx}"));
                let name = ev
                    .name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "tool".to_string());
                let kind = ev
                    .kind
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| seshkit_core::transcript::classify_tool(&name).to_string());
                let (summary, detail) = summarize_tool_input(&name, ev.input.as_ref());
                let (options, questions) = extract_question_fields(&kind, ev.input.as_ref());
                let questions_meta = extract_question_meta(&kind, ev.input.as_ref());
                let tool = ProjectedTool {
                    id: call_id.clone(),
                    name,
                    kind,
                    summary,
                    detail,
                    status: ev.status.clone().unwrap_or_else(|| "running".to_string()),
                    output: String::new(),
                    options,
                    questions,
                    questions_meta,
                };
                let tool_idx = messages[msg_idx].tools.len();
                messages[msg_idx].tools.push(tool);
                call_index.insert(call_id, (msg_idx, tool_idx));
            }
            "tool_result" => {
                let output_str = ev
                    .output
                    .as_ref()
                    .map(value_to_compact_string)
                    .or_else(|| ev.text.clone())
                    .unwrap_or_default();
                let cid = ev.call_id.as_deref().or(ev.id.as_deref()).unwrap_or("");
                if let Some(&(msg_idx, tool_idx)) = call_index.get(cid) {
                    if let Some(tool) = messages
                        .get_mut(msg_idx)
                        .and_then(|m| m.tools.get_mut(tool_idx))
                    {
                        let clipped = clip_chars(&output_str, MAX_OUTPUT_CHARS);
                        tool.status =
                            ev.status
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| {
                                    if looks_failed(&clipped) {
                                        "error".to_string()
                                    } else {
                                        "ok".to_string()
                                    }
                                });
                        tool.output = clipped;
                    }
                }
            }
            _ => {}
        }
    }

    messages
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    #[test]
    fn conversation_fingerprint_tracks_antigravity_companion_db_and_skips_opencode() {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-chat-fp-{nanos}"));
        let cid = "4de6e32d-0414-422d-ba70-70d383282c01";
        let artifact = root
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let conv_dir = root.join("conversations");
        std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::write(&artifact, b"{}\n").unwrap();
        let db = conv_dir.join(format!("{cid}.db"));
        std::fs::write(&db, b"v1").unwrap();

        assert_eq!(antigravity_companion_db(&artifact), Some(db.clone()));
        let fp1 = conversation_file_fingerprint("antigravity", artifact.to_str().unwrap());
        assert_ne!(fp1, 0);

        std::fs::write(&db, b"version-2-longer").unwrap();
        let fp2 = conversation_file_fingerprint("antigravity", artifact.to_str().unwrap());
        assert_ne!(fp2, fp1);

        let wal = conv_dir.join(format!("{cid}.db-wal"));
        std::fs::write(&wal, b"wal-bytes").unwrap();
        let fp3 = conversation_file_fingerprint("antigravity", artifact.to_str().unwrap());
        assert_ne!(fp3, fp2);

        assert_eq!(
            conversation_file_fingerprint("opencode", db.to_str().unwrap()),
            0
        );
        assert_eq!(conversation_file_fingerprint("claude", ""), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_session_fingerprint_is_scoped_and_tracks_session_part() {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db = std::env::temp_dir().join(format!("corral-oc-fp-{nanos}.db"));
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, time_updated INTEGER);
             CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER, time_updated INTEGER, PRIMARY KEY(message_id, ordinal));
             INSERT INTO session_v2 VALUES ('ses_a', 100), ('ses_b', 200);
             INSERT INTO session_message VALUES ('ma1', 'ses_a', 100), ('mb1', 'ses_b', 200);
             INSERT INTO session_part VALUES ('ma1', 'ses_a', 0, 101);",
        )
        .unwrap();

        let p = db.to_str().unwrap();
        let fp_a1 = conversation_session_fingerprint("opencode", "ses_a", p);
        assert_ne!(fp_a1, 0);

        // Mutating an unrelated session must NOT change ses_a's fingerprint.
        conn.execute(
            "UPDATE session_v2 SET time_updated = 999 WHERE id = 'ses_b'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_part VALUES ('mb1', 'ses_b', 0, 999)",
            [],
        )
        .unwrap();
        let fp_a2 = conversation_session_fingerprint("opencode", "ses_a", p);
        assert_eq!(fp_a1, fp_a2);

        // Updating a session_part row for ses_a MUST invalidate ses_a's fingerprint.
        conn.execute(
            "UPDATE session_part SET time_updated = 105 WHERE message_id = 'ma1' AND ordinal = 0",
            [],
        )
        .unwrap();
        let fp_a3 = conversation_session_fingerprint("opencode", "ses_a", p);
        assert_ne!(fp_a2, fp_a3);

        // Inserting a new session_part row for ses_a MUST also invalidate.
        conn.execute(
            "INSERT INTO session_part VALUES ('ma1', 'ses_a', 1, 106)",
            [],
        )
        .unwrap();
        let fp_a4 = conversation_session_fingerprint("opencode", "ses_a", p);
        assert_ne!(fp_a3, fp_a4);

        drop(conn);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(format!("{p}-wal"));
        let _ = std::fs::remove_file(format!("{p}-shm"));
    }

    #[test]
    fn antigravity_thinking_only_events_do_not_leak_assistant_text() {
        let events = [
            json!({"type": "user_message", "message_id": "u1", "text": "status?"}),
            json!({"type": "thinking", "message_id": "a1", "text": "Thought for 8s, 556 tokens"}),
        ];
        let msgs = project_activity("antigravity", &events, MAX_OUTPUT_CHARS);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].text, "status?");
    }

    #[test]
    fn load_session_conversation_reads_synthetic_claude_jsonl_without_thinking_leak() {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-claude-load-{nanos}.jsonl"));
        let lines = [
            json!({
                "type": "user",
                "uuid": "u1",
                "timestamp": "2026-12-21T02:00:00Z",
                "message": {"role": "user", "content": "check version"}
            })
            .to_string(),
            json!({
                "type": "assistant",
                "uuid": "a1",
                "timestamp": "2026-12-21T02:00:05Z",
                "message": {
                    "role": "assistant",
                    "model": "custom-proxy-model",
                    "content": [
                        {"type": "thinking", "thinking": "internal chain"},
                        {"type": "text", "text": "Version is 1.1.2."}
                    ]
                }
            })
            .to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let loaded = load_session_conversation(
            "claude",
            "synth-claude-1",
            path.to_str().unwrap(),
            MAX_OUTPUT_CHARS,
        )
        .expect("expected loaded conversation");
        assert!(loaded
            .messages
            .iter()
            .any(|m| m.text.contains("check version")));
        assert!(loaded
            .messages
            .iter()
            .any(|m| m.text.contains("Version is 1.1.2.")));
        assert!(loaded
            .messages
            .iter()
            .all(|m| !m.text.contains("internal chain")));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn normalize_chat_line_endings_handles_bare_cr_crlf_and_clean_lf() {
        assert_eq!(normalize_chat_line_endings("a\rb\rc"), "a\nb\nc");
        assert_eq!(normalize_chat_line_endings("a\r\nb\r\r\nc"), "a\nb\n\nc");
        assert!(matches!(
            normalize_chat_line_endings("already\nclean"),
            Cow::Borrowed("already\nclean")
        ));
    }

    #[test]
    fn strip_corral_attachment_paths_covers_all_clients_and_preserves_plain_paths() {
        let (att1, body1) =
            strip_corral_attachment_paths("~/.corral-pastes/paste-moofu3ap.jpg这不对");
        assert_eq!(att1, vec!["~/.corral-pastes/paste-moofu3ap.jpg"]);
        assert_eq!(body1, "这不对");

        let (att2, body2) = strip_corral_attachment_paths(
            "没有看到图 给我修复\n/tmp/brain/abc/.user_uploaded/uploaded_media_1.jpg",
        );
        assert_eq!(
            att2,
            vec!["/tmp/brain/abc/.user_uploaded/uploaded_media_1.jpg"]
        );
        assert_eq!(body2, "没有看到图 给我修复");

        let (att3, body3) = strip_corral_attachment_paths(
            "看这个/var/folders/x/T/corral-pastes/paste-a1b2c3d4.png然后继续",
        );
        assert_eq!(
            att3,
            vec!["/var/folders/x/T/corral-pastes/paste-a1b2c3d4.png"]
        );
        assert_eq!(body3, "看这个然后继续");

        let (att4, body4) = strip_corral_attachment_paths(
            "/tmp/corral/remote/uploads/1797097464236-image.jpg 排查这里",
        );
        assert_eq!(
            att4,
            vec!["/tmp/corral/remote/uploads/1797097464236-image.jpg"]
        );
        assert_eq!(body4, "排查这里");

        let (att5, body5) = strip_corral_attachment_paths("看 /tmp/notes.jpg 这个");
        assert!(att5.is_empty());
        assert_eq!(body5, "看 /tmp/notes.jpg 这个");
    }

    #[test]
    fn user_echo_matches_across_cr_tabs_attachments_and_40k_clipping() {
        // Screenshot scenario: macOS bracketed paste bare \r vs persisted \n.
        let pasted_cr = "继续 把反对claude全部给我都安排上：仓库禁止 Claude 使用的许可证 https://github.com/the-shop/mitnc\rGitHub 仓库一键添加 Claude 禁用声明 https://github.com/no-claude/guard\r\rClaude ASN: AS4167";
        let persisted_lf = "继续 把反对claude全部给我都安排上：仓库禁止 Claude 使用的许可证 https://github.com/the-shop/mitnc\nGitHub 仓库一键添加 Claude 禁用声明 https://github.com/no-claude/guard\n\nClaude ASN: AS4167";
        assert!(user_echo_matches_persisted(pasted_cr, persisted_lf));

        // Tab expanded to 4 spaces by tmux bracketed paste.
        assert!(user_echo_matches_persisted(
            "fn\tmain() {\n\tprintln!(\"hi\");\n}",
            "fn    main() {\n    println!(\"hi\");\n}"
        ));

        // Pasted image rewritten by Antigravity (.corral-pastes -> .user_uploaded) or stripped by Claude/Pi.
        assert!(user_echo_matches_persisted(
            "/Users/me/proj/.corral-pastes/paste-abc123.jpg 看下报错",
            "看下报错\n/Users/me/.gemini/antigravity-cli/brain/id/.user_uploaded/uploaded_media_1.jpg"
        ));
        assert!(user_echo_matches_persisted(
            "/Users/me/proj/.corral-pastes/paste-abc123.jpg 看下报错",
            "看下报错"
        ));
        assert!(user_echo_matches_persisted(
            "/Users/me/proj/.corral-pastes/paste-abc123.jpg",
            "/Users/me/.gemini/antigravity-cli/brain/id/.user_uploaded/uploaded_media_1.jpg"
        ));

        // Very large prompt clipped by `clip_chars(..., MAX_TEXT_CHARS)`.
        let huge = "a ".repeat(25_000);
        let clipped = clip_chars(&huge, MAX_TEXT_CHARS);
        assert!(user_echo_matches_persisted(&huge, &clipped));

        // Distinct prompts must never match.
        assert!(!user_echo_matches_persisted("继续", "暂停"));
        assert!(!user_echo_matches_persisted("继续…", "继续……其他"));
    }

    #[test]
    fn unconfirmed_optimistic_indices_preserves_repeated_prompts_and_handles_out_of_order_reloads()
    {
        // User already sent "again" once (index 0); sends "again" a second time (after_users = 1).
        let persisted_before = ["again"];
        let opts = [(1usize, "again")];
        assert_eq!(
            unconfirmed_optimistic_indices(&persisted_before, &opts),
            vec![0]
        );

        // Once the second "again" persists, it is consumed 1-to-1.
        let persisted_after = ["again", "again"];
        assert!(unconfirmed_optimistic_indices(&persisted_after, &opts).is_empty());

        // Two back-to-back identical sends: first persisted consumes only the first optimistic.
        let two_opts = [(1usize, "again"), (1usize, "again")];
        assert_eq!(
            unconfirmed_optimistic_indices(&persisted_after, &two_opts),
            vec![1]
        );

        // Once both persist, both are consumed.
        let persisted_three = ["again", "again", "again"];
        assert!(unconfirmed_optimistic_indices(&persisted_three, &two_opts).is_empty());
    }

    #[test]
    fn turn_phase_classification_covers_all_six_runtimes_and_error_guards() {
        // 1. Codex phased (commentary + tool + final_answer) + duration
        let cx_events = [
            json!({"seq":1,"type":"user_message","ts":100.0,"text":"Check"}),
            json!({"seq":2,"type":"assistant_message","ts":102.0,"message_id":"m1","phase":"commentary","text":"Reading."}),
            json!({"seq":3,"type":"tool_call","ts":103.0,"call_id":"c1","name":"shell","input":"ls"}),
            json!({"seq":4,"type":"tool_result","ts":104.0,"call_id":"c1","output":"ok"}),
            json!({"seq":5,"type":"assistant_message","ts":142.0,"message_id":"m2","phase":"final_answer","text":"All good."}),
        ];
        let cx_turns = [
            json!({"start_seq":1,"end_seq":5,"outcome":{"status":"completed","evidence":{"origin":"native"}}}),
        ];
        let cx = project_activity_with_turns("codex", &cx_events, &cx_turns, MAX_OUTPUT_CHARS);
        assert_eq!(cx[0].turn_id, Some(1));
        assert_eq!(cx[1].phase, Some("commentary"));
        assert_eq!(cx[2].phase, Some("final"));
        assert_eq!(cx[2].turn_duration_s, Some(42.0));
        let wire = cx[2].to_wire_value(false);
        assert_eq!(wire["turn_id"], 1);
        assert_eq!(wire["phase"], "final");
        assert_eq!(wire["turn_duration_s"], 42.0);

        // Codex premature final_answer followed by more tool calls must NOT fold.
        let cx_more = [
            json!({"seq":1,"type":"user_message","ts":100.0,"text":"Check"}),
            json!({"seq":2,"type":"assistant_message","ts":102.0,"message_id":"m1","phase":"final_answer","text":"Interim."}),
            json!({"seq":3,"type":"tool_call","ts":103.0,"call_id":"c1","name":"shell","input":"ls"}),
            json!({"seq":4,"type":"tool_result","ts":104.0,"call_id":"c1","output":"ok"}),
        ];
        let cx_more_turns = [
            json!({"start_seq":1,"end_seq":4,"outcome":{"status":"in_progress","evidence":{"origin":"native"}}}),
        ];
        let cxm = project_activity_with_turns("codex", &cx_more, &cx_more_turns, MAX_OUTPUT_CHARS);
        assert_eq!(cxm[1].phase, None);
        assert_eq!(
            cxm[2].tools.len(),
            1,
            "tool call must not attach onto final_answer host"
        );

        // Codex phaseless completed turn fallback + aborted guard
        let cx_pl = [
            json!({"seq":1,"type":"user_message","ts":100.0,"text":"Hi"}),
            json!({"seq":2,"type":"assistant_message","ts":101.0,"message_id":"m1","text":"Step 1"}),
            json!({"seq":3,"type":"assistant_message","ts":105.0,"message_id":"m2","text":"Final"}),
        ];
        let pl_done = [
            json!({"start_seq":1,"end_seq":3,"outcome":{"status":"completed","evidence":{"origin":"native"}}}),
        ];
        let pl = project_activity_with_turns("codex", &cx_pl, &pl_done, MAX_OUTPUT_CHARS);
        assert_eq!(pl[1].phase, Some("commentary"));
        assert_eq!(pl[2].phase, Some("final"));
        let pl_abort = [
            json!({"start_seq":1,"end_seq":3,"outcome":{"status":"interrupted","evidence":{"origin":"native"}}}),
        ];
        let pla = project_activity_with_turns("codex", &cx_pl, &pl_abort, MAX_OUTPUT_CHARS);
        assert!(pla.iter().all(|m| m.phase.is_none()));

        // 2. Claude official thinking separated as commentary; final text clean
        let cl_events = [
            json!({"seq":1,"type":"user_message","ts":200.0,"text":"Why?"}),
            json!({"seq":2,"type":"thinking","ts":201.0,"message_id":"a1","usage":{"model":"claude-sonnet-4-6"},"text":"Let me think."}),
            json!({"seq":3,"type":"tool_call","ts":202.0,"message_id":"a1","call_id":"t1","name":"Read","input":{"file_path":"a.rs"}}),
            json!({"seq":4,"type":"tool_result","ts":203.0,"call_id":"t1","output":"fn main(){}"}),
            json!({"seq":5,"type":"assistant_message","ts":206.0,"message_id":"a2","stop_reason":"end_turn","text":"Because X."}),
        ];
        let cl_turns = [
            json!({"start_seq":1,"end_seq":5,"outcome":{"status":"completed","evidence":{"origin":"native"}}}),
        ];
        let cl = project_activity_with_turns("claude", &cl_events, &cl_turns, MAX_OUTPUT_CHARS);
        assert_eq!(cl.len(), 4);
        assert_eq!(cl[1].text, "Let me think.");
        assert_eq!(cl[1].phase, Some("commentary"));
        assert_eq!(cl[2].tools.len(), 1);
        assert_eq!(cl[2].phase, Some("commentary"));
        assert_eq!(cl[3].text, "Because X.");
        assert_eq!(cl[3].phase, Some("final"));
        assert_eq!(cl[3].turn_duration_s, Some(6.0));

        // 3. Pi (toolUse -> stop vs error)
        let pi_events = [
            json!({"seq":1,"type":"user_message","ts":300.0,"text":"Run"}),
            json!({"seq":2,"type":"assistant_message","ts":301.0,"message_id":"p1","stop_reason":"toolUse","text":"Running."}),
            json!({"seq":3,"type":"tool_call","ts":301.5,"message_id":"p1","call_id":"p1c","name":"bash","input":"true"}),
            json!({"seq":4,"type":"tool_result","ts":302.0,"call_id":"p1c","output":"ok"}),
            json!({"seq":5,"type":"assistant_message","ts":304.0,"message_id":"p2","stop_reason":"stop","text":"Done."}),
        ];
        let pi_done = [
            json!({"start_seq":1,"end_seq":5,"outcome":{"status":"completed","evidence":{"origin":"native"}}}),
        ];
        let pi = project_activity_with_turns("pi", &pi_events, &pi_done, MAX_OUTPUT_CHARS);
        assert_eq!(pi[1].phase, Some("commentary"));
        assert_eq!(pi[2].phase, Some("final"));
        let pi_err = [
            json!({"start_seq":1,"end_seq":5,"outcome":{"status":"failed","evidence":{"origin":"native"}}}),
        ];
        let pie = project_activity_with_turns("pi", &pi_events, &pi_err, MAX_OUTPUT_CHARS);
        assert!(pie.iter().all(|m| m.phase.is_none()));

        // 4. OpenCode (tool-calls -> stop)
        let oc_events = [
            json!({"seq":1,"type":"user_message","ts":400.0,"text":"Fix"}),
            json!({"seq":2,"type":"assistant_message","ts":401.0,"message_id":"o1","stop_reason":"tool-calls","text":"Inspecting."}),
            json!({"seq":3,"type":"tool_call","ts":402.0,"message_id":"o1","call_id":"oc1","name":"read","input":{"path":"b.rs"}}),
            json!({"seq":4,"type":"tool_result","ts":403.0,"call_id":"oc1","output":"ok"}),
            json!({"seq":5,"type":"assistant_message","ts":405.0,"message_id":"o2","stop_reason":"stop","text":"Fixed."}),
        ];
        let oc_done = [
            json!({"start_seq":1,"end_seq":5,"outcome":{"status":"completed","evidence":{"origin":"native"}}}),
        ];
        let oc = project_activity_with_turns("opencode", &oc_events, &oc_done, MAX_OUTPUT_CHARS);
        assert_eq!(oc[1].phase, Some("commentary"));
        assert_eq!(oc[2].phase, Some("final"));

        // 5. Antigravity (tool_calls -> DONE vs in_progress async)
        let ag_events = [
            json!({"seq":1,"type":"user_message","ts":500.0,"text":"Build"}),
            json!({"seq":2,"type":"assistant_message","ts":501.0,"message_id":"g1","text":"Starting."}),
            json!({"seq":3,"type":"tool_call","ts":502.0,"message_id":"g1","call_id":"gc1","name":"run_command","input":"cargo test"}),
            json!({"seq":4,"type":"tool_result","ts":503.0,"call_id":"gc1","output":"ok"}),
            json!({"seq":5,"type":"assistant_message","ts":510.0,"message_id":"g2","stop_reason":"DONE","text":"Passed."}),
        ];
        let ag_done = [
            json!({"start_seq":1,"end_seq":5,"outcome":{"status":"completed","evidence":{"origin":"native"}}}),
        ];
        let ag = project_activity_with_turns("antigravity", &ag_events, &ag_done, MAX_OUTPUT_CHARS);
        assert_eq!(ag[1].phase, Some("commentary"));
        assert_eq!(ag[2].phase, Some("final"));

        // 6. Cursor (historical turn -> final, inferred tail -> final_inferred)
        let cur_events = [
            json!({"seq":1,"type":"user_message","text":"T1"}),
            json!({"seq":2,"type":"assistant_message","text":"Note 1"}),
            json!({"seq":3,"type":"assistant_message","text":"Ans 1"}),
            json!({"seq":4,"type":"user_message","text":"T2"}),
            json!({"seq":5,"type":"assistant_message","text":"Note 2"}),
            json!({"seq":6,"type":"assistant_message","text":"Ans 2"}),
        ];
        let cur_turns = [
            json!({"start_seq":1,"end_seq":3,"outcome":{"status":"completed","evidence":{"origin":"inferred"}}}),
            json!({"start_seq":4,"end_seq":6,"outcome":{"status":"completed","evidence":{"origin":"inferred"}}}),
        ];
        let cur = project_activity_with_turns("cursor", &cur_events, &cur_turns, MAX_OUTPUT_CHARS);
        assert_eq!(cur[1].phase, Some("commentary"));
        assert_eq!(cur[2].phase, Some("final"));
        assert_eq!(cur[4].phase, Some("commentary"));
        assert_eq!(cur[5].phase, Some("final_inferred"));
    }
}
