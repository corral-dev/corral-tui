//! Per-runtime model & reasoning-effort discovery, SWR disk caching, and switching
//! (`session.models`, `session.setModel`, `session.messages` `model_catalog`),
//! matching legacy Python `corral.remote.model_switch` and Apple `ComposerCompletions.swift`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) mod agy_state;
pub mod claude_hook;
mod claude_tui;
mod discovery;
mod session_store;
mod state;
#[cfg(test)]
mod tests;

use claude_tui::select_claude_session_setting_live;
pub use claude_tui::*;
pub use discovery::*;
use discovery::{discover_raw_for_runtime, split_agy_label_effort, split_agy_slug_effort};
pub use state::*;
use state::{load_overrides_from, overrides_path};

const CATALOG_TTL_SECS: f64 = 1800.0;
const PI_NATIVE_EFFORTS_VERSION: u32 = 1;
const EFFORT_ORDER: &[&str] = &[
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

#[derive(Clone, Debug)]
pub struct SwitchSession {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub path: String,
    pub pane: Option<String>,
    pub attention: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub default_effort: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub variant_ids: BTreeMap<String, String>,
    #[serde(
        rename = "_cacheable",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub cacheable: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct OverrideEntry {
    model: Option<String>,
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    updated_at: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DiskCatalogEntry {
    updated_at: f64,
    models: Vec<ModelOption>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    native_efforts_version: Option<u32>,
}

#[derive(Default)]
struct CatalogCacheState {
    disk_loaded: bool,
    entries: HashMap<String, (f64, Vec<ModelOption>)>,
    refreshing: HashSet<String>,
}

fn catalog_cache() -> &'static Mutex<CatalogCacheState> {
    static CACHE: OnceLock<Mutex<CatalogCacheState>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CatalogCacheState::default()))
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn effort_rank(lv: &str) -> usize {
    EFFORT_ORDER.iter().position(|&x| x == lv).unwrap_or(99)
}

pub fn sort_efforts<I, S>(efforts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = HashSet::new();
    let mut cleaned = Vec::new();
    for raw in efforts {
        let lv = raw.as_ref().trim().to_ascii_lowercase();
        if !lv.is_empty() && seen.insert(lv.clone()) {
            cleaned.push(lv);
        }
    }
    cleaned.sort_by(|a, b| effort_rank(a).cmp(&effort_rank(b)).then_with(|| a.cmp(b)));
    cleaned
}

fn disk_cache_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("corral")
                .join("model_catalog.json");
        }
    }
    crate::paths::home_dir()
        .join(".cache")
        .join("corral")
        .join("model_catalog.json")
}

fn load_disk_cache_locked(state: &mut CatalogCacheState) {
    if state.disk_loaded {
        return;
    }
    state.disk_loaded = true;
    let path = disk_cache_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(map) = serde_json::from_str::<HashMap<String, DiskCatalogEntry>>(&raw) else {
        return;
    };
    for (rt, entry) in map {
        if rt == "pi" && entry.native_efforts_version != Some(PI_NATIVE_EFFORTS_VERSION) {
            continue;
        }
        if !entry.models.is_empty() {
            state.entries.insert(rt, (entry.updated_at, entry.models));
        }
    }
}

