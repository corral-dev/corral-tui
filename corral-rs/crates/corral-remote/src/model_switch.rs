//! Runtime model & reasoning-effort discovery and switching
//! (`session.models`, `session.setModel`, `session.messages` `model_catalog`),
//! matching legacy Python `corral.remote.model_switch` and Apple `ComposerCompletions.swift`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct SwitchSession {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub path: String,
    pub pane: Option<String>,
    pub attention: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct OverrideEntry {
    model: Option<String>,
    effort: Option<String>,
}

fn overrides_path() -> PathBuf {
    corral_core::paths::config_state_dir().join("model-overrides.json")
}

fn load_overrides_from(path: &Path) -> BTreeMap<String, OverrideEntry> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_overrides_to(path: &Path, map: &BTreeMap<String, OverrideEntry>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(map) {
        let _ = fs::write(path, bytes);
    }
}

pub fn record_switch_override(
    runtime: &str,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    let key = format!(
        "{}:{}",
        runtime.trim().to_ascii_lowercase(),
        session_id.trim()
    );
    let path = overrides_path();
    let mut map = load_overrides_from(&path);
    let entry = map.entry(key).or_default();
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        entry.model = Some(m.trim().to_string());
    }
    if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
        entry.effort = Some(e.trim().to_string());
    }
    save_overrides_to(&path, &map);
}

pub fn resolve_session_model(
    runtime: &str,
    session_id: &str,
    history_path: &str,
) -> (Option<String>, Option<String>) {
    let key = format!(
        "{}:{}",
        runtime.trim().to_ascii_lowercase(),
        session_id.trim()
    );
    let map = load_overrides_from(&overrides_path());
    if let Some(entry) = map.get(&key) {
        if entry.model.is_some() || entry.effort.is_some() {
            return (entry.model.clone(), entry.effort.clone());
        }
    }
    if !history_path.is_empty() && Path::new(history_path).is_file() {
        if let Ok(raw) = fs::read_to_string(history_path) {
            let mut model: Option<String> = None;
            let mut effort: Option<String> = None;
            for line in raw.lines().rev().take(80) {
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if model.is_none() {
                    model = v
                        .get("model")
                        .or_else(|| v.pointer("/message/model"))
                        .or_else(|| v.pointer("/payload/model"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                }
                if effort.is_none() {
                    effort = v
                        .get("reasoning_effort")
                        .or_else(|| v.get("reasoning_level"))
                        .or_else(|| v.pointer("/payload/effort"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                }
                if model.is_some() && effort.is_some() {
                    break;
                }
            }
            return (model, effort);
        }
    }
    (None, None)
}

pub fn validate_switch_value(v: Option<&str>, field: &str) -> Result<Option<String>, String> {
    let Some(raw) = v else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 160
        || trimmed
            .chars()
            .any(|c| c.is_control() || c == '\n' || c == '\r')
        || trimmed.starts_with('-')
    {
        return Err(format!("invalid {field} value"));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn build_resume_extra_argv(
    runtime: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    match runtime.trim().to_ascii_lowercase().as_str() {
        "claude" => {
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                out.push("--model".into());
                out.push(m.into());
            }
            if let Some(e) = effort.filter(|s| !s.is_empty()) {
                out.push("--effort".into());
                out.push(e.into());
            }
        }
        "codex" => {
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                out.push("-m".into());
                out.push(m.into());
            }
            if let Some(e) = effort.filter(|s| !s.is_empty()) {
                out.push("-c".into());
                out.push(format!("model_reasoning_effort=\"{e}\""));
            }
        }
        "pi" => {
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                out.push("--model".into());
                out.push(m.into());
            }
            if let Some(e) = effort.filter(|s| !s.is_empty()) {
                out.push("--thinking".into());
                out.push(e.into());
            }
        }
        "opencode" | "cursor" | "antigravity" => {
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                out.push("--model".into());
                out.push(m.into());
            }
        }
        _ => {}
    }
    out
}

fn discover_antigravity_models() -> Vec<Value> {
    let Ok(out) = Command::new("agy").arg("models").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let mut parts = trimmed.splitn(2, '\t');
            let id = parts.next()?.trim();
            let label = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            Some(json!({ "id": id, "label": label, "efforts": [] }))
        })
        .collect()
}

