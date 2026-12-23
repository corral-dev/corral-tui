//! Unified Cursor and OpenCode session cloning / fork helpers shared across
//! `corral-tui` and `corral-remote`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static UUID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when the given `opencode` executable supports native `--fork`.
pub fn opencode_supports_fork(exe: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(&cached) = guard.get(exe) {
            return cached;
        }
    }
    let mut cmd = std::process::Command::new(exe);
    crate::shell_env::apply_to_command(&mut cmd);
    let supported = cmd.arg("--help").output().is_ok_and(|out| {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let head = combined.split("SUBCOMMANDS").next().unwrap_or(&combined);
        head.contains("--fork")
    });
    if let Ok(mut guard) = cache.lock() {
        if guard.len() < 16 {
            guard.insert(exe.to_string(), supported);
        }
    }
    supported
}

/// Strips any known fork/copy suffix and appends `suffix` (e.g. `" (fork)"` or `" (copy)"`).
pub fn normalize_fork_title_with_suffix(raw: &str, suffix: &str) -> String {
    let mut base = raw.trim().to_string();
    for known in [" (fork)", " (copy)", "（分叉）", "（副本）"] {
        if let Some(stripped) = base.strip_suffix(known) {
            base = stripped.trim_end().to_string();
        }
    }
    if base.is_empty() {
        format!("Session{suffix}")
    } else {
        format!("{base}{suffix}")
    }
}

/// Strips any known fork/copy suffix and appends `" (fork)"`.
pub fn normalize_fork_title(raw: &str) -> String {
    normalize_fork_title_with_suffix(raw, " (fork)")
}

fn gen_uuid_like() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let pid = std::process::id() as u128;
    let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let mix = nanos
        ^ (pid << 64)
        ^ (seq.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ 0x9e37_79b9_7f4a_7c15_u128;
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        (mix >> 96) as u32,
        ((mix >> 80) & 0xffff) as u16,
        ((mix >> 68) & 0x0fff) as u16,
        ((mix >> 56) & 0x0fff) as u16,
        (mix & 0x0000_ffff_ffff_ffff) as u64
    )
}

fn copy_dir_files(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_p = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_files(&entry.path(), &dst_p)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &dst_p)?;
        }
    }
    Ok(())
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn copy_cursor_aux_files(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            "store.db" | "store.db-wal" | "store.db-shm"
        ) {
            continue;
        }
        let ty = entry.file_type()?;
        let dst_p = dst.join(&name);
        if ty.is_dir() {
            copy_dir_files(&entry.path(), &dst_p)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &dst_p)?;
        }
    }
    Ok(())
}

