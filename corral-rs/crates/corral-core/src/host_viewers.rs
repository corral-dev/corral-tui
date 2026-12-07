//! Shared multi-client viewport arbitration registry (`~/.cache/corral/host-viewers.sqlite3`).
//!
//! Implements the Corral multi-viewer sizing contract (2026-10-12):
//! - Multiple clients (local TUI, Mac app, iOS app) can view the same hosted tmux pane.
//! - The **most recently used / activated** live viewer wins (`used_at` epoch seconds).
//! - Ties break by wider (`width`), then taller (`height`).
//! - Background lease renewals update `updated_at` with `used_at = 0.0` (SQLite
//!   `MAX(host_viewers.used_at, excluded.used_at)` preserves prior `used_at` without stealing focus).
//! - Viewers below `MIN_HOST_WIDTH x MIN_HOST_HEIGHT` (40x10) withdraw their claim.
//! - Detaching or disconnecting releases the viewer row and returns the next winning size
//!   so remaining live clients immediately reclaim the pane.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection};

pub const MIN_HOST_WIDTH: u16 = 40;
pub const MIN_HOST_HEIGHT: u16 = 10;
pub const VIEWER_TTL_SECS: f64 = 30.0;

/// Returns the default shared host-viewers SQLite database path.
pub fn default_db_path() -> PathBuf {
    crate::paths::cache_dir().join("host-viewers.sqlite3")
}

/// Monotonic clock in seconds matching POSIX / Python `time.monotonic()`.
pub fn monotonic_seconds() -> f64 {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: valid pointer to stack-allocated timespec.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        if rc == 0 {
            return (ts.tv_sec as f64) + (ts.tv_nsec as f64) * 1e-9;
        }
        crate::attention::now_unix_f64()
    }
    #[cfg(not(unix))]
    {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_secs_f64()
    }
}

