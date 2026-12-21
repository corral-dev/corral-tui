//! Schema-compatible `sidebar-layout.sqlite3` store shared across `corral-tui-rs`,
//! `corral-remote` (`layout.*` RPCs), Apple desktop clients, and legacy Python Corral.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::paths::cache_dir;

const LAYOUT_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS layout_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS split_group (
    group_id TEXT PRIMARY KEY,
    project_cwd TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL DEFAULT '',
    focus_key TEXT,
    collapsed INTEGER NOT NULL DEFAULT 0,
    updated_at REAL NOT NULL DEFAULT 0,
    pinned_at REAL
);
CREATE TABLE IF NOT EXISTS split_group_member (
    group_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    session_key TEXT NOT NULL,
    PRIMARY KEY(group_id, position)
);
CREATE TABLE IF NOT EXISTS pinned_session (
    session_key TEXT PRIMARY KEY,
    pinned_at REAL NOT NULL
);
INSERT OR IGNORE INTO layout_meta(key, value) VALUES('revision', '0');
"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SplitGroupRecord {
    pub group_id: String,
    pub project_cwd: String,
    pub focus_key: Option<String>,
    pub collapsed: bool,
    pub pinned_at: Option<f64>,
    pub members: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub revision: i64,
    pub pinned_sessions: HashMap<String, f64>,
    pub groups: Vec<SplitGroupRecord>,
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Clone, Debug)]
pub struct LayoutStore {
    pub path: PathBuf,
}

type LayoutFileSig = (u128, u64, u64);
type LayoutWalSig = (LayoutFileSig, Option<LayoutFileSig>);

static LAYOUT_SNAPSHOT_CACHE: OnceLock<Mutex<HashMap<PathBuf, (LayoutWalSig, LayoutSnapshot)>>> =
    OnceLock::new();

fn layout_file_sig(path: &Path) -> Option<LayoutFileSig> {
    let m = std::fs::metadata(path).ok()?;
    let mtime_nanos = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        m.ino()
    };
    #[cfg(not(unix))]
    let ino = 0;
    Some((mtime_nanos, m.len(), ino))
}

fn layout_wal_sig(db_path: &Path) -> Option<LayoutWalSig> {
    let db_sig = layout_file_sig(db_path)?;
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    Some((db_sig, layout_file_sig(Path::new(&wal_os))))
}

