//! Bounded LRU cache for assembled rich session messages (`build_messages_page`,
//! `session.toolDetail`, `session.userPrompts`, `session.locate_message`).
//!
//! Each entry is validated against `(file_mtime, size_bytes)` plus SQLite `-wal` / `-shm`
//! sidecars (critical for Cursor / OpenCode / Antigravity) so pagination never reparses
//! unchanged histories while any disk write invalidates immediately.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;
use seshkit_core::models::SessionInfo;

use crate::rpc_helpers::load_session_rich_messages;

const DEFAULT_CAPACITY: usize = 64;
const DEFAULT_RETAINED_BYTES: usize = 64 * 1024 * 1024;

fn estimated_json_bytes(value: &Value) -> usize {
    std::mem::size_of::<Value>()
        + match value {
            Value::String(text) => text.capacity(),
            Value::Array(items) => items.iter().map(estimated_json_bytes).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| {
                    // Approximate the string header and the map storage per entry.
                    2 * std::mem::size_of::<String>() + key.capacity() + estimated_json_bytes(value)
                })
                .sum(),
            _ => 0,
        }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct FileFingerprint {
    pub exists: bool,
    pub mtime_nanos: u128,
    pub size_bytes: u64,
    pub wal_mtime_nanos: u128,
    pub wal_size_bytes: u64,
    pub shm_mtime_nanos: u128,
    pub shm_size_bytes: u64,
    /// Companion SQLite DB (+ WAL/SHM) for Antigravity `brain/<cid>/...` histories,
    /// where turn-ending errors (e.g. 429 quota) can be written only to `conversations/<cid>.db`.
    pub companion_mtime_nanos: u128,
    pub companion_size_bytes: u64,
    pub companion_wal_mtime_nanos: u128,
    pub companion_wal_size_bytes: u64,
    /// Companion Coco canonical timeline SQLite DB (+ WAL) when this session belongs to
    /// Coco's workspace, so new proactive assistant bubbles invalidate the cache immediately.
    pub coco_timeline_mtime_nanos: u128,
    pub coco_timeline_size_bytes: u64,
    pub coco_timeline_wal_mtime_nanos: u128,
    pub coco_timeline_wal_size_bytes: u64,
}

fn stat_pair(path: &Path) -> (bool, u128, u64) {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (true, mtime, meta.len())
        }
        Err(_) => (false, 0, 0),
    }
}

/// Derives `<root>/conversations/<cid>.db` for an Antigravity transcript path under
/// `<root>/brain/<cid>/.system_generated/logs/transcript*.jsonl`.
fn antigravity_companion_db(path: &Path) -> Option<std::path::PathBuf> {
    let item = path.parent()?.parent()?.parent()?;
    let brain = item.parent()?;
    if brain.file_name()? != "brain" {
        return None;
    }
    let mut name = item.file_name()?.to_os_string();
    name.push(".db");
    Some(brain.parent()?.join("conversations").join(name))
}

/// Computes a freshness fingerprint for a session backing file, including SQLite WAL/SHM sidecars
/// and Antigravity's companion `conversations/<cid>.db` (+ WAL).
pub fn fingerprint_for_path(path: &Path) -> FileFingerprint {
    if path.as_os_str().is_empty() {
        return FileFingerprint::default();
    }
    let (exists, mtime_nanos, size_bytes) = stat_pair(path);
    let raw = path.to_string_lossy();
    let (_, wal_mtime_nanos, wal_size_bytes) = stat_pair(Path::new(&format!("{raw}-wal")));
    let (_, shm_mtime_nanos, shm_size_bytes) = stat_pair(Path::new(&format!("{raw}-shm")));
    let (
        companion_mtime_nanos,
        companion_size_bytes,
        companion_wal_mtime_nanos,
        companion_wal_size_bytes,
    ) = if let Some(db) = antigravity_companion_db(path) {
        let (_, db_m, db_s) = stat_pair(&db);
        let db_raw = db.to_string_lossy();
        let (_, dw_m, dw_s) = stat_pair(Path::new(&format!("{db_raw}-wal")));
        (db_m, db_s, dw_m, dw_s)
    } else {
        (0, 0, 0, 0)
    };
    FileFingerprint {
        exists,
        mtime_nanos,
        size_bytes,
        wal_mtime_nanos,
        wal_size_bytes,
        shm_mtime_nanos,
        shm_size_bytes,
        companion_mtime_nanos,
        companion_size_bytes,
        companion_wal_mtime_nanos,
        companion_wal_size_bytes,
        coco_timeline_mtime_nanos: 0,
        coco_timeline_size_bytes: 0,
        coco_timeline_wal_mtime_nanos: 0,
        coco_timeline_wal_size_bytes: 0,
    }
}

