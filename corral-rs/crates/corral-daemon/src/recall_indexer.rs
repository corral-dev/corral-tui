//! Low-priority background incremental indexer for `corral recall`.
//!
//! Invoked periodically by `corral-daemon` with strict offline and low-overhead bounds:
//! - Default interval: 15 minutes (900s), overridable via `CORRAL_RECALL_INDEX_INTERVAL_SECS`
//! - O(1) `stat()` mtime short-circuit on `search-index.sqlite3` (+ `-wal`): if unchanged since
//!   the last completed pass, skips opening SQLite or loading any embedding model completely
//! - `allow_model_download = false` (never triggers network downloads in the background)
//! - Bounded per pass (`max_sessions`, `max_embed_chunks`) so daemon CPU/IO stays tiny
//! - Respects `CORRAL_DISABLE_RECALL_INDEX=1`

use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::Result;
use corral_core::paths;
use corral_core::recall::{IndexOptions, RecallEngine, RecallIndexReport};

/// Default background recall indexing interval (15 minutes).
pub const DEFAULT_RECALL_INDEX_INTERVAL_SECS: u64 = 900;
/// Minimum allowed interval when overridden via `CORRAL_RECALL_INDEX_INTERVAL_SECS`.
pub const MIN_RECALL_INDEX_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_DAEMON_MAX_SESSIONS_PER_PASS: usize = 32;
pub const DEFAULT_DAEMON_MAX_EMBED_CHUNKS_PER_PASS: usize = 512;

static LAST_COMPLETE_SOURCE_MTIME: Mutex<Option<SystemTime>> = Mutex::new(None);

/// Returns the configured background recall index interval in seconds, honoring
/// `CORRAL_RECALL_INDEX_INTERVAL_SECS` (clamped to at least 60s).
pub fn configured_recall_index_interval_secs() -> u64 {
    paths::corral_env("RECALL_INDEX_INTERVAL_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.max(MIN_RECALL_INDEX_INTERVAL_SECS))
        .unwrap_or(DEFAULT_RECALL_INDEX_INTERVAL_SECS)
}

/// Computes the latest modification timestamp across `db_path` and its `-wal` sidecar.
fn latest_sqlite_mtime(db_path: &Path) -> Option<SystemTime> {
    let main_mt = std::fs::metadata(db_path).ok()?.modified().ok()?;
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_mt = std::fs::metadata(Path::new(&wal_os))
        .ok()
        .and_then(|m| m.modified().ok());
    Some(match wal_mt {
        Some(w) if w > main_mt => w,
        _ => main_mt,
    })
}

/// Runs one bounded, strictly offline incremental recall indexing pass.
///
/// Returns `Ok(None)` when disabled via env, when `search-index.sqlite3` does not exist yet,
/// or when `search-index.sqlite3` (and its `-wal`) has not changed since the last complete pass.
pub fn run_recall_index_pass(
    max_sessions: usize,
    max_embed_chunks: usize,
) -> Result<Option<RecallIndexReport>> {
    if paths::corral_env_disabled("RECALL_INDEX") {
        return Ok(None);
    }
    let source_db = paths::search_index_db_path();
    let Some(source_mtime) = latest_sqlite_mtime(&source_db) else {
        return Ok(None);
    };

    // O(1) stat() short-circuit: skip opening SQLite or loading the embedding model if nothing changed.
    if paths::agent_search_db_path().is_file() {
        if let Ok(guard) = LAST_COMPLETE_SOURCE_MTIME.lock() {
            if *guard == Some(source_mtime) {
                return Ok(None);
            }
        }
    }

    let engine = RecallEngine::default_engine();
    let opts = IndexOptions {
        with_vectors: true,
        allow_model_download: false,
        force_rebuild: false,
        max_sessions: Some(max_sessions),
        max_embed_chunks: Some(max_embed_chunks),
    };
    let report = engine.index_incremental(&opts)?;

    // Only advance the mtime watermark when we did not hit a per-pass backlog cap.
    let hit_cap =
        report.indexed_sessions >= max_sessions || report.embedded_chunks >= max_embed_chunks;
    if !hit_cap {
        if let Ok(mut guard) = LAST_COMPLETE_SOURCE_MTIME.lock() {
            *guard = Some(source_mtime);
        }
    }

    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_sqlite_mtime_picks_newer_wal() {
        let dir =
            std::env::temp_dir().join(format!("corral-recall-mtime-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("search-index.sqlite3");
        let wal = dir.join("search-index.sqlite3-wal");
        std::fs::write(&db, b"db").unwrap();
        let t1 = latest_sqlite_mtime(&db).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&wal, b"wal").unwrap();
        let t2 = latest_sqlite_mtime(&db).unwrap();
        assert!(t2 >= t1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_interval_is_fifteen_minutes() {
        assert_eq!(DEFAULT_RECALL_INDEX_INTERVAL_SECS, 900);
    }
}
