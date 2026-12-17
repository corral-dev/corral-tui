//! Per-runtime model catalog discovery (Antigravity, Codex, Pi, Claude, Cursor).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{find_executable, sort_efforts, ModelOption};

pub(super) fn split_agy_slug_effort(slug: &str) -> Option<(&str, &'static str)> {
    const SUFFIXES: &[(&str, &str)] = &[
        ("-extra-high", "xhigh"),
        ("-extra_high", "xhigh"),
        ("-minimal", "minimal"),
        ("-xhigh", "xhigh"),
        ("-medium", "medium"),
        ("-ultra", "ultra"),
        ("-high", "high"),
        ("-low", "low"),
        ("-max", "max"),
        ("-off", "off"),
    ];
    let lower = slug.to_ascii_lowercase();
    for &(suf, effort) in SUFFIXES {
        if lower.ends_with(suf) && slug.len() > suf.len() {
            return Some((&slug[..slug.len() - suf.len()], effort));
        }
    }
    None
}

pub(super) fn split_agy_label_effort(label: &str) -> Option<(&str, &'static str)> {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind('(') {
        if trimmed.ends_with(')') && open > 0 {
            let inner = trimmed[open + 1..trimmed.len() - 1]
                .trim()
                .to_ascii_lowercase();
            let effort = match inner.as_str() {
                "off" | "none" => Some("off"),
                "minimal" | "min" => Some("minimal"),
                "low" => Some("low"),
                "medium" | "med" => Some("medium"),
                "high" => Some("high"),
                "xhigh" | "x-high" | "extra high" | "extra-high" | "extra_high" => Some("xhigh"),
                "max" => Some("max"),
                "ultra" => Some("ultra"),
                _ => None,
            };
            if let Some(eff) = effort {
                let base = trimmed[..open].trim();
                if !base.is_empty() {
                    return Some((base, eff));
                }
            }
        }
    }
    // Also handle unparenthesized trailing effort e.g. "Gemini 4 Neon Medium"
    let lower = trimmed.to_ascii_lowercase();
    for &(word, effort) in &[
        (" extra high", "xhigh"),
        (" extra-high", "xhigh"),
        (" extra_high", "xhigh"),
        (" minimal", "minimal"),
        (" xhigh", "xhigh"),
        (" medium", "medium"),
        (" ultra", "ultra"),
        (" high", "high"),
        (" low", "low"),
        (" max", "max"),
    ] {
        if lower.ends_with(word) && trimmed.len() > word.len() {
            return Some((trimmed[..trimmed.len() - word.len()].trim(), effort));
        }
    }
    None
}

pub fn parse_antigravity_models_output(text: &str) -> Vec<ModelOption> {
    let mut groups: HashMap<String, ModelOption> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Real rows are tab-delimited: `<slug>\t<Label>`. Skip status banners like "Fetching available models...".
        let Some((raw_slug, raw_label)) = line.split_once('\t') else {
            continue;
        };
        let slug = raw_slug.trim();
        let label = raw_label.trim();
        if slug.is_empty() || slug.contains(' ') {
            continue;
        }
        let label = if label.is_empty() { slug } else { label };
        if let Some((base_id, effort)) = split_agy_slug_effort(slug) {
            let base_label = split_agy_label_effort(label)
                .map(|(b, _)| b)
                .unwrap_or(base_id);
            let entry = groups.entry(base_id.to_string()).or_insert_with(|| {
                order.push(base_id.to_string());
                ModelOption {
                    id: base_id.to_string(),
                    label: base_label.to_string(),
                    efforts: Vec::new(),
                    provider: None,
                    default_effort: None,
                    variant_ids: BTreeMap::new(),
                    cacheable: None,
                }
            });
            entry
                .variant_ids
                .insert(effort.to_string(), slug.to_string());
            entry.efforts.push(effort.to_string());
        } else if !groups.contains_key(slug) {
            order.push(slug.to_string());
            groups.insert(
                slug.to_string(),
                ModelOption {
                    id: slug.to_string(),
                    label: label.to_string(),
                    efforts: Vec::new(),
                    provider: None,
                    default_effort: None,
                    variant_ids: BTreeMap::new(),
                    cacheable: None,
                },
            );
        }
    }

    let mut result = Vec::with_capacity(order.len());
    for key in order {
        if let Some(mut entry) = groups.remove(&key) {
            entry.efforts = sort_efforts(&entry.efforts);
            entry.default_effort = if entry.efforts.iter().any(|e| e == "medium") {
                Some("medium".to_string())
            } else if entry.efforts.iter().any(|e| e == "high") {
                Some("high".to_string())
            } else {
                entry.efforts.first().cloned()
            };
            result.push(entry);
        }
    }
    result
}