fn coco_timeline_dir_for_session(info: &SessionInfo) -> Option<std::path::PathBuf> {
    if info.cwd.is_empty() {
        return None;
    }
    let cwd_path = Path::new(&info.cwd);
    if cwd_path.join("coco-timeline.sqlite3").exists() {
        return Some(cwd_path.to_path_buf());
    }
    if corral_core::paths::is_coco_workspace_cwd(&info.cwd) {
        return Some(corral_core::paths::coco_workspace_dir());
    }
    None
}

/// Computes a freshness fingerprint for `info`, including Coco's canonical
/// `coco-timeline.sqlite3` (+ WAL) when `info` belongs to Coco's workspace.
pub fn fingerprint_for_session(info: &SessionInfo) -> FileFingerprint {
    let mut fp = fingerprint_for_path(Path::new(&info.path));
    if let Some(dir) = coco_timeline_dir_for_session(info) {
        let db = dir.join("coco-timeline.sqlite3");
        let (_, db_m, db_s) = stat_pair(&db);
        let db_raw = db.to_string_lossy();
        let (_, wal_m, wal_s) = stat_pair(Path::new(&format!("{db_raw}-wal")));
        fp.coco_timeline_mtime_nanos = db_m;
        fp.coco_timeline_size_bytes = db_s;
        fp.coco_timeline_wal_mtime_nanos = wal_m;
        fp.coco_timeline_wal_size_bytes = wal_s;
    }
    fp
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    session_key: String,
    include_tool_bodies: bool,
}

#[derive(Clone)]
struct CacheEntry {
    path: String,
    fingerprint: FileFingerprint,
    messages: Arc<Vec<Value>>,
    revision: String,
    bytes: usize,
}

struct LruInner {
    capacity: usize,
    max_bytes: usize,
    retained_bytes: usize,
    entries: HashMap<CacheKey, CacheEntry>,
    order: VecDeque<CacheKey>,
    info_index: HashMap<String, SessionInfo>,
}

impl LruInner {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            max_bytes: DEFAULT_RETAINED_BYTES,
            retained_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
            info_index: HashMap::new(),
        }
    }

    fn touch(&mut self, key: &CacheKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn remove(&mut self, key: &CacheKey) {
        if let Some(entry) = self.entries.remove(key) {
            self.retained_bytes -= entry.bytes;
        }
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
    }

    fn insert(&mut self, key: CacheKey, entry: CacheEntry) {
        self.remove(&key);
        if entry.bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.capacity
            || self.retained_bytes > self.max_bytes - entry.bytes
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.retained_bytes -= evicted.bytes;
            }
        }
        self.retained_bytes += entry.bytes;
        self.entries.insert(key.clone(), entry);
        self.order.push_back(key);
    }
}

/// Bounded thread-safe LRU cache for parsed session messages and resolved `SessionInfo`.
pub struct MessageCache {
    inner: Mutex<LruInner>,
    hits: AtomicU64,
    misses: AtomicU64,
}

const FRESH_PLACEHOLDER_TTL: Duration = Duration::from_secs(5);

fn fresh_placeholders() -> &'static Mutex<HashMap<String, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

impl MessageCache {
    pub fn mark_fresh_placeholder(&self, key: &str) {
        let mut guard = fresh_placeholders()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        guard.retain(|_, ts| now.duration_since(*ts) < FRESH_PLACEHOLDER_TTL);
        guard.insert(key.to_string(), now);
    }

    pub fn clear_fresh_placeholder(&self, key: &str) {
        let mut guard = fresh_placeholders()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(key);
    }