fn save_disk_cache_locked(state: &CatalogCacheState) {
    let path = disk_cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut payload: BTreeMap<String, DiskCatalogEntry> = BTreeMap::new();
    for (rt, (ts, models)) in &state.entries {
        if models.is_empty() {
            continue;
        }
        payload.insert(
            rt.clone(),
            DiskCatalogEntry {
                updated_at: *ts,
                models: models.clone(),
                native_efforts_version: (rt == "pi").then_some(PI_NATIVE_EFFORTS_VERSION),
            },
        );
    }
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, bytes).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // Check common macOS Homebrew / user paths if PATH is minimal under launchd
    for fallback in [
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        crate::paths::home_dir().join(".local/bin"),
    ] {
        let candidate = fallback.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn extract_history_model(v: &Value, rt: &str) -> Option<String> {
    let raw_model = v
        .get("model")
        .or_else(|| v.get("modelId"))
        .or_else(|| v.pointer("/message/model"))
        .or_else(|| v.pointer("/payload/model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("<synthetic>")
                && !s.eq_ignore_ascii_case("synthetic")
        })?;
    if rt != "pi" {
        return Some(raw_model.to_string());
    }
    let provider = v
        .get("provider")
        .or_else(|| v.pointer("/message/provider"))
        .or_else(|| v.pointer("/payload/provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(p) = provider {
        Some(format!("{p}/{raw_model}"))
    } else {
        Some(raw_model.to_string())
    }
}

fn extract_history_effort(v: &Value) -> Option<String> {
    v.get("thinkingLevel")
        .or_else(|| v.get("thinking_level"))
        .or_else(|| v.get("reasoning_effort"))
        .or_else(|| v.get("reasoning_level"))
        .or_else(|| v.pointer("/payload/effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn resolve_session_model_from_history(
    rt: &str,
    history_path: &str,
    mut model: Option<String>,
    mut effort: Option<String>,
) -> (Option<String>, Option<String>) {
    if model.is_some() && effort.is_some() {
        return (model, effort);
    }
    if matches!(rt, "cursor" | "opencode") || !Path::new(history_path).is_file() {
        return (model, effort);
    }
    // Walk newest records first, stopping at the previous selection boundary.
    // Ignore non-runtime records and skip oversized inline attachments without
    // repeatedly copying a multi-megabyte line on each backwards read.
    let Ok(file) = fs::File::open(history_path) else {
        return (model, effort);
    };
    use std::io::{BufReader, Seek, SeekFrom};
    let mut reader = BufReader::new(file);
    let len = reader.get_ref().metadata().map_or(0, |m| m.len());
    let mut end = len;
    let mut carry = Vec::new();
    let mut skipping = false;
    while end > 0 {
        let start = end.saturating_sub(65536);
        if reader.seek(SeekFrom::Start(start)).is_err() {
            break;
        }
        let mut data = vec![0; (end - start) as usize];
        if std::io::Read::read_exact(&mut reader, &mut data).is_err() {
            break;
        }
        if skipping {
            let Some(last) = data.iter().rposition(|b| *b == b'\n') else {
                end = start;
                continue;
            };
            data.truncate(last + 1);
            skipping = false;
        } else {
            data.append(&mut carry);
        }
        let cut = if start == 0 {
            0
        } else {
            data.iter()
                .position(|b| *b == b'\n')
                .map_or(data.len(), |i| i + 1)
        };
        for line in data[cut..].rsplit(|b| *b == b'\n') {
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            if !line.contains("\"model") && !line.contains("thinking_level_change") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let kind = v["type"].as_str().unwrap_or("");
            let valid = match rt {
                "pi" => {
                    matches!(kind, "model_change" | "thinking_level_change")
                        || (kind == "message" && v["message"]["role"] == "assistant")
                }
                "claude" => kind == "assistant" && v["isSidechain"] != true,
                "codex" => kind == "turn_context",
                "antigravity" => {
                    kind == "assistant" || (kind == "PLANNER_RESPONSE" && v["source"] == "MODEL")
                }
                _ => false,
            };
            if !valid {
                continue;
            }
            if let Some(m) = extract_history_model(&v, rt) {
                if model.as_ref().is_some_and(|prev| prev != &m) {
                    return (model, effort);
                }
                model = Some(m);
            }
            effort = effort.or_else(|| extract_history_effort(&v));
            if model.is_some() && (effort.is_some() || kind == "model_change" || rt != "pi") {
                return (model, effort);
            }
        }
        if cut > 2 * 1024 * 1024 {
            skipping = true;
        } else {
            carry.extend_from_slice(&data[..cut]);
        }
        end = start;
    }
    (model, effort)
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_top_level_toml_string(raw: &str, target_key: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim() != target_key {
            continue;
        }
        let val = v.split('#').next().unwrap_or("").trim();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(val)
            .trim();
        if !unquoted.is_empty() {
            return Some(unquoted.to_string());
        }
    }
    None
}

pub fn resolve_runtime_default_model_from(
    runtime: &str,
    home: &Path,
) -> (Option<String>, Option<String>) {
    let rt = runtime.trim().to_ascii_lowercase();
    match rt.as_str() {
        "antigravity" => {
            let path = home
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            let Ok(raw) = fs::read_to_string(path) else {
                return (None, None);
            };
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                return (None, None);
            };
            let Some(m) = non_empty_str(data.get("model")) else {
                return (None, None);
            };
            if let Some((base, eff)) = split_agy_label_effort(&m) {
                (Some(base.to_string()), Some(eff.to_string()))
            } else if let Some((base, eff)) = split_agy_slug_effort(&m) {
                (Some(base.to_string()), Some(eff.to_string()))
            } else {
                (Some(m), None)
            }
        }
        "pi" => {
            let path = home.join(".pi").join("agent").join("settings.json");
            let Ok(raw) = fs::read_to_string(path) else {
                return (None, None);
            };
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                return (None, None);
            };
            let enabled: Vec<String> = data
                .get("enabledModels")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(|v| non_empty_str(Some(v))).collect())
                .unwrap_or_default();
            let raw_model = non_empty_str(data.get("defaultModel"));
            let candidate = raw_model.as_deref().map(|rm| {
                if rm.contains('/') {
                    rm.to_string()
                } else if let Some(provider) = non_empty_str(data.get("defaultProvider")) {
                    format!("{provider}/{rm}")
                } else {
                    rm.to_string()
                }
            });
            // Match Pi's own startup behavior: when `enabledModels` is scoped and
            // `defaultProvider/defaultModel` is not in it, Pi falls back to the first
            // enabled model rather than launching with an excluded default.
            let full_model = match candidate {
                Some(ref c) if enabled.is_empty() => c.clone(),
                Some(ref c)
                    if enabled.iter().any(|e| {
                        e.eq_ignore_ascii_case(c)
                            || (!c.contains('/')
                                && e.to_ascii_lowercase()
                                    .ends_with(&format!("/{}", c.to_ascii_lowercase())))
                    }) =>
                {
                    c.clone()
                }
                _ => match enabled.first() {
                    Some(first) => first.clone(),
                    None => return (None, None),
                },
            };
            let short_model = full_model
                .split_once('/')
                .map(|(_, m)| m)
                .unwrap_or(&full_model);
            let per_model_effort = data
                .get("modelThinkingLevels")
                .and_then(Value::as_object)
                .and_then(|obj| {
                    non_empty_str(obj.get(&full_model))
                        .or_else(|| non_empty_str(obj.get(short_model)))
                });
            let effort = per_model_effort
                .or_else(|| non_empty_str(data.get("defaultThinkingLevel")))
                .map(|s| s.to_ascii_lowercase());
            (Some(full_model), effort)
        }
        "codex" => {
            let path = home.join(".codex").join("config.toml");
            let Ok(raw) = fs::read_to_string(path) else {
                return (None, None);
            };
            let model = parse_top_level_toml_string(&raw, "model");
            let effort = parse_top_level_toml_string(&raw, "model_reasoning_effort")
                .map(|s| s.to_ascii_lowercase());
            (model, effort)
        }
        "claude" => {
            let path = home.join(".claude").join("settings.json");
            let Ok(raw) = fs::read_to_string(path) else {
                return (None, None);
            };
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                return (None, None);
            };
            let configured = non_empty_str(data.get("model"))
                .filter(|s| !s.eq_ignore_ascii_case("default"))
                .or_else(|| non_empty_str(data.pointer("/env/ANTHROPIC_MODEL")));
            let per_model_effort = configured.as_deref().and_then(|m| {
                data.get("modelSettings")
                    .and_then(Value::as_object)
                    .and_then(|obj| obj.get(m))
                    .and_then(|entry| non_empty_str(entry.get("effortLevel")))
            });
            let effort = per_model_effort
                .or_else(|| non_empty_str(data.get("effortLevel")))
                .or_else(|| non_empty_str(data.pointer("/env/CLAUDE_CODE_EFFORT_LEVEL")))
                .map(|s| s.to_ascii_lowercase());
            (configured, effort)
        }
        "cursor" => {
            let path = home.join(".cursor").join("cli-config.json");
            let Ok(raw) = fs::read_to_string(path) else {
                return (None, None);
            };
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                return (None, None);
            };
            let model = non_empty_str(data.pointer("/model/displayModelId"))
                .or_else(|| {
                    non_empty_str(data.pointer("/model/modelId"))
                        .filter(|s| !s.eq_ignore_ascii_case("default"))
                })
                .or_else(|| non_empty_str(data.pointer("/model/displayNameShort")));
            (model, None)
        }
        _ => (None, None),
    }
}

