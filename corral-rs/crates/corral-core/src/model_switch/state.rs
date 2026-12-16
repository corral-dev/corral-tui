//! Persistent overrides, runtime defaults, and pending model-switch state files.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::OverrideEntry;

pub(super) fn overrides_path() -> PathBuf {
    crate::paths::config_state_dir().join("model-overrides.json")
}

pub(super) fn runtime_defaults_path() -> PathBuf {
    crate::paths::config_state_dir().join("model-runtime-defaults.json")
}

pub(super) fn pending_switches_path() -> PathBuf {
    crate::paths::config_state_dir().join("model-pending-switches.json")
}

pub(super) fn state_file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn pending_switch_keys_cache() -> &'static Mutex<Option<HashSet<String>>> {
    static KEYS: OnceLock<Mutex<Option<HashSet<String>>>> = OnceLock::new();
    KEYS.get_or_init(|| Mutex::new(None))
}

fn ensure_pending_keys_loaded_locked(slot: &mut Option<HashSet<String>>) -> &mut HashSet<String> {
    if slot.is_none() {
        let map = load_overrides_from(&pending_switches_path());
        *slot = Some(map.into_keys().collect());
    }
    slot.as_mut().unwrap()
}

fn canonical_switch_key(runtime: &str, session_id: &str) -> String {
    format!(
        "{}:{}",
        runtime.trim().to_ascii_lowercase(),
        session_id.trim()
    )
}

pub fn has_pending_switch(canonical_key: &str) -> bool {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let keys = ensure_pending_keys_loaded_locked(&mut guard);
    keys.contains(canonical_key)
}

pub fn pending_switch_keys() -> Vec<String> {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let keys = ensure_pending_keys_loaded_locked(&mut guard);
    keys.iter().cloned().collect()
}

fn record_pending_switch_to_locked(
    path: &Path,
    runtime: &str,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> String {
    let key = canonical_switch_key(runtime, session_id);
    let mut map = load_overrides_from(path);
    let entry = map.entry(key.clone()).or_default();
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        entry.model = Some(m.trim().to_string());
    }
    entry.effort = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    save_overrides_to(path, &map);
    key
}

pub fn record_pending_switch_to(
    path: &Path,
    runtime: &str,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = record_pending_switch_to_locked(path, runtime, session_id, model, effort);
}

pub fn record_pending_switch(
    runtime: &str,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let key = record_pending_switch_to_locked(
        &pending_switches_path(),
        runtime,
        session_id,
        model,
        effort,
    );
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ensure_pending_keys_loaded_locked(&mut guard).insert(key);
}

pub fn load_pending_switch_from(
    path: &Path,
    runtime: &str,
    session_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let key = canonical_switch_key(runtime, session_id);
    let map = load_overrides_from(path);
    map.get(&key)
        .map(|entry| (entry.model.clone(), entry.effort.clone()))
}

pub fn load_pending_switch(
    runtime: &str,
    session_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    load_pending_switch_from(&pending_switches_path(), runtime, session_id)
}

fn clear_pending_switch_from_locked(path: &Path, runtime: &str, session_id: &str) -> String {
    let key = canonical_switch_key(runtime, session_id);
    let mut map = load_overrides_from(path);
    if map.remove(&key).is_some() {
        save_overrides_to(path, &map);
    }
    key
}

pub fn clear_pending_switch_from(path: &Path, runtime: &str, session_id: &str) {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = clear_pending_switch_from_locked(path, runtime, session_id);
}

pub fn clear_pending_switch(runtime: &str, session_id: &str) {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let key = clear_pending_switch_from_locked(&pending_switches_path(), runtime, session_id);
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(keys) = guard.as_mut() {
        keys.remove(&key);
    }
}

pub fn load_runtime_default_from(path: &Path, runtime: &str) -> (Option<String>, Option<String>) {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let rt = runtime.trim().to_ascii_lowercase();
    let map = load_overrides_from(path);
    map.get(&rt)
        .map(|entry| (entry.model.clone(), entry.effort.clone()))
        .unwrap_or((None, None))
}

pub fn load_runtime_default(runtime: &str) -> (Option<String>, Option<String>) {
    load_runtime_default_from(&runtime_defaults_path(), runtime)
}

pub fn record_runtime_default_to(
    path: &Path,
    runtime: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    let rt = runtime.trim().to_ascii_lowercase();
    if rt.is_empty() {
        return;
    }
    let clean_m = model.map(str::trim).filter(|s| !s.is_empty());
    let clean_e = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if clean_m.is_none() && clean_e.is_none() {
        return;
    }
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load_overrides_from(path);
    let entry = map.entry(rt).or_default();
    if let Some(m) = clean_m {
        entry.model = Some(m.to_string());
    }
    // Always sync effort with the confirmed switch: if switching to a model
    // without an effort (None), clear any stale effort from a previous model.
    entry.effort = clean_e;
    save_overrides_to(path, &map);
}

pub fn record_runtime_default(runtime: &str, model: Option<&str>, effort: Option<&str>) {
    record_runtime_default_to(&runtime_defaults_path(), runtime, model, effort);
}

pub(super) fn load_overrides_from(path: &Path) -> BTreeMap<String, OverrideEntry> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(super) fn save_overrides_to(path: &Path, map: &BTreeMap<String, OverrideEntry>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(map) {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json");
        let tmp_path =
            path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        if fs::write(&tmp_path, bytes).is_ok() {
            if fs::rename(&tmp_path, path).is_err() {
                let _ = fs::remove_file(&tmp_path);
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
        }
    }
}

pub fn record_switch_override(
    runtime: &str,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = overrides_path();
    record_switch_override_to(&path, runtime, session_id, model, effort);
}

pub fn record_switch_override_to(
    path: &Path,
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
    let mut map = load_overrides_from(path);
    let entry = map.entry(key).or_default();
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        entry.model = Some(m.trim().to_string());
    }
    entry.effort = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    entry.updated_at = Some(super::now_unix_secs());
    save_overrides_to(path, &map);
}