fn discover_antigravity_models() -> Vec<ModelOption> {
    let Some(exe) = find_executable("agy") else {
        return Vec::new();
    };
    let Ok(out) = Command::new(exe).arg("models").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_antigravity_models_output(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_codex_models_cache(raw: &str) -> Vec<ModelOption> {
    const DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let rows = data
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    let Some(rows) = rows else {
        return Vec::new();
    };
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for item in rows {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(vis) = obj.get("visibility").and_then(Value::as_str) {
            if vis != "list" {
                continue;
            }
        }
        let slug = obj
            .get("slug")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if slug.is_empty() || !seen.insert(slug.to_string()) {
            continue;
        }
        let label = obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug);
        let raw_levels: Vec<String> = obj
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|lv| {
                        lv.get("effort")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let efforts = if raw_levels.is_empty() {
            DEFAULT_EFFORTS.iter().map(|s| (*s).to_string()).collect()
        } else {
            sort_efforts(raw_levels)
        };
        let default_effort = obj
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        models.push(ModelOption {
            id: slug.to_string(),
            label: label.to_string(),
            efforts,
            provider: None,
            default_effort,
            variant_ids: BTreeMap::new(),
            cacheable: None,
        });
    }
    models
}

fn discover_codex_models() -> Vec<ModelOption> {
    let cache_path = crate::paths::home_dir()
        .join(".codex")
        .join("models_cache.json");
    if let Ok(raw) = fs::read_to_string(&cache_path) {
        let parsed = parse_codex_models_cache(&raw);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    Vec::new()
}

fn probe_pi_native_efforts(exe: &Path) -> Option<HashMap<String, Vec<String>>> {
    let mut cmd = Command::new(exe);
    cmd.args([
        "--mode",
        "rpc",
        "--no-session",
        "--no-mcp",
        "--no-skills",
        "--no-context-files",
        "--no-prompt-templates",
        "--no-themes",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    // Strip managed-session identity env vars so the ephemeral probe never collides.
    for (k, _) in std::env::vars() {
        if k.starts_with("CORRAL_") || k.starts_with("SC_") {
            cmd.env_remove(&k);
        }
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut counter: u64 = 0;

    let mut request = |payload: Value| -> Option<Value> {
        counter += 1;
        let req_id = counter.to_string();
        let mut obj = payload.as_object()?.clone();
        obj.insert("id".to_string(), json!(req_id));
        let line = serde_json::to_string(&Value::Object(obj)).ok()?;
        stdin.write_all(line.as_bytes()).ok()?;
        stdin.write_all(b"\n").ok()?;
        stdin.flush().ok()?;
        let mut buf = String::new();
        while Instant::now() < deadline {
            buf.clear();
            let n = reader.read_line(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            if let Ok(val) = serde_json::from_str::<Value>(&buf) {
                if val.get("id").and_then(Value::as_str) == Some(req_id.as_str()) {
                    return Some(val);
                }
            }
        }
        None
    };

    let result = (|| -> Option<HashMap<String, Vec<String>>> {
        let resp = request(json!({ "type": "get_available_models" }))?;
        if resp.get("success").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let models = resp.pointer("/data/models")?.as_array()?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for model in models {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(provider) = model.get("provider").and_then(Value::as_str) else {
                continue;
            };
            let Some(model_id) = model.get("id").and_then(Value::as_str) else {
                continue;
            };
            if provider.is_empty() || model_id.is_empty() {
                continue;
            }
            let full_id = format!("{provider}/{model_id}");
            if model.get("reasoning").and_then(Value::as_bool) != Some(true) {
                map.insert(full_id, Vec::new());
                continue;
            }
            let Some(switched) = request(json!({
                "type": "set_model",
                "provider": provider,
                "modelId": model_id,
            })) else {
                continue;
            };
            if switched.get("success").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let Some(levels) = request(json!({ "type": "get_available_thinking_levels" })) else {
                continue;
            };
            if levels.get("success").and_then(Value::as_bool) == Some(true) {
                if let Some(arr) = levels.pointer("/data/levels").and_then(Value::as_array) {
                    let vals: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    map.insert(full_id, sort_efforts(vals));
                }
            }
        }
        Some(map)
    })();

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn discover_pi_models() -> Vec<ModelOption> {
    let Some(exe) = find_executable("pi") else {
        return Vec::new();
    };
    let Ok(out) = Command::new(&exe).arg("--list-models").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let native_efforts = probe_pi_native_efforts(&exe);
    let cacheable = native_efforts.is_some();
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.to_ascii_lowercase().starts_with("provider ")
            || line.starts_with("Warning:")
        {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        let provider = cols[0];
        let model_id = cols[1];
        let thinking = cols[4].eq_ignore_ascii_case("yes");
        let full_id = format!("{provider}/{model_id}");
        if !seen.insert(full_id.clone()) {
            continue;
        }
        let efforts = if thinking {
            native_efforts
                .as_ref()
                .and_then(|m| m.get(&full_id))
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        models.push(ModelOption {
            id: full_id,
            label: model_id.to_string(),
            efforts,
            provider: Some(provider.to_string()),
            default_effort: None,
            variant_ids: BTreeMap::new(),
            cacheable: Some(cacheable),
        });
    }
    models
}

fn discover_claude_models() -> Vec<ModelOption> {
    let mut models = vec![
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Opus 5.5".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Sonnet 5.5".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "claude-haiku-5-5".into(),
            label: "Haiku 5.5".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            ..Default::default()
        },
        ModelOption {
            id: "claude-fable-5-2".into(),
            label: "Fable 5.2".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "claude-opus-4-6".into(),
            label: "Opus 4.6".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "claude-sonnet-4-6".into(),
            label: "Sonnet 4.6".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "claude-haiku-4-5".into(),
            label: "Haiku 4.5".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            ..Default::default()
        },
    ];
    let seen: HashSet<String> = models.iter().map(|m| m.id.to_ascii_lowercase()).collect();
    let settings_path = crate::paths::home_dir()
        .join(".claude")
        .join("settings.json");
    if let Ok(raw) = fs::read_to_string(&settings_path) {
        if let Ok(data) = serde_json::from_str::<Value>(&raw) {
            if let Some(configured) = data.get("model").and_then(Value::as_str).map(str::trim) {
                let low = configured.to_ascii_lowercase();
                if !configured.is_empty()
                    && !matches!(low.as_str(), "opus" | "sonnet" | "haiku" | "default")
                    && !seen.contains(&low)
                {
                    models.insert(
                        0,
                        ModelOption {
                            id: configured.to_string(),
                            label: configured.to_string(),
                            efforts: vec![
                                "low".into(),
                                "medium".into(),
                                "high".into(),
                                "xhigh".into(),
                                "max".into(),
                            ],
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }
    models
}

fn discover_cursor_models() -> Vec<ModelOption> {
    let Some(exe) = find_executable("agent") else {
        return Vec::new();
    };
    let Ok(out) = Command::new(exe).arg("models").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("Error:") || line.starts_with("Usage:") {
            continue;
        }
        if let Some(mid) = line.split_whitespace().next() {
            if !mid.is_empty() && seen.insert(mid.to_string()) {
                models.push(ModelOption {
                    id: mid.to_string(),
                    label: mid.to_string(),
                    ..Default::default()
                });
            }
        }
    }
    models
}

pub(super) fn discover_raw_for_runtime(rt: &str) -> Vec<ModelOption> {
    match rt {
        "antigravity" => discover_antigravity_models(),
        "codex" => discover_codex_models(),
        "pi" => discover_pi_models(),
        "claude" => discover_claude_models(),
        "cursor" => discover_cursor_models(),
        _ => Vec::new(),
    }
}
