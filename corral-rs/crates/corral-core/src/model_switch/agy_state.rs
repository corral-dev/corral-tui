//! Session-scoped Antigravity (`agy`) model observation.
//!
//! Antigravity's `transcript_full.jsonl` logs the *internal* planner sub-model
//! (e.g. `gemini-4-neon-high` or `gemini-helium-high`) rather than the user's
//! selected top-level model (e.g. `Orchestrator (Neon)` / `gemini-pro-orchestrator-neon`).
//!
//! This module resolves the real session-scoped model without plugins or hooks:
//! 1. Live hosted sessions: Corral passes `agy --log-file <cache>/agy-logs/<id>.log`
//!    and reads the latest `Propagating selected model override to backend: label="..."`
//!    (or `Resolving model <slug>`) line, which Antigravity emits on startup and on
//!    every in-TUI `/model` switch. For brand-new sessions whose provisional 8-char
//!    ident differs from the later-discovered conversation UUID, recent logs are
//!    matched by conversation UUID inside the log.
//! 2. Existing/historical sessions without a Corral log: reads the latest
//!    `executor_metadata` row from `~/.gemini/antigravity-cli/conversations/<uuid>.db`
//!    and checks `f10.f1.f60` (Antigravity's Orchestrator config submessage, where
//!    varint `f1 = 1556` is Orchestrator Neon and `f1 = 1525` is Orchestrator Carbon)
//!    before falling back to single-model `f10.f1.f28`.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::identity;
use crate::paths::{cache_dir, home_dir};

use super::discovery::{split_agy_label_effort, split_agy_slug_effort};
use super::validate_switch_value;

const LOG_MAX_AGE_SECS: u64 = 86_400;
const LOG_HEAD_BYTES: usize = 32_768;
const LOG_TAIL_BYTES: u64 = 131_072;
const LOG_SCAN_MAX_FILES: usize = 32;
const ORCHESTRATOR_NEON_ENUM: u64 = 1556;
const ORCHESTRATOR_CARBON_ENUM: u64 = 1525;

fn logs_dir() -> PathBuf {
    cache_dir().join("agy-logs")
}

fn sanitize_id(id: &str) -> Option<&str> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(trimmed)
}

fn log_path_in(dir: &Path, id: &str) -> Option<PathBuf> {
    let clean = sanitize_id(id)?;
    Some(dir.join(format!("{clean}.log")))
}

fn extract_conversation_uuid(argv: &[String]) -> Option<&str> {
    argv.windows(2)
        .find(|pair| matches!(pair[0].as_str(), "--conversation" | "--resume" | "-r"))
        .map(|pair| pair[1].as_str())
        .filter(|s| identity::is_uuid_like(s))
}

fn is_non_interactive_agy_invocation(argv: &[String]) -> bool {
    if argv
        .iter()
        .skip(1)
        .any(|a| matches!(a.as_str(), "--version" | "-v" | "-V" | "--help" | "-h"))
    {
        return true;
    }
    matches!(
        argv.get(1).map(String::as_str),
        Some(
            "acp"
                | "agent"
                | "agents"
                | "agentview"
                | "auth"
                | "changelog"
                | "config"
                | "conversations"
                | "doctor"
                | "help"
                | "install"
                | "login"
                | "logout"
                | "mcp"
                | "mic-serve"
                | "models"
                | "plugin"
                | "plugins"
                | "remote-control"
                | "server"
                | "sessions"
                | "status"
                | "update"
                | "usage"
                | "version"
        )
    )
}