pub fn resolve_runtime_default_model(runtime: &str) -> (Option<String>, Option<String>) {
    let (saved_m, saved_e) = load_runtime_default(runtime);
    if saved_m.is_some() {
        return (saved_m, saved_e);
    }
    resolve_runtime_default_model_from(runtime, &crate::paths::home_dir())
}

pub fn resolve_session_model(
    runtime: &str,
    session_id: &str,
    history_path: &str,
) -> (Option<String>, Option<String>) {
    resolve_session_model_with_overrides_path(runtime, session_id, history_path, &overrides_path())
}

pub fn resolve_session_model_with_overrides_path(
    runtime: &str,
    session_id: &str,
    history_path: &str,
    overrides_file: &Path,
) -> (Option<String>, Option<String>) {
    let rt = runtime.trim().to_ascii_lowercase();
    let id = session_id.trim();
    if id.is_empty() {
        return (None, None);
    }
    let store_sel = session_store::selection_with_timestamp(&rt, id, history_path);
    resolve_session_model_inner(&rt, id, history_path, overrides_file, store_sel)
}

fn resolve_session_model_inner(
    rt: &str,
    id: &str,
    history_path: &str,
    overrides_file: &Path,
    store_sel: Option<session_store::ObservedSelection>,
) -> (Option<String>, Option<String>) {
    let key = format!("{rt}:{id}");
    let map = load_overrides_from(overrides_file);
    let (override_model, override_effort, override_updated_at) = map
        .get(&key)
        .map(|entry| (entry.model.clone(), entry.effort.clone(), entry.updated_at))
        .unwrap_or((None, None, None));
    let has_override = override_model.is_some() || override_effort.is_some();

    // Native session-store evidence (agy logs/db, claude hooks, pi/codex claims,
    // cursor meta/store.db) wins when there is no timestamped Corral override OR
    // when the native store was updated strictly after the Corral switch (e.g.
    // respawn finished booting or the user switched directly inside the TUI).
    // While a respawned CLI is booting after `session.setModel`, stale pre-switch
    // store files must NOT revert the UI back to the old model.
    let store_wins = match (&store_sel, has_override, override_updated_at) {
        (None, _, _) => false,
        (Some(_), false, _) => true,
        (Some(_), true, None) => true,
        (Some(obs), true, Some(ovr_ts)) => {
            obs.observed_at.is_some_and(|obs_ts| obs_ts > ovr_ts + 0.5)
        }
    };

    if store_wins {
        let obs = store_sel.unwrap();
        if obs.effort.is_none() && rt == "claude" {
            let override_effort = override_model
                .as_deref()
                .is_none_or(|om| om.eq_ignore_ascii_case(&obs.model))
                .then_some(override_effort)
                .flatten();
            let fallback_effort = override_effort.or_else(|| {
                let (def_m, def_e) =
                    resolve_runtime_default_model_from("claude", &crate::paths::home_dir());
                def_m
                    .as_deref()
                    .is_none_or(|dm| dm.eq_ignore_ascii_case(&obs.model))
                    .then_some(def_e)
                    .flatten()
            });
            return (Some(obs.model), fallback_effort);
        }
        return (Some(obs.model), obs.effort);
    }

    let history_mtime = if history_path.trim().is_empty() {
        None
    } else {
        fs::metadata(history_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
    };
    // If the session history file was updated after the recorded Corral override
    // (for example, the user switched models directly inside the agent's TUI),
    // prefer the live model recorded in history over the stale override.
    let history_is_newer = has_override
        && (matches!((override_updated_at, history_mtime), (Some(ts), Some(mt)) if mt > ts + 0.5)
            || matches!((override_updated_at, history_mtime), (None, Some(_))));
    let (model, effort) = if history_is_newer {
        let (hist_model, hist_effort) =
            resolve_session_model_from_history(rt, history_path, None, None);
        let same_model = hist_model.is_none()
            || override_model
                .as_deref()
                .zip(hist_model.as_deref())
                .is_some_and(|(o, h)| o.eq_ignore_ascii_case(h));
        let m = hist_model.or(override_model);
        let e = hist_effort.or(if same_model { override_effort } else { None });
        (m, e)
    } else {
        let seed_model = override_model.or_else(|| store_sel.as_ref().map(|s| s.model.clone()));
        resolve_session_model_from_history(rt, history_path, seed_model, override_effort)
    };
    // No runtime-wide setting proves which model this session is using.
    (model, effort)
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

#[derive(Clone, Copy, Debug)]
struct RuntimeAdapterMeta {
    executable: &'static str,
    supports_model_switch: bool,
    supports_effort_switch: bool,
    use_disk_cache: bool,
}

fn adapter_meta(rt: &str) -> Option<RuntimeAdapterMeta> {
    match rt {
        "antigravity" => Some(RuntimeAdapterMeta {
            executable: "agy",
            supports_model_switch: true,
            supports_effort_switch: true,
            use_disk_cache: true,
        }),
        "codex" => Some(RuntimeAdapterMeta {
            executable: "codex",
            supports_model_switch: true,
            supports_effort_switch: true,
            use_disk_cache: false,
        }),
        "pi" => Some(RuntimeAdapterMeta {
            executable: "pi",
            supports_model_switch: true,
            supports_effort_switch: true,
            use_disk_cache: true,
        }),
        "claude" => Some(RuntimeAdapterMeta {
            executable: "claude",
            supports_model_switch: true,
            supports_effort_switch: true,
            use_disk_cache: false,
        }),
        "cursor" => Some(RuntimeAdapterMeta {
            executable: "agent",
            supports_model_switch: true,
            supports_effort_switch: false,
            use_disk_cache: true,
        }),
        "opencode" => Some(RuntimeAdapterMeta {
            executable: "opencode",
            supports_model_switch: false,
            supports_effort_switch: false,
            use_disk_cache: false,
        }),
        _ => None,
    }
}

fn is_cacheable_catalog(models: &[ModelOption]) -> bool {
    !models.is_empty() && models.iter().all(|m| m.cacheable.unwrap_or(true))
}

fn refresh_runtime_async(rt: String, use_disk_cache: bool) {
    {
        let mut guard = catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !guard.refreshing.insert(rt.clone()) {
            return;
        }
    }
    let _ = std::thread::Builder::new()
        .name(format!("corral-models-{rt}"))
        .spawn(move || {
            let models = discover_raw_for_runtime(&rt);
            let mut guard = catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
            if is_cacheable_catalog(&models) {
                guard.entries.insert(rt.clone(), (now_unix_secs(), models));
                if use_disk_cache {
                    save_disk_cache_locked(&guard);
                }
            }
            guard.refreshing.remove(&rt);
        });
}

pub fn get_catalog(rt: &str, allow_blocking: bool) -> Vec<ModelOption> {
    let Some(meta) = adapter_meta(rt) else {
        return Vec::new();
    };
    if !meta.supports_model_switch && !meta.supports_effort_switch {
        return Vec::new();
    }

    let now = now_unix_secs();
    let mut cached_models: Option<Vec<ModelOption>> = None;
    let mut needs_refresh = false;
    {
        let mut guard = catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
        if meta.use_disk_cache {
            load_disk_cache_locked(&mut guard);
        }
        if let Some((ts, models)) = guard.entries.get(rt) {
            if !models.is_empty() {
                cached_models = Some(models.clone());
                needs_refresh = (now - *ts) >= CATALOG_TTL_SECS;
            }
        }
    }

    if let Some(models) = cached_models {
        if needs_refresh {
            refresh_runtime_async(rt.to_string(), meta.use_disk_cache);
        }
        return models;
    }

    if !allow_blocking && meta.use_disk_cache {
        refresh_runtime_async(rt.to_string(), meta.use_disk_cache);
        return Vec::new();
    }

    let models = discover_raw_for_runtime(rt);
    if is_cacheable_catalog(&models) {
        let mut guard = catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .insert(rt.to_string(), (now_unix_secs(), models.clone()));
        if meta.use_disk_cache {
            save_disk_cache_locked(&guard);
        }
    }
    models
}

/// Warm installed disk-cached runtimes' model catalogs asynchronously on host startup.
pub fn warm_model_catalogs() {
    let _ = std::thread::Builder::new()
        .name("corral-models-warm".to_string())
        .spawn(|| {
            let now = now_unix_secs();
            let mut to_warm: Vec<&'static str> = Vec::new();
            {
                let mut guard = catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
                load_disk_cache_locked(&mut guard);
                for rt in ["antigravity", "pi", "cursor"] {
                    let Some(meta) = adapter_meta(rt) else {
                        continue;
                    };
                    if find_executable(meta.executable).is_none() {
                        continue;
                    }
                    if let Some((ts, models)) = guard.entries.get(rt) {
                        if !models.is_empty() && (now - *ts) < CATALOG_TTL_SECS {
                            continue;
                        }
                    }
                    to_warm.push(rt);
                }
            }
            for rt in to_warm {
                refresh_runtime_async(rt.to_string(), true);
            }
        });
}

pub fn normalize_selection(
    rt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    catalog: &[ModelOption],
) -> (Option<String>, Option<String>) {
    let mut clean_m = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut clean_e = effort
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let Some(m_val) = clean_m.as_deref() else {
        return (None, clean_e);
    };

    match rt {
        "antigravity" => {
            if let Some((base, eff)) = split_agy_label_effort(m_val) {
                clean_m = Some(base.to_string());
                if clean_e.is_none() {
                    clean_e = Some(eff.to_string());
                }
            } else if let Some((base, eff)) = split_agy_slug_effort(m_val) {
                clean_m = Some(base.to_string());
                if clean_e.is_none() {
                    clean_e = Some(eff.to_string());
                }
            }
            if let Some(ref cm) = clean_m {
                let low = cm.to_ascii_lowercase();
                for entry in catalog {
                    if entry.id.eq_ignore_ascii_case(&low) || entry.label.eq_ignore_ascii_case(&low)
                    {
                        let sanitized_e = if entry.efforts.is_empty() {
                            None
                        } else {
                            clean_e.filter(|e| {
                                entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e))
                            })
                        };
                        return (Some(entry.id.clone()), sanitized_e);
                    }
                    for (v_eff, v_slug) in &entry.variant_ids {
                        if v_slug.eq_ignore_ascii_case(&low) {
                            let resolved_e = clean_e.or_else(|| Some(v_eff.to_ascii_lowercase()));
                            let sanitized_e = if entry.efforts.is_empty() {
                                None
                            } else {
                                resolved_e.filter(|e| {
                                    entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e))
                                })
                            };
                            return (Some(entry.id.clone()), sanitized_e);
                        }
                    }
                }
            }
            (clean_m, clean_e)
        }
        "pi" => {
            let stripped_pi = m_val.rsplit_once(':').and_then(|(base, suffix)| {
                let eff = match suffix.trim().to_ascii_lowercase().as_str() {
                    "off" | "none" => Some("off"),
                    "minimal" | "min" => Some("minimal"),
                    "low" => Some("low"),
                    "medium" | "med" => Some("medium"),
                    "high" => Some("high"),
                    "xhigh" | "x-high" | "extra_high" | "extra-high" => Some("xhigh"),
                    "max" => Some("max"),
                    "ultra" => Some("ultra"),
                    _ => None,
                }?;
                let base = base.trim();
                (!base.is_empty()).then(|| (base.to_string(), eff.to_string()))
            });
            if let Some((base, eff)) = stripped_pi {
                clean_m = Some(base);
                if clean_e.is_none() {
                    clean_e = Some(eff);
                }
            }
            let cur_m = clean_m.as_deref().unwrap_or("");
            let low = cur_m.to_ascii_lowercase();
            for entry in catalog {
                if entry.id.eq_ignore_ascii_case(&low) {
                    let sanitized_e = if entry.efforts.is_empty() {
                        None
                    } else {
                        clean_e
                            .filter(|e| entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e)))
                    };
                    return (Some(entry.id.clone()), sanitized_e);
                }
            }
            if !cur_m.contains('/') {
                let suffix = format!("/{low}");
                let matches: Vec<&ModelOption> = catalog
                    .iter()
                    .filter(|e| e.id.to_ascii_lowercase().ends_with(&suffix))
                    .collect();
                if matches.len() == 1 {
                    let entry = matches[0];
                    let sanitized_e = if entry.efforts.is_empty() {
                        None
                    } else {
                        clean_e
                            .filter(|e| entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e)))
                    };
                    return (Some(entry.id.clone()), sanitized_e);
                }
            }
            (clean_m, clean_e)
        }
        _ => {
            if let Some(ref cm) = clean_m {
                if let Some(entry) = catalog
                    .iter()
                    .find(|e| e.id.eq_ignore_ascii_case(cm) || e.label.eq_ignore_ascii_case(cm))
                {
                    let sanitized_e = if entry.efforts.is_empty() {
                        None
                    } else {
                        clean_e
                            .filter(|e| entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e)))
                    };
                    return (Some(entry.id.clone()), sanitized_e);
                }
            }
            (clean_m, clean_e)
        }
    }
}