pub fn discover_runtime_models(
    runtime: &str,
    current_model: Option<&str>,
    current_effort: Option<&str>,
    allow_blocking: bool,
) -> Value {
    let rt = runtime.trim().to_ascii_lowercase();
    let (can_model, can_effort, requires_idle, mut models, efforts): (
        bool,
        bool,
        bool,
        Vec<Value>,
        Vec<&str>,
    ) = match rt.as_str() {
        "claude" => (
            true,
            true,
            true,
            vec![
                json!({"id": "opus", "label": "Claude Opus", "efforts": ["low", "medium", "high", "max"]}),
                json!({"id": "sonnet", "label": "Claude Sonnet", "efforts": ["low", "medium", "high", "max"]}),
                json!({"id": "haiku", "label": "Claude Haiku", "efforts": ["low", "medium", "high"]}),
            ],
            vec!["low", "medium", "high", "max"],
        ),
        "codex" => (
            true,
            true,
            true,
            vec![
                json!({"id": "gpt-5.4", "label": "GPT-5.4", "efforts": ["low", "medium", "high", "xhigh"]}),
                json!({"id": "gpt-5.3-codex", "label": "GPT-5.3 Codex", "efforts": ["low", "medium", "high", "xhigh"]}),
                json!({"id": "o3", "label": "o3", "efforts": ["low", "medium", "high"]}),
            ],
            vec!["low", "medium", "high", "xhigh"],
        ),
        "pi" => (
            true,
            true,
            true,
            vec![
                json!({"id": "subswap-opencode-go/deepseek-v4.1-flash", "label": "DeepSeek V4.1 Flash", "efforts": ["off", "low", "medium", "high", "max"]}),
            ],
            vec!["off", "low", "medium", "high", "max"],
        ),
        "antigravity" => {
            let discovered = if allow_blocking {
                discover_antigravity_models()
            } else {
                Vec::new()
            };
            (true, false, true, discovered, vec![])
        }
        "opencode" | "cursor" => (true, false, true, vec![], vec![]),
        _ => (false, false, false, vec![], vec![]),
    };

    if let Some(cur) = current_model.filter(|s| !s.trim().is_empty()) {
        let present = models
            .iter()
            .any(|m| m.get("id").and_then(Value::as_str) == Some(cur));
        if !present {
            models.insert(0, json!({ "id": cur, "label": cur, "efforts": efforts }));
        }
    }

    json!({
        "runtime": rt,
        "current_model": current_model,
        "current_effort": current_effort,
        "can_switch_model": can_model,
        "can_switch_effort": can_effort,
        "requires_idle": requires_idle,
        "models": models,
        "efforts": efforts,
    })
}