fn pid_is_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` only checks process existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM means the process exists (owned by another user); ESRCH means dead.
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(handle: *mut std::ffi::c_void, code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if h.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            let _ = CloseHandle(h);
            ok && code == STILL_ACTIVE
        }
    }
}

struct CachedConn {
    path: PathBuf,
    conn: Connection,
}

static CONN: OnceLock<Mutex<Option<CachedConn>>> = OnceLock::new();

fn open_conn(db_path: &Path) -> Option<Connection> {
    if let Some(parent) = db_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(db_path).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    let _ = conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA wal_autocheckpoint=200;
         CREATE TABLE IF NOT EXISTS host_viewers (
             session_name TEXT NOT NULL,
             viewer_id TEXT NOT NULL,
             width INTEGER NOT NULL,
             height INTEGER NOT NULL,
             pid INTEGER NOT NULL,
             updated_at REAL NOT NULL,
             used_at REAL NOT NULL DEFAULT 0,
             PRIMARY KEY (session_name, viewer_id)
         );",
    );
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Some(conn)
}

fn with_conn<T>(
    db_path: &Path,
    create_if_missing: bool,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Option<T> {
    if !create_if_missing && !db_path.exists() {
        return None;
    }
    let mutex = CONN.get_or_init(|| Mutex::new(None));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    let needs_open = match guard.as_ref() {
        Some(cached) => cached.path != db_path || !db_path.exists(),
        None => true,
    };
    if needs_open {
        let conn = open_conn(db_path)?;
        *guard = Some(CachedConn {
            path: db_path.to_path_buf(),
            conn,
        });
    }
    let res = f(&guard.as_ref().unwrap().conn);
    match res {
        Ok(v) => Some(v),
        Err(_) => {
            *guard = None;
            None
        }
    }
}

fn prune_and_select_winner(
    conn: &Connection,
    session_name: &str,
    now_mono: f64,
) -> rusqlite::Result<Option<(u16, u16)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT viewer_id, width, height, pid, updated_at, used_at
         FROM host_viewers
         WHERE session_name = ?1",
    )?;
    let rows: Vec<(String, i64, i64, i64, f64, f64)> = stmt
        .query_map(params![session_name], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .filter_map(Result::ok)
        .collect();

    let mut stale_ids: Vec<String> = Vec::new();
    let mut winner: Option<(f64, u16, u16)> = None;

    for (vid, w, h, pid, updated_at, used_at) in rows {
        // Stale if expired (> TTL), from a prior boot (updated_at > now_mono + 5s), or dead PID.
        let expired = updated_at > now_mono + 5.0 || (now_mono - updated_at) > VIEWER_TTL_SECS;
        if expired || !pid_is_alive(pid) {
            stale_ids.push(vid);
            continue;
        }
        let wu = w.clamp(i64::from(MIN_HOST_WIDTH), i64::from(u16::MAX)) as u16;
        let hu = h.clamp(i64::from(MIN_HOST_HEIGHT), i64::from(u16::MAX)) as u16;
        let replace = match winner {
            None => true,
            Some((best_used, best_w, best_h)) => {
                used_at > best_used
                    || (used_at == best_used && (wu > best_w || (wu == best_w && hu > best_h)))
            }
        };
        if replace {
            winner = Some((used_at, wu, hu));
        }
    }

    if !stale_ids.is_empty() {
        let mut del = conn.prepare_cached(
            "DELETE FROM host_viewers WHERE session_name = ?1 AND viewer_id = ?2",
        )?;
        for vid in stale_ids {
            let _ = del.execute(params![session_name, vid]);
        }
    }

    Ok(winner.map(|(_, w, h)| (w, h)))
}

/// Records or renews a viewer's viewport claim and returns the arbitrated winning size
/// `(width, height)` for `session_name`.
pub fn record_viewer_at(
    db_path: &Path,
    session_name: &str,
    viewer_id: &str,
    width: u16,
    height: u16,
    pid: u32,
    bump_used_at: bool,
) -> Option<(u16, u16)> {
    if session_name.is_empty() || viewer_id.is_empty() {
        return None;
    }
    let now_mono = monotonic_seconds();
    if width < MIN_HOST_WIDTH || height < MIN_HOST_HEIGHT {
        return with_conn(db_path, false, |conn| {
            conn.prepare_cached(
                "DELETE FROM host_viewers WHERE session_name = ?1 AND viewer_id = ?2",
            )?
            .execute(params![session_name, viewer_id])?;
            prune_and_select_winner(conn, session_name, now_mono)
        })
        .flatten();
    }
    let used_at = if bump_used_at {
        crate::attention::now_unix_f64()
    } else {
        0.0
    };
    with_conn(db_path, true, |conn| {
        conn.prepare_cached(
            "INSERT INTO host_viewers(session_name, viewer_id, width, height, pid, updated_at, used_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(session_name, viewer_id) DO UPDATE SET
                 width = excluded.width,
                 height = excluded.height,
                 pid = excluded.pid,
                 updated_at = excluded.updated_at,
                 used_at = MAX(host_viewers.used_at, excluded.used_at)",
        )?
        .execute(params![
            session_name,
            viewer_id,
            i64::from(width),
            i64::from(height),
            i64::from(pid),
            now_mono,
            used_at
        ])?;
        prune_and_select_winner(conn, session_name, now_mono)
    })
    .flatten()
}

/// Releases a single `(session_name, viewer_id)` claim and returns the new winning
/// size among any remaining live viewers (so the remaining viewer can reclaim immediately).
pub fn release_viewer_at(
    db_path: &Path,
    session_name: &str,
    viewer_id: &str,
) -> Option<(u16, u16)> {
    if session_name.is_empty() || viewer_id.is_empty() {
        return None;
    }
    let now_mono = monotonic_seconds();
    with_conn(db_path, false, |conn| {
        conn.prepare_cached("DELETE FROM host_viewers WHERE session_name = ?1 AND viewer_id = ?2")?
            .execute(params![session_name, viewer_id])?;
        prune_and_select_winner(conn, session_name, now_mono)
    })
    .flatten()
}

/// Releases all claims owned by `viewer_id` across all sessions and returns
/// `(session_name, winning_size)` for every session that still has another live viewer.
pub fn release_all_for_viewer_at(db_path: &Path, viewer_id: &str) -> Vec<(String, (u16, u16))> {
    if viewer_id.is_empty() {
        return Vec::new();
    }
    let now_mono = monotonic_seconds();
    with_conn(db_path, false, |conn| {
        let sessions: Vec<String> = conn
            .prepare_cached("SELECT DISTINCT session_name FROM host_viewers WHERE viewer_id = ?1")?
            .query_map(params![viewer_id], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        conn.prepare_cached("DELETE FROM host_viewers WHERE viewer_id = ?1")?
            .execute(params![viewer_id])?;
        let mut out = Vec::new();
        for s in sessions {
            if let Some(size) = prune_and_select_winner(conn, &s, now_mono)? {
                out.push((s, size));
            }
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// Releases all claims owned by `pid` (used on process exit/panic) and returns
/// `(session_name, winning_size)` for every session that still has another live viewer.
pub fn release_all_for_pid_at(db_path: &Path, pid: u32) -> Vec<(String, (u16, u16))> {
    let now_mono = monotonic_seconds();
    with_conn(db_path, false, |conn| {
        let sessions: Vec<String> = conn
            .prepare_cached("SELECT DISTINCT session_name FROM host_viewers WHERE pid = ?1")?
            .query_map(params![i64::from(pid)], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        conn.prepare_cached("DELETE FROM host_viewers WHERE pid = ?1")?
            .execute(params![i64::from(pid)])?;
        let mut out = Vec::new();
        for s in sessions {
            if let Some(size) = prune_and_select_winner(conn, &s, now_mono)? {
                out.push((s, size));
            }
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// Queries the current arbitrated winning size for `session_name` after pruning stale/dead rows.
pub fn desired_host_size_at(db_path: &Path, session_name: &str) -> Option<(u16, u16)> {
    if session_name.is_empty() {
        return None;
    }
    let now_mono = monotonic_seconds();
    with_conn(db_path, false, |conn| {
        prune_and_select_winner(conn, session_name, now_mono)
    })
    .flatten()
}

pub fn record_viewer(
    session_name: &str,
    viewer_id: &str,
    width: u16,
    height: u16,
    pid: u32,
    bump_used_at: bool,
) -> Option<(u16, u16)> {
    record_viewer_at(
        &default_db_path(),
        session_name,
        viewer_id,
        width,
        height,
        pid,
        bump_used_at,
    )
}

pub fn release_viewer(session_name: &str, viewer_id: &str) -> Option<(u16, u16)> {
    release_viewer_at(&default_db_path(), session_name, viewer_id)
}

pub fn release_all_for_viewer(viewer_id: &str) -> Vec<(String, (u16, u16))> {
    release_all_for_viewer_at(&default_db_path(), viewer_id)
}

pub fn release_all_for_pid(pid: u32) -> Vec<(String, (u16, u16))> {
    release_all_for_pid_at(&default_db_path(), pid)
}

pub fn desired_host_size(session_name: &str) -> Option<(u16, u16)> {
    desired_host_size_at(&default_db_path(), session_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("corral-core-hv-{name}-{nanos}.sqlite3"))
    }

    #[test]
    fn latest_used_at_wins_and_background_renewal_never_steals() {
        let db = temp_db("latest-wins");
        let pid = std::process::id();
        let pane = "corral-pi-0866f01d";

        // 1. Desktop TUI opens pane at 140x48 (active)
        let w1 = record_viewer_at(&db, pane, "desktop:tui:1", 140, 48, pid, true);
        assert_eq!(w1, Some((140, 48)));

        std::thread::sleep(std::time::Duration::from_millis(5));

        // 2. Mac app opens same pane at 84x40 (active) -> Mac app wins
        let w2 = record_viewer_at(&db, pane, "remote:mac1", 84, 40, pid, true);
        assert_eq!(w2, Some((84, 40)));

        // 3. Desktop TUI background renewal (bump_used_at = false) MUST NOT steal size!
        let w3 = record_viewer_at(&db, pane, "desktop:tui:1", 140, 48, pid, false);
        assert_eq!(w3, Some((84, 40)));

        std::thread::sleep(std::time::Duration::from_millis(5));

        // 4. User clicks back into Desktop TUI (bump_used_at = true) -> Desktop TUI reclaims!
        let w4 = record_viewer_at(&db, pane, "desktop:tui:1", 140, 48, pid, true);
        assert_eq!(w4, Some((140, 48)));

        // 5. Desktop TUI closes -> Mac app automatically becomes winner again!
        let w5 = release_viewer_at(&db, pane, "desktop:tui:1");
        assert_eq!(w5, Some((84, 40)));

        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn below_min_size_withdraws_claim_and_dead_pid_pruned() {
        let db = temp_db("min-and-dead");
        let pid = std::process::id();
        let pane = "corral-pi-deadtest";

        // Insert a dead PID row directly with a huge future used_at.
        let _ = record_viewer_at(&db, pane, "desktop:alive", 120, 40, pid, true);
        with_conn(&db, true, |conn| {
            conn.execute(
                "INSERT INTO host_viewers(session_name, viewer_id, width, height, pid, updated_at, used_at)
                 VALUES(?1, 'desktop:dead', 200, 60, 99999999, ?2, 9999999999.0)",
                params![pane, monotonic_seconds()],
            )
        });
        assert_eq!(desired_host_size_at(&db, pane), Some((120, 40)));

        // Below-min claim withdraws viewer's own row.
        let after = record_viewer_at(&db, pane, "desktop:alive", 20, 8, pid, true);
        assert_eq!(after, None);

        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn release_all_for_viewer_hands_back_remaining_sessions() {
        let db = temp_db("release-all-viewer");
        let pid = std::process::id();
        let _ = record_viewer_at(&db, "corral-pi-1", "desktop:tui", 130, 45, pid, true);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let _ = record_viewer_at(&db, "corral-pi-1", "remote:ch1", 80, 30, pid, true);
        assert_eq!(desired_host_size_at(&db, "corral-pi-1"), Some((80, 30)));

        let handbacks = release_all_for_viewer_at(&db, "remote:ch1");
        assert_eq!(handbacks, vec![("corral-pi-1".to_string(), (130, 45))]);
        let _ = std::fs::remove_file(db);
    }
}