pub fn build_resume_extra_argv_with_catalog(
    runtime: &str,
    model: Option<&str>,
    effort: Option<&str>,
    catalog: &[ModelOption],
) -> Vec<String> {
    let rt = runtime.trim().to_ascii_lowercase();
    let (norm_m, norm_e) = normalize_selection(&rt, model, effort, catalog);
    let mut out = Vec::new();
    match rt.as_str() {
        "antigravity" => {
            if let Some(ref m) = norm_m {
                if let Some(entry) = catalog.iter().find(|e| e.id.eq_ignore_ascii_case(m)) {
                    if !entry.variant_ids.is_empty() {
                        let desired = norm_e
                            .as_deref()
                            .or(entry.default_effort.as_deref())
                            .unwrap_or("");
                        let slug = entry
                            .variant_ids
                            .get(desired)
                            .or_else(|| {
                                entry
                                    .default_effort
                                    .as_deref()
                                    .and_then(|d| entry.variant_ids.get(d))
                            })
                            .or_else(|| entry.variant_ids.values().next());
                        if let Some(s) = slug {
                            out.push("--model".into());
                            out.push(s.clone());
                            return out;
                        }
                    }
                    out.push("--model".into());
                    out.push(entry.id.clone());
                } else {
                    out.push("--model".into());
                    out.push(m.clone());
                    if let Some(ref e) = norm_e {
                        out.push("--effort".into());
                        out.push(e.clone());
                    }
                }
            }
        }
        "claude" => {
            if let Some(m) = norm_m {
                out.push("--model".into());
                out.push(m);
            }
            if let Some(e) = norm_e {
                out.push("--effort".into());
                out.push(e);
            }
        }
        "codex" => {
            if let Some(m) = norm_m {
                out.push("-m".into());
                out.push(m);
            }
            if let Some(e) = norm_e {
                out.push("-c".into());
                out.push(format!("model_reasoning_effort=\"{e}\""));
            }
        }
        "pi" => {
            if let Some(m) = norm_m {
                out.push("--model".into());
                out.push(m);
            }
            if let Some(e) = norm_e {
                out.push("--thinking".into());
                out.push(e);
            }
        }
        "cursor" => {
            if let Some(m) = norm_m {
                out.push("--model".into());
                out.push(m);
            }
        }
        _ => {}
    }
    out
}

