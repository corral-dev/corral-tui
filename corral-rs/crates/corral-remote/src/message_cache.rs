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
use std::time::UNIX_EPOCH;

use serde_json::Value;
use seshkit_core::models::SessionInfo;

use crate::rpc_helpers::load_session_rich_messages;

const DEFAULT_CAPACITY: usize = 64;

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
    }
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
}

struct LruInner {
    capacity: usize,
    entries: HashMap<CacheKey, CacheEntry>,
    order: VecDeque<CacheKey>,
    info_index: HashMap<String, SessionInfo>,
}

impl LruInner {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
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

    fn insert(&mut self, key: CacheKey, entry: CacheEntry) {
        if self.entries.contains_key(&key) {
            self.entries.insert(key.clone(), entry);
            self.touch(&key);
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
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

impl MessageCache {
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
        let opts = seshkit_core::parsers::ScanOptions {
            limit: 500,
            include_missing_cwd: true,
            home: corral_core::paths::home_dir(),
        };
        let info = seshkit_core::commands::resolve_ref(key, &opts)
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
        let fp = fingerprint_for_path(Path::new(&info.path));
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
        let (msgs, revision) = load_session_rich_messages(info, include_tool_bodies)?;
        let arc_msgs = Arc::new(msgs);

        if fp.exists {
            if let Ok(mut guard) = self.inner.lock() {
                guard.insert(
                    ckey,
                    CacheEntry {
                        path: info.path.clone(),
                        fingerprint: fp,
                        messages: Arc::clone(&arc_msgs),
                        revision: revision.clone(),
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
                guard.entries.remove(&k);
                if let Some(pos) = guard.order.iter().position(|x| x == &k) {
                    guard.order.remove(pos);
                }
            }
            guard.info_index.remove(session_key);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.entries.clear();
            guard.order.clear();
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
}