    fn is_fresh_placeholder(&self, key: &str) -> bool {
        let mut guard = fresh_placeholders()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.get(key).copied() {
            Some(ts) if ts.elapsed() < FRESH_PLACEHOLDER_TTL => true,
            Some(_) => {
                guard.remove(key);
                false
            }
            None => false,
        }
    }

    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(LruInner::new(capacity)),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Resolves `SessionInfo` with a fast path when the cached backing path still exists,
    /// falling back to the complete in-memory `SearchService` catalog before disk `resolve_ref`.
    pub fn resolve_session_info(&self, key: &str) -> Result<SessionInfo, (&'static str, String)> {
        if let Ok(guard) = self.inner.lock() {
            if let Some(cached) = guard.info_index.get(key) {
                if !cached.path.is_empty() && Path::new(&cached.path).exists() {
                    return Ok(cached.clone());
                }
            }
        }
        if let Some(info) =
            corral_core::search_index::global_search_service().find_session_info(key)
        {
            if let Ok(mut guard) = self.inner.lock() {
                guard.info_index.insert(key.to_string(), info.clone());
            }
            return Ok(info);
        }
        // Brand-new hosted placeholder keys have no transcript on disk yet;
        // avoid a 500-session full disk scan on every initial watch/get/models/setModel.
        if self.is_fresh_placeholder(key) {
            return Err(("not_found", "fresh placeholder session".to_string()));
        }
        let opts = seshkit_core::parsers::ScanOptions {
            limit: 500,
            include_missing_cwd: true,
            home: corral_core::paths::home_dir(),
        };
        let info = seshkit_core::commands::resolve_ref_projected(key, &opts, false)
            .map_err(|e| ("not_found", e.message))?;
        if let Ok(mut guard) = self.inner.lock() {
            if guard.info_index.len() >= guard.capacity * 2 {
                guard.info_index.clear();
            }
            guard.info_index.insert(key.to_string(), info.clone());
            guard.info_index.insert(info.key(), info.clone());
        }
        Ok(info)
    }