pub fn build_resume_extra_argv(
    runtime: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    let rt = runtime.trim().to_ascii_lowercase();
    let catalog = if matches!(rt.as_str(), "antigravity" | "pi") {
        get_catalog(&rt, false)
    } else {
        Vec::new()
    };
    build_resume_extra_argv_with_catalog(&rt, model, effort, &catalog)
}

/// Applies switch `extra_argv` onto a resume command plan.
/// For `codex resume [OPTIONS] <SESSION_ID>`, flags must precede `<SESSION_ID>`.
pub fn apply_switch_argv_to_plan(
    runtime: &str,
    mut argv: Vec<String>,
    extra_argv: &[String],
) -> Vec<String> {
    if extra_argv.is_empty() {
        return argv;
    }
    if runtime.eq_ignore_ascii_case("codex") && argv.len() >= 3 && argv[1] == "resume" {
        let sid = argv.pop().unwrap();
        argv.extend(extra_argv.iter().cloned());
        argv.push(sid);
        return argv;
    }
    argv.extend(extra_argv.iter().cloned());
    argv
}

/// Resolves launch argv flags for a remembered per-runtime default when an
/// interactive Corral UI (`corral-tui` or `corral-remote` `session.new`) creates
/// a built-in runtime session with no explicit model/effort or custom-runtime
/// preset. Intentionally NOT called by CLI direct launch (`corral <runtime>`).
///
/// Returns `(extra_argv, applied_model, applied_effort)`. When `extra_argv` is
/// empty (e.g. no saved default, or a runtime without switch flags such as
/// `opencode`), both `applied_model` and `applied_effort` are `None`.
pub fn resolve_remembered_launch_flags_from(
    defaults_path: &Path,
    runtime: &str,
) -> (Vec<String>, Option<String>, Option<String>) {
    let (saved_m, saved_e) = load_runtime_default_from(defaults_path, runtime);
    if saved_m.is_none() && saved_e.is_none() {
        return (Vec::new(), None, None);
    }
    let extra = build_resume_extra_argv(runtime, saved_m.as_deref(), saved_e.as_deref());
    if extra.is_empty() {
        return (Vec::new(), None, None);
    }
    (extra, saved_m, saved_e)
}

