//! Only per-session evidence belongs here. Catalogs and launch preferences are not observations.
use crate::identity;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

type Selection = (String, Option<String>);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ObservedSelection {
    pub model: String,
    pub effort: Option<String>,
    /// Unix timestamp (seconds) when this native session-store evidence was last updated.
    pub observed_at: Option<f64>,
}

fn file_mtime_unix_secs(path: &Path) -> Option<f64> {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

fn sqlite_mtime_unix_secs(db_path: &Path) -> Option<f64> {
    let mut mtime = file_mtime_unix_secs(db_path);
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = Path::new(&wal_os);
    if fs::metadata(wal_path).is_ok_and(|meta| meta.len() > 0) {
        if let Some(wal_mt) = file_mtime_unix_secs(wal_path) {
            mtime = Some(mtime.map_or(wal_mt, |db_mt| db_mt.max(wal_mt)));
        }
    }
    mtime
}

fn read_db(path: &Path) -> Option<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    db.busy_timeout(Duration::from_millis(40)).ok()?;
    Some(db)
}

fn field(v: &Value, key: &str) -> Option<String> {
    super::validate_switch_value(v.get(key)?.as_str(), key)
        .ok()
        .flatten()
}

fn live_opencode(path: &Path, id: &str) -> Option<ObservedSelection> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    if meta.len() > 4096 || modified.elapsed().ok()? > Duration::from_secs(30) {
        return None;
    }
    let observed_at = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64());
    let v: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
    if v["id"].as_str()? != id || pid == 0 || !identity::process_alive(pid) {
        return None;
    }
    let m = &v["selection"];
    Some(ObservedSelection {
        model: format!("{}/{}", field(m, "providerID")?, field(m, "modelID")?),
        effort: field(m, "variant"),
        observed_at,
    })
}

fn opencode(db: &Connection, id: &str) -> Option<Selection> {
    // v2 persists the selected model even before the first assistant message.
    for sql in [
        "SELECT model FROM session_v2 WHERE id=?1",
        "SELECT json_extract(data,'$.model') FROM session_message WHERE session_id=?1 AND type='assistant' ORDER BY seq DESC LIMIT 1",
        "SELECT data FROM message WHERE session_id=?1 AND json_extract(data,'$.role') IN ('assistant','user') ORDER BY time_created DESC LIMIT 1",
    ] {
        let Ok(Some(raw)) = db.query_row(sql,[id],|row| row.get::<_,String>(0)).optional() else {continue};
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {continue};
        let v = value.get("model").filter(|v| v.is_object()).unwrap_or(&value);
        let Some(model) = field(v,"modelID").or_else(||field(v,"id")) else {continue};
        let provider = field(v,"providerID")?;
        return Some((format!("{provider}/{model}"),field(v,"variant")));
    }
    None
}

fn cursor(path: &Path, id: &str) -> Option<ObservedSelection> {
    let dir = if path.is_dir() { path } else { path.parent()? };
    if dir.file_name()?.to_str()? != id {
        return None;
    }
    let meta = dir.join("meta.json");
    let store_db = dir.join("store.db");
    let on_disk = fs::metadata(&meta)
        .ok()
        .filter(|m| m.len() <= 65536)
        .and_then(|_| serde_json::from_slice::<Value>(&fs::read(&meta).ok()?).ok());
    let stored = || {
        let db = read_db(&store_db)?;
        let text: String = db
            .query_row(
                "SELECT value FROM meta WHERE key='0' AND length(value)<=131072",
                [],
                |r| r.get(0),
            )
            .ok()?;
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            return Some(v);
        }
        if !text.is_ascii() || !text.len().is_multiple_of(2) {
            return None;
        }
        let bytes = (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        serde_json::from_slice::<Value>(&bytes).ok()
    };
    let extract = |v: Value| {
        Some((
            field(&v, "modelId")
                .or_else(|| field(&v["model"], "modelId"))
                .or_else(|| field(&v, "model"))?,
            field(&v, "reasoningEffort"),
        ))
    };
    if let Some((model, effort)) = on_disk.and_then(extract) {
        return Some(ObservedSelection {
            model,
            effort,
            observed_at: file_mtime_unix_secs(&meta),
        });
    }
    let (model, effort) = stored().and_then(extract)?;
    Some(ObservedSelection {
        model,
        effort,
        observed_at: sqlite_mtime_unix_secs(&store_db),
    })
}

pub(super) fn selection_with_timestamp(
    rt: &str,
    id: &str,
    path: &str,
) -> Option<ObservedSelection> {
    if id.is_empty() {
        return None;
    }
    match rt {
        "pi" => identity::active_pi_selection_with_mtime(id).map(|(model, effort, observed_at)| {
            ObservedSelection {
                model,
                effort,
                observed_at,
            }
        }),
        "claude" => {
            super::claude_hook::selection_with_mtime(id).map(|(model, effort, observed_at)| {
                ObservedSelection {
                    model,
                    effort,
                    observed_at,
                }
            })
        }
        "codex" => identity::codex_selection_with_mtime(id).map(|(model, effort, observed_at)| {
            ObservedSelection {
                model,
                effort,
                observed_at,
            }
        }),
        "antigravity" => {
            super::agy_state::selection_with_mtime(id, path).map(|(model, effort, observed_at)| {
                ObservedSelection {
                    model,
                    effort,
                    observed_at,
                }
            })
        }
        "opencode" => {
            let canonical = if identity::is_full_opencode_session_id(id) {
                id.to_owned()
            } else {
                identity::opencode_ses_id_for_ident(id)?
            };
            let live = identity::opencode_claims_dir()
                .join("model")
                .join(format!("{canonical}.json"));
            if let Some(selection) = live_opencode(&live, &canonical) {
                return Some(selection);
            }
            let db_path = if path.is_empty() {
                std::env::var_os("XDG_DATA_HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| crate::paths::home_dir().join(".local/share"))
                    .join("opencode/opencode.db")
            } else {
                path.into()
            };
            let (model, effort) = opencode(&read_db(&db_path)?, &canonical)?;
            Some(ObservedSelection {
                model,
                effort,
                observed_at: sqlite_mtime_unix_secs(&db_path),
            })
        }
        "cursor" => cursor(Path::new(path), id),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn selection(rt: &str, id: &str, path: &str) -> Option<Selection> {
    selection_with_timestamp(rt, id, path).map(|obs| (obs.model, obs.effort))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opencode_is_scoped_and_tracks_live_selection() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(r#"CREATE TABLE session_v2(id TEXT PRIMARY KEY, model TEXT);
        INSERT INTO session_v2 VALUES('one','{"providerID":"a","id":"first","variant":"max"}');
        CREATE TABLE message(session_id TEXT,time_created INTEGER,data TEXT);
        INSERT INTO message VALUES('two',1,'{"role":"assistant","providerID":"b","modelID":"second"}');
        INSERT INTO message VALUES('two',2,'{"role":"tool","providerID":"b","modelID":"fake"}');"#).unwrap();
        assert_eq!(
            opencode(&db, "one"),
            Some(("a/first".into(), Some("max".into())))
        );
        assert_eq!(opencode(&db, "two"), Some(("b/second".into(), None)));
        assert_eq!(opencode(&db, "three"), None);
    }
}
