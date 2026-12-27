//! Shared Corral CLI contract: JSON envelope (`ok`, `data`, `error`, `meta`),
//! exit codes (`0`, `2`, `3`, `5`, `6`), TSV formatting, and time/project helpers.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

#[allow(dead_code)]
pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_CONFLICT: i32 = 5;
pub const EXIT_TIMEOUT: i32 = 6;

#[derive(Clone, Debug)]
pub struct CliError {
    pub exit_code: i32,
    pub code: String,
    pub message: String,
    pub hint: Option<String>,
    pub next_commands: Vec<String>,
}

impl CliError {
    pub fn usage(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_USAGE,
            code: "usage_error".into(),
            message: msg.into(),
            hint: None,
            next_commands: Vec::new(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_NOT_FOUND,
            code: "not_found".into(),
            message: msg.into(),
            hint: None,
            next_commands: Vec::new(),
        }
    }

    pub fn conflict(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_CONFLICT,
            code: code.into(),
            message: msg.into(),
            hint: None,
            next_commands: Vec::new(),
        }
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_TIMEOUT,
            code: "timeout".into(),
            message: msg.into(),
            hint: None,
            next_commands: Vec::new(),
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_next(mut self, cmd: impl Into<String>) -> Self {
        self.next_commands.push(cmd.into());
        self
    }

    pub fn to_envelope(&self) -> Value {
        let mut err_obj = Map::new();
        err_obj.insert("code".into(), Value::String(self.code.clone()));
        err_obj.insert("message".into(), Value::String(self.message.clone()));
        if let Some(ref hint) = self.hint {
            err_obj.insert("hint".into(), Value::String(hint.clone()));
        }
        if !self.next_commands.is_empty() {
            err_obj.insert(
                "next_commands".into(),
                Value::Array(
                    self.next_commands
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect(),
                ),
            );
        }
        json!({
            "ok": false,
            "data": Value::Null,
            "error": Value::Object(err_obj),
            "meta": default_meta(None),
        })
    }
}

impl From<seshkit_core::ApiError> for CliError {
    fn from(e: seshkit_core::ApiError) -> Self {
        let exit_code = match e.exit_code {
            2 => EXIT_USAGE,
            3 => EXIT_NOT_FOUND,
            4 | 5 => EXIT_CONFLICT,
            6 => EXIT_TIMEOUT,
            other => other,
        };
        Self {
            exit_code,
            code: e.code,
            message: e.message,
            hint: e.hint,
            next_commands: Vec::new(),
        }
    }
}

impl From<seshctl_core::ControlError> for CliError {
    fn from(e: seshctl_core::ControlError) -> Self {
        let exit_code = match e.code.as_str() {
            "usage_error" => EXIT_USAGE,
            "not_found" => EXIT_NOT_FOUND,
            "timeout" | "wait_timeout" => EXIT_TIMEOUT,
            "conflict" | "idempotency_conflict" | "terminal_run" | "lost_ownership" => {
                EXIT_CONFLICT
            }
            _ => e.exit_code,
        };
        Self {
            exit_code,
            code: e.code,
            message: e.message,
            hint: e.hint,
            next_commands: Vec::new(),
        }
    }
}

/// Agent API contract version (`meta.version`). Integer, bumped only on
/// breaking envelope changes (legacy `AGENT_API_VERSION = 1`).
pub const AGENT_API_VERSION: i64 = 1;

/// Output format resolved from `--format` / `--json` / `--compact`.
///
/// Agent query/control commands default to the JSON envelope; `--format tsv`
/// or `--format text` must be requested explicitly, and `--compact` (or
/// `--json`) always wins and forces JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum OutFmt {
    Json,
    Tsv,
    Text,
    Jsonl,
}

#[allow(dead_code)]
impl OutFmt {
    pub fn is_json(self) -> bool {
        matches!(self, OutFmt::Json)
    }
}

/// Resolve the output format for an agent command. `allowed` lists the
/// non-JSON formats the command accepts (e.g. `&["tsv", "text"]`).
#[allow(dead_code)]
pub fn resolve_format(
    format: Option<&str>,
    as_json: bool,
    compact: bool,
    allowed: &[&str],
) -> Result<OutFmt, CliError> {
    if as_json || compact {
        // `--format tsv --json` is contradictory only when tsv explicitly given
        // together with --json; legacy argparse let the later flag win, so we
        // simply prefer JSON.
        if let Some(f) = format.map(str::trim).filter(|f| !f.is_empty()) {
            if f.eq_ignore_ascii_case("jsonl") && allowed.contains(&"jsonl") && !as_json {
                return Ok(OutFmt::Jsonl);
            }
        }
        return Ok(OutFmt::Json);
    }
    let Some(raw) = format.map(str::trim).filter(|f| !f.is_empty()) else {
        return Ok(OutFmt::Json);
    };
    let lower = raw.to_ascii_lowercase();
    let fmt = match lower.as_str() {
        "json" => return Ok(OutFmt::Json),
        "tsv" => OutFmt::Tsv,
        "text" | "plain" | "human" => OutFmt::Text,
        "jsonl" | "ndjson" => OutFmt::Jsonl,
        _ => {
            return Err(usage_bad_format(raw, allowed));
        }
    };
    let name = match fmt {
        OutFmt::Tsv => "tsv",
        OutFmt::Text => "text",
        OutFmt::Jsonl => "jsonl",
        OutFmt::Json => "json",
    };
    if !allowed.contains(&name) {
        return Err(usage_bad_format(raw, allowed));
    }
    Ok(fmt)
}

