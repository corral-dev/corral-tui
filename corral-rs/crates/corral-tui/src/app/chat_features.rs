//! Chat mode parity helpers: model & reasoning effort display/switching,
//! and `/` skill & `@` file composer completions.

use corral_core::model_switch::ModelOption;
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionModelInfo {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub catalog: Option<Value>,
    pub switching: bool,
}

fn normalize_effort_key(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some("off"),
        "minimal" | "min" => Some("minimal"),
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" | "extra high" | "extra-high" | "extra_high" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

fn is_unambiguous_effort_key(key: &str) -> bool {
    matches!(key, "minimal" | "low" | "medium" | "high" | "xhigh")
}

/// Splits an embedded reasoning effort suffix out of a raw model string,
/// matching Corral Mac's `ComposerModelFormatter.splitEmbeddedEffort`.
///
/// Examples:
/// - `"Gemini 4 Neon High"` -> `("Gemini 4 Neon", Some("high"))`
/// - `"Gemini 4 Neon (High)"` -> `("Gemini 4 Neon", Some("high"))`
/// - `"gemini-4-neon-xhigh"` -> `("gemini-4-neon", Some("xhigh"))`
/// - `"provider/deepseek-v4.1-flash:max"` -> `("provider/deepseek-v4.1-flash", Some("max"))`
/// - `"gpt-5.1-codex-max"` -> `("gpt-5.1-codex-max", None)` (ambiguous `-max` preserved)
pub fn split_embedded_effort(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }

    // 1. Explicit `:effort` suffix (e.g. Pi / OpenCode `model:max`, `model:high`)
    if let Some((base, suffix)) = trimmed.rsplit_once(':') {
        if let Some(eff) = normalize_effort_key(suffix) {
            let base = base.trim();
            if !base.is_empty() {
                return (base.to_string(), Some(eff.to_string()));
            }
        }
    }

    // 2. Trailing parenthesized effort: `Gemini 4 Neon (High)`
    if let Some(open) = trimmed.rfind('(') {
        if trimmed.ends_with(')') && open > 0 {
            let inner = &trimmed[open + 1..trimmed.len() - 1];
            if let Some(eff) = normalize_effort_key(inner) {
                let base = trimmed[..open].trim();
                if !base.is_empty() {
                    return (base.to_string(), Some(eff.to_string()));
                }
            }
        }
    }

    // 3. Compound trailing `extra high` / `extra-high` / `extra_high`
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [
        " extra high",
        "-extra-high",
        "_extra_high",
        " extra-high",
        " extra_high",
    ] {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            let base = trimmed[..trimmed.len() - suffix.len()].trim();
            if !base.is_empty() {
                return (base.to_string(), Some("xhigh".to_string()));
            }
        }
    }

    // 4. Unambiguous single trailing token separated by space, `-`, `_`, or `.`
    if let Some(sep_idx) = trimmed.rfind([' ', '-', '_', '.']) {
        let suffix = &trimmed[sep_idx + 1..];
        if let Some(eff) = normalize_effort_key(suffix) {
            if is_unambiguous_effort_key(eff) {
                let base = trimmed[..sep_idx].trim();
                if !base.is_empty() {
                    return (base.to_string(), Some(eff.to_string()));
                }
            }
        }
    }

    (trimmed.to_string(), None)
}

fn contains_standalone_word_ci(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() {
        return false;
    }
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok.eq_ignore_ascii_case(needle))
}

impl SessionModelInfo {
    /// Checks whether a candidate model string (canonical ID, display label,
    /// variant slug, or string with embedded effort) refers to `opt`.
    pub fn matches_option(opt: &ModelOption, candidate: &str) -> bool {
        let cand = candidate.trim();
        if cand.is_empty() {
            return false;
        }
        if opt.id.eq_ignore_ascii_case(cand)
            || (!opt.label.trim().is_empty() && opt.label.trim().eq_ignore_ascii_case(cand))
            || opt
                .variant_ids
                .values()
                .any(|v| v.eq_ignore_ascii_case(cand))
        {
            return true;
        }
        let (base, _) = split_embedded_effort(cand);
        if !base.is_empty() && !base.eq_ignore_ascii_case(cand) {
            return opt.id.eq_ignore_ascii_case(&base)
                || (!opt.label.trim().is_empty() && opt.label.trim().eq_ignore_ascii_case(&base))
                || opt
                    .variant_ids
                    .values()
                    .any(|v| v.eq_ignore_ascii_case(&base));
        }
        false
    }