/// Injects `agy --log-file <cache>/agy-logs/<id>.log` when not already set.
pub(crate) fn bind(mut argv: Vec<String>, ident: &str) -> Vec<String> {
    if argv.is_empty()
        || is_non_interactive_agy_invocation(&argv)
        || argv
            .iter()
            .any(|a| a == "--log-file" || a.starts_with("--log-file="))
    {
        return argv;
    }
    let key = extract_conversation_uuid(&argv)
        .or_else(|| sanitize_id(ident))
        .map(str::to_string);
    let Some(key) = key else {
        return argv;
    };
    let dir = logs_dir();
    let _ = fs::create_dir_all(&dir);
    let Some(path) = log_path_in(&dir, &key) else {
        return argv;
    };
    argv.splice(
        1..1,
        [
            "--log-file".to_string(),
            path.to_string_lossy().into_owned(),
        ],
    );
    argv
}

fn split_agy_model_token(raw: &str) -> Option<(String, Option<String>)> {
    let cleaned = validate_switch_value(Some(raw), "model").ok().flatten()?;
    if let Some((base, eff)) = split_agy_label_effort(&cleaned) {
        Some((base.to_string(), Some(eff.to_string())))
    } else if let Some((base, eff)) = split_agy_slug_effort(&cleaned) {
        Some((base.to_string(), Some(eff.to_string())))
    } else {
        Some((cleaned, None))
    }
}

/// Parses the latest selected model from an Antigravity CLI log tail.
pub(crate) fn parse_log_selection(text: &str) -> Option<(String, Option<String>)> {
    let mut fallback_resolving: Option<(String, Option<String>)> = None;
    for line in text.lines().rev() {
        if let Some(pos) = line.find("Propagating selected model override to backend: label=\"") {
            let rest =
                &line[pos + "Propagating selected model override to backend: label=\"".len()..];
            if let Some(end) = rest.find('"') {
                let label = rest[..end].trim();
                if let Some(sel) = split_agy_model_token(label) {
                    return Some(sel);
                }
            }
        }
        if fallback_resolving.is_none() {
            if let Some(pos) = line.find("Resolving model ") {
                let slug = line[pos + "Resolving model ".len()..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim();
                if !slug.is_empty() {
                    fallback_resolving = split_agy_model_token(slug);
                }
            }
        }
    }
    fallback_resolving
}

fn read_tail_with_max_age(path: &Path, max_age_secs: Option<u64>) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if let Some(max_age) = max_age_secs {
        if meta.modified().ok()?.elapsed().ok()?.as_secs() > max_age {
            return None;
        }
    }
    let mut file = File::open(path).ok()?;
    let len = meta.len();
    let start = len.saturating_sub(LOG_TAIL_BYTES);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_tail(path: &Path) -> Option<String> {
    read_tail_with_max_age(path, Some(LOG_MAX_AGE_SECS))
}

const CONVERSATION_UUID_LOG_MARKERS: &[&str] = &[
    "Created conversation ",
    "Streaming conversation ",
    "GetConversationDetail: found conversation ",
    "Resuming conversation ",
];

fn parse_conversation_uuid_from_log(text: &str) -> Option<String> {
    for line in text.lines().rev() {
        for marker in CONVERSATION_UUID_LOG_MARKERS {
            if let Some(pos) = line.find(marker) {
                let rest = &line[pos + marker.len()..];
                let token = rest
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .next()
                    .unwrap_or("");
                if identity::is_uuid_like(token) {
                    return Some(token.to_string());
                }
            }
        }
    }
    None
}

fn read_conversation_uuid_from_log_file(path: &Path) -> Option<String> {
    // Ignore LOG_MAX_AGE_SECS for actively hosted panes so >24h sessions still pick up
    // the latest conversation UUID from the tail instead of falling back to a stale head UUID.
    if let Some(tail) = read_tail_with_max_age(path, None) {
        if let Some(uuid) = parse_conversation_uuid_from_log(&tail) {
            return Some(uuid);
        }
    }
    // Long-running sessions may have scrolled `Created conversation <uuid>` past the tail.
    let mut file = File::open(path).ok()?;
    let mut head = vec![0u8; LOG_HEAD_BYTES];
    let n = file.read(&mut head).ok()?;
    head.truncate(n);
    let head_str = String::from_utf8_lossy(&head);
    parse_conversation_uuid_from_log(&head_str)
}

pub(crate) fn conversation_uuid_for_hosted_ident_in(dir: &Path, ident: &str) -> Option<String> {
    let path = log_path_in(dir, ident)?;
    if let Some(uuid) = read_conversation_uuid_from_log_file(&path) {
        return Some(uuid);
    }
    // Resumed Antigravity panes name their log `<full-uuid>.log` while the hosted tmux
    // ident is only the 8-char hex prefix; accept a unique `<ident>-*.log` UUID match.
    if ident.len() >= 8 && ident.bytes().all(|b| b.is_ascii_hexdigit()) {
        let prefix = format!("{}-", ident.to_ascii_lowercase());
        let mut matches = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let candidate = entry.path();
                if candidate.extension().and_then(|s| s.to_str()) != Some("log") {
                    continue;
                }
                let Some(stem) = candidate.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if stem.to_ascii_lowercase().starts_with(&prefix) && identity::is_uuid_like(stem) {
                    matches.push(candidate);
                    if matches.len() > 1 {
                        return None;
                    }
                }
            }
        }
        if matches.len() == 1 {
            return read_conversation_uuid_from_log_file(&matches[0]);
        }
    }
    None
}

