//! Shared product projection of SeshKit activity. Clients adapt these typed
//! messages to their own wire format or renderer without parsing events again.
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_TEXT_CHARS: usize = 40_000;
const MAX_DETAIL_CHARS: usize = 4_000;
pub const MAX_OUTPUT_CHARS: usize = 2_000;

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
    let trimmed = s.trim();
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
            return Ok(LoadedConversation {
                messages: project_activity(&info.source, events, output_limit),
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
                    let projected = project_activity(runtime, events, output_limit);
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

pub fn project_activity(
    runtime: &str,
    events: &[Value],
    output_limit: usize,
) -> Vec<ProjectedMessage> {
    let mut messages: Vec<ProjectedMessage> = Vec::new();
    let mut groups: HashMap<String, usize> = HashMap::new();
    let mut call_index: HashMap<String, (usize, usize)> = HashMap::new();
    let mut async_remaining: HashMap<String, HashSet<usize>> = HashMap::new();
    let mut seq: usize = 0;

    let get_or_create_host = |messages: &mut Vec<ProjectedMessage>,
                              groups: &mut HashMap<String, usize>,
                              seq: &mut usize,
                              key: &str,
                              role: &'static str,
                              ts: Option<f64>|
     -> usize {
        if !key.is_empty() {
            if let Some(&idx) = groups.get(key) {
                if messages[idx].role == role {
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
        });
        if !key.is_empty() {
            groups.insert(key.to_string(), idx);
        }
        idx
    };

    for (idx, ev) in events.iter().enumerate() {
        let mut etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if etype == "thinking" {
            if runtime == "claude" {
                let model = ev
                    .get("usage")
                    .and_then(|u| u.get("model"))
                    .and_then(Value::as_str);
                if !is_official_claude_model(model) {
                    continue;
                }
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
        let key = typed_group_key(ev, runtime);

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
                        continue;
                    }
                }
                let host_idx =
                    get_or_create_host(&mut messages, &mut groups, &mut seq, &key, "assistant", ts);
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
                {
                    messages.len() - 1
                } else {
                    get_or_create_host(&mut messages, &mut groups, &mut seq, &key, "assistant", ts)
                };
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
                let host_idx =
                    get_or_create_host(&mut messages, &mut groups, &mut seq, &key, "assistant", ts);
                messages[host_idx].text = clip_chars(err_msg, MAX_TEXT_CHARS);
            }
            _ => {}
        }
    }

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
}
