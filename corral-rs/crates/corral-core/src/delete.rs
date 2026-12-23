//! Safe, runtime-aware session history deletion for Corral.
//!
//! Never calls `remove_file` on shared SQLite databases (`opencode.db`,
//! `conversation_summaries.db`). Each runtime uses its native storage boundary:
//! - `claude` / `codex` / `pi`: single per-session `.jsonl` file
//! - `cursor`: per-session chat directory (`store.db` / `meta.json` / `prompt_history.json`)
//! - `opencode`: transactional row deletion across v1/v2 tables in `opencode.db`
//! - `antigravity`: transactional row deletion in `conversation_summaries.db` + per-cid files

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};

use crate::paths::home_dir;

fn is_safe_ident(id: &str) -> bool {
    let t = id.trim();
    !t.is_empty()
        && t != "."
        && t != ".."
        && !t.contains('/')
        && !t.contains('\\')
        && !t.contains('\0')
}

fn table_set(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = HashSet::new();
    for name in rows.flatten() {
        out.insert(name);
    }
    Ok(out)
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    let found = rows.flatten().any(|c| c == col);
    drop(stmt);
    found
}

fn delete_jsonl_session(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    if !path.is_file() {
        bail!(
            "refusing to delete non-file session path: {}",
            path.display()
        );
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "jsonl" {
        bail!(
            "refusing to delete non-jsonl file for jsonl runtime: {}",
            path.display()
        );
    }
    fs::remove_file(path).with_context(|| format!("failed removing {}", path.display()))?;
    Ok(true)
}

fn delete_cursor_session(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let chat_dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !matches!(fname, "store.db" | "meta.json" | "prompt_history.json") {
            bail!(
                "refusing to delete unrecognized cursor session path: {}",
                path.display()
            );
        }
        path.parent()
            .map(Path::to_path_buf)
            .with_context(|| format!("cursor path has no parent: {}", path.display()))?
    };

    let home = home_dir();
    if chat_dir == Path::new("/") || chat_dir == home || chat_dir.parent().is_none() {
        bail!(
            "refusing to delete protected directory as cursor chat: {}",
            chat_dir.display()
        );
    }
    let looks_like_cursor_chat = chat_dir.join("store.db").exists()
        || chat_dir.join("meta.json").exists()
        || chat_dir.join("prompt_history.json").exists();
    if !looks_like_cursor_chat {
        bail!(
            "refusing to delete directory lacking cursor session markers: {}",
            chat_dir.display()
        );
    }

    fs::remove_dir_all(&chat_dir)
        .with_context(|| format!("failed removing cursor chat dir {}", chat_dir.display()))?;
    Ok(true)
}

fn delete_opencode_session(db_path: &Path, session_id: &str) -> Result<bool> {
    if session_id.trim().is_empty() || !db_path.is_file() {
        return Ok(false);
    }
    let mut conn = Connection::open(db_path)
        .with_context(|| format!("failed opening opencode db {}", db_path.display()))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));

    let existing = table_set(&conn)?;
    if existing.is_empty() {
        return Ok(false);
    }

    let tx = conn.transaction()?;

    // Collect target session and all descendant child sessions across v1 and v2 tables.
    let mut targets: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    targets.insert(session_id.to_string());
    queue.push_back(session_id.to_string());

    let has_v1_parent =
        existing.contains("session") && table_has_column(&tx, "session", "parent_id");
    let has_v2_parent =
        existing.contains("session_v2") && table_has_column(&tx, "session_v2", "parent_id");

    while let Some(cur) = queue.pop_front() {
        for (enabled, sql) in [
            (has_v1_parent, "SELECT id FROM session WHERE parent_id = ?1"),
            (
                has_v2_parent,
                "SELECT id FROM session_v2 WHERE parent_id = ?1",
            ),
        ] {
            if !enabled {
                continue;
            }
            if let Ok(mut stmt) = tx.prepare(sql) {
                if let Ok(rows) = stmt.query_map(params![&cur], |r| r.get::<_, String>(0)) {
                    for child in rows.flatten() {
                        if targets.insert(child.clone()) {
                            queue.push_back(child);
                        }
                    }
                }
            }
        }
    }

    let part_has_session_id =
        existing.contains("part") && table_has_column(&tx, "part", "session_id");
    let part_has_message_id =
        existing.contains("part") && table_has_column(&tx, "part", "message_id");
    let has_message = existing.contains("message");

    let mut total_deleted: usize = 0;
    for tid in &targets {
        if part_has_message_id && has_message {
            total_deleted += tx
                .execute(
                    "DELETE FROM part WHERE message_id IN (SELECT id FROM message WHERE session_id = ?1)",
                    params![tid],
                )
                .unwrap_or(0);
        }
        if part_has_session_id {
            total_deleted += tx
                .execute("DELETE FROM part WHERE session_id = ?1", params![tid])
                .unwrap_or(0);
        }
        if has_message {
            total_deleted += tx
                .execute("DELETE FROM message WHERE session_id = ?1", params![tid])
                .unwrap_or(0);
        }
        if existing.contains("session_part") {
            total_deleted += tx
                .execute(
                    "DELETE FROM session_part WHERE session_id = ?1",
                    params![tid],
                )
                .unwrap_or(0);
        }
        if existing.contains("session_message") {
            total_deleted += tx
                .execute(
                    "DELETE FROM session_message WHERE session_id = ?1",
                    params![tid],
                )
                .unwrap_or(0);
        }
        for side_table in ["todo", "share", "permission"] {
            if existing.contains(side_table) && table_has_column(&tx, side_table, "session_id") {
                let sql = format!("DELETE FROM {side_table} WHERE session_id = ?1");
                total_deleted += tx.execute(&sql, params![tid]).unwrap_or(0);
            }
        }
        if existing.contains("session") {
            total_deleted += tx
                .execute("DELETE FROM session WHERE id = ?1", params![tid])
                .unwrap_or(0);
        }
        if existing.contains("session_v2") {
            total_deleted += tx
                .execute("DELETE FROM session_v2 WHERE id = ?1", params![tid])
                .unwrap_or(0);
        }
    }

    tx.commit()?;
    Ok(total_deleted > 0)
}

