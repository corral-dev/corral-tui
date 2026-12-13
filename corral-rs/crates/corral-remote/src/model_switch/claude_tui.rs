//! Claude Code interactive `/model` and `/effort` TUI picker parsing and driving.

use std::process::Command;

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

pub(super) fn select_claude_session_setting_live(
    pane: &str,
    setting: &str,
    requested: &str,
) -> bool {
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