pub fn resolve_remembered_launch_flags(
    runtime: &str,
) -> (Vec<String>, Option<String>, Option<String>) {
    resolve_remembered_launch_flags_from(&state::runtime_defaults_path(), runtime)
}

/// Resolves model/effort flags to inject when resuming an unhosted session that
/// has either a deferred pending switch or a fresh per-session switch override
/// recorded after its transcript file was last modified.
///
/// Returns `(extra_argv, model, effort, from_pending)`.
pub fn resolve_resume_switch_flags_from(
    pending_path: &Path,
    overrides_file: &Path,
    runtime: &str,
    session_id: &str,
    history_path: &str,
) -> (Vec<String>, Option<String>, Option<String>, bool) {
    let (candidate, from_pending) =
        if let Some(p) = load_pending_switch_from(pending_path, runtime, session_id) {
            (Some(p), true)
        } else {
            (
                load_fresh_switch_override_from(overrides_file, runtime, session_id, history_path),
                false,
            )
        };
    let Some((m, e)) = candidate else {
        return (Vec::new(), None, None, false);
    };
    let extra = build_resume_extra_argv(runtime, m.as_deref(), e.as_deref());
    if extra.is_empty() {
        return (Vec::new(), None, None, false);
    }
    (extra, m, e, from_pending)
}