pub fn set_session_model(
    s: &SwitchSession,
    model: Option<&str>,
    effort: Option<&str>,
    restart: &dyn Fn(&[String]) -> Result<(), String>,
) -> Result<Value, (&'static str, String)> {
    let model = validate_switch_value(model, "model").map_err(|e| ("usage_error", e))?;
    let effort = validate_switch_value(effort, "effort").map_err(|e| ("usage_error", e))?;
    if model.is_none() && effort.is_none() {
        return Err((
            "usage_error",
            "at least one of model or effort is required".into(),
        ));
    }
    if s.attention == "working" {
        return Err((
            "busy",
            "session is currently working; wait until idle to switch model".into(),
        ));
    }

    if s.runtime.eq_ignore_ascii_case("claude") {
        if let Some(pane) = s.pane.as_deref().filter(|p| !p.is_empty()) {
            let mut ok = true;
            if let Some(ref m) = model {
                ok = ok && select_claude_session_setting_live(pane, "model", m);
            }
            if ok {
                if let Some(ref e) = effort {
                    ok = ok && select_claude_session_setting_live(pane, "effort", e);
                }
            }
            if !ok {
                return Err((
                    "unavailable",
                    "Claude session picker was not ready for live switch".into(),
                ));
            }
            record_switch_override(&s.runtime, &s.id, model.as_deref(), effort.as_deref());
            return Ok(json!({
                "ok": true,
                "model": model,
                "reasoning_level": effort,
            }));
        }
    }

    let extra = build_resume_extra_argv(&s.runtime, model.as_deref(), effort.as_deref());
    if extra.is_empty() {
        return Err((
            "unavailable",
            format!("model switching is not supported for runtime {}", s.runtime),
        ));
    }

    restart(&extra).map_err(|e| ("unavailable", e))?;
    record_switch_override(&s.runtime, &s.id, model.as_deref(), effort.as_deref());

    Ok(json!({
        "ok": true,
        "model": model,
        "reasoning_level": effort,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudePicker {
    pub choices: Vec<Vec<String>>,
    pub selected: usize,
}

fn parse_claude_model_row(line: &str) -> Option<(bool, String, String)> {
    let trimmed = line.trim_start();
    let (marker, rest) = if let Some(r) = trimmed.strip_prefix('❯') {
        (true, r.trim_start())
    } else {
        (false, trimmed)
    };
    let (num_str, after_dot) = rest.split_once(". ")?;
    if num_str.is_empty() || !num_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let after_dot = after_dot.trim_start();
    let split_pos = after_dot.find("  ")?;
    let title = after_dot[..split_pos]
        .trim()
        .strip_suffix(" ✔")
        .unwrap_or(after_dot[..split_pos].trim())
        .to_string();
    let detail = after_dot[split_pos..].trim().to_string();
    if title.is_empty() || detail.is_empty() {
        return None;
    }
    Some((marker, title, detail))
}

pub fn parse_claude_model_picker(lines: &[&str]) -> Option<ClaudePicker> {
    let mut choices = Vec::new();
    let mut selected = Vec::new();
    for line in lines {
        let Some((marker, title, detail)) = parse_claude_model_row(line) else {
            continue;
        };
        let lower = title.to_ascii_lowercase();
        let mut names = vec![lower.clone()];
        if matches!(lower.as_str(), "opus" | "sonnet" | "haiku" | "fable") {
            let detail_lower = detail.to_ascii_lowercase();
            if let Some(rest) = detail_lower.strip_prefix(&format!("{lower} ")) {
                let ver = rest.split_whitespace().next().unwrap_or("");
                if ver.contains('.') {
                    names.push(format!("{lower} {ver}"));
                }
            }
        }
        if marker {
            selected.push(choices.len());
        }
        choices.push(names);
    }
    if selected.len() == 1 {
        Some(ClaudePicker {
            choices,
            selected: selected[0],
        })
    } else {
        None
    }
}

pub fn parse_claude_effort_picker(lines: &[&str]) -> Option<ClaudePicker> {
    const EFFORT_WORDS: &[&str] = &["low", "medium", "high", "xhigh", "max", "auto"];
    for idx in 0..lines.len().saturating_sub(1) {
        let Some(caret_byte) = lines[idx].find('▲') else {
            continue;
        };
        let caret = lines[idx][..caret_byte].chars().count() as f64;
        let next_line = lines[idx + 1];
        let mut labels: Vec<(String, f64)> = Vec::new();
        let mut i = 0usize;
        let bytes = next_line.as_bytes();
        while i < bytes.len() {
            if bytes[i].is_ascii_alphabetic() {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let word = &next_line[start..i];
                if EFFORT_WORDS.contains(&word) {
                    let center = (start as f64 + (i - 1) as f64) / 2.0;
                    labels.push((word.to_string(), center));
                }
            } else {
                i += 1;
            }
        }
        if labels.len() < 2 {
            continue;
        }
        let mut best_idx = 0usize;
        let mut best_dist = f64::MAX;
        let mut ties = 0usize;
        for (li, (_, center)) in labels.iter().enumerate() {
            let d = (caret - center).abs();
            if (d - best_dist).abs() < 1e-6 {
                ties += 1;
            } else if d < best_dist {
                best_dist = d;
                best_idx = li;
                ties = 1;
            }
        }
        if ties == 1 {
            return Some(ClaudePicker {
                choices: labels.into_iter().map(|(w, _)| vec![w]).collect(),
                selected: best_idx,
            });
        }
    }
    None
}

pub fn parse_claude_picker(screen: &str, setting: &str) -> Option<ClaudePicker> {
    let lines: Vec<&str> = screen
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty())
        .collect();
    let last = lines.last()?;
    if !last.contains("s to use this session only") {
        return None;
    }
    let heading = if setting == "model" {
        "Select model"
    } else {
        "Effort"
    };
    let head_idx = lines.iter().rposition(|l| l.trim() == heading)?;
    let body = &lines[head_idx + 1..lines.len() - 1];
    if setting == "model" {
        parse_claude_model_picker(body)
    } else {
        parse_claude_effort_picker(body)
    }
}

pub fn claude_target_names(setting: &str, requested: &str) -> std::collections::HashSet<String> {
    let lower = requested.trim().to_ascii_lowercase();
    let mut names = std::collections::HashSet::new();
    names.insert(lower.clone());
    if setting == "model" {
        if let Some(rest) = lower.strip_prefix("claude-") {
            let parts: Vec<&str> = rest.split('-').collect();
            if parts.len() == 3
                && matches!(parts[0], "opus" | "sonnet" | "haiku" | "fable")
                && parts[1].chars().all(|c| c.is_ascii_digit())
                && parts[2].chars().all(|c| c.is_ascii_digit())
            {
                names.insert(format!("{} {}.{}", parts[0], parts[1], parts[2]));
            }
        }
    }
    names
}

pub fn claude_receipt_count(
    screen: &str,
    setting: &str,
    names: &std::collections::HashSet<String>,
) -> usize {
    screen
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix("⎿").map(str::trim) else {
                return false;
            };
            if setting == "model" {
                let picked = rest
                    .strip_prefix("Set model to ")
                    .and_then(|s| s.strip_suffix(" for this session only"))
                    .or_else(|| rest.strip_prefix("Kept model as "));
                picked.is_some_and(|m| names.contains(&m.trim().to_ascii_lowercase()))
            } else {
                let Some(rest) = rest.strip_prefix("Set effort level to ") else {
                    return false;
                };
                let word = rest.split_whitespace().next().unwrap_or("");
                rest.contains("(this session only)") && names.contains(&word.to_ascii_lowercase())
            }
        })
        .count()
}

fn capture_pane_plain(pane: &str) -> String {
    let socket = corral_core::paths::socket_for_session_name(pane);
    let Ok(out) = Command::new("tmux")
        .args(["-L", &socket, "capture-pane", "-p", "-t", pane])
        .output()
    else {
        return String::new();
    };
    if out.status.success() {
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        String::new()
    }
}

pub fn select_claude_session_setting_with<F1, F2, F3>(
    setting: &str,
    requested: &str,
    mut capture: F1,
    mut paste: F2,
    mut send_key: F3,
    timeout: std::time::Duration,
    interval: std::time::Duration,
) -> bool
where
    F1: FnMut() -> String,
    F2: FnMut(&str) -> bool,
    F3: FnMut(&str) -> bool,
{
    let names = claude_target_names(setting, requested);
    let baseline = capture();
    if baseline.is_empty() || !paste(&format!("/{setting}")) || !send_key("Enter") {
        return false;
    }
    let deadline = std::time::Instant::now() + timeout;
    let wait_for_picker = |prev: Option<&ClaudePicker>, cap: &mut F1| -> Option<ClaudePicker> {
        while std::time::Instant::now() < deadline {
            if let Some(found) = parse_claude_picker(&cap(), setting) {
                if prev != Some(&found) {
                    return Some(found);
                }
            }
            std::thread::sleep(interval);
        }
        None
    };

    let mut current = wait_for_picker(None, &mut capture);
    while let Some(cur) = current {
        let matches: Vec<usize> = cur
            .choices
            .iter()
            .enumerate()
            .filter_map(|(i, aliases)| aliases.iter().any(|a| names.contains(a)).then_some(i))
            .collect();
        if matches.len() != 1 {
            let _ = send_key("Escape");
            return false;
        }
        let target = matches[0];
        if cur.selected == target {
            if !send_key("s") {
                return false;
            }
            let base_count = claude_receipt_count(&baseline, setting, &names);
            while std::time::Instant::now() < deadline {
                if claude_receipt_count(&capture(), setting, &names) > base_count {
                    return true;
                }
                std::thread::sleep(interval);
            }
            return false;
        }
        let backwards = target < cur.selected;
        let key = if setting == "model" {
            if backwards {
                "Up"
            } else {
                "Down"
            }
        } else if backwards {
            "Left"
        } else {
            "Right"
        };
        if !send_key(key) {
            return false;
        }
        let next = wait_for_picker(Some(&cur), &mut capture);
        let expected = if backwards {
            cur.selected.saturating_sub(1)
        } else {
            cur.selected + 1
        };
        let Some(next_picker) = next else {
            return false;
        };
        if next_picker.choices != cur.choices || next_picker.selected != expected {
            return false;
        }
        current = Some(next_picker);
    }
    false
}

fn select_claude_session_setting_live(pane: &str, setting: &str, requested: &str) -> bool {
    let backend = corral_core::control::bound_asc_backend(pane);
    select_claude_session_setting_with(
        setting,
        requested,
        || capture_pane_plain(pane),
        |text| backend.paste_text(pane, text).is_ok(),
        |key| backend.send_keys(pane, &[key]).is_ok(),
        std::time::Duration::from_secs(3),
        std::time::Duration::from_millis(80),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_extra_argv_per_runtime() {
        assert_eq!(
            build_resume_extra_argv("claude", Some("opus"), Some("high")),
            vec!["--model", "opus", "--effort", "high"]
        );
        assert_eq!(
            build_resume_extra_argv("codex", Some("gpt-5.4"), Some("xhigh")),
            vec!["-m", "gpt-5.4", "-c", "model_reasoning_effort=\"xhigh\""]
        );
        assert_eq!(
            build_resume_extra_argv("pi", Some("m1"), Some("max")),
            vec!["--model", "m1", "--thinking", "max"]
        );
    }

    #[test]
    fn validates_model_strings() {
        assert!(validate_switch_value(Some("--evil"), "model").is_err());
        assert!(validate_switch_value(Some("bad\nline"), "model").is_err());
        assert_eq!(
            validate_switch_value(Some(" claude-opus "), "model").unwrap(),
            Some("claude-opus".into())
        );
    }

    #[test]
    fn discover_models_matches_apple_wire_shape() {
        let v = discover_runtime_models("claude", Some("sonnet"), Some("high"), false);
        assert_eq!(v["can_switch_model"], true);
        assert_eq!(v["can_switch_effort"], true);
        assert_eq!(v["requires_idle"], true);
        assert_eq!(v["current_model"], "sonnet");
        assert_eq!(v["current_effort"], "high");
        assert!(!v["models"].as_array().unwrap().is_empty());
    }

    #[test]
    fn parses_claude_model_and_effort_pickers_and_receipts() {
        let model_screen = "\
Select model
❯ 1. Opus ✔   Opus 4.6 · Most capable
  2. Sonnet   Sonnet 4.6 · Daily driver
Enter to confirm · s to use this session only";
        let mp = parse_claude_picker(model_screen, "model").unwrap();
        assert_eq!(mp.selected, 0);
        assert_eq!(mp.choices.len(), 2);
        assert!(mp.choices[1].contains(&"sonnet 4.6".to_string()));

        let effort_screen = "\
Effort
        ▲
  low  medium  high
Enter to confirm · s to use this session only";
        let ep = parse_claude_picker(effort_screen, "effort").unwrap();
        assert_eq!(ep.selected, 1);
        assert_eq!(ep.choices, vec![vec!["low"], vec!["medium"], vec!["high"]]);

        let names = claude_target_names("model", "claude-sonnet-4-6");
        assert!(names.contains("sonnet 4.6"));
        assert_eq!(
            claude_receipt_count(
                "  ⎿ Set model to Sonnet 4.6 for this session only\n",
                "model",
                &names
            ),
            1
        );
    }
}