    /// Loads rich messages for `info`, returning a cached `Arc<Vec<Value>>` when the
    /// backing file (and WAL/SHM sidecars) have not changed.
    pub fn get_or_load(
        &self,
        info: &SessionInfo,
        include_tool_bodies: bool,
    ) -> Result<(Arc<Vec<Value>>, String), String> {
        let session_key = info.key();
        let fp = fingerprint_for_session(info);
        let ckey = CacheKey {
            session_key,
            include_tool_bodies,
        };

        if fp.exists {
            if let Ok(mut guard) = self.inner.lock() {
                if let Some(entry) = guard.entries.get(&ckey).cloned() {
                    if entry.path == info.path && entry.fingerprint == fp {
                        guard.touch(&ckey);
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return Ok((entry.messages, entry.revision));
                    }
                }
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let (mut msgs, revision) = load_session_rich_messages(info, include_tool_bodies)?;
        if let Some(coco_dir) = coco_timeline_dir_for_session(info) {
            sanitize_coco_sync_prefixes(&mut msgs);
            merge_coco_proactive_messages(&mut msgs, info, &coco_dir);
        }
        let arc_msgs = Arc::new(msgs);

        if fp.exists {
            let bytes = arc_msgs.iter().map(estimated_json_bytes).sum();
            if let Ok(mut guard) = self.inner.lock() {
                guard.insert(
                    ckey,
                    CacheEntry {
                        path: info.path.clone(),
                        fingerprint: fp,
                        messages: Arc::clone(&arc_msgs),
                        revision: revision.clone(),
                        bytes,
                    },
                );
            }
        }

        Ok((arc_msgs, revision))
    }

    pub fn invalidate_session(&self, session_key: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            for include_tool_bodies in [false, true] {
                let k = CacheKey {
                    session_key: session_key.to_string(),
                    include_tool_bodies,
                };
                guard.remove(&k);
            }
            guard.info_index.remove(session_key);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.entries.clear();
            guard.order.clear();
            guard.retained_bytes = 0;
            guard.info_index.clear();
        }
        self.hits.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
    }

    /// Returns `(hits, misses)` counters.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}

pub fn global_message_cache() -> &'static MessageCache {
    static CACHE: OnceLock<MessageCache> = OnceLock::new();
    CACHE.get_or_init(|| MessageCache::new(DEFAULT_CAPACITY))
}

pub fn load_cached_rich_messages(
    info: &SessionInfo,
    include_tool_bodies: bool,
) -> Result<(Arc<Vec<Value>>, String), String> {
    global_message_cache().get_or_load(info, include_tool_bodies)
}

fn sanitize_coco_sync_prefixes(msgs: &mut [Value]) {
    for msg in msgs {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(text_val) = obj.get_mut("text") {
            if let Some(raw) = text_val.as_str() {
                let stripped = corral_core::coco_timeline::strip_turn_sync_prefix(raw);
                if stripped.len() != raw.len() {
                    *text_val = Value::String(stripped.to_string());
                }
            }
        }
        if let Some(blocks) = obj.get_mut("blocks").and_then(Value::as_array_mut) {
            for block in blocks {
                let Some(bobj) = block.as_object_mut() else {
                    continue;
                };
                if bobj.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                if let Some(text_val) = bobj.get_mut("text") {
                    if let Some(raw) = text_val.as_str() {
                        let stripped = corral_core::coco_timeline::strip_turn_sync_prefix(raw);
                        if stripped.len() != raw.len() {
                            *text_val = Value::String(stripped.to_string());
                        }
                    }
                }
            }
        }
    }
}

/// Chronologically merges user-visible Coco proactive messages (and non-duplicated
/// finished background job results) from `coco-timeline.sqlite3` into the runtime
/// message stream as ordinary `"role": "assistant"` chat bubbles.
fn merge_coco_proactive_messages(msgs: &mut Vec<Value>, info: &SessionInfo, coco_dir: &Path) {
    let Ok(tl) = corral_core::coco_timeline::CocoTimelineStore::open_in_dir(coco_dir) else {
        return;
    };
    let Ok(bubble_events) =
        tl.list_timeline_bubble_events(corral_core::coco_timeline::DEFAULT_THREAD_ID, 200)
    else {
        return;
    };
    if bubble_events.is_empty() {
        return;
    }

    let loop_bounds = tl
        .loop_bounds_for_session(corral_core::coco_timeline::DEFAULT_THREAD_ID, &info.key())
        .ok()
        .flatten();
    let other_active_loop_started_ms = if loop_bounds.is_none() {
        tl.active_loop(corral_core::coco_timeline::DEFAULT_THREAD_ID)
            .ok()
            .flatten()
            .filter(|l| {
                l.session_key
                    .as_deref()
                    .is_some_and(|ak| !ak.eq_ignore_ascii_case(&info.key()))
            })
            .map(|l| l.started_at_ms)
    } else {
        None
    };

    // Compute carry-forward timestamps for runtime messages so messages without `ts`
    // stay anchored next to their neighbors during chronological sorting.
    let first_valid_ts = msgs
        .iter()
        .filter_map(|m| m.get("ts").and_then(Value::as_f64))
        .find(|&t| t > 0.0);
    let mut runtime_ts = Vec::with_capacity(msgs.len());
    let mut last_ts = first_valid_ts.unwrap_or(0.0);
    for msg in msgs.iter() {
        if let Some(ts) = msg.get("ts").and_then(Value::as_f64).filter(|&t| t > 0.0) {
            last_ts = ts;
        }
        runtime_ts.push(last_ts);
    }

    let mut to_insert = Vec::new();
    for ev in bubble_events {
        let ev_ts = ev.created_at_ms as f64 / 1000.0;
        let in_loop_window = match loop_bounds {
            Some((started_ms, Some(retired_ms), false)) => {
                ev.created_at_ms >= started_ms - 60_000 && ev.created_at_ms <= retired_ms
            }
            Some((started_ms, _, true)) => {
                let started_ts = (started_ms - 60_000) as f64 / 1000.0;
                let lower_ts = match first_valid_ts {
                    Some(first) => first.min(started_ts) - 60.0,
                    None => started_ts,
                };
                ev_ts >= lower_ts
            }
            _ => {
                let above_start = match first_valid_ts {
                    Some(first) => ev_ts >= first - 60.0,
                    None => true,
                };
                let before_other_active =
                    other_active_loop_started_ms.is_none_or(|s| ev.created_at_ms <= s);
                above_start && before_other_active
            }
        };
        if !in_loop_window {
            continue;
        }

        let trimmed = ev.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dup_existing = msgs.iter().enumerate().any(|(idx, m)| {
            if m.get("role").and_then(Value::as_str) != Some("assistant") {
                return false;
            }
            let same_text = m
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.trim() == trimmed);
            if !same_text {
                return false;
            }
            let mts = runtime_ts[idx];
            mts <= 0.0 || (mts - ev_ts).abs() <= 30.0
        });
        if dup_existing {
            continue;
        }

        to_insert.push((
            ev_ts,
            serde_json::json!({
                "seq": 0,
                "role": "assistant",
                "text": ev.text,
                "ts": ev_ts,
            }),
        ));
    }