    /// Returns a compact human-readable `(model_label, effort_label)` pair
    /// matching Corral Mac's `ComposerModelParts` formatting (e.g. `("Opus 4.6", Some("High"))`).
    pub fn display_parts(&self) -> (Option<String>, Option<String>) {
        let raw_model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let explicit_effort = self
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let options = self.model_options();
        let (stripped_model, embedded_effort) = match raw_model {
            Some(m) => split_embedded_effort(m),
            None => (String::new(), None),
        };

        let matched_opt =
            raw_model.and_then(|m| options.iter().find(|opt| Self::matches_option(opt, m)));
        let model_label = raw_model.map(|_| {
            // Prefer catalog's human label if it matches this model (ID, label, variant, or stripped base)
            if let Some(opt) = matched_opt {
                let lbl = if opt.label.trim().is_empty() {
                    opt.id.as_str()
                } else {
                    opt.label.as_str()
                };
                let (clean_lbl, _) = split_embedded_effort(lbl);
                return shorten_model_label(&clean_lbl);
            }

            shorten_model_label(&stripped_model)
        });

        let suppresses_effort = matched_opt.is_some_and(|opt| opt.efforts.is_empty());
        let raw_effort = if suppresses_effort {
            None
        } else {
            explicit_effort.or(embedded_effort.as_deref())
        };
        let mut effort_label = raw_effort
            .map(format_effort_label)
            .filter(|e| !e.is_empty());
        if let (Some(ref m), Some(ref e)) = (&model_label, &effort_label) {
            if contains_standalone_word_ci(m, e) {
                effort_label = None;
            }
        }
        (model_label, effort_label)
    }