fn infer_antigravity_root(history_path: &Path) -> Option<PathBuf> {
    for anc in history_path.ancestors() {
        let name = anc.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(name, "brain" | "annotations" | "conversations" | "presence") {
            if let Some(parent) = anc.parent() {
                return Some(parent.to_path_buf());
            }
        }
        if anc.join("conversation_summaries.db").is_file() {
            return Some(anc.to_path_buf());
        }
    }
    let default_root = home_dir().join(".gemini").join("antigravity");
    if default_root.is_dir() {
        Some(default_root)
    } else {
        None
    }
}

fn delete_antigravity_session(history_path: &Path, session_id: &str) -> Result<bool> {
    if !is_safe_ident(session_id) {
        bail!("invalid antigravity session id: {session_id}");
    }
    let Some(root) = infer_antigravity_root(history_path) else {
        return Ok(false);
    };

    let mut targets: HashSet<String> = HashSet::new();
    targets.insert(session_id.to_string());
    let mut deleted_any = false;

    let summary_db = root.join("conversation_summaries.db");
    if summary_db.is_file() {
        let mut conn = Connection::open(&summary_db)
            .with_context(|| format!("failed opening {}", summary_db.display()))?;
        let _ = conn.busy_timeout(Duration::from_secs(5));
        let existing = table_set(&conn)?;
        let tx = conn.transaction()?;

        if existing.contains("conversation_parents")
            && table_has_column(&tx, "conversation_parents", "conversation_id")
            && table_has_column(&tx, "conversation_parents", "parent_id")
        {
            let mut queue: VecDeque<String> = VecDeque::from([session_id.to_string()]);
            while let Some(cur) = queue.pop_front() {
                if let Ok(mut stmt) = tx.prepare(
                    "SELECT conversation_id FROM conversation_parents WHERE parent_id = ?1",
                ) {
                    if let Ok(rows) = stmt.query_map(params![&cur], |r| r.get::<_, String>(0)) {
                        for child in rows.flatten() {
                            if is_safe_ident(&child) && targets.insert(child.clone()) {
                                queue.push_back(child);
                            }
                        }
                    }
                }
            }
        }

        for tid in &targets {
            if existing.contains("conversation_summaries") {
                if table_has_column(&tx, "conversation_summaries", "conversation_id") {
                    if tx
                        .execute(
                            "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
                            params![tid],
                        )
                        .unwrap_or(0)
                        > 0
                    {
                        deleted_any = true;
                    }
                } else if table_has_column(&tx, "conversation_summaries", "id")
                    && tx
                        .execute(
                            "DELETE FROM conversation_summaries WHERE id = ?1",
                            params![tid],
                        )
                        .unwrap_or(0)
                        > 0
                {
                    deleted_any = true;
                }
            }
            if existing.contains("conversation_parents")
                && table_has_column(&tx, "conversation_parents", "conversation_id")
            {
                let _ = tx.execute(
                    "DELETE FROM conversation_parents WHERE conversation_id = ?1 OR parent_id = ?1",
                    params![tid],
                );
            }
        }
        tx.commit()?;
    }

    for tid in &targets {
        let brain_dir = root.join("brain").join(tid);
        if brain_dir.is_dir() && fs::remove_dir_all(&brain_dir).is_ok() {
            deleted_any = true;
        }
        for rel in [
            root.join("annotations").join(format!("{tid}.pbtxt")),
            root.join("conversations").join(format!("{tid}.db")),
            root.join("conversations").join(format!("{tid}.db-wal")),
            root.join("conversations").join(format!("{tid}.db-shm")),
            root.join("conversations").join(format!("{tid}.pb")),
        ] {
            if rel.is_file() && fs::remove_file(&rel).is_ok() {
                deleted_any = true;
            }
        }
    }

    Ok(deleted_any)
}