#[allow(dead_code)]
fn usage_bad_format(raw: &str, allowed: &[&str]) -> CliError {
    let mut choices = vec!["json"];
    choices.extend_from_slice(allowed);
    CliError::usage(format!(
        "invalid --format {raw:?} (choose from: {})",
        choices.join(", ")
    ))
}

/// Whether errors for this invocation should be emitted as a JSON envelope on
/// stdout (default for agent commands) rather than human text on stderr.
#[allow(dead_code)]
pub fn json_errors(format: Option<&str>, as_json: bool, compact: bool) -> bool {
    if as_json || compact {
        return true;
    }
    match format.map(|f| f.trim().to_ascii_lowercase()) {
        None => true,
        Some(f) => f.is_empty() || f == "json" || f == "jsonl" || f == "ndjson",
    }
}

/// Validate a `--fields` projection against the command's known field set.
/// Unknown fields are a usage error (exit 2) listing the valid names.
#[allow(dead_code)]
pub fn check_fields(fields: Option<&[String]>, valid: &[&str]) -> Result<(), CliError> {
    let Some(fs) = fields else {
        return Ok(());
    };
    let unknown: Vec<&str> = fs
        .iter()
        .map(String::as_str)
        .filter(|f| !valid.contains(f))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let mut sorted: Vec<&str> = valid.to_vec();
    sorted.sort_unstable();
    Err(CliError::usage(format!(
        "unknown --fields: {} (valid: {})",
        unknown.join(", "),
        sorted.join(", ")
    ))
    .with_hint("Pass a comma-separated subset of the valid field names."))
}

pub const SESSION_FIELD_NAMES: &[&str] = &[
    "ref",
    "key",
    "corral_id",
    "link",
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "status_tag",
    "completion_id",
    "terminal_error_kind",
    "terminal_error_retryable",
    "attention",
    "marker",
    "needs_attention",
    "live",
    "keepalive",
    "keepalive_name",
    "control",
    "mtime",
    "file_mtime",
    "time",
    "display_time",
    "cwd",
    "cwd_display",
    "history_path",
    "size_kb",
    "pid",
    "loop_count",
    "viewed_at",
    "resumable",
    "resume_command",
    "first_user_msg",
    "last_user",
    "last_agent",
    "last_msg_role",
    "initiated_by",
    "origin",
    "delegated_run",
];

pub const SEARCH_EXTRA_FIELDS: &[&str] = &["score", "matched_fields", "matched_via", "snippet"];

pub const SHOW_EXTRA_FIELDS: &[&str] = &[
    "messages",
    "message_count_shown",
    "message_count_total",
    "total_messages",
    "returned_messages",
    "control",
    "session_origin",
];

/// Validate `--out` destination path before writing.
pub fn resolve_out_path(raw: &Path) -> Result<PathBuf, CliError> {
    let text = raw.to_string_lossy();
    if text.trim().is_empty() {
        return Err(CliError::usage(format!("invalid output path: {text:?}")));
    }
    let expanded = if let Some(rest) = text.strip_prefix("~/") {
        corral_core::paths::home_dir().join(rest)
    } else {
        raw.to_path_buf()
    };
    if expanded.is_dir() {
        return Err(CliError::usage(format!(
            "output path is a directory: {}",
            expanded.display()
        )));
    }
    if let Some(parent) = expanded.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.is_dir() {
            return Err(CliError::usage(format!(
                "output directory does not exist: {}",
                parent.display()
            )));
        }
    }
    if expanded.exists() && !expanded.is_file() {
        return Err(CliError::usage(format!(
            "output path is not a regular file: {}",
            expanded.display()
        )));
    }
    Ok(expanded)
}

pub fn default_meta(extra: Option<Map<String, Value>>) -> Value {
    let mut meta = Map::new();
    meta.insert("version".into(), json!(AGENT_API_VERSION));
    meta.insert("package".into(), Value::String("corral".into()));
    meta.insert(
        "package_version".into(),
        Value::String(env!("CARGO_PKG_VERSION").into()),
    );
    meta.insert("implementation".into(), Value::String("rust".into()));
    if let Some(m) = extra {
        for (k, v) in m {
            meta.insert(k, v);
        }
    }
    Value::Object(meta)
}