/// Clones a Cursor chat directory (`store.db` + `meta.json` + auxiliary files)
/// into a sibling UUID directory, cleanly snapshotting `store.db` via SQLite `VACUUM INTO`
/// (safely folding any live WAL pages without mutating the source), rewriting `store.db`'s
/// hex-encoded `meta` (`agentId`, `name`, `createdAt`), and atomically updating `meta.json`.
pub fn clone_cursor_session_with_suffix(
    source_path: &str,
    source_title: &str,
    title_suffix: &str,
) -> Result<(String, PathBuf), String> {
    let src_p = Path::new(source_path);
    let src_dir = if src_p.is_dir() {
        src_p.to_path_buf()
    } else {
        src_p
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "cursor session path has no parent directory".to_string())?
    };
    if !src_dir.is_dir() {
        return Err(format!(
            "cursor chat directory not found: {}",
            src_dir.display()
        ));
    }
    let parent = src_dir
        .parent()
        .ok_or_else(|| "cursor chat dir has no parent".to_string())?;
    let (new_id, dst_dir) = {
        let mut chosen = None;
        for _ in 0..8 {
            let cand_id = gen_uuid_like();
            let cand_dir = parent.join(&cand_id);
            if !cand_dir.exists() {
                chosen = Some((cand_id, cand_dir));
                break;
            }
        }
        chosen.ok_or_else(|| "failed allocating unique cursor clone directory".to_string())?
    };
    if let Err(e) = copy_cursor_aux_files(&src_dir, &dst_dir) {
        let _ = std::fs::remove_dir_all(&dst_dir);
        return Err(format!("failed copying cursor chat files: {e}"));
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let fork_title = normalize_fork_title_with_suffix(source_title, title_suffix);

    let src_db = src_dir.join("store.db");
    let dst_db = dst_dir.join("store.db");
    if src_db.is_file() {
        let db_res = (|| -> Result<(), String> {
            let src_conn = rusqlite::Connection::open_with_flags(
                &src_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| e.to_string())?;
            let _ = src_conn.busy_timeout(Duration::from_secs(5));
            src_conn
                .execute(
                    "VACUUM INTO ?1",
                    rusqlite::params![dst_db.to_string_lossy().as_ref()],
                )
                .map_err(|e| e.to_string())?;
            drop(src_conn);
            let dst_conn = rusqlite::Connection::open(&dst_db).map_err(|e| e.to_string())?;
            if let Ok(hex_val) =
                dst_conn.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| {
                    r.get::<_, String>(0)
                })
            {
                if let Some(decoded) = decode_hex(&hex_val) {
                    if let Ok(mut meta_val) = serde_json::from_slice::<serde_json::Value>(&decoded)
                    {
                        if let Some(obj) = meta_val.as_object_mut() {
                            obj.insert(
                                "agentId".to_string(),
                                serde_json::Value::String(new_id.clone()),
                            );
                            let base_name = obj
                                .get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(source_title);
                            obj.insert(
                                "name".to_string(),
                                serde_json::Value::String(normalize_fork_title_with_suffix(
                                    base_name,
                                    title_suffix,
                                )),
                            );
                            obj.insert("createdAt".to_string(), serde_json::json!(now_ms));
                            let new_bytes =
                                serde_json::to_vec(&meta_val).map_err(|e| e.to_string())?;
                            let new_hex = encode_hex(&new_bytes);
                            dst_conn
                                .execute(
                                    "UPDATE meta SET value = ?1 WHERE key = '0'",
                                    rusqlite::params![new_hex],
                                )
                                .map_err(|e| e.to_string())?;
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = db_res {
            let _ = std::fs::remove_dir_all(&dst_dir);
            return Err(format!("failed cloning cursor store.db: {e}"));
        }
    }

    let meta_path = dst_dir.join("meta.json");
    if meta_path.is_file() {
        let update_res = (|| -> Result<(), String> {
            let raw = std::fs::read_to_string(&meta_path).map_err(|e| e.to_string())?;
            let mut val: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            if let Some(obj) = val.as_object_mut() {
                let cur_title = obj
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&fork_title);
                obj.insert(
                    "title".to_string(),
                    serde_json::Value::String(normalize_fork_title_with_suffix(
                        cur_title,
                        title_suffix,
                    )),
                );
                obj.insert("createdAtMs".to_string(), serde_json::json!(now_ms));
                obj.insert("updatedAtMs".to_string(), serde_json::json!(now_ms));
            }
            let tmp = dst_dir.join("meta.json.fork-tmp");
            std::fs::write(
                &tmp,
                serde_json::to_vec_pretty(&val).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &meta_path).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = update_res {
            let _ = std::fs::remove_dir_all(&dst_dir);
            return Err(format!("failed updating cursor fork meta.json: {e}"));
        }
    }

    let ret_path = if dst_db.is_file() { dst_db } else { dst_dir };
    Ok((new_id, ret_path))
}

/// Clones a Cursor chat directory using the standard `" (fork)"` suffix.
pub fn clone_cursor_session(
    source_path: &str,
    source_title: &str,
) -> Result<(String, PathBuf), String> {
    clone_cursor_session_with_suffix(source_path, source_title, " (fork)")
}

/// Clones an OpenCode session inside `opencode.db` (v1 `session`/`message`/`part` and/or
/// v2 `session_v2`/`session_message`) with a fresh session ID, remapped message `parentID`
/// references, and ` (fork)` title. When `source_title` is empty, reads the existing row title.
pub fn clone_opencode_session(
    db_path: &str,
    source_id: &str,
    source_title: &str,
) -> Result<String, String> {
    let p = Path::new(db_path);
    if !p.is_file() {
        return Err(format!("opencode.db not found: {db_path}"));
    }
    let mut conn = rusqlite::Connection::open(p).map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(Duration::from_secs(5));

    let tables: HashSet<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };

    let new_id = format!("ses_{}", gen_uuid_like().replace('-', ""));
    let fk_suffix: String = new_id.chars().skip(4).take(8).collect();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut cloned_any = false;

    let table_cols = |tx: &rusqlite::Transaction<'_>, tbl: &str| -> Vec<String> {
        let Ok(mut st) = tx.prepare(&format!("PRAGMA table_info({tbl})")) else {
            return Vec::new();
        };
        let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) else {
            return Vec::new();
        };
        rows.flatten().collect()
    };

    for tbl in ["session", "session_v2"] {
        if !tables.contains(tbl) {
            continue;
        }
        let cols = table_cols(&tx, tbl);
        if cols.is_empty() || !cols.iter().any(|c| c == "id") {
            continue;
        }
        let exists: bool = tx
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {tbl} WHERE id = ?1)"),
                rusqlite::params![source_id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !exists {
            continue;
        }
        let resolved_title = if source_title.trim().is_empty() && cols.iter().any(|c| c == "title")
        {
            tx.query_row(
                &format!("SELECT title FROM {tbl} WHERE id = ?1"),
                rusqlite::params![source_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .unwrap_or_default()
        } else {
            source_title.to_string()
        };
        let fork_title = normalize_fork_title(&resolved_title);
        let col_list = cols.join(", ");
        let mut bind_vals: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(source_id.to_string())];
        let mut push_param = |val: rusqlite::types::Value| -> String {
            bind_vals.push(val);
            format!("?{}", bind_vals.len())
        };
        let mut id_param = None;
        let mut title_param = None;
        let mut time_param = None;
        let select_exprs: Vec<String> = cols
            .iter()
            .map(|c| match c.as_str() {
                "id" => id_param
                    .get_or_insert_with(|| push_param(rusqlite::types::Value::Text(new_id.clone())))
                    .clone(),
                "title" => title_param
                    .get_or_insert_with(|| {
                        push_param(rusqlite::types::Value::Text(fork_title.clone()))
                    })
                    .clone(),
                "parent_id" => "NULL".to_string(),
                "time_created" | "time_updated" | "created_at" | "updated_at" => time_param
                    .get_or_insert_with(|| push_param(rusqlite::types::Value::Integer(now_ms)))
                    .clone(),
                other => other.to_string(),
            })
            .collect();
        let sql = format!(
            "INSERT INTO {tbl} ({col_list}) SELECT {} FROM {tbl} WHERE id = ?1",
            select_exprs.join(", ")
        );
        if tx
            .execute(&sql, rusqlite::params_from_iter(bind_vals))
            .is_ok()
        {
            cloned_any = true;
        }
    }

    if !cloned_any {
        return Err(format!(
            "opencode session '{source_id}' not found in database"
        ));
    }

    if tables.contains("session_message") {
        let cols = table_cols(&tx, "session_message");
        if cols.iter().any(|c| c == "id") && cols.iter().any(|c| c == "session_id") {
            let col_list = cols.join(", ");
            let select_exprs: Vec<String> = cols
                .iter()
                .map(|c| match c.as_str() {
                    "id" => "id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO session_message ({col_list}) SELECT {} FROM session_message WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);
        }
    }

    if tables.contains("session_part") {
        let pcols = table_cols(&tx, "session_part");
        if pcols.iter().any(|c| c == "message_id") && pcols.iter().any(|c| c == "session_id") {
            let col_list = pcols.join(", ");
            let select_exprs: Vec<String> = pcols
                .iter()
                .map(|c| match c.as_str() {
                    "message_id" => "message_id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO session_part ({col_list}) SELECT {} FROM session_part WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);
        }
    }

    if tables.contains("message") {
        let mcols = table_cols(&tx, "message");
        if mcols.iter().any(|c| c == "id") && mcols.iter().any(|c| c == "session_id") {
            let orig_ids: HashSet<String> = {
                let mut st = tx
                    .prepare("SELECT id FROM message WHERE session_id = ?1")
                    .map_err(|e| e.to_string())?;
                let rows = st
                    .query_map(rusqlite::params![source_id], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                rows.flatten().collect()
            };
            let col_list = mcols.join(", ");
            let select_exprs: Vec<String> = mcols
                .iter()
                .map(|c| match c.as_str() {
                    "id" => "id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO message ({col_list}) SELECT {} FROM message WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);

            if mcols.iter().any(|c| c == "data") && !orig_ids.is_empty() {
                let mut updates: Vec<(String, String)> = Vec::new();
                {
                    let mut st = tx
                        .prepare("SELECT id, data FROM message WHERE session_id = ?1")
                        .map_err(|e| e.to_string())?;
                    let rows = st
                        .query_map(rusqlite::params![&new_id], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(|e| e.to_string())?;
                    for (mid, raw_data) in rows.flatten() {
                        if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw_data) {
                            if let Some(obj) = val.as_object_mut() {
                                if let Some(pid) = obj.get("parentID").and_then(|v| v.as_str()) {
                                    if orig_ids.contains(pid) {
                                        let remapped = format!("{pid}_fk_{fk_suffix}");
                                        obj.insert(
                                            "parentID".to_string(),
                                            serde_json::Value::String(remapped),
                                        );
                                        if let Ok(serialized) = serde_json::to_string(&val) {
                                            updates.push((mid, serialized));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for (mid, new_data) in updates {
                    let _ = tx.execute(
                        "UPDATE message SET data = ?1 WHERE id = ?2",
                        rusqlite::params![new_data, mid],
                    );
                }
            }
        }
    }
    if tables.contains("part") {
        let pcols = table_cols(&tx, "part");
        if pcols.iter().any(|c| c == "id") && pcols.iter().any(|c| c == "session_id") {
            let col_list = pcols.join(", ");
            let select_exprs: Vec<String> = pcols
                .iter()
                .map(|c| match c.as_str() {
                    "id" => "id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    "message_id" => "message_id || '_fk_' || ?3".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO part ({col_list}) SELECT {} FROM part WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    Ok(new_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_cursor_session_snapshots_store_db_and_rewrites_hex_meta_and_meta_json() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-cursor-clone-{nanos}"));
        let src_dir = root.join("816f7a16-1f74-4973-9b3e-17d0259d846b");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_db = src_dir.join("store.db");
        {
            let conn = rusqlite::Connection::open(&src_db).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
            )
            .unwrap();
            let orig_meta = serde_json::json!({
                "agentId": "816f7a16-1f74-4973-9b3e-17d0259d846b",
                "name": "Fix login bug",
                "createdAt": 1000
            });
            let hex = encode_hex(&serde_json::to_vec(&orig_meta).unwrap());
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('0', ?1)",
                rusqlite::params![hex],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blobs (id, data) VALUES ('b1', X'deadbeef')",
                [],
            )
            .unwrap();
        }
        std::fs::write(
            src_dir.join("meta.json"),
            r#"{"schemaVersion":1,"title":"Fix login bug","cwd":"/tmp/demo"}"#,
        )
        .unwrap();

        let (new_id, cloned_db) =
            clone_cursor_session(src_db.to_str().unwrap(), "Fix login bug").unwrap();
        assert_ne!(new_id, "816f7a16-1f74-4973-9b3e-17d0259d846b");
        assert!(cloned_db.is_file());

        let cconn = rusqlite::Connection::open(&cloned_db).unwrap();
        let new_hex: String = cconn
            .query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))
            .unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&decode_hex(&new_hex).unwrap()).unwrap();
        assert_eq!(parsed["agentId"].as_str(), Some(new_id.as_str()));
        assert_eq!(parsed["name"].as_str(), Some("Fix login bug (fork)"));
        let blob_count: i64 = cconn
            .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(blob_count, 1);

        let meta_val: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(cloned_db.parent().unwrap().join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta_val["title"].as_str(), Some("Fix login bug (fork)"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clone_opencode_session_clones_v1_rows_and_remaps_message_parent_id() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("corral-opencode-clone-{nanos}.db"));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT,
                    slug TEXT, directory TEXT, title TEXT,
                    time_created INTEGER, time_updated INTEGER
                 );
                 CREATE TABLE message (
                    id TEXT PRIMARY KEY, session_id TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT
                 );
                 CREATE TABLE part (
                    id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_orig', 'p1', NULL, 'lucky', '/tmp', 'Orig Title', 100, 200)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('msg_1', 'ses_orig', 100, 100, '{\"role\":\"user\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('msg_2', 'ses_orig', 101, 101, '{\"role\":\"assistant\",\"parentID\":\"msg_1\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO part VALUES ('prt_1', 'msg_2', 'ses_orig', 101, 101, '{\"type\":\"text\"}')",
                [],
            )
            .unwrap();
        }

        // Empty `source_title` should preserve existing DB title with ` (fork)`.
        let new_id = clone_opencode_session(db_path.to_str().unwrap(), "ses_orig", "").unwrap();
        assert!(new_id.starts_with("ses_"));
        assert_ne!(new_id, "ses_orig");

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let title: String = conn
            .query_row(
                "SELECT title FROM session WHERE id = ?1",
                rusqlite::params![&new_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title, "Orig Title (fork)");

        let suffix: String = new_id.chars().skip(4).take(8).collect();
        let expected_m1 = format!("msg_1_fk_{suffix}");
        let expected_m2 = format!("msg_2_fk_{suffix}");
        let m2_data: String = conn
            .query_row(
                "SELECT data FROM message WHERE id = ?1",
                rusqlite::params![&expected_m2],
                |r| r.get(0),
            )
            .unwrap();
        let m2_json: serde_json::Value = serde_json::from_str(&m2_data).unwrap();
        assert_eq!(m2_json["parentID"].as_str(), Some(expected_m1.as_str()));

        let part_mid: String = conn
            .query_row(
                "SELECT message_id FROM part WHERE session_id = ?1",
                rusqlite::params![&new_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(part_mid, expected_m2);

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn clone_opencode_session_clones_v2_schema() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("corral-opencode-v2-clone-{nanos}.db"));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (
                    id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT,
                    slug TEXT, directory TEXT, title TEXT,
                    time_created INTEGER, time_updated INTEGER
                 );
                 CREATE TABLE session_message (
                    id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER,
                    type TEXT, data TEXT, time_created INTEGER
                 );
                 CREATE TABLE session_part (
                    message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                    type TEXT NOT NULL, call_id TEXT, time_created INTEGER, time_updated INTEGER,
                    data TEXT NOT NULL, PRIMARY KEY(message_id, ordinal)
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('ses_v2', 'p1', 'parent', 's', '/tmp', 'V2 Chat', 100, 200)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('sm_1', 'ses_v2', 1, 'user', '{\"text\":\"hi\"}', 100)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('sm_2', 'ses_v2', 2, 'assistant', '{\"content\":[]}', 110)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_part VALUES ('sm_2', 'ses_v2', 0, 'text', NULL, 111, 111, '{\"type\":\"text\",\"text\":\"hello\"}')",
                [],
            )
            .unwrap();
        }

        let new_id =
            clone_opencode_session(db_path.to_str().unwrap(), "ses_v2", "V2 Chat").unwrap();
        assert_ne!(new_id, "ses_v2");

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let (title, parent): (String, Option<String>) = conn
            .query_row(
                "SELECT title, parent_id FROM session_v2 WHERE id = ?1",
                rusqlite::params![&new_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "V2 Chat (fork)");
        assert!(parent.is_none());

        let msg_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_message WHERE session_id = ?1",
                rusqlite::params![&new_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg_count, 2);

        let (part_msg_id, part_data): (String, String) = conn
            .query_row(
                "SELECT message_id, data FROM session_part WHERE session_id = ?1",
                rusqlite::params![&new_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(part_msg_id.starts_with("sm_2_fk_"));
        assert!(part_data.contains("hello"));

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn clone_opencode_session_handles_minimal_schema_without_title_or_timestamps() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("corral-opencode-min-clone-{nanos}.db"));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT);
                 INSERT INTO session VALUES ('ses_min', '/tmp');",
            )
            .unwrap();
        }
        let new_id = clone_opencode_session(db_path.to_str().unwrap(), "ses_min", "").unwrap();
        assert_ne!(new_id, "ses_min");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let dir: String = conn
            .query_row(
                "SELECT directory FROM session WHERE id = ?1",
                rusqlite::params![&new_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dir, "/tmp");
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn clone_cursor_session_errors_cleanly_on_missing_dir() {
        let missing = "/tmp/corral-definitely-missing-cursor-dir-12345/store.db";
        assert!(clone_cursor_session(missing, "Missing").is_err());
    }
}
