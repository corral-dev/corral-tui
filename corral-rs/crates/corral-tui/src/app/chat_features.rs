//! Chat mode parity helpers: model & reasoning effort display/switching,
//! `/` skill & `@` file composer completions, and inline `/skill` reverse-highlight tokenization.

use corral_core::model_switch::ModelOption;
use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct SessionModelInfo {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub catalog: Option<Value>,
    pub switching: bool,
}

impl SessionModelInfo {
    /// Returns a compact human-readable `(model_label, effort_label)` pair
    /// matching Corral Mac's `ComposerModelParts` formatting (e.g. `("Opus 4.6", Some("High"))`).
    pub fn display_parts(&self) -> (Option<String>, Option<String>) {
        let raw_model = self
            .model
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.catalog
                    .as_ref()
                    .and_then(|c| c.get("current_model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            });
        let raw_effort = self
            .effort
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.catalog
                    .as_ref()
                    .and_then(|c| c.get("current_effort"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            });

        let model_label = raw_model.map(|m| {
            // Prefer catalog's human label if it matches this model ID
            if let Some(lbl) = self
                .model_options()
                .into_iter()
                .find(|opt| opt.id.eq_ignore_ascii_case(m))
                .map(|opt| opt.label)
                .filter(|l| !l.trim().is_empty())
            {
                return shorten_model_label(&lbl);
            }
            shorten_model_label(m)
        });
        let effort_label = raw_effort.map(format_effort_label);
        (model_label, effort_label)
    }

    pub fn format_badge(&self, compact: bool) -> Option<String> {
        if self.switching {
            return Some("switching…".to_string());
        }
        let (m, e) = self.display_parts();
        match (m, e) {
            (Some(model), Some(effort)) if !compact => Some(format!("{model} · {effort}")),
            (Some(model), _) => Some(model),
            (None, Some(effort)) => Some(effort),
            (None, None) => None,
        }
    }

    pub fn model_options(&self) -> Vec<ModelOption> {
        let Some(cat) = self.catalog.as_ref() else {
            return Vec::new();
        };
        let Some(arr) = cat.get("models").and_then(Value::as_array) else {
            return Vec::new();
        };
        arr.iter()
            .filter_map(|v| serde_json::from_value::<ModelOption>(v.clone()).ok())
            .collect()
    }
}

pub fn shorten_model_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Strip provider prefix like "anthropic/" or "openai/"
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("claude-") {
        // e.g. claude-opus-4-6 -> Opus 4.6, claude-sonnet-4-5-20250929 -> Sonnet 4.5
        let parts: Vec<&str> = rest.split('-').collect();
        if let Some(family) = parts.first() {
            let mut cap = String::new();
            let mut chs = family.chars();
            if let Some(f) = chs.next() {
                cap.push(f.to_ascii_uppercase());
                cap.push_str(chs.as_str());
            }
            let nums: Vec<&str> = parts[1..]
                .iter()
                .copied()
                .take_while(|p| p.len() <= 2 && p.chars().all(|c| c.is_ascii_digit()))
                .collect();
            if !nums.is_empty() {
                return format!("{cap} {}", nums.join("."));
            }
            return cap;
        }
    }
    if lower.starts_with("gpt-") {
        return format!("GPT-{}", &base[4..]);
    }
    if let Some(rest) = lower.strip_prefix("gemini-") {
        let clean = rest
            .trim_end_matches("-preview")
            .trim_end_matches("-latest")
            .replace('-', " ");
        let pretty: Vec<String> = clean
            .split_whitespace()
            .map(|w| {
                let mut chs = w.chars();
                match chs.next() {
                    Some(f) if f.is_ascii_alphabetic() => {
                        format!("{}{}", f.to_ascii_uppercase(), chs.as_str())
                    }
                    _ => w.to_string(),
                }
            })
            .collect();
        return format!("Gemini {}", pretty.join(" "));
    }
    base.to_string()
}

pub fn format_effort_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => "Off".to_string(),
        "minimal" | "min" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" | "med" | "default" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" | "x-high" | "extra_high" => "XHigh".to_string(),
        "max" => "Max".to_string(),
        "ultra" => "Ultra".to_string(),
        other => {
            let mut chs = other.chars();
            match chs.next() {
                Some(f) => format!("{}{}", f.to_ascii_uppercase(), chs.as_str()),
                None => String::new(),
            }
        }
    }
}