/// Safely deletes a single session's native history using runtime-appropriate boundaries.
/// Returns `Ok(true)` if at least one file/directory/row was deleted, `Ok(false)` if already absent.
pub fn delete_session_history(runtime: &str, session_id: &str, history_path: &str) -> Result<bool> {
    let path = Path::new(history_path);
    match runtime {
        "claude" | "codex" | "pi" => delete_jsonl_session(path),
        "cursor" => delete_cursor_session(path),
        "opencode" => delete_opencode_session(path, session_id),
        "antigravity" => delete_antigravity_session(path, session_id),
        other => bail!("unsupported runtime for session deletion: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-delete-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn opencode_delete_removes_only_target_and_children_preserving_shared_db() {
        let dir = temp_dir("opencode");
        let db = dir.join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT);
             CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER);
             INSERT INTO session VALUES ('ses_target', NULL), ('ses_child', 'ses_target'), ('ses_keep', NULL);
             INSERT INTO message VALUES ('m1', 'ses_target'), ('m2', 'ses_child'), ('m3', 'ses_keep');
             INSERT INTO part VALUES ('p1', 'm1', 'ses_target'), ('p2', 'm2', 'ses_child'), ('p3', 'm3', 'ses_keep');
             INSERT INTO session_v2 VALUES ('ses_target', NULL), ('ses_keep', NULL);
             INSERT INTO session_message VALUES ('sm1', 'ses_target'), ('sm2', 'ses_keep');
             INSERT INTO session_part VALUES ('sm1', 'ses_target', 0), ('sm2', 'ses_keep', 0);",
        )
        .unwrap();
        drop(conn);

        let deleted =
            delete_session_history("opencode", "ses_target", db.to_str().unwrap()).unwrap();
        assert!(deleted);
        assert!(db.is_file(), "shared opencode.db must NEVER be deleted");

        let conn = Connection::open(&db).unwrap();
        let remaining_v1: Vec<String> = conn
            .prepare("SELECT id FROM session")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining_v1, vec!["ses_keep"]);

        let remaining_v2: Vec<String> = conn
            .prepare("SELECT id FROM session_v2")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining_v2, vec!["ses_keep"]);

        let remaining_parts: i64 = conn
            .query_row("SELECT COUNT(*) FROM part", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_parts, 1);

        let remaining_v2_parts: Vec<String> = conn
            .prepare("SELECT session_id FROM session_part")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining_v2_parts, vec!["ses_keep"]);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn jsonl_runtimes_delete_only_jsonl_and_refuse_db_files() {
        let dir = temp_dir("jsonl");
        let good = dir.join("abc.jsonl");
        let bad = dir.join("shared.db");
        fs::write(&good, "{}\n").unwrap();
        fs::write(&bad, "sqlite").unwrap();

        assert!(delete_session_history("claude", "abc", good.to_str().unwrap()).unwrap());
        assert!(!good.exists());

        assert!(delete_session_history("claude", "abc", bad.to_str().unwrap()).is_err());
        assert!(bad.exists(), "shared db must not be deleted");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_delete_removes_chat_directory_from_store_db_path() {
        let dir = temp_dir("cursor");
        let chat = dir.join("chat-123");
        fs::create_dir_all(&chat).unwrap();
        let store = chat.join("store.db");
        fs::write(&store, "").unwrap();
        fs::write(chat.join("meta.json"), "{}").unwrap();

        assert!(delete_session_history("cursor", "chat-123", store.to_str().unwrap()).unwrap());
        assert!(!chat.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn antigravity_delete_preserves_shared_summaries_db_and_sibling_sessions() {
        let root = temp_dir("agy");
        fs::create_dir_all(root.join("brain/cid-target")).unwrap();
        fs::create_dir_all(root.join("brain/cid-keep")).unwrap();
        fs::create_dir_all(root.join("conversations")).unwrap();
        fs::write(root.join("conversations/cid-target.db"), "").unwrap();
        fs::write(root.join("conversations/cid-keep.db"), "").unwrap();

        let summary_db = root.join("conversation_summaries.db");
        let conn = Connection::open(&summary_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);
             CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT);
             INSERT INTO conversation_summaries VALUES ('cid-target', 'del'), ('cid-keep', 'stay');",
        )
        .unwrap();
        drop(conn);

        let target_path = root.join("conversations/cid-target.db");
        assert!(
            delete_session_history("antigravity", "cid-target", target_path.to_str().unwrap())
                .unwrap()
        );
        assert!(
            summary_db.is_file(),
            "shared conversation_summaries.db must remain"
        );
        assert!(!root.join("brain/cid-target").exists());
        assert!(!target_path.exists());
        assert!(root.join("brain/cid-keep").is_dir());
        assert!(root.join("conversations/cid-keep.db").is_file());

        let conn = Connection::open(&summary_db).unwrap();
        let remaining: Vec<String> = conn
            .prepare("SELECT conversation_id FROM conversation_summaries")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining, vec!["cid-keep"]);

        let _ = fs::remove_dir_all(root);
    }
}