/// Resolves the canonical Antigravity conversation UUID bound to a hosted tmux pane
/// from Corral's `--log-file <cache>/agy-logs/<ident>.log` output.
pub(crate) fn conversation_uuid_for_hosted_ident(ident: &str) -> Option<String> {
    conversation_uuid_for_hosted_ident_in(&logs_dir(), ident)
}

fn log_mentions_uuid(path: &Path, tail: &str, uuid: &str) -> bool {
    if tail.contains(uuid) {
        return true;
    }
    // For long-running sessions where `Created conversation <uuid>` scrolled past the tail,
    // check the head of the log as well.
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut head = vec![0u8; LOG_HEAD_BYTES];
    let Ok(n) = file.read(&mut head) else {
        return false;
    };
    head.truncate(n);
    String::from_utf8_lossy(&head).contains(uuid)
}

fn file_mtime_unix_secs(path: &Path) -> Option<f64> {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

/// Detaches any pre-respawn canonical `<uuid>.log` before launching a replacement
/// `agy` process so a dying child `language_server` holding the old fd cannot bump
/// the new log's mtime with stale pre-switch model lines. Provisional 8-char logs
/// are left untouched because they carry the ident->UUID mapping.
pub(super) fn reset_live_log_before_respawn(id: &str) {
    if !identity::is_uuid_like(id) {
        return;
    }
    if let Some(p) = log_path_in(&logs_dir(), id) {
        let _ = fs::remove_file(p);
    }
}

fn live_log_is_booting_in(dir: &Path, id: &str) -> bool {
    let Some(p) = log_path_in(dir, id) else {
        return false;
    };
    let Ok(meta) = fs::metadata(&p) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(elapsed) = modified.elapsed() else {
        return false;
    };
    if elapsed.as_secs() > 30 {
        return false;
    }
    read_tail(&p).is_none_or(|tail| parse_log_selection(&tail).is_none())
}

fn live_log_selection_with_mtime_in(
    dir: &Path,
    id: &str,
) -> Option<(String, Option<String>, Option<f64>)> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(p) = log_path_in(dir, id) {
        candidates.push(p);
    }
    // Hosted launches before UUID discovery use the 8-char ident; match `<uuid[..8]>.log` too.
    if identity::is_uuid_like(id) && id.len() >= 8 {
        if let Some(p) = log_path_in(dir, &id[..8]) {
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }
    }
    // Prefer the most recently modified candidate when both short and full logs exist.
    candidates.sort_by_key(|p| {
        fs::metadata(p)
            .ok()
            .and_then(|m| m.modified().ok())
            .map(std::cmp::Reverse)
    });
    for p in &candidates {
        if let Some(tail) = read_tail(p) {
            if let Some((m, e)) = parse_log_selection(&tail) {
                return Some((m, e, file_mtime_unix_secs(p)));
            }
        }
    }
    // Brand-new hosted sessions start with a random 8-char provisional ident (`<ident>.log`)
    // that differs from the later-created conversation UUID. Match recent logs mentioning `id`.
    if identity::is_uuid_like(id) {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut recent: Vec<(std::time::SystemTime, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.extension().and_then(|s| s.to_str()) != Some("log")
                        || candidates.contains(&p)
                    {
                        return None;
                    }
                    let mtime = e.metadata().ok()?.modified().ok()?;
                    if mtime.elapsed().ok()?.as_secs() > LOG_MAX_AGE_SECS {
                        return None;
                    }
                    Some((mtime, p))
                })
                .collect();
            recent.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
            for (_, p) in recent.into_iter().take(LOG_SCAN_MAX_FILES) {
                if let Some(tail) = read_tail(&p) {
                    if log_mentions_uuid(&p, &tail, id) {
                        if let Some((m, e)) = parse_log_selection(&tail) {
                            return Some((m, e, file_mtime_unix_secs(&p)));
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
fn live_log_selection_in(dir: &Path, id: &str) -> Option<(String, Option<String>)> {
    live_log_selection_with_mtime_in(dir, id).map(|(m, e, _)| (m, e))
}

// ---------------------------------------------------------------------------
// Minimal wire-format protobuf reader for `conversations/<uuid>.db`
// ---------------------------------------------------------------------------

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut shift = 0u32;
    let mut val = 0u64;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn find_pb_bytes(buf: &[u8], target_field: u32) -> Option<&[u8]> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field_no = (key >> 3) as u32;
        let wire_type = key & 7;
        match wire_type {
            0 => {
                let _ = read_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > buf.len() {
                    return None;
                }
            }
            2 => {
                let len = usize::try_from(read_varint(buf, &mut pos)?).ok()?;
                let end = pos.checked_add(len)?;
                if end > buf.len() {
                    return None;
                }
                let slice = &buf[pos..end];
                pos = end;
                if field_no == target_field {
                    return Some(slice);
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > buf.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

fn find_pb_varint(buf: &[u8], target_field: u32) -> Option<u64> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field_no = (key >> 3) as u32;
        let wire_type = key & 7;
        match wire_type {
            0 => {
                let v = read_varint(buf, &mut pos)?;
                if field_no == target_field {
                    return Some(v);
                }
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > buf.len() {
                    return None;
                }
            }
            2 => {
                let len = usize::try_from(read_varint(buf, &mut pos)?).ok()?;
                pos = pos.checked_add(len)?;
                if pos > buf.len() {
                    return None;
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > buf.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

/// Decodes an Antigravity `executor_metadata.data` protobuf blob into `(model, effort)`.
pub(crate) fn parse_executor_metadata_blob(blob: &[u8]) -> Option<(String, Option<String>)> {
    let f10 = find_pb_bytes(blob, 10)?;
    let f1 = find_pb_bytes(f10, 1)?;
    let model_bytes = find_pb_bytes(f1, 28)?;
    let slug = std::str::from_utf8(model_bytes).ok()?.trim();
    if slug.is_empty() {
        return None;
    }
    // `f10.f1.f60` is present exclusively when an Orchestrator model is active
    // (absent on plain single-model sessions like `gemini-4-neon-high` or `claude-opus-5-5-medium`,
    // even though plain Gemini models also carry a multi-KB `f10.f2` routing table).
    if let Some(f60) = find_pb_bytes(f1, 60).filter(|b| !b.is_empty()) {
        let orch_id = find_pb_varint(f60, 1);
        let low = slug.to_ascii_lowercase();
        return match orch_id {
            Some(ORCHESTRATOR_NEON_ENUM) => {
                Some(("gemini-pro-orchestrator-neon".to_string(), None))
            }
            Some(ORCHESTRATOR_CARBON_ENUM) => Some(("gemini-pro-orchestrator".to_string(), None)),
            _ if low.contains("carbon") => Some(("gemini-pro-orchestrator".to_string(), None)),
            _ => Some(("gemini-pro-orchestrator-neon".to_string(), None)),
        };
    }
    split_agy_model_token(slug)
}

fn resolve_conversation_uuid<'a>(id: &'a str, history_path: &'a str) -> Option<&'a str> {
    if identity::is_uuid_like(id) {
        return Some(id);
    }
    // Extract `<uuid>` from `.../.gemini/antigravity-cli/brain/<uuid>/...`
    for comp in Path::new(history_path).components() {
        if let Some(s) = comp.as_os_str().to_str() {
            if identity::is_uuid_like(s) {
                return Some(s);
            }
        }
    }
    None
}

fn db_selection_with_mtime_in(
    agy_home: &Path,
    id: &str,
    history_path: &str,
    ignore_wal_mtime: bool,
) -> Option<(String, Option<String>, Option<f64>)> {
    let uuid = resolve_conversation_uuid(id, history_path)?;
    let db_path = agy_home.join("conversations").join(format!("{uuid}.db"));
    if !db_path.is_file() {
        return None;
    }
    let db = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = db.busy_timeout(Duration::from_millis(40));
    let blob: Option<Vec<u8>> = db
        .query_row(
            "SELECT data FROM executor_metadata ORDER BY idx DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let (m, e) = blob.as_deref().and_then(parse_executor_metadata_blob)?;
    let mut mtime = file_mtime_unix_secs(&db_path);
    if !ignore_wal_mtime {
        let wal_path = agy_home
            .join("conversations")
            .join(format!("{uuid}.db-wal"));
        if fs::metadata(&wal_path).is_ok_and(|meta| meta.len() > 0) {
            if let Some(wal_mt) = file_mtime_unix_secs(&wal_path) {
                mtime = Some(mtime.map_or(wal_mt, |db_mt| db_mt.max(wal_mt)));
            }
        }
    }
    Some((m, e, mtime))
}

/// Resolves Antigravity's session-scoped model with evidence mtime:
/// live CLI log first, then conversation DB.
pub(super) fn selection_with_mtime(
    id: &str,
    history_path: &str,
) -> Option<(String, Option<String>, Option<f64>)> {
    let dir = logs_dir();
    if let Some(sel) = live_log_selection_with_mtime_in(&dir, id) {
        return Some(sel);
    }
    let agy_home = home_dir().join(".gemini").join("antigravity-cli");
    let booting = live_log_is_booting_in(&dir, id);
    db_selection_with_mtime_in(&agy_home, id, history_path, booting)
}

#[allow(dead_code)]
pub(super) fn selection(id: &str, history_path: &str) -> Option<(String, Option<String>)> {
    selection_with_mtime(id, history_path).map(|(m, e, _)| (m, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_orchestrator_and_effort_models_from_agy_log() {
        let log = "\
I1220 00:39:54.943170 1 model_config_manager.go:410] Propagating selected model override to backend: label=\"Orchestrator (Neon)\"\n\
I1220 00:43:20.592450 1638 model_config_manager.go:410] Propagating selected model override to backend: label=\"Claude Opus 5.5 (Medium)\"\n";
        assert_eq!(
            parse_log_selection(log),
            Some(("Claude Opus 5.5".to_string(), Some("medium".to_string())))
        );

        let orch_log = "I1220 00:39:54.943170 1 model_config_manager.go:410] Propagating selected model override to backend: label=\"Orchestrator (Neon)\"\n";
        assert_eq!(
            parse_log_selection(orch_log),
            Some(("Orchestrator (Neon)".to_string(), None))
        );
    }

    #[test]
    fn live_log_finds_provisional_log_by_conversation_uuid() {
        let tmp = std::env::temp_dir().join(format!("corral-agy-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let uuid = "b2acbdc8-a8a9-429e-9b6e-31e60ce0f767";
        let provisional_log = tmp.join("8616f7a7.log");
        fs::write(
            &provisional_log,
            format!(
                "I1220 01:33:22.506 1 model_config_manager.go:410] Propagating selected model override to backend: label=\"Orchestrator (Neon)\"\n\
                 I1220 01:33:24.431 1 server.go:1579] Created conversation {uuid} (backend=BACKEND_TYPE_UNSPECIFIED)\n"
            ),
        )
        .unwrap();
        assert_eq!(
            live_log_selection_in(&tmp, uuid),
            Some(("Orchestrator (Neon)".to_string(), None))
        );
        assert_eq!(
            conversation_uuid_for_hosted_ident_in(&tmp, "8616f7a7"),
            Some(uuid.to_string())
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_conversation_uuid_markers_from_agy_log() {
        let uuid = "4de6e32d-0414-422d-ba70-70d383282c01";
        for marker in [
            "Created conversation",
            "Streaming conversation",
            "GetConversationDetail: found conversation",
            "Resuming conversation",
        ] {
            let log = format!("I1221 10:15:10.677 1 server.go:1579] {marker} {uuid} (active)\n");
            assert_eq!(
                parse_conversation_uuid_from_log(&log),
                Some(uuid.to_string()),
                "marker={marker}"
            );
        }
        assert_eq!(parse_conversation_uuid_from_log("no uuid here\n"), None);
    }

    #[test]
    fn bind_injects_log_file_once() {
        let argv = vec![
            "agy".to_string(),
            "--resume".to_string(),
            "769a1150-ed3d-4e59-824b-58f839ebd08b".to_string(),
        ];
        let bound = bind(argv, "769a1150");
        assert_eq!(bound[1], "--log-file");
        assert!(bound[2].ends_with("769a1150-ed3d-4e59-824b-58f839ebd08b.log"));
        // Idempotent when --log-file is already present
        let bound2 = bind(bound.clone(), "769a1150");
        assert_eq!(bound2, bound);

        // Skips non-interactive flags and subcommands
        let ver = vec!["agy".to_string(), "--version".to_string()];
        assert_eq!(bind(ver.clone(), "769a1150"), ver);
        let models = vec!["agy".to_string(), "models".to_string()];
        assert_eq!(bind(models.clone(), "769a1150"), models);
        let conv = vec!["agy".to_string(), "conversations".to_string()];
        assert_eq!(bind(conv.clone(), "769a1150"), conv);
    }

    #[test]
    fn parses_orchestrator_vs_single_model_from_executor_metadata_blob() {
        fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut byte = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn encode_varint_field(field: u32, v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            encode_varint((field as u64) << 3, &mut out);
            encode_varint(v, &mut out);
            out
        }
        fn encode_len_delimited(field: u32, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            encode_varint(((field as u64) << 3) | 2, &mut out);
            encode_varint(payload.len() as u64, &mut out);
            out.extend_from_slice(payload);
            out
        }

        // Single-model Claude row: f10.f1.f28 = "claude-opus-5-5-medium", no f60
        let f1_claude = encode_len_delimited(28, b"claude-opus-5-5-medium");
        let mut f10_claude = encode_len_delimited(1, &f1_claude);
        f10_claude.extend_from_slice(&encode_len_delimited(2, &[0u8; 102]));
        let blob_claude = encode_len_delimited(10, &f10_claude);
        assert_eq!(
            parse_executor_metadata_blob(&blob_claude),
            Some(("claude-opus-5-5".to_string(), Some("medium".to_string())))
        );

        // Plain Gemini Neon row: has 4040-byte f10.f2 routing table, NO f10.f1.f60 — must NOT
        // be misclassified as Orchestrator!
        let f1_plain_neon = encode_len_delimited(28, b"gemini-4-neon-high");
        let mut f10_plain_neon = encode_len_delimited(1, &f1_plain_neon);
        f10_plain_neon.extend_from_slice(&encode_len_delimited(2, &[0u8; 4040]));
        let blob_plain_neon = encode_len_delimited(10, &f10_plain_neon);
        assert_eq!(
            parse_executor_metadata_blob(&blob_plain_neon),
            Some(("gemini-4-neon".to_string(), Some("high".to_string())))
        );

        // Orchestrator (Neon) row: f10.f1.f60 has field 1 = 1556, even when sub-turn uses helium
        let mut f1_orch_neon = encode_len_delimited(28, b"gemini-helium-high");
        f1_orch_neon.extend_from_slice(&encode_len_delimited(
            60,
            &encode_varint_field(1, ORCHESTRATOR_NEON_ENUM),
        ));
        let blob_orch_neon = encode_len_delimited(10, &encode_len_delimited(1, &f1_orch_neon));
        assert_eq!(
            parse_executor_metadata_blob(&blob_orch_neon),
            Some(("gemini-pro-orchestrator-neon".to_string(), None))
        );

        // Orchestrator (Carbon) row: f10.f1.f60 has field 1 = 1525
        let mut f1_orch_carbon = encode_len_delimited(28, b"gemini-4-neon-high");
        f1_orch_carbon.extend_from_slice(&encode_len_delimited(
            60,
            &encode_varint_field(1, ORCHESTRATOR_CARBON_ENUM),
        ));
        let blob_orch_carbon = encode_len_delimited(10, &encode_len_delimited(1, &f1_orch_carbon));
        assert_eq!(
            parse_executor_metadata_blob(&blob_orch_carbon),
            Some(("gemini-pro-orchestrator".to_string(), None))
        );
    }

    #[test]
    fn conversation_uuid_prefers_latest_tail_and_falls_back_to_head() {
        let tmp = std::env::temp_dir().join(format!(
            "corral-agy-long-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let initial_uuid = "11111111-1111-4111-8111-111111111111";
        let latest_uuid = "22222222-2222-4222-8222-222222222222";
        let filler = "noise log line without any conversation marker\n".repeat(3_500);
        assert!(filler.len() as u64 > LOG_TAIL_BYTES);

        // Head has initial UUID, tail has no markers -> falls back to head.
        fs::write(
            tmp.join("headonly.log"),
            format!("Created conversation {initial_uuid}\n{filler}"),
        )
        .unwrap();
        assert_eq!(
            conversation_uuid_for_hosted_ident_in(&tmp, "headonly"),
            Some(initial_uuid.to_string())
        );

        // Tail has newer Resuming marker -> picks latest UUID from tail.
        fs::write(
            tmp.join("tailnew.log"),
            format!("Created conversation {initial_uuid}\n{filler}Resuming conversation {latest_uuid}\n"),
        )
        .unwrap();
        assert_eq!(
            conversation_uuid_for_hosted_ident_in(&tmp, "tailnew"),
            Some(latest_uuid.to_string())
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn conversation_uuid_resolves_unique_resumed_full_uuid_log_by_prefix() {
        let tmp = std::env::temp_dir().join(format!(
            "corral-agy-prefix-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let resumed_uuid = "3419ff23-06ae-4e2b-9700-0b076e6fdabb";
        let switched_uuid = "99999999-1111-4111-8111-111111111111";
        fs::write(
            tmp.join(format!("{resumed_uuid}.log")),
            format!("Resuming conversation {resumed_uuid}\nCreated conversation {switched_uuid}\n"),
        )
        .unwrap();
        assert_eq!(
            conversation_uuid_for_hosted_ident_in(&tmp, "3419ff23"),
            Some(switched_uuid.to_string())
        );

        // Ambiguous prefix with two UUID logs must fail closed.
        let colliding_uuid = "3419ff23-ffff-4fff-8fff-ffffffffffff";
        fs::write(
            tmp.join(format!("{colliding_uuid}.log")),
            format!("Resuming conversation {colliding_uuid}\n"),
        )
        .unwrap();
        assert_eq!(
            conversation_uuid_for_hosted_ident_in(&tmp, "3419ff23"),
            None
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