impl LayoutStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_store() -> Self {
        Self::new(cache_dir().join("sidebar-layout.sqlite3"))
    }

    fn open_rw(&self) -> Result<Connection> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed creating dir {}", parent.display()))?;
        }
        let mut last_err = None;
        for attempt in 0..8u32 {
            let conn = Connection::open(&self.path)
                .with_context(|| format!("failed opening layout db {}", self.path.display()))?;
            conn.busy_timeout(Duration::from_millis(3000))?;
            let mode: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .unwrap_or_default();
            let init_res = (|| -> rusqlite::Result<()> {
                if !mode.eq_ignore_ascii_case("wal") {
                    let _: String = conn.query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))?;
                }
                conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
                // Check the last table created by LAYOUT_SCHEMA_SQL; create all tables atomically
                // inside BEGIN IMMEDIATE so concurrent openers never see half-initialized schema.
                let has_schema: bool = conn
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='pinned_session'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if !has_schema {
                    conn.execute_batch("BEGIN IMMEDIATE;")?;
                    let res = conn.execute_batch(LAYOUT_SCHEMA_SQL);
                    if res.is_ok() {
                        conn.execute_batch("COMMIT;")?;
                    } else {
                        let _ = conn.execute_batch("ROLLBACK;");
                        res?;
                    }
                }
                Ok(())
            })();
            match init_res {
                Ok(()) => {
                    self.invalidate_cache();
                    return Ok(conn);
                }
                Err(err) => {
                    let is_busy = matches!(
                        err.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    );
                    last_err = Some(err);
                    if !is_busy || attempt == 7 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(15 * u64::from(attempt + 1)));
                }
            }
        }
        Err(anyhow::anyhow!(
            "failed initializing layout db {}: {}",
            self.path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".into())
        ))
    }

    fn invalidate_cache(&self) {
        if let Some(cache) = LAYOUT_SNAPSHOT_CACHE.get() {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&self.path);
        }
    }

    fn bump_revision(conn: &Connection) -> i64 {
        let cur = conn
            .query_row(
                "SELECT value FROM layout_meta WHERE key = 'revision'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let next = cur + 1;
        let _ = conn.execute(
            "INSERT INTO layout_meta(key, value) VALUES('revision', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![next.to_string()],
        );
        next
    }

    /// Fast single-row indexed lookup of `layout_meta.revision` without scanning all
    /// split groups and members.
    pub fn read_revision(&self) -> i64 {
        let Ok(conn) = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            return 0;
        };
        let _ = conn.busy_timeout(Duration::from_millis(500));
        conn.query_row(
            "SELECT value FROM layout_meta WHERE key = 'revision'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
    }

    /// Reads the requested `layout_meta` keys in a single read-only query.
    pub fn read_meta_keys(&self, keys: &[&str]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return out;
        }
        let Ok(conn) = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            return out;
        };
        let _ = conn.busy_timeout(Duration::from_millis(500));
        let placeholders = std::iter::repeat_n("?", keys.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT key, value FROM layout_meta WHERE key IN ({placeholders})");
        if let Ok(mut stmt) = conn.prepare(&sql) {
            let params = rusqlite::params_from_iter(keys.iter().copied());
            if let Ok(rows) = stmt.query_map(params, |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (k, v) in rows.flatten() {
                    out.insert(k, v);
                }
            }
        }
        out
    }

    /// Upserts a single `layout_meta` key/value pair under WAL mode with `busy_timeout`.
    pub fn set_meta_key(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.open_rw()?;
        conn.execute(
            "INSERT INTO layout_meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        self.invalidate_cache();
        Ok(())
    }

    /// Reads the current layout snapshot strictly read-only (never creates DB if missing).
    pub fn read_snapshot(&self) -> LayoutSnapshot {
        let Some(sig) = layout_wal_sig(&self.path) else {
            return LayoutSnapshot::default();
        };
        let cache = LAYOUT_SNAPSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_sig, snap)) = guard.get(&self.path) {
                if *cached_sig == sig {
                    return snap.clone();
                }
            }
        }
        let Ok(conn) = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            return LayoutSnapshot::default();
        };
        let _ = conn.busy_timeout(Duration::from_millis(500));
        let mut snap = LayoutSnapshot {
            revision: conn
                .query_row(
                    "SELECT value FROM layout_meta WHERE key = 'revision'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0),
            ..Default::default()
        };

        if let Ok(mut stmt) = conn.prepare("SELECT session_key, pinned_at FROM pinned_session") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            {
                for (k, ts) in rows.flatten() {
                    snap.pinned_sessions.insert(k, ts);
                }
            }
        }

        let mut members_by_group: HashMap<String, Vec<String>> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT group_id, session_key FROM split_group_member ORDER BY group_id, position ASC",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (gid, sk) in rows.flatten() {
                    members_by_group.entry(gid).or_default().push(sk);
                }
            }
        }

        if let Ok(mut stmt) = conn.prepare(
            "SELECT group_id, project_cwd, focus_key, collapsed, pinned_at FROM split_group",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, Option<f64>>(4)?,
                ))
            }) {
                for (gid, project_cwd, focus_key, collapsed, pinned_at) in rows.flatten() {
                    let members = members_by_group.remove(&gid).unwrap_or_default();
                    if members.len() >= 2 {
                        snap.groups.push(SplitGroupRecord {
                            group_id: gid,
                            project_cwd,
                            focus_key,
                            collapsed,
                            pinned_at,
                            members,
                        });
                    }
                }
            }
        }
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 8 && !guard.contains_key(&self.path) {
            guard.clear();
        }
        guard.insert(self.path.clone(), (sig, snap.clone()));
        snap
    }

    pub fn toggle_pin_session(&self, session_key: &str) -> Result<LayoutSnapshot> {
        let conn = self.open_rw()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM pinned_session WHERE session_key = ?1",
                params![session_key],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if exists {
            conn.execute(
                "DELETE FROM pinned_session WHERE session_key = ?1",
                params![session_key],
            )?;
        } else {
            conn.execute(
                "INSERT INTO pinned_session(session_key, pinned_at) VALUES(?1, ?2)",
                params![session_key, now_epoch()],
            )?;
        }
        Self::bump_revision(&conn);
        conn.execute_batch("COMMIT;")?;
        Ok(self.read_snapshot())
    }

    pub fn toggle_pin_group(&self, group_id: &str) -> Result<LayoutSnapshot> {
        let conn = self.open_rw()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let cur_pin: Option<f64> = conn
            .query_row(
                "SELECT pinned_at FROM split_group WHERE group_id = ?1",
                params![group_id],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let changed = if cur_pin.is_some() {
            conn.execute(
                "UPDATE split_group SET pinned_at = NULL WHERE group_id = ?1",
                params![group_id],
            )?
        } else {
            conn.execute(
                "UPDATE split_group SET pinned_at = ?1 WHERE group_id = ?2",
                params![now_epoch(), group_id],
            )?
        };
        if changed > 0 {
            Self::bump_revision(&conn);
        }
        conn.execute_batch("COMMIT;")?;
        Ok(self.read_snapshot())
    }

    pub fn set_group_collapsed(&self, group_id: &str, collapsed: bool) -> Result<LayoutSnapshot> {
        let conn = self.open_rw()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let changed = conn.execute(
            "UPDATE split_group SET collapsed = ?1 WHERE group_id = ?2",
            params![i64::from(collapsed), group_id],
        )?;
        if changed > 0 {
            Self::bump_revision(&conn);
        }
        conn.execute_batch("COMMIT;")?;
        Ok(self.read_snapshot())
    }

    pub fn set_split_group(
        &self,
        project_cwd: &str,
        member_keys: &[String],
        focus_key: Option<&str>,
    ) -> Result<LayoutSnapshot> {
        if member_keys.len() < 2 {
            return Ok(self.read_snapshot());
        }
        let conn = self.open_rw()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut existing_gid: Option<String> = None;
        for mk in member_keys {
            if let Ok(gid) = conn.query_row(
                "SELECT group_id FROM split_group_member WHERE session_key = ?1 LIMIT 1",
                params![mk],
                |r| r.get::<_, String>(0),
            ) {
                existing_gid = Some(gid);
                break;
            }
        }
        let gid = existing_gid.unwrap_or_else(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("grp-{:x}", nanos & 0xffff_ffff_ffff)
        });
        conn.execute(
            "INSERT INTO split_group(group_id, project_cwd, name, focus_key, collapsed, updated_at)
             VALUES(?1, ?2, '', ?3, 0, ?4)
             ON CONFLICT(group_id) DO UPDATE SET
                 project_cwd = CASE WHEN excluded.project_cwd != '' THEN excluded.project_cwd ELSE split_group.project_cwd END,
                 focus_key = excluded.focus_key,
                 updated_at = excluded.updated_at",
            params![gid, project_cwd, focus_key, now_epoch()],
        )?;
        conn.execute(
            "DELETE FROM split_group_member WHERE group_id = ?1",
            params![gid],
        )?;
        for (pos, mk) in member_keys.iter().enumerate() {
            conn.execute(
                "DELETE FROM split_group_member WHERE session_key = ?1",
                params![mk],
            )?;
            conn.execute(
                "INSERT INTO split_group_member(group_id, position, session_key) VALUES(?1, ?2, ?3)",
                params![gid, pos as i64, mk],
            )?;
        }
        Self::bump_revision(&conn);
        conn.execute_batch("COMMIT;")?;
        Ok(self.read_snapshot())
    }

    pub fn remove_session(&self, session_key: &str) -> Result<LayoutSnapshot> {
        let conn = self.open_rw()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let gid: Option<String> = conn
            .query_row(
                "SELECT group_id FROM split_group_member WHERE session_key = ?1 LIMIT 1",
                params![session_key],
                |r| r.get::<_, String>(0),
            )
            .ok();
        if let Some(gid) = gid {
            conn.execute(
                "DELETE FROM split_group_member WHERE group_id = ?1 AND session_key = ?2",
                params![gid, session_key],
            )?;
            let remaining: Vec<String> = conn
                .prepare("SELECT session_key FROM split_group_member WHERE group_id = ?1 ORDER BY position ASC")
                .ok()
                .and_then(|mut s| {
                    s.query_map(params![gid], |r| r.get::<_, String>(0))
                        .ok()
                        .map(|it| it.flatten().collect())
                })
                .unwrap_or_default();
            if remaining.len() < 2 {
                conn.execute(
                    "DELETE FROM split_group_member WHERE group_id = ?1",
                    params![gid],
                )?;
                conn.execute("DELETE FROM split_group WHERE group_id = ?1", params![gid])?;
            } else {
                let fallback_focus = remaining.first().cloned();
                conn.execute(
                    "UPDATE split_group SET focus_key = ?1 WHERE group_id = ?2 AND focus_key = ?3",
                    params![fallback_focus, gid, session_key],
                )?;
            }
            Self::bump_revision(&conn);
        }
        conn.execute_batch("COMMIT;")?;
        Ok(self.read_snapshot())
    }

    /// Promotes a provisional session key to its canonical key across split groups,
    /// focus pointers, pins, and `last_focus_key`. Returns `Ok(true)` if any row changed.
    pub fn migrate_session_key(&self, old_key: &str, new_key: &str) -> Result<bool> {
        if old_key.is_empty() || new_key.is_empty() || old_key == new_key || !self.path.exists() {
            return Ok(false);
        }
        // Fast read-only probe so daemon ticks avoid opening a write transaction on no-ops.
        if let Ok(ro) = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            let _ = ro.busy_timeout(Duration::from_millis(500));
            let has_ref: bool = ro
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM split_group_member WHERE session_key = ?1
                        UNION ALL
                        SELECT 1 FROM split_group WHERE focus_key = ?1
                        UNION ALL
                        SELECT 1 FROM pinned_session WHERE session_key = ?1
                        UNION ALL
                        SELECT 1 FROM layout_meta WHERE key = 'last_focus_key' AND value = ?1
                    )",
                    params![old_key],
                    |r| r.get::<_, i64>(0),
                )
                .map(|v| v != 0)
                .unwrap_or(false);
            if !has_ref {
                return Ok(false);
            }
        }

        let conn = self.open_rw()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut changed = false;

        let old_groups: Vec<String> = conn
            .prepare("SELECT DISTINCT group_id FROM split_group_member WHERE session_key = ?1")
            .ok()
            .and_then(|mut s| {
                s.query_map(params![old_key], |r| r.get::<_, String>(0))
                    .ok()
                    .map(|it| it.flatten().collect())
            })
            .unwrap_or_default();

        let new_existing_group: Option<String> = conn
            .query_row(
                "SELECT group_id FROM split_group_member WHERE session_key = ?1 LIMIT 1",
                params![new_key],
                |r| r.get::<_, String>(0),
            )
            .ok();

        for gid in old_groups {
            let members: Vec<String> = conn
                .prepare(
                    "SELECT session_key FROM split_group_member WHERE group_id = ?1 ORDER BY position ASC",
                )
                .ok()
                .and_then(|mut s| {
                    s.query_map(params![gid], |r| r.get::<_, String>(0))
                        .ok()
                        .map(|it| it.flatten().collect())
                })
                .unwrap_or_default();

            let new_lives_elsewhere = new_existing_group
                .as_deref()
                .is_some_and(|other| other != gid.as_str());

            let mut updated: Vec<String> = Vec::with_capacity(members.len());
            for m in members {
                let candidate = if m == old_key {
                    if new_lives_elsewhere {
                        continue;
                    }
                    new_key.to_string()
                } else {
                    m
                };
                if !updated.contains(&candidate) {
                    updated.push(candidate);
                }
            }

            conn.execute(
                "DELETE FROM split_group_member WHERE group_id = ?1",
                params![gid],
            )?;
            if updated.len() < 2 {
                conn.execute("DELETE FROM split_group WHERE group_id = ?1", params![gid])?;
            } else {
                for (pos, mk) in updated.iter().enumerate() {
                    conn.execute(
                        "INSERT INTO split_group_member(group_id, position, session_key) VALUES(?1, ?2, ?3)",
                        params![gid, pos as i64, mk],
                    )?;
                }
                let next_focus = if new_lives_elsewhere {
                    updated.first().map(String::as_str)
                } else {
                    Some(new_key)
                };
                conn.execute(
                    "UPDATE split_group SET focus_key = ?1, updated_at = ?2 WHERE group_id = ?3 AND focus_key = ?4",
                    params![next_focus, now_epoch(), gid, old_key],
                )?;
            }
            changed = true;
        }

        let focus_rows = conn.execute(
            "UPDATE split_group SET focus_key = ?1 WHERE focus_key = ?2",
            params![new_key, old_key],
        )?;
        if focus_rows > 0 {
            changed = true;
        }

        if let Ok(pinned_at) = conn.query_row(
            "SELECT pinned_at FROM pinned_session WHERE session_key = ?1",
            params![old_key],
            |r| r.get::<_, f64>(0),
        ) {
            conn.execute(
                "INSERT INTO pinned_session(session_key, pinned_at) VALUES(?1, ?2)
                 ON CONFLICT(session_key) DO UPDATE SET pinned_at = MIN(pinned_session.pinned_at, excluded.pinned_at)",
                params![new_key, pinned_at],
            )?;
            conn.execute(
                "DELETE FROM pinned_session WHERE session_key = ?1",
                params![old_key],
            )?;
            changed = true;
        }

        let meta_rows = conn.execute(
            "UPDATE layout_meta SET value = ?1 WHERE key = 'last_focus_key' AND value = ?2",
            params![new_key, old_key],
        )?;
        if meta_rows > 0 {
            changed = true;
        }

        if changed {
            Self::bump_revision(&conn);
        }
        conn.execute_batch("COMMIT;")?;
        Ok(changed)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_store_pin_group_and_revision_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-layout-test-{nanos}.sqlite3"));
        let store = LayoutStore::new(path.clone());

        assert_eq!(store.read_snapshot().revision, 0);
        let s1 = store.toggle_pin_session("codex:a").unwrap();
        assert_eq!(s1.revision, 1);
        assert!(s1.pinned_sessions.contains_key("codex:a"));

        let s2 = store
            .set_split_group(
                "/tmp/proj",
                &["codex:a".into(), "claude:b".into()],
                Some("codex:a"),
            )
            .unwrap();
        assert_eq!(s2.revision, 2);
        assert_eq!(s2.groups.len(), 1);
        let gid = s2.groups[0].group_id.clone();

        let s3 = store.set_group_collapsed(&gid, true).unwrap();
        assert!(s3.groups[0].collapsed);

        let s4 = store.remove_session("claude:b").unwrap();
        assert!(s4.groups.is_empty());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn layout_store_migrates_provisional_key_in_groups_pins_and_focus() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-layout-migrate-test-{nanos}.sqlite3"));
        let store = LayoutStore::new(path.clone());

        // No-op before DB exists should not create or bump revision.
        assert!(!store
            .migrate_session_key("antigravity:b84a0c20", "antigravity:e55cc566")
            .unwrap());

        store
            .set_split_group(
                "/tmp/corral",
                &["pi:802a3c0f".into(), "antigravity:b84a0c20".into()],
                Some("antigravity:b84a0c20"),
            )
            .unwrap();
        store.toggle_pin_session("antigravity:b84a0c20").unwrap();
        let rev_before = store.read_snapshot().revision;

        // Unrelated key migration must be a no-op without bumping revision.
        assert!(!store
            .migrate_session_key("antigravity:other", "antigravity:canon")
            .unwrap());
        assert_eq!(store.read_snapshot().revision, rev_before);

        // Real provisional -> canonical promotion rewrites member, focus, and pin atomically.
        assert!(store
            .migrate_session_key(
                "antigravity:b84a0c20",
                "antigravity:e55cc566-df59-47bc-9c3d-6efb6587d343"
            )
            .unwrap());

        let snap = store.read_snapshot();
        assert_eq!(snap.revision, rev_before + 1);
        assert_eq!(snap.groups.len(), 1);
        assert_eq!(
            snap.groups[0].members,
            vec![
                "pi:802a3c0f".to_string(),
                "antigravity:e55cc566-df59-47bc-9c3d-6efb6587d343".to_string()
            ]
        );
        assert_eq!(
            snap.groups[0].focus_key.as_deref(),
            Some("antigravity:e55cc566-df59-47bc-9c3d-6efb6587d343")
        );
        assert!(!snap.pinned_sessions.contains_key("antigravity:b84a0c20"));
        assert!(snap
            .pinned_sessions
            .contains_key("antigravity:e55cc566-df59-47bc-9c3d-6efb6587d343"));

        // Second call is idempotent no-op.
        assert!(!store
            .migrate_session_key(
                "antigravity:b84a0c20",
                "antigravity:e55cc566-df59-47bc-9c3d-6efb6587d343"
            )
            .unwrap());
        assert_eq!(store.read_snapshot().revision, rev_before + 1);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn layout_store_meta_helpers_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-layout-meta-test-{nanos}.sqlite3"));
        let store = LayoutStore::new(path.clone());

        assert_eq!(store.read_revision(), 0);
        assert!(store.read_meta_keys(&["sidebar_width"]).is_empty());

        store.set_meta_key("sidebar_width", "44").unwrap();
        store.set_meta_key("smart_list_enabled", "0").unwrap();
        let meta = store.read_meta_keys(&["sidebar_width", "smart_list_enabled", "missing"]);
        assert_eq!(meta.get("sidebar_width").map(String::as_str), Some("44"));
        assert_eq!(
            meta.get("smart_list_enabled").map(String::as_str),
            Some("0")
        );
        assert!(!meta.contains_key("missing"));

        let s1 = store.toggle_pin_session("codex:meta").unwrap();
        assert_eq!(store.read_revision(), s1.revision);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn set_meta_key_revision_invalidates_snapshot_cache() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-layout-cache-test-{nanos}.sqlite3"));
        let store = LayoutStore::new(path.clone());
        let s1 = store.toggle_pin_session("codex:cache").unwrap();
        assert_eq!(store.read_snapshot().revision, s1.revision);

        store.set_meta_key("revision", "99").unwrap();
        assert_eq!(store.read_snapshot().revision, 99);

        let _ = std::fs::remove_file(path);
    }
}