    if to_insert.is_empty() {
        return;
    }

    let mut merged: Vec<(f64, bool, usize, Value)> =
        Vec::with_capacity(msgs.len() + to_insert.len());
    for (idx, msg) in msgs.drain(..).enumerate() {
        merged.push((runtime_ts[idx], false, idx, msg));
    }
    for (idx, (ts, val)) in to_insert.into_iter().enumerate() {
        merged.push((ts, true, idx, val));
    }
    merged.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    for (i, (_, _, _, mut val)) in merged.into_iter().enumerate() {
        if let Some(obj) = val.as_object_mut() {
            obj.insert("seq".to_string(), Value::from((i + 1) as u64));
        }
        msgs.push(val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn make_claude_info(path: &Path, id: &str) -> SessionInfo {
        SessionInfo {
            source: "claude".into(),
            id: id.into(),
            short_id: id[..id.len().min(8)].into(),
            path: path.to_string_lossy().into_owned(),
            cwd: "/tmp/demo".into(),
            cwd_display: "/tmp/demo".into(),
            mtime: 100.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(100.0),
            file_mtime: 100.0,
            size_bytes: 100,
            size_kb: 0.1,
            native_title: Some("Cache test".into()),
            fallback_title: "Cache test".into(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            loop_count: None,
        }
    }

    #[test]
    fn cache_evicts_by_bytes_and_does_not_retain_oversized_histories() {
        let mut inner = LruInner::new(16);
        inner.max_bytes = 100;
        let key = |name: &str| CacheKey {
            session_key: name.to_string(),
            include_tool_bodies: false,
        };
        let entry = |bytes| CacheEntry {
            path: String::new(),
            fingerprint: FileFingerprint::default(),
            messages: Arc::new(Vec::new()),
            revision: String::new(),
            bytes,
        };
        inner.insert(key("older"), entry(60));
        inner.insert(key("newer"), entry(50));
        assert!(!inner.entries.contains_key(&key("older")));
        assert_eq!(inner.retained_bytes, 50);
        inner.insert(key("oversized"), entry(101));
        assert_eq!(inner.entries.len(), 1);
        assert_eq!(inner.retained_bytes, 50);
        inner.insert(key("newer"), entry(100));
        assert_eq!(inner.retained_bytes, 100);
        inner.remove(&key("newer"));
        assert_eq!(inner.retained_bytes, 0);
    }

    #[test]
    fn cache_hits_on_unchanged_file_and_invalidates_on_append_or_wal_change() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-msg-cache-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sess-1.jsonl");
        let line1 = r#"{"type":"user","timestamp":"2026-12-05T10:00:00Z","cwd":"/tmp/demo","message":{"role":"user","content":"First message"}}"#;
        std::fs::write(&file, format!("{line1}\n")).unwrap();

        let cache = MessageCache::new(4);
        let info = make_claude_info(&file, "sess-1");

        let (m1, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(m1.len(), 1);
        assert_eq!(cache.stats(), (0, 1));

        // Second load hits cache
        let (m2, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(m2.len(), 1);
        assert_eq!(cache.stats(), (1, 1));

        // Append a new message -> size_bytes changes -> cache invalidates automatically
        let line2 = r#"{"type":"assistant","timestamp":"2026-12-05T10:00:05Z","cwd":"/tmp/demo","message":{"role":"assistant","content":"Second message"}}"#;
        std::fs::write(&file, format!("{line1}\n{line2}\n")).unwrap();

        let (m3, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(m3.len(), 2);
        assert_eq!(cache.stats(), (1, 2));

        // Simulate SQLite WAL write -> fingerprint changes -> cache invalidates
        let wal_path = format!("{}-wal", file.display());
        let wal = Path::new(&wal_path);
        std::fs::write(wal, b"wal-bytes-1").unwrap();
        let (m4, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(m4.len(), 2);
        assert_eq!(cache.stats(), (1, 3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_evicts_lru_entries_at_capacity() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-msg-cache-lru-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let cache = MessageCache::new(2);
        let mut infos = Vec::new();
        for i in 1..=3 {
            let f = dir.join(format!("s{i}.jsonl"));
            std::fs::write(
                &f,
                format!(
                    r#"{{"type":"user","timestamp":"2026-12-05T10:00:0{i}Z","cwd":"/tmp/demo","message":{{"role":"user","content":"msg {i}"}}}}"#
                ),
            )
            .unwrap();
            infos.push(make_claude_info(&f, &format!("s{i}")));
        }

        let _ = cache.get_or_load(&infos[0], false).unwrap(); // miss 1
        let _ = cache.get_or_load(&infos[1], false).unwrap(); // miss 2
        let _ = cache.get_or_load(&infos[0], false).unwrap(); // hit 1 (s0 now MRU)
        let _ = cache.get_or_load(&infos[2], false).unwrap(); // miss 3 (evicts s1)
        let _ = cache.get_or_load(&infos[0], false).unwrap(); // hit 2 (s0 still present)
        let _ = cache.get_or_load(&infos[1], false).unwrap(); // miss 4 (s1 was evicted)
        assert_eq!(cache.stats(), (2, 4));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_companion_db_write_invalidates_fingerprint() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-ag-fp-{nanos}"));
        let logs = root
            .join("brain")
            .join("cid-123")
            .join(".system_generated")
            .join("logs");
        let convs = root.join("conversations");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&convs).unwrap();

        let jsonl = logs.join("transcript_full.jsonl");
        let db = convs.join("cid-123.db");
        let wal = convs.join("cid-123.db-wal");
        std::fs::write(&jsonl, "{}\n").unwrap();
        std::fs::write(&db, b"db-v1").unwrap();

        let fp1 = fingerprint_for_path(&jsonl);
        assert_eq!(fp1.companion_size_bytes, 5);
        assert_eq!(fp1.companion_wal_size_bytes, 0);

        // Write companion DB/WAL without touching transcript_full.jsonl -> fingerprint MUST change!
        std::fs::write(&wal, b"wal-error-step-17").unwrap();
        let fp2 = fingerprint_for_path(&jsonl);
        assert_ne!(fp1, fp2);
        assert_eq!(fp2.companion_wal_size_bytes, 17);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_coco_sync_prefixes_strips_user_text_and_blocks() {
        let mut msgs = vec![
            serde_json::json!({
                "role": "user",
                "text": "[Coco Core Memory]\n- `user.name` (profile): User's name is Max\n---\n我现在叫什么名字？",
                "blocks": [
                    {
                        "type": "text",
                        "text": "[Coco Core Memory]\n- `user.name` (profile): User's name is Max\n---\n我现在叫什么名字？"
                    }
                ]
            }),
            serde_json::json!({
                "role": "assistant",
                "text": "[Coco Core Memory]\n---\nShould not touch assistant"
            }),
        ];
        sanitize_coco_sync_prefixes(&mut msgs);
        assert_eq!(msgs[0]["text"], "我现在叫什么名字？");
        assert_eq!(msgs[0]["blocks"][0]["text"], "我现在叫什么名字？");
        assert_eq!(
            msgs[1]["text"],
            "[Coco Core Memory]\n---\nShould not touch assistant"
        );
    }

    #[test]
    fn coco_proactive_bubbles_merge_chronologically_and_invalidate_cache() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-coco-merge-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("coco-sess.jsonl");
        let line1 = r#"{"type":"user","timestamp":"2026-12-20T13:53:00Z","cwd":"/tmp","message":{"role":"user","content":"我现在叫什么名字？"}}"#;
        let line2 = r#"{"type":"assistant","timestamp":"2026-12-20T13:53:05Z","cwd":"/tmp","message":{"role":"assistant","content":"你叫 Max。"}}"#;
        let line3 = r#"{"type":"user","timestamp":"2026-12-20T14:04:00Z","cwd":"/tmp","message":{"role":"user","content":"刚才后台查的版本是多少？"}}"#;
        std::fs::write(&file, format!("{line1}\n{line2}\n{line3}\n")).unwrap();

        let mut tl = corral_core::coco_timeline::CocoTimelineStore::open_in_dir(&dir).unwrap();
        // 2026-12-20T14:03:54Z in Unix milliseconds.
        let mid_ms: i64 = 1_797_775_434_000;
        let cand = corral_core::coco_timeline::ProactiveCandidate {
            source_kind: "reminder".to_string(),
            source_id: "mtr-1".to_string(),
            dedupe_key: "rem:mtr-1".to_string(),
            title: "Coco".to_string(),
            body: "后台查完了：macOS 27.3。".to_string(),
            session_key: None,
            matter_ids: vec!["mtr-1".to_string()],
            tier: 0,
            decision: "sent".to_string(),
        };
        tl.record_outreach_and_event(
            corral_core::coco_timeline::DEFAULT_THREAD_ID,
            &cand,
            mid_ms,
            "daemon",
        )
        .unwrap();

        let mut info = make_claude_info(&file, "coco-sess");
        info.cwd = dir.display().to_string();

        let cache = MessageCache::new(4);
        let (m1, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(m1.len(), 4);
        assert_eq!(m1[0]["seq"], 1);
        assert_eq!(m1[1]["seq"], 2);
        assert_eq!(m1[2]["seq"], 3);
        assert_eq!(m1[2]["role"], "assistant");
        assert_eq!(m1[2]["text"], "后台查完了：macOS 27.3。");
        assert_eq!(m1[3]["seq"], 4);
        assert_eq!(m1[3]["role"], "user");

        // Second load hits cache when neither transcript nor coco-timeline changed.
        let (_, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(cache.stats(), (1, 1));

        // Appending a new tail proactive bubble invalidates the cache and appends at seq 5.
        // 2026-12-20T14:10:00Z in Unix milliseconds.
        let tail_ms: i64 = 1_797_775_800_000;
        let cand2 = corral_core::coco_timeline::ProactiveCandidate {
            source_kind: "autonomous_heartbeat".to_string(),
            source_id: "pi:build-9".to_string(),
            dedupe_key: "auto:pi:build-9:1".to_string(),
            title: "Coco".to_string(),
            body: "Corral 的测试已经跑绿了。".to_string(),
            session_key: Some("pi:build-9".to_string()),
            matter_ids: Vec::new(),
            tier: 1,
            decision: "sent".to_string(),
        };
        tl.record_outreach_and_event(
            corral_core::coco_timeline::DEFAULT_THREAD_ID,
            &cand2,
            tail_ms,
            "daemon-auto",
        )
        .unwrap();

        let (m2, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(m2.len(), 5);
        assert_eq!(cache.stats(), (1, 2));
        // Prefix stays identical so incremental push replay stays contiguous.
        for i in 0..4 {
            assert_eq!(m2[i]["seq"], m1[i]["seq"]);
            assert_eq!(m2[i]["text"], m1[i]["text"]);
        }
        assert_eq!(m2[4]["seq"], 5);
        assert_eq!(m2[4]["role"], "assistant");
        assert_eq!(m2[4]["text"], "Corral 的测试已经跑绿了。");

        // Register an active loop for a different session started BEFORE `tail_ms`:
        // an older unregistered session must not leak future proactive events from the newer active loop.
        tl.touch_foreground_loop_at(
            corral_core::coco_timeline::DEFAULT_THREAD_ID,
            "claude:newer-active",
            "claude",
            &dir.display().to_string(),
            mid_ms + 60_000,
        )
        .unwrap();
        let (m3, _) = cache.get_or_load(&info, false).unwrap();
        assert_eq!(
            m3.len(),
            4,
            "older unregistered Coco session must not include proactive events after a newer active loop started"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