    pub fn format_badge(&self, compact: bool) -> Option<String> {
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
    let (without_effort, _) = split_embedded_effort(trimmed);
    let clean_raw = if without_effort.is_empty() {
        trimmed
    } else {
        without_effort.as_str()
    };
    // Strip provider prefix like "anthropic/" or "openai/"
    let base = clean_raw.rsplit('/').next().unwrap_or(clean_raw);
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
        "xhigh" | "x-high" | "extra_high" | "extra-high" | "extra high" => "XHigh".to_string(),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionAction {
    OpenModelPicker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatSlashCommand {
    Model { filter: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    pub name: String,
    pub detail: String,
    pub badge: String,
    pub insert_text: String,
    pub action: Option<CompletionAction>,
}

/// Parses a standalone single-line chat slash command from composer text.
pub fn parse_chat_slash_command(raw: &str) -> Option<ChatSlashCommand> {
    if raw.contains('\n') || raw.contains('\r') {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (cmd, rest) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
        None => (trimmed, ""),
    };
    if cmd.eq_ignore_ascii_case("/model") {
        let filter = (!rest.is_empty()).then(|| rest.to_string());
        Some(ChatSlashCommand::Model { filter })
    } else {
        None
    }
}

/// Returns built-in slash command completion items matching `query`.
pub fn builtin_slash_command_items(
    query: &str,
    lang: crate::core::i18n::UiLang,
    allow_model_picker: bool,
) -> Vec<CompletionItem> {
    if !allow_model_picker {
        return Vec::new();
    }
    let desc = lang.chat_slash_model_desc();
    let en_desc = crate::core::i18n::UiLang::En.chat_slash_model_desc();
    let matched = corral_core::composer_completions::skill_match_tier("model", desc, query)
        .is_some()
        || corral_core::composer_completions::skill_match_tier("model", en_desc, query).is_some();
    if matched {
        vec![CompletionItem {
            name: "model".into(),
            detail: desc.into(),
            badge: "command".into(),
            insert_text: "/model ".into(),
            action: Some(CompletionAction::OpenModelPicker),
        }]
    } else {
        Vec::new()
    }
}

/// Merges built-in slash commands with discovered skill completions, deduplicating
/// colliding names and keeping built-ins ahead of equal-tier skills.
pub fn merge_builtin_slash_completions(
    query: &str,
    builtins: Vec<CompletionItem>,
    skills: Vec<CompletionItem>,
) -> Vec<CompletionItem> {
    if builtins.is_empty() {
        return skills;
    }
    let builtin_names: std::collections::HashSet<String> = builtins
        .iter()
        .map(|b| b.name.to_ascii_lowercase())
        .collect();
    let mut combined: Vec<(u8, u8, CompletionItem)> = builtins
        .into_iter()
        .map(|item| {
            let tier = corral_core::composer_completions::skill_match_tier(
                &item.name,
                &item.detail,
                query,
            )
            .unwrap_or(9);
            (tier, 0u8, item)
        })
        .collect();
    for item in skills {
        if builtin_names.contains(&item.name.to_ascii_lowercase()) {
            continue;
        }
        let tier =
            corral_core::composer_completions::skill_match_tier(&item.name, &item.detail, query)
                .unwrap_or(9);
        combined.push((tier, 1u8, item));
    }
    combined.sort_by_key(|&(tier, prio, _)| (tier, prio));
    combined.into_iter().map(|(_, _, item)| item).collect()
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

impl ComposerCompletionState {
    pub fn move_selection(&mut self, up: bool) {
        self.cursor = if up {
            self.cursor.saturating_sub(1)
        } else {
            self.cursor
                .saturating_add(1)
                .min(self.items.len().saturating_sub(1))
        };
    }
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
                    action: None,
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
                    action: None,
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
            action: None,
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
            action: None,
        })
        .collect::<Vec<_>>(),
    };
    match kind {
        CompletionKind::Skill => {
            let mut ranked: Vec<(u8, CompletionItem)> = all
                .into_iter()
                .filter_map(|it| {
                    corral_core::composer_completions::skill_match_tier(&it.name, &it.detail, &q)
                        .map(|tier| (tier, it))
                })
                .collect();
            if !q.is_empty() {
                ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
            }
            ranked.into_iter().map(|(_, it)| it).collect()
        }
        CompletionKind::File => all
            .into_iter()
            .filter(|it| {
                q.is_empty()
                    || it.name.to_ascii_lowercase().contains(&q)
                    || it.detail.to_ascii_lowercase().contains(&q)
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn split_embedded_effort_handles_all_runtime_formats() {
        assert_eq!(
            split_embedded_effort("Gemini 4 Neon High"),
            ("Gemini 4 Neon".into(), Some("high".into()))
        );
        assert_eq!(
            split_embedded_effort("Gemini 4 Neon (Medium)"),
            ("Gemini 4 Neon".into(), Some("medium".into()))
        );
        assert_eq!(
            split_embedded_effort("gemini-4-neon-xhigh"),
            ("gemini-4-neon".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_embedded_effort("gemini-4-neon-extra-high"),
            ("gemini-4-neon".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_embedded_effort("subswap-opencode-go/deepseek-v4.1-flash:max"),
            (
                "subswap-opencode-go/deepseek-v4.1-flash".into(),
                Some("max".into())
            )
        );
        // Ambiguous `-max` on model names like gpt-5.1-codex-max must be preserved.
        assert_eq!(
            split_embedded_effort("gpt-5.1-codex-max"),
            ("gpt-5.1-codex-max".into(), None)
        );
    }

    #[test]
    fn format_badge_never_duplicates_reasoning_effort() {
        // Exact regression for screenshot: "Gemini 4 Neon High" + "high" -> "Gemini 4 Neon · High"
        let agy_raw = SessionModelInfo {
            model: Some("Gemini 4 Neon High".into()),
            effort: Some("high".into()),
            catalog: Some(json!({
                "current_model": "gemini-4-neon",
                "current_effort": "high",
                "models": [
                    {
                        "id": "gemini-4-neon",
                        "label": "Gemini 4 Neon",
                        "efforts": ["low", "medium", "high", "xhigh"]
                    }
                ]
            })),
            switching: false,
        };
        assert_eq!(
            agy_raw.format_badge(false).as_deref(),
            Some("Gemini 4 Neon · High")
        );
        assert_eq!(agy_raw.format_badge(true).as_deref(), Some("Gemini 4 Neon"));

        // Even without a catalog, embedded effort is stripped and never duplicated.
        let agy_nocat = SessionModelInfo {
            model: Some("Gemini 4 Neon High".into()),
            effort: Some("high".into()),
            catalog: None,
            switching: false,
        };
        assert_eq!(
            agy_nocat.format_badge(false).as_deref(),
            Some("Gemini 4 Neon · High")
        );

        // Pi model with `:max` suffix + explicit `max` effort
        let pi_info = SessionModelInfo {
            model: Some("subswap-opencode-go/deepseek-v4.1-flash:max".into()),
            effort: Some("max".into()),
            catalog: None,
            switching: false,
        };
        assert_eq!(
            pi_info.format_badge(false).as_deref(),
            Some("deepseek-v4.1-flash · Max")
        );

        // Codex `-max` model name + `max` effort must not emit `...max · Max`
        let codex_max = SessionModelInfo {
            model: Some("gpt-5.1-codex-max".into()),
            effort: Some("max".into()),
            catalog: None,
            switching: false,
        };
        assert_eq!(
            codex_max.format_badge(false).as_deref(),
            Some("GPT-5.1-codex-max")
        );
        let codex_high = SessionModelInfo {
            model: Some("gpt-5.1-codex-max".into()),
            effort: Some("high".into()),
            catalog: None,
            switching: false,
        };
        assert_eq!(
            codex_high.format_badge(false).as_deref(),
            Some("GPT-5.1-codex-max · High")
        );

        // Claude standard model + effort
        let claude_info = SessionModelInfo {
            model: Some("claude-opus-4-6".into()),
            effort: Some("high".into()),
            catalog: None,
            switching: false,
        };
        assert_eq!(
            claude_info.format_badge(false).as_deref(),
            Some("Opus 4.6 · High")
        );
    }

    #[test]
    fn matches_option_handles_id_label_and_embedded_effort() {
        let opt = ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            ..Default::default()
        };
        assert!(SessionModelInfo::matches_option(&opt, "gemini-4-neon"));
        assert!(SessionModelInfo::matches_option(&opt, "Gemini 4 Neon"));
        assert!(SessionModelInfo::matches_option(&opt, "Gemini 4 Neon High"));
        assert!(SessionModelInfo::matches_option(
            &opt,
            "Gemini 4 Neon (High)"
        ));
        assert!(SessionModelInfo::matches_option(&opt, "gemini-4-neon-high"));
        assert!(!SessionModelInfo::matches_option(&opt, "gemini-4-carbon"));
    }

    #[test]
    fn demo_skill_completions_support_initials_and_tier_ranking() {
        let items = demo_completions(CompletionKind::Skill, "cr");
        assert_eq!(
            items.first().map(|it| it.name.as_str()),
            Some("code-review")
        );
    }

    #[test]
    fn parse_chat_slash_command_matches_only_standalone_single_line_model() {
        assert_eq!(
            parse_chat_slash_command("/model"),
            Some(ChatSlashCommand::Model { filter: None })
        );
        assert_eq!(
            parse_chat_slash_command("  /MODEL   "),
            Some(ChatSlashCommand::Model { filter: None })
        );
        assert_eq!(
            parse_chat_slash_command("/model sonnet"),
            Some(ChatSlashCommand::Model {
                filter: Some("sonnet".into())
            })
        );
        assert_eq!(parse_chat_slash_command("/models"), None);
        assert_eq!(parse_chat_slash_command("/model-eval"), None);
        assert_eq!(parse_chat_slash_command("check /model"), None);
        assert_eq!(parse_chat_slash_command("/model\nline2"), None);
        assert_eq!(parse_chat_slash_command("/model\rline2"), None);
        assert_eq!(parse_chat_slash_command(""), None);
    }

    #[test]
    fn builtin_slash_command_items_and_merge_rank_model_first() {
        use crate::core::i18n::UiLang;

        assert!(builtin_slash_command_items("mod", UiLang::En, false).is_empty());
        let zh_en_match = builtin_slash_command_items("switch", UiLang::Zh, true);
        assert_eq!(zh_en_match.len(), 1);
        assert_eq!(zh_en_match[0].name, "model");
        assert_eq!(zh_en_match[0].detail, UiLang::Zh.chat_slash_model_desc());
        assert_eq!(
            zh_en_match[0].action,
            Some(CompletionAction::OpenModelPicker)
        );

        let builtins = builtin_slash_command_items("model", UiLang::En, true);
        let skills = vec![
            CompletionItem {
                name: "other-tool".into(),
                detail: "Pick a model for evaluation".into(),
                badge: "user".into(),
                insert_text: "/other-tool ".into(),
                action: None,
            },
            CompletionItem {
                name: "model".into(),
                detail: "Colliding skill".into(),
                badge: "user".into(),
                insert_text: "/model ".into(),
                action: None,
            },
        ];
        let merged = merge_builtin_slash_completions("model", builtins, skills);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "model");
        assert_eq!(merged[0].action, Some(CompletionAction::OpenModelPicker));
        assert_eq!(merged[1].name, "other-tool");

        let empty_q = merge_builtin_slash_completions(
            "",
            builtin_slash_command_items("", UiLang::En, true),
            demo_completions(CompletionKind::Skill, ""),
        );
        assert_eq!(empty_q[0].name, "model");
        assert_eq!(empty_q[0].action, Some(CompletionAction::OpenModelPicker));

        assert!(builtin_slash_command_items("ux", UiLang::En, true).is_empty());
    }
}