pub fn resolve_resume_switch_flags(
    runtime: &str,
    session_id: &str,
    history_path: &str,
) -> (Vec<String>, Option<String>, Option<String>, bool) {
    resolve_resume_switch_flags_from(
        &state::pending_switches_path(),
        &overrides_path(),
        runtime,
        session_id,
        history_path,
    )
}

pub fn resolve_session_model_state(
    runtime: &str,
    session_id: &str,
    history_path: &str,
    allow_blocking: bool,
) -> (Option<String>, Option<String>, Value) {
    let (cur_model, cur_effort) = resolve_session_model(runtime, session_id, history_path);
    let catalog = discover_runtime_models(
        runtime,
        cur_model.as_deref(),
        cur_effort.as_deref(),
        allow_blocking,
    );
    let norm_model = non_empty_str(catalog.get("current_model")).or(cur_model);
    let norm_effort = non_empty_str(catalog.get("current_effort")).or(cur_effort);
    (norm_model, norm_effort, catalog)
}

pub fn discover_runtime_models(
    runtime: &str,
    current_model: Option<&str>,
    current_effort: Option<&str>,
    allow_blocking: bool,
) -> Value {
    let rt = runtime.trim().to_ascii_lowercase();
    let Some(meta) = adapter_meta(&rt) else {
        return json!({
            "runtime": rt,
            "current_model": current_model,
            "current_effort": current_effort,
            "can_switch_model": false,
            "can_switch_effort": false,
            "requires_idle": false,
            "models": [],
            "efforts": [],
        });
    };

    let catalog = get_catalog(&rt, allow_blocking);
    let (norm_model, norm_effort) =
        normalize_selection(&rt, current_model, current_effort, &catalog);

    let mut wire_models: Vec<Value> = Vec::with_capacity(catalog.len() + 1);
    let mut matched_efforts: Option<Vec<String>> = None;
    let mut efforts_union: Vec<String> = Vec::new();

    for entry in &catalog {
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(entry.id));
        obj.insert("label".into(), json!(entry.label));
        obj.insert("efforts".into(), json!(entry.efforts));
        if let Some(ref p) = entry.provider {
            obj.insert("provider".into(), json!(p));
        }
        if let Some(ref d) = entry.default_effort {
            obj.insert("default_effort".into(), json!(d));
        }
        if let Some(ref nm) = norm_model {
            if entry.id.eq_ignore_ascii_case(nm) {
                matched_efforts = Some(entry.efforts.clone());
            }
        }
        for lv in &entry.efforts {
            if !efforts_union.contains(lv) {
                efforts_union.push(lv.clone());
            }
        }
        wire_models.push(Value::Object(obj));
    }

    let active_efforts = if let Some(me) = matched_efforts.clone() {
        me
    } else if rt == "pi" {
        Vec::new()
    } else {
        sort_efforts(&efforts_union)
    };

    if let Some(ref nm) = norm_model {
        if matched_efforts.is_none() && !wire_models.is_empty() {
            wire_models.insert(
                0,
                json!({
                    "id": nm,
                    "label": nm,
                    "efforts": active_efforts,
                }),
            );
        }
    }

    let cold_miss_pending = !allow_blocking && meta.use_disk_cache && wire_models.is_empty();
    let can_switch_model =
        meta.supports_model_switch && (wire_models.len() > 1 || cold_miss_pending);
    let can_switch_effort = meta.supports_effort_switch
        && (active_efforts.len() > 1
            || wire_models.iter().any(|m| {
                m.get("efforts")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.len() > 1)
            }));

    json!({
        "runtime": rt,
        "current_model": norm_model,
        "current_effort": norm_effort,
        "can_switch_model": can_switch_model,
        "can_switch_effort": can_switch_effort,
        "requires_idle": false,
        "models": if can_switch_model { wire_models } else { Vec::new() },
        "efforts": if can_switch_effort || rt == "pi" { active_efforts } else { Vec::new() },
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

    let rt = s.runtime.trim().to_ascii_lowercase();
    let catalog = get_catalog(&rt, true);
    let (cur_model_raw, cur_effort_raw) = resolve_session_model(&rt, &s.id, &s.path);
    let (cur_model, cur_effort) = normalize_selection(
        &rt,
        cur_model_raw.as_deref(),
        cur_effort_raw.as_deref(),
        &catalog,
    );
    let (req_model, req_effort) =
        normalize_selection(&rt, model.as_deref(), effort.as_deref(), &catalog);

    let model_changed = match (req_model.as_deref(), cur_model.as_deref()) {
        (Some(rm), Some(cm)) => !rm.eq_ignore_ascii_case(cm),
        (Some(_), None) => true,
        _ => false,
    };
    let effective_model = req_model.clone().or(cur_model);
    let target_entry = effective_model
        .as_deref()
        .and_then(|m| catalog.iter().find(|c| c.id.eq_ignore_ascii_case(m)));
    let effective_effort = if let Some(e) = req_effort.clone() {
        if target_entry.is_some_and(|entry| entry.efforts.is_empty()) {
            None
        } else {
            Some(e)
        }
    } else if let Some(entry) = target_entry {
        if entry.efforts.is_empty() {
            None
        } else if let Some(ce) =
            cur_effort.filter(|e| entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e)))
        {
            Some(ce)
        } else if model_changed {
            entry.default_effort.clone()
        } else {
            None
        }
    } else if model_changed {
        None
    } else {
        cur_effort
    };

    // Reject Pi reasoning levels not advertised for the target model.
    if rt == "pi" {
        if let Some(ref e) = req_effort {
            if let Some(ref target_m) = effective_model {
                if let Some(entry) = catalog.iter().find(|c| c.id.eq_ignore_ascii_case(target_m)) {
                    if !entry.efforts.iter().any(|lv| lv.eq_ignore_ascii_case(e)) {
                        return Err((
                            "usage_error",
                            format!("reasoning level '{e}' is not supported by model '{target_m}'"),
                        ));
                    }
                }
            }
        }
    }

    let extra = build_resume_extra_argv_with_catalog(
        &rt,
        effective_model.as_deref(),
        effective_effort.as_deref(),
        &catalog,
    );
    if extra.is_empty() {
        return Err((
            "unavailable",
            format!("model switching is not supported for runtime {}", s.runtime),
        ));
    }

    // Offline-first desired-state semantics: when the session is actively working,
    // record the desired model/effort immediately without interrupting the current turn.
    // The host converges automatically when the session returns to idle or before the next turn.
    if s.attention == "working" {
        record_pending_switch(
            &s.runtime,
            &s.id,
            effective_model.as_deref(),
            effective_effort.as_deref(),
        );

        let model_known = catalog.is_empty()
            || effective_model
                .as_deref()
                .is_none_or(|m| catalog.iter().any(|c| c.id.eq_ignore_ascii_case(m)));
        if model_known {
            record_runtime_default(
                &s.runtime,
                effective_model.as_deref(),
                effective_effort.as_deref(),
            );
        }
        return Ok(json!({
            "ok": true,
            "model": effective_model,
            "reasoning_level": effective_effort,
            "applied": "deferred",
        }));
    }

    if rt == "claude" && !s.path.is_empty() {
        if let Some(pane) = s.pane.as_deref().filter(|p| !p.is_empty()) {
            let mut ok = true;
            if let Some(ref m) = req_model {
                ok = ok && select_claude_session_setting_live(pane, "model", m);
            }
            if ok {
                if let Some(ref e) = req_effort {
                    ok = ok && select_claude_session_setting_live(pane, "effort", e);
                }
            }
            if ok {
                clear_pending_switch(&s.runtime, &s.id);
                record_switch_override(
                    &s.runtime,
                    &s.id,
                    effective_model.as_deref(),
                    effective_effort.as_deref(),
                );
                let model_known = catalog.is_empty()
                    || effective_model
                        .as_deref()
                        .is_none_or(|m| catalog.iter().any(|c| c.id.eq_ignore_ascii_case(m)));
                if model_known {
                    record_runtime_default(
                        &s.runtime,
                        effective_model.as_deref(),
                        effective_effort.as_deref(),
                    );
                }
                return Ok(json!({
                    "ok": true,
                    "model": effective_model,
                    "reasoning_level": effective_effort,
                    "applied": "immediate",
                }));
            }
            // Live picker wasn't ready — fall through cleanly to CLI respawn
            // with `--model`/`--effort` instead of surfacing a transient error.
        }
    }

    if rt == "antigravity" {
        agy_state::reset_live_log_before_respawn(&s.id);
    }
    restart(&extra).map_err(|e| ("unavailable", e))?;
    if rt == "claude" {
        claude_hook::clear_cached_selection(&s.id);
    }
    clear_pending_switch(&s.runtime, &s.id);
    record_switch_override(
        &s.runtime,
        &s.id,
        effective_model.as_deref(),
        effective_effort.as_deref(),
    );
    let model_known = catalog.is_empty()
        || effective_model
            .as_deref()
            .is_none_or(|m| catalog.iter().any(|c| c.id.eq_ignore_ascii_case(m)));
    if model_known {
        record_runtime_default(
            &s.runtime,
            effective_model.as_deref(),
            effective_effort.as_deref(),
        );
    }

    Ok(json!({
        "ok": true,
        "model": effective_model,
        "reasoning_level": effective_effort,
        "applied": "immediate",
    }))
}
