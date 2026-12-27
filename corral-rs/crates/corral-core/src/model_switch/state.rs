//! Persistent overrides, runtime defaults, and pending model-switch state files.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::OverrideEntry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
    })
}

#[derive(Default)]
struct PendingKeysCache {
    loaded: bool,
    stamp: Option<FileStamp>,
    keys: HashSet<String>,
}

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

fn pending_switch_keys_cache() -> &'static Mutex<PendingKeysCache> {
    static KEYS: OnceLock<Mutex<PendingKeysCache>> = OnceLock::new();
    KEYS.get_or_init(|| Mutex::new(PendingKeysCache::default()))
}

fn ensure_pending_keys_loaded_locked(slot: &mut PendingKeysCache) -> &mut HashSet<String> {
    let path = pending_switches_path();
    let cur_stamp = file_stamp(&path);
    if !slot.loaded || slot.stamp != cur_stamp {
        let map = load_overrides_from(&path);
        slot.keys = map.into_keys().collect();
        slot.stamp = cur_stamp;
        slot.loaded = true;
    }
    &mut slot.keys
}

fn canonical_switch_key(runtime: &str, session_id: &str) -> String {
    format!(
        "{}:{}",
        runtime.trim().to_ascii_lowercase(),
        session_id.trim()
    )
}

pub fn has_any_pending_switches() -> bool {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    !ensure_pending_keys_loaded_locked(&mut guard).is_empty()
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
    let path = pending_switches_path();
    let key = record_pending_switch_to_locked(&path, runtime, session_id, model, effort);
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.loaded {
        guard.keys.insert(key);
        guard.stamp = file_stamp(&path);
    }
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
    let path = pending_switches_path();
    let key = clear_pending_switch_from_locked(&path, runtime, session_id);
    let mut guard = pending_switch_keys_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.loaded {
        guard.keys.remove(&key);
        guard.stamp = file_stamp(&path);
    }
}

/// Resolves a pending switch for `(runtime, session_id)`, also checking the
/// provisional ident parsed from `pane_name` (e.g. `corral-antigravity-a1b2c3d4`)
/// so switches queued before provisional→canonical promotion still converge.
pub fn find_pending_switch_id_from(
    path: &Path,
    runtime: &str,
    session_id: &str,
    pane_name: Option<&str>,
) -> Option<(String, Option<String>, Option<String>)> {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let map = load_overrides_from(path);
    let primary_key = canonical_switch_key(runtime, session_id);
    if let Some(entry) = map.get(&primary_key) {
        return Some((
            session_id.trim().to_string(),
            entry.model.clone(),
            entry.effort.clone(),
        ));
    }
    if let Some(pane) = pane_name {
        if let Some((pane_rt, prov_id)) = crate::scanner::parse_hosted_session_name(pane) {
            if pane_rt.eq_ignore_ascii_case(runtime.trim())
                && !prov_id.is_empty()
                && prov_id != session_id.trim()
            {
                let prov_key = canonical_switch_key(runtime, &prov_id);
                if let Some(entry) = map.get(&prov_key) {
                    return Some((prov_id, entry.model.clone(), entry.effort.clone()));
                }
            }
        }
    }
    None
}

pub fn find_pending_switch_id(
    runtime: &str,
    session_id: &str,
    pane_name: Option<&str>,
) -> Option<(String, Option<String>, Option<String>)> {
    if !has_any_pending_switches() {
        return None;
    }
    find_pending_switch_id_from(&pending_switches_path(), runtime, session_id, pane_name)
}

/// Returns a recorded per-session model override only when it is strictly fresher
/// than `history_path` (or `history_path` has no file yet), preventing stale
/// historical overrides from clobbering later in-TUI switches on resume.
pub fn load_fresh_switch_override_from(
    path: &Path,
    runtime: &str,
    session_id: &str,
    history_path: &str,
) -> Option<(Option<String>, Option<String>)> {
    let _io_guard = state_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let key = canonical_switch_key(runtime, session_id);
    let map = load_overrides_from(path);
    let entry = map.get(&key)?;
    if entry.model.is_none() && entry.effort.is_none() {
        return None;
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
    let is_stale = match (entry.updated_at, history_mtime) {
        (Some(ts), Some(mt)) => mt > ts + 0.5,
        (None, Some(_)) => true,
        _ => false,
    };
    if is_stale {
        return None;
    }
    Some((entry.model.clone(), entry.effort.clone()))
}

pub fn load_fresh_switch_override(
    runtime: &str,
    session_id: &str,
    history_path: &str,
) -> Option<(Option<String>, Option<String>)> {
    load_fresh_switch_override_from(&overrides_path(), runtime, session_id, history_path)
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