pub fn demo_model_for_runtime(runtime: &str) -> SessionModelInfo {
    match runtime {
        "claude" => SessionModelInfo {
            model: Some("claude-opus-4-6".into()),
            effort: Some("high".into()),
            catalog: Some(serde_json::json!({
                "current_model": "claude-opus-4-6",
                "current_effort": "high",
                "can_switch_model": true,
                "can_switch_effort": true,
                "models": [
                    {"id": "claude-opus-4-6", "label": "Opus 4.6", "efforts": ["low", "medium", "high", "max"]},
                    {"id": "claude-sonnet-4-6", "label": "Sonnet 4.6", "efforts": ["low", "medium", "high"]},
                    {"id": "claude-haiku-4-5", "label": "Haiku 4.5", "efforts": ["low", "medium"]}
                ]
            })),
            switching: false,
        },
        "codex" => SessionModelInfo {
            model: Some("gpt-5.4".into()),
            effort: Some("xhigh".into()),
            catalog: Some(serde_json::json!({
                "current_model": "gpt-5.4",
                "current_effort": "xhigh",
                "can_switch_model": true,
                "can_switch_effort": true,
                "models": [
                    {"id": "gpt-5.4", "label": "GPT-5.4", "efforts": ["low", "medium", "high", "xhigh"]},
                    {"id": "gpt-5.3-codex", "label": "GPT-5.3 Codex", "efforts": ["low", "medium", "high", "xhigh"]}
                ]
            })),
            switching: false,
        },
        "antigravity" => SessionModelInfo {
            model: Some("gemini-3.1-pro".into()),
            effort: Some("high".into()),
            catalog: Some(serde_json::json!({
                "current_model": "gemini-3.1-pro",
                "current_effort": "high",
                "can_switch_model": true,
                "can_switch_effort": true,
                "models": [
                    {"id": "gemini-3.1-pro", "label": "Gemini 3.1 Pro", "efforts": ["low", "medium", "high"]},
                    {"id": "gemini-3.1-flash", "label": "Gemini 3.1 Flash", "efforts": ["low", "medium", "high"]}
                ]
            })),
            switching: false,
        },
        _ => SessionModelInfo {
            model: Some("claude-sonnet-4-6".into()),
            effort: Some("medium".into()),
            catalog: Some(serde_json::json!({
                "current_model": "claude-sonnet-4-6",
                "current_effort": "medium",
                "can_switch_model": true,
                "can_switch_effort": true,
                "models": [
                    {"id": "claude-sonnet-4-6", "label": "Sonnet 4.6", "efforts": ["low", "medium", "high"]},
                    {"id": "claude-opus-4-6", "label": "Opus 4.6", "efforts": ["low", "medium", "high", "max"]}
                ]
            })),
            switching: false,
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    Skill,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    pub name: String,
    pub detail: String,
    pub badge: String,
    pub insert_text: String,
}

#[derive(Clone, Debug)]
pub struct ComposerCompletionState {
    pub pane_idx: usize,
    pub session_key: String,
    pub kind: CompletionKind,
    pub token_start: usize,
    pub token_end: usize,
    pub query: String,
    pub items: Vec<CompletionItem>,
    pub cursor: usize,
}

/// Inspect the token immediately preceding `cursor_byte` in `text`.
/// `/` at start of text or after whitespace triggers Skill completions.
/// `@` at start of text or after whitespace triggers File completions.
pub fn detect_completion_trigger(
    text: &str,
    cursor_byte: usize,
) -> Option<(CompletionKind, usize, usize, String)> {
    let mut end = cursor_byte.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let before = &text[..end];
    let token_start = before
        .char_indices()
        .rev()
        .take_while(|&(_, ch)| !ch.is_whitespace())
        .last()
        .map(|(i, _)| i)?;
    let token = &before[token_start..end];
    let mut chars = token.chars();
    let first = chars.next()?;
    let query = chars.as_str();
    match first {
        '/' => {
            if query.contains('/') || query.starts_with("skill:") {
                return None;
            }
            Some((CompletionKind::Skill, token_start, end, query.to_string()))
        }
        '@' => {
            if query.contains('@') {
                return None;
            }
            Some((CompletionKind::File, token_start, end, query.to_string()))
        }
        _ => None,
    }
}

pub fn completions_from_json(kind: CompletionKind, values: &[Value]) -> Vec<CompletionItem> {
    match kind {
        CompletionKind::Skill => values
            .iter()
            .filter_map(|v| {
                let name = v.get("name")?.as_str()?.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                let detail = v
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let badge = v
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                Some(CompletionItem {
                    insert_text: format!("/{name} "),
                    name,
                    detail,
                    badge,
                })
            })
            .collect(),
        CompletionKind::File => values
            .iter()
            .filter_map(|v| {
                let path = v.get("path")?.as_str()?.trim().to_string();
                if path.is_empty() {
                    return None;
                }
                let is_dir = v.get("dir").and_then(Value::as_bool).unwrap_or(false);
                let name = path.rsplit('/').next().unwrap_or(&path).to_string();
                let dir = path
                    .rsplit_once('/')
                    .map(|(d, _)| d.to_string())
                    .unwrap_or_default();
                Some(CompletionItem {
                    insert_text: format!("@{path} "),
                    name,
                    detail: dir,
                    badge: if is_dir { "dir".into() } else { String::new() },
                })
            })
            .collect(),
    }
}

pub fn demo_completions(kind: CompletionKind, query: &str) -> Vec<CompletionItem> {
    let q = query.trim().to_ascii_lowercase();
    let all = match kind {
        CompletionKind::Skill => vec![
            (
                "ux-audit",
                "Explore app as a first-time user and write a UX report",
                "user",
            ),
            (
                "code-review",
                "Parallel architecture, bug, and diff review workflow",
                "user",
            ),
            (
                "coding-workflow",
                "Structured local coding, build, and test verification",
                "user",
            ),
            (
                "frontend-e2e",
                "Systematic Web E2E testing across pages and views",
                "user",
            ),
            (
                "corral",
                "Manage Corral sessions, handoffs, and remote hosts",
                "project",
            ),
        ]
        .into_iter()
        .map(|(n, d, b)| CompletionItem {
            name: n.into(),
            detail: d.into(),
            badge: b.into(),
            insert_text: format!("/{n} "),
        })
        .collect::<Vec<_>>(),
        CompletionKind::File => vec![
            ("src/auth/refresh-lock.ts", "refresh-lock.ts", "src/auth"),
            (
                "tests/auth/refresh.test.ts",
                "refresh.test.ts",
                "tests/auth",
            ),
            ("src/ui/pane.rs", "pane.rs", "src/ui"),
            ("Cargo.toml", "Cargo.toml", ""),
        ]
        .into_iter()
        .map(|(p, n, d)| CompletionItem {
            name: n.into(),
            detail: d.into(),
            badge: String::new(),
            insert_text: format!("@{p} "),
        })
        .collect::<Vec<_>>(),
    };
    all.into_iter()
        .filter(|it| {
            q.is_empty()
                || it.name.to_ascii_lowercase().contains(&q)
                || it.detail.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineTokenKind {
    Plain,
    Skill,
    File,
}

/// Splits a line into plain text, `/skill-name` tokens, and `@file-path` tokens
/// for reverse-highlighting ("反显") inside the composer and user message bubbles.
pub fn tokenize_composer_mentions(line: &str) -> Vec<(&str, InlineTokenKind)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = line.len();
    let mut plain_start = 0usize;
    let mut i = 0usize;

    while i < len {
        let ch = line[i..].chars().next().unwrap();
        let prev_is_boundary = i == 0
            || line[..i]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        if prev_is_boundary && (ch == '/' || ch == '@') {
            let mut j = i + ch.len_utf8();
            while j < len {
                let nc = line[j..].chars().next().unwrap();
                if nc.is_whitespace() {
                    break;
                }
                j += nc.len_utf8();
            }
            let tok = &line[i..j];
            let body = &tok[1..];
            let valid_skill = ch == '/'
                && !body.is_empty()
                && body
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'));
            let valid_file =
                ch == '@' && !body.is_empty() && body.chars().any(|c| c.is_ascii_alphanumeric());
            if valid_skill || valid_file {
                if plain_start < i {
                    out.push((&line[plain_start..i], InlineTokenKind::Plain));
                }
                out.push((
                    tok,
                    if valid_skill {
                        InlineTokenKind::Skill
                    } else {
                        InlineTokenKind::File
                    },
                ));
                i = j;
                plain_start = j;
                continue;
            }
        }
        i += ch.len_utf8();
        let _ = bytes;
    }
    if plain_start < len {
        out.push((&line[plain_start..len], InlineTokenKind::Plain));
    }
    out
}