/// Structural collection keys preserved even when empty so callers iterating
/// primary payload arrays never hit missing-key errors.
const PRESERVED_EMPTY_ARRAY_KEYS: &[&str] = &[
    "sessions",
    "peers",
    "runs",
    "events",
    "messages",
    "devices",
    "device_list",
    "results",
    "items",
    "candidates",
    "errors",
];

/// Recursively strip `null`, empty strings, and non-primary empty arrays from
/// `data` payloads to keep agent context lean and free of empty-field noise.
pub fn strip_empty_values(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.retain(|k, v| {
                strip_empty_values(v);
                match v {
                    Value::Null => false,
                    Value::String(s) => !s.is_empty(),
                    Value::Array(arr) => {
                        !arr.is_empty() || PRESERVED_EMPTY_ARRAY_KEYS.contains(&k.as_str())
                    }
                    Value::Object(obj) => !obj.is_empty(),
                    _ => true,
                }
            });
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_empty_values(item);
            }
        }
        _ => {}
    }
}

pub fn ok_envelope(mut data: Value, extra_meta: Option<Map<String, Value>>) -> Value {
    strip_empty_values(&mut data);
    json!({
        "ok": true,
        "data": data,
        "error": Value::Null,
        "meta": default_meta(extra_meta),
    })
}

pub fn print_json(val: &Value, compact: bool) {
    // Use compact single-line JSON whenever `--compact` is set OR stdout is
    // non-TTY (agents/pipes), avoiding ~20% pretty-print whitespace bloat.
    let use_compact = compact || !std::io::stdout().is_terminal();
    if use_compact {
        if let Ok(s) = serde_json::to_string(val) {
            println!("{s}");
        }
    } else if let Ok(s) = serde_json::to_string_pretty(val) {
        println!("{s}");
    }
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn tsv_cell(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let clean = tsv_cell(raw);
    if max_chars == 0 || clean.chars().count() <= max_chars {
        return clean;
    }
    let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn resolve_project_filter(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "." {
        if let Ok(cwd) = std::env::current_dir() {
            return cwd
                .canonicalize()
                .unwrap_or(cwd)
                .to_string_lossy()
                .into_owned();
        }
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        corral_core::paths::home_dir().join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    expanded
        .canonicalize()
        .unwrap_or(expanded)
        .to_string_lossy()
        .into_owned()
}

pub fn matches_project(session_cwd: &str, filter: &str) -> bool {
    if filter.trim().is_empty() {
        return true;
    }
    let norm_filter = resolve_project_filter(filter);
    let sess_path = Path::new(session_cwd);
    let norm_sess = sess_path
        .canonicalize()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| session_cwd.to_string());
    norm_sess == norm_filter
        || norm_sess.starts_with(&format!("{norm_filter}/"))
        || norm_sess.to_lowercase().contains(&filter.to_lowercase())
}

pub fn parse_bound(raw: Option<&str>, is_until: bool) -> Result<Option<f64>, CliError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let ts = seshkit_core::timeutil::parse_time_bound(s, is_until, now_unix())?;
    Ok(Some(ts))
}

pub fn parse_fields_arg(raw: Option<&str>) -> Option<Vec<String>> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let list: Vec<String> = s
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

/// Default `--compact` projection for session objects: decision-necessary
/// fields only (callers needing `id`, `resume_command`, `history_path`, etc.
/// can request them explicitly via `--fields`).
pub const COMPACT_FIELDS: &[&str] = &[
    "ref",
    "link",
    "title",
    "status",
    "attention",
    "live",
    "display_time",
    "cwd_display",
    "matched_fields",
    "matched_via",
    "snippet",
];

/// Default lean projection for `list` / `search` JSON items when `--fields`
/// is not specified.
pub const DEFAULT_LIST_FIELDS: &[&str] = &[
    "ref",
    "link",
    "runtime",
    "title",
    "status",
    "attention",
    "live",
    "display_time",
    "cwd_display",
    "last_user",
    "matched_fields",
    "matched_via",
    "snippet",
];

pub fn project_fields(obj: Value, fields: Option<&[String]>, compact: bool) -> Value {
    let Value::Object(map) = obj else {
        return obj;
    };
    let allow: Option<Vec<&str>> = if let Some(fs) = fields {
        Some(fs.iter().map(String::as_str).collect())
    } else if compact {
        Some(COMPACT_FIELDS.to_vec())
    } else {
        None
    };
    let Some(keys) = allow else {
        return Value::Object(map);
    };
    let mut out = Map::new();
    for k in keys {
        if let Some(v) = map.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(out)
}
