//! Session lifecycle mutations (`session.new`, `session.resume`, `session.restart`,
//! `session.copy`, `session.handoff`, `session.stop`, `session.delete`, `session.export`,
//! `session.interrupt`), input delivery (`input.*`), and bounded media reads (`media.*`).

mod pi_uploads;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};

use crate::config::{load_state_from, remote_dir};
use crate::media::{handle_media_file, handle_media_image};
use crate::protocol::{err_response, ok_response};
use crate::rpc::session_list::{mark_deleted_tombstones, release_deleted_tombstones};
use crate::rpc::{
    cwd_display_for, find_hosted_pane_for_key, load_cached_or_fresh_snapshot, now_unix_f64,
    resolve_canonical_session_key, runtime_display_name,
};
use crate::rpc_helpers::{
    interrupt_keys_for_runtime, is_active_runtime, load_cached_titles, load_session_rich_messages,
    resolve_session_title, stage_uploaded_file,
};
use crate::terminal::{ensure_manual_window_size, tmux_bin};
use crate::worker::RpcContext;

/// Waits briefly (up to 1s) after hosting a command to catch immediate non-zero
/// startup failures (missing binary, rejected flag, bad config) and surface the
/// exit code + last printed error line.
fn wait_for_startup_failure(socket: &str, tmux_name: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(1);
    let min_alive_check = Instant::now() + Duration::from_millis(350);
    while Instant::now() < deadline {
        let out = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                socket,
                "list-panes",
                "-t",
                tmux_name,
                "-F",
                "#{pane_dead} #{pane_dead_status}",
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let first = text.lines().next().unwrap_or("").trim();
                let mut parts = first.split_whitespace();
                let dead = parts.next().unwrap_or("0") == "1";
                let code = parts.next().unwrap_or("0");
                if dead {
                    let cap = std::process::Command::new(tmux_bin())
                        .args(["-L", socket, "capture-pane", "-p", "-t", tmux_name])
                        .output()
                        .ok()
                        .map(|c| String::from_utf8_lossy(&c.stdout).into_owned())
                        .unwrap_or_default();
                    let last_line = cap
                        .lines()
                        .map(str::trim)
                        .rfind(|l| !l.is_empty())
                        .unwrap_or("");
                    let _ = corral_core::scanner::kill_tmux_session_and_reap(socket, tmux_name);
                    if code != "0" {
                        if last_line.is_empty() {
                            return Err(format!("assistant exited immediately (code {code})"));
                        }
                        return Err(format!(
                            "assistant exited immediately (code {code}): {last_line}"
                        ));
                    }
                    return Ok(());
                }
                if Instant::now() >= min_alive_check {
                    let cap = std::process::Command::new(tmux_bin())
                        .args(["-L", socket, "capture-pane", "-p", "-t", tmux_name])
                        .output()
                        .ok()
                        .map(|c| String::from_utf8_lossy(&c.stdout).into_owned())
                        .unwrap_or_default();
                    if cap.lines().any(|l| !l.trim().is_empty()) {
                        break;
                    }
                }
            }
            _ => break,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::process::Command::new(tmux_bin())
        .args([
            "-L",
            socket,
            "set-option",
            "-p",
            "-t",
            tmux_name,
            "remain-on-exit",
            "off",
        ])
        .status();
    Ok(())
}

fn verify_pane_absent_after_kill(socket: &str, pane: &str) -> bool {
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        let status = std::process::Command::new(tmux_bin())
            .args(["-L", socket, "has-session", "-t", pane])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(s) if !s.success() => return true,
            Err(_) => return false,
            Ok(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    false
}

/// Fast non-blocking variant for `session.new` and `session.setModel` respawns:
/// returns immediately once tmux spawns the detached pane instead of blocking
/// 350-1000ms in `wait_for_startup_failure` while the agent TUI boots.
pub(crate) fn spawn_hosted_tmux_fast(
    runtime: &str,
    ident: &str,
    cwd: &str,
    argv: &[String],
    theme: Option<&[u8]>,
) -> Result<String, String> {
    spawn_hosted_tmux_inner(runtime, ident, cwd, argv, theme, false)
}

fn configured_tmux_sockets() -> &'static Mutex<HashSet<String>> {
    static SOCKETS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SOCKETS.get_or_init(|| Mutex::new(HashSet::new()))
}

const FRESH_PANE_SETTLE_WINDOW: Duration = Duration::from_secs(10);

fn freshly_spawned_panes() -> &'static Mutex<HashMap<String, Instant>> {
    static PANES: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    PANES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mark_pane_freshly_spawned(pane: &str) {
    let mut guard = freshly_spawned_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    guard.retain(|_, ts| now.duration_since(*ts) < FRESH_PANE_SETTLE_WINDOW);
    guard.insert(pane.to_string(), now);
}

fn take_freshly_spawned_pane(pane: &str) -> bool {
    let mut guard = freshly_spawned_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match guard.remove(pane) {
        Some(ts) => ts.elapsed() < FRESH_PANE_SETTLE_WINDOW,
        None => false,
    }
}

const INITIAL_PROMPT_BUSY_WINDOW: Duration = Duration::from_secs(60);

fn initial_prompt_busy_panes() -> &'static Mutex<HashMap<String, Instant>> {
    static BUSY: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn mark_pane_initial_prompt_busy(pane: &str) {
    let mut guard = initial_prompt_busy_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    guard.retain(|_, ts| now.duration_since(*ts) < INITIAL_PROMPT_BUSY_WINDOW);
    guard.insert(pane.to_string(), now);
}

pub(crate) fn is_pane_initial_prompt_busy(pane: &str) -> bool {
    let mut guard = initial_prompt_busy_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match guard.get(pane).copied() {
        Some(ts) if ts.elapsed() < INITIAL_PROMPT_BUSY_WINDOW => true,
        Some(_) => {
            guard.remove(pane);
            false
        }
        None => false,
    }
}

fn spawn_hosted_tmux(
    runtime: &str,
    ident: &str,
    cwd: &str,
    argv: &[String],
    theme: Option<&[u8]>,
) -> Result<String, String> {
    spawn_hosted_tmux_inner(runtime, ident, cwd, argv, theme, true)
}

fn spawn_hosted_tmux_inner(
    runtime: &str,
    ident: &str,
    cwd: &str,
    argv: &[String],
    theme: Option<&[u8]>,
    wait_for_startup: bool,
) -> Result<String, String> {
    if argv.is_empty() {
        return Err("empty launch argv".to_string());
    }
    let tmux_name = format!("corral-{runtime}-{ident}");
    let effective_cwd = if Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        corral_core::paths::home_dir().display().to_string()
    };
    let (bound_argv, identity_env) =
        corral_core::identity::hosted_identity_bindings(runtime, argv, &effective_cwd, ident);
    let socket = corral_core::paths::socket_for_session_name(&tmux_name);
    let conf_path = corral_tmux::prepare_keepalive_server(&socket);
    let theme_env = crate::terminal::theme_env_pairs(theme);
    let status = corral_tmux::tmux_cmd_for_socket(&socket)
        .arg("-f")
        .arg(&conf_path)
        .args([
            "new-session",
            "-d",
            "-s",
            &tmux_name,
            "-x",
            "120",
            "-y",
            "36",
            "-c",
            &effective_cwd,
            "-e",
            &format!("CORRAL_RUNTIME={runtime}"),
            "-e",
            &format!("CORRAL_SESSION_ID={ident}"),
        ])
        .args(&theme_env)
        .args(&identity_env)
        .arg("--")
        .args(&bound_argv)
        .status()
        .map_err(|e| format!("failed spawning hosted tmux session: {e}"))?;
    if !status.success() {
        return Err("failed spawning hosted tmux session".to_string());
    }
    let needs_socket_init = {
        let mut guard = configured_tmux_sockets()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(socket.clone())
    };
    if needs_socket_init {
        let _ = corral_tmux::ensure_truecolor_on_socket(&socket);
        ensure_manual_window_size(&socket);
    }
    if let Some(report) = theme {
        crate::terminal::send_theme_to_pane(&tmux_name, report);
    }
    if wait_for_startup {
        let _ = corral_tmux::tmux_cmd_for_socket(&socket)
            .args(["set-option", "-p", "-t", &tmux_name, "remain-on-exit", "on"])
            .status();
        wait_for_startup_failure(&socket, &tmux_name)?;
    } else {
        mark_pane_freshly_spawned(&tmux_name);
    }
    Ok(tmux_name)
}

/// Maximum time `input.*` waits for a freshly auto-resumed pane's TUI to
/// finish drawing its startup banner before injecting text (leaves comfortable
/// headroom inside the Apple client's 20-second RPC timeout).
const RESUME_INPUT_SETTLE_MAX_WAIT: Duration = Duration::from_secs(12);
const RESUME_INPUT_SETTLE_POLL: Duration = Duration::from_millis(250);
const RESUME_INPUT_SETTLE_STABLE_POLLS: usize = 4;

pub(crate) fn per_key_resume_lock(canonical_key: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.retain(|_, v| Arc::strong_count(v) > 1);
    }
    guard
        .entry(canonical_key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Waits for a freshly auto-resumed tmux pane to finish printing its startup
/// banner and settle (unchanged non-empty screen for ~1 s, bounded by
/// `max_wait`) so the first pasted message or Enter key is not swallowed while
/// the assistant is still initializing (`REMOTE_KNOWLEDGE_BASE.md` /
/// `MOBILE_REMOTE_DATA_PLANE_DESIGN.md` §11).
///
/// Fails fast if the resumed pane exits before becoming ready. If `max_wait`
/// expires while the pane is still alive (e.g. a live spinner or clock),
/// returns `Ok(())` so delivery proceeds without error.
fn wait_for_resumed_pane_ready(pane: &str, max_wait: Duration) -> Result<(), String> {
    let socket = corral_core::paths::socket_for_session_name(pane);
    wait_for_resumed_pane_ready_on_socket(&socket, pane, max_wait, RESUME_INPUT_SETTLE_POLL)
}

fn wait_for_resumed_pane_ready_on_socket(
    socket: &str,
    pane: &str,
    max_wait: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + max_wait;
    let mut last_screen: Option<String> = None;
    let mut stable_polls: usize = 0;

    while Instant::now() < deadline {
        let out = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                socket,
                "list-panes",
                "-t",
                pane,
                "-F",
                "#{pane_dead} #{pane_dead_status}",
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let first = text.lines().next().unwrap_or("").trim();
                let mut parts = first.split_whitespace();
                let dead = parts.next().unwrap_or("0") == "1";
                let code = parts.next().unwrap_or("0");
                if dead {
                    return Err(format!(
                        "resumed session exited before becoming ready (code {code})"
                    ));
                }
            }
            Ok(_) => {
                return Err("resumed session exited before becoming ready".to_string());
            }
            Err(e) => {
                return Err(format!("failed checking resumed session liveness: {e}"));
            }
        }

        let cap = std::process::Command::new(tmux_bin())
            .args(["-L", socket, "capture-pane", "-p", "-t", pane])
            .output()
            .ok()
            .filter(|c| c.status.success())
            .map(|c| String::from_utf8_lossy(&c.stdout).trim().to_string())
            .unwrap_or_default();

        if !cap.is_empty() {
            if last_screen.as_deref() == Some(cap.as_str()) {
                stable_polls += 1;
                if stable_polls >= RESUME_INPUT_SETTLE_STABLE_POLLS {
                    return Ok(());
                }
            } else {
                last_screen = Some(cap);
                stable_polls = 0;
            }
        } else {
            last_screen = None;
            stable_polls = 0;
        }

        std::thread::sleep(poll_interval);
    }

    Ok(())
}

/// Ensures `key` has a live hosted tmux pane, auto-resuming a stopped session
/// when possible. Returns `(pane_name, resumed_now)` where `resumed_now` is
/// `true` only when this call freshly spawned the tmux pane.
fn ensure_hosted_pane_for_input(
    key: &str,
    ctx: Option<&RpcContext>,
    theme: Option<&[u8]>,
) -> Result<(String, bool), (&'static str, String)> {
    if let Some(existing) = find_hosted_pane_for_key(key) {
        return Ok((existing, false));
    }
    if key.starts_with("shell:") {
        return Err(("not_found", "session is not hosted in tmux".to_string()));
    }
    let canonical = resolve_canonical_session_key(key);
    let key_lock = per_key_resume_lock(&canonical);
    let _guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(existing) =
        find_hosted_pane_for_key(key).or_else(|| find_hosted_pane_for_key(&canonical))
    {
        return Ok((existing, false));
    }

    // Release any warm chat-mode ACP process before spawning tmux resume so
    // the two backends never contend on the same native session.
    crate::acp_chat::global_acp_chat_manager().release_for_handover(&canonical);

    let (runtime, sid) = canonical
        .split_once(':')
        .ok_or_else(|| ("usage_error", "key must be <runtime>:<id>".to_string()))?;
    if !is_active_runtime(runtime) {
        return Err((
            "usage_error",
            format!("unsupported or dormant runtime: {runtime}"),
        ));
    }
    let resolved = corral_core::search_index::global_search_service()
        .find_session_info(&canonical)
        .or_else(|| {
            let opts = seshkit_core::parsers::ScanOptions {
                limit: 500,
                include_missing_cwd: true,
                home: corral_core::paths::home_dir(),
            };
            seshkit_core::commands::resolve_ref(&canonical, &opts).ok()
        });
    let default_home = corral_core::paths::home_dir().display().to_string();
    let cwd = resolved
        .as_ref()
        .map(|r| r.cwd.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_home);
    let path = resolved
        .as_ref()
        .map(|r| r.path.clone())
        .unwrap_or_default();
    let argv = corral_core::control::prepare_resume_argv(runtime, sid, &path, &cwd)
        .map_err(|error| ("unavailable", error.message))?;
    let ident: String = sid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let tmux_name =
        spawn_hosted_tmux(runtime, &ident, &cwd, &argv, theme).map_err(|m| ("unavailable", m))?;
    notify_hosted_sessions_mutated(ctx);
    Ok((tmux_name, true))
}

pub(crate) fn auto_resume_hosted_session(
    key: &str,
    ctx: Option<&RpcContext>,
    theme: Option<&[u8]>,
) -> Result<String, String> {
    ensure_hosted_pane_for_input(key, ctx, theme)
        .map(|(pane, _)| pane)
        .map_err(|(_, msg)| msg)
}

fn fresh_short_ident() -> String {
    let mut rand_bytes = [0u8; 4];
    let _ = getrandom::getrandom(&mut rand_bytes);
    format!("{:08x}", u32::from_be_bytes(rand_bytes))
}

fn fresh_uuid_v4() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

pub(crate) fn clone_cursor_session_dir(src_path: &str) -> Option<(String, PathBuf)> {
    let p = Path::new(src_path);
    let src_dir = if p.is_dir() { p } else { p.parent()? };
    if !src_dir.is_dir() {
        return None;
    }
    let parent = src_dir.parent()?;
    let new_id = fresh_uuid_v4();
    let dst_dir = parent.join(&new_id);
    if dst_dir.exists() || copy_dir_recursive(src_dir, &dst_dir).is_err() {
        let _ = std::fs::remove_dir_all(&dst_dir);
        return None;
    }
    let meta_path = dst_dir.join("meta.json");
    if let Ok(raw) = std::fs::read_to_string(&meta_path) {
        if let Ok(mut meta) = serde_json::from_str::<Value>(&raw) {
            let now_ms = (now_unix_f64() * 1000.0) as u64;
            if let Some(obj) = meta.as_object_mut() {
                if let Some(title) = obj.get("title").and_then(Value::as_str).map(str::to_string) {
                    if !title.ends_with(" (copy)") && !title.ends_with("（副本）") {
                        obj.insert("title".into(), json!(format!("{title} (copy)")));
                    }
                }
                obj.insert("updatedAtMs".into(), json!(now_ms));
                obj.entry("createdAtMs".to_string())
                    .or_insert_with(|| json!(now_ms));
            }
            if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
                let _ = std::fs::write(&meta_path, bytes);
            }
        }
    }
    Some((new_id, dst_dir))
}

fn clone_opencode_session_id(db_path: &Path, source_id: &str) -> Option<String> {
    if !db_path.is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open(db_path).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(2000));
    let mut rnd = [0u8; 20];
    let _ = getrandom::getrandom(&mut rnd);
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let suffix: String = rnd
        .iter()
        .map(|b| ALPH[usize::from(*b) % ALPH.len()] as char)
        .collect();
    let new_id = format!("ses_{suffix}");
    let now_ms = (now_unix_f64() * 1000.0) as i64;

    // Try v1 `session` table first.
    let v1_exists: bool = conn
        .query_row(
            "SELECT 1 FROM session WHERE id = ?1",
            rusqlite::params![source_id],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if v1_exists {
        let tx = conn.unchecked_transaction().ok()?;
        let ok = tx
            .execute(
                "INSERT INTO session (id, project_id, parent_id, slug, directory, title, version, share_url, summary_additions, summary_deletions, summary_files, summary_diffs, time_created, time_updated, time_compacting, time_archived)
                 SELECT ?1, project_id, NULL, slug, directory, title || ' (copy)', version, NULL, summary_additions, summary_deletions, summary_files, summary_diffs, ?2, ?2, NULL, NULL
                 FROM session WHERE id = ?3",
                rusqlite::params![new_id, now_ms, source_id],
            )
            .is_ok();
        if ok {
            let mut msg_stmt = tx
                .prepare("SELECT id, time_created, data FROM message WHERE session_id = ?1")
                .ok()?;
            let msgs: Vec<(String, i64, String)> = msg_stmt
                .query_map(rusqlite::params![source_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .ok()?
                .flatten()
                .collect();
            drop(msg_stmt);
            for (idx, (old_mid, tc, data)) in msgs.iter().enumerate() {
                let new_mid = format!("msg_{suffix}{idx:04x}");
                let _ = tx.execute(
                    "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![new_mid, new_id, tc, now_ms, data],
                );
                let mut part_stmt = tx
                    .prepare("SELECT time_created, data FROM part WHERE session_id = ?1 AND message_id = ?2")
                    .ok()?;
                let parts: Vec<(i64, String)> = part_stmt
                    .query_map(rusqlite::params![source_id, old_mid], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .ok()?
                    .flatten()
                    .collect();
                drop(part_stmt);
                for (pidx, (ptc, pdata)) in parts.iter().enumerate() {
                    let new_pid = format!("prt_{suffix}{idx:03x}{pidx:03x}");
                    let _ = tx.execute(
                        "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        rusqlite::params![new_pid, new_mid, new_id, ptc, now_ms, pdata],
                    );
                }
            }
            if tx.commit().is_ok() {
                return Some(new_id);
            }
        }
        return None;
    }

    // Try v2 `session_v2` table.
    let v2_exists: bool = conn
        .query_row(
            "SELECT 1 FROM session_v2 WHERE id = ?1",
            rusqlite::params![source_id],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if v2_exists {
        let tx = conn.unchecked_transaction().ok()?;
        let max_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM session_message WHERE session_id = ?1",
                rusqlite::params![source_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let ok = tx
            .execute(
                "INSERT INTO session_v2 (id, project_id, parent_id, fork_session_id, fork_boundary, slug, directory, title, version, time_created, time_updated)
                 SELECT ?1, project_id, NULL, ?2, ?3, slug, directory, title || ' (copy)', version, ?4, ?4
                 FROM session_v2 WHERE id = ?2",
                rusqlite::params![new_id, source_id, max_seq, now_ms],
            )
            .is_ok();
        if ok {
            let mut stmt = tx
                .prepare("SELECT id, seq, type, data, time_created FROM session_message WHERE session_id = ?1 ORDER BY seq ASC")
                .ok()?;
            let rows: Vec<(String, i64, String, String, i64)> = stmt
                .query_map(rusqlite::params![source_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .ok()?
                .flatten()
                .collect();
            drop(stmt);
            for (idx, (_old_mid, seq, mtype, data, tc)) in rows.iter().enumerate() {
                let new_mid = format!("msg_{suffix}{idx:04x}");
                let _ = tx.execute(
                    "INSERT INTO session_message (id, session_id, seq, type, data, time_created) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![new_mid, new_id, seq, mtype, data, tc],
                );
            }
            if tx.commit().is_ok() {
                return Some(new_id);
            }
        }
    }
    None
}

fn opencode_supports_fork_flag() -> bool {
    std::process::Command::new("opencode")
        .arg("--help")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("--fork"))
}

fn build_native_fork_plan(
    source_rt: &str,
    source_sid: &str,
    info: &seshkit_core::models::SessionInfo,
    cwd: &str,
) -> Option<(String, Vec<String>)> {
    match source_rt {
        "pi" if !Path::new(&info.path).is_file() => None,
        "claude" | "codex" | "pi" => {
            let id = if source_rt == "codex" {
                source_sid
            } else {
                &info.id
            };
            let argv = corral_core::control::prepare_fork_argv(
                source_rt,
                id,
                &info.path,
                cwd,
                source_rt != "codex",
            )
            .ok()?;
            Some((fresh_short_ident(), argv))
        }
        "opencode" if opencode_supports_fork_flag() => {
            let argv =
                corral_core::control::prepare_fork_argv(source_rt, &info.id, &info.path, cwd, true)
                    .ok()?;
            Some((fresh_short_ident(), argv))
        }
        "opencode" => {
            let db_path = if !info.path.is_empty() && Path::new(&info.path).is_file() {
                PathBuf::from(&info.path)
            } else {
                corral_core::paths::home_dir()
                    .join(".local")
                    .join("share")
                    .join("opencode")
                    .join("opencode.db")
            };
            let cloned_id = clone_opencode_session_id(&db_path, &info.id)?;
            let argv = corral_core::control::prepare_resume_argv(
                "opencode",
                &cloned_id,
                &db_path.display().to_string(),
                cwd,
            )
            .ok()?;
            Some((cloned_id, argv))
        }
        "cursor" => {
            let (cloned_id, dst_dir) = clone_cursor_session_dir(&info.path)?;
            let argv = corral_core::control::build_resume_argv(
                "cursor",
                &cloned_id,
                &dst_dir.display().to_string(),
                cwd,
            )?;
            Some((cloned_id, argv))
        }
        _ => None,
    }
}

/// Verifies that an explicitly requested `session.new` working directory falls
/// within a known project root or `cwd_whitelist` (matching `REMOTE_KNOWLEDGE_BASE.md`).
pub(crate) fn assert_cwd_allowed(
    cwd: &str,
    known_projects: &[String],
    whitelist: &[String],
) -> Result<(), String> {
    let expand = |raw: &str| -> PathBuf {
        let trimmed = raw.trim();
        let home = corral_core::paths::home_dir();
        if trimmed == "~" {
            home
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(trimmed)
        }
    };
    let target = std::fs::canonicalize(expand(cwd))
        .map_err(|_| format!("invalid or missing project directory: {cwd}"))?;
    if !target.is_dir() {
        return Err(format!("project path is not a directory: {cwd}"));
    }
    for root in known_projects.iter().chain(whitelist.iter()) {
        if root.trim().is_empty() {
            continue;
        }
        if let Ok(allowed) = std::fs::canonicalize(expand(root)) {
            if target == allowed || target.starts_with(&allowed) {
                return Ok(());
            }
        }
    }
    Err(format!(
        "directory is not in known projects or cwd_whitelist: {}",
        target.display()
    ))
}

fn spawn_session_with_options(
    runtime: &str,
    cwd: &str,
    model: Option<&str>,
    initial_prompt: Option<&str>,
    theme: Option<&[u8]>,
) -> Result<Value, (&'static str, String)> {
    if !is_active_runtime(runtime) {
        return Err((
            "usage_error",
            format!("unsupported or dormant runtime: {runtime}"),
        ));
    }
    let abs_cwd = Path::new(cwd).is_absolute().then_some(cwd);
    let has_initial_prompt = initial_prompt.map(str::trim).is_some_and(|s| !s.is_empty());
    let extra_args = if has_initial_prompt {
        seshctl_core::runtime::owned_terminal_args(runtime)
    } else {
        Vec::new()
    };
    let mut argv = seshctl_core::runtime::build_create_plan(
        runtime,
        abs_cwd,
        &seshctl_core::runtime::CreatePlanOptions {
            model,
            auto_approve: true,
            extra_args: &extra_args,
            ..Default::default()
        },
    )
    .ok()
    .map(|p| p.argv)
    .or_else(|| corral_core::control::build_create_argv(runtime, cwd))
    .ok_or_else(|| {
        (
            "usage_error",
            format!("unsupported or unavailable runtime: {runtime}"),
        )
    })?;

    // If no explicit model was requested on `session.new`, apply the user's
    // remembered Corral default model & effort for this runtime so the launched
    // agent matches what the client shows on frame 0.
    if model.is_none() {
        let (saved_m, saved_e) = crate::model_switch::load_runtime_default(runtime);
        if saved_m.is_some() || saved_e.is_some() {
            let extra = crate::model_switch::build_resume_extra_argv(
                runtime,
                saved_m.as_deref(),
                saved_e.as_deref(),
            );
            argv = crate::model_switch::apply_switch_argv_to_plan(runtime, argv, &extra);
        }
    }

    let mut rand_bytes = [0u8; 4];
    let _ = getrandom::getrandom(&mut rand_bytes);
    let ident = format!("{:08x}", u32::from_be_bytes(rand_bytes));
    let tmux_name = spawn_hosted_tmux_fast(runtime, &ident, cwd, &argv, theme)
        .map_err(|msg| ("unavailable", msg))?;

    if let Some(prompt_text) = initial_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        mark_pane_initial_prompt_busy(&tmux_name);
        let pane_clone = tmux_name.clone();
        let text_clone = prompt_text.to_string();
        let runtime_clone = runtime.to_string();
        std::thread::spawn(move || {
            let backend = corral_core::control::bound_asc_backend(&pane_clone);
            let _ = backend.submit_text_verified(&pane_clone, &text_clone, &runtime_clone, true);
        });
    }

    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        crate::model_switch::record_switch_override(runtime, &ident, Some(m), None);
    }
    let (cur_model, cur_effort) = crate::model_switch::resolve_session_model(runtime, &ident, "");

    let has_initial_prompt = initial_prompt.map(str::trim).is_some_and(|s| !s.is_empty());
    let key = format!("{runtime}:{ident}");
    crate::message_cache::global_message_cache().mark_fresh_placeholder(&key);
    let now = now_unix_f64();
    let initial_attention = if has_initial_prompt {
        "working"
    } else {
        "none"
    };
    let initial_marker = if has_initial_prompt { "working" } else { "" };
    Ok(json!({
        "session": {
            "key": key,
            "runtime": runtime,
            "id": ident,
            "short_id": ident,
            "corral_id": "",
            "title": format!("{} · 新会话", runtime_display_name(runtime)),
            "cwd": cwd,
            "cwd_display": cwd_display_for(cwd),
            "mtime": now,
            "time": "just now",
            "size_kb": 0.0,
            "status": "",
            "live": true,
            "hosted": true,
            "keepalive_name": tmux_name,
            "attention": initial_attention,
            "marker": initial_marker,
            "needs_attention": true,
            "last_user": initial_prompt.unwrap_or(""),
            "last_agent": "",
            "completion_id": "",
            "model": cur_model,
            "reasoning_level": cur_effort,
            "rich": true,
            "pinned": false,
        }
    }))
}

/// Submit key for chat-mode `input.text`.
///
/// Client chat sends always steer into a running turn, never park as a
/// follow-up (owner ruling 2026-09-11, Antigravity correction 2026-11-18;
/// see `REMOTE_KNOWLEDGE_BASE.md`). Antigravity's default `queuedMessages =
/// "queue"` turns a mid-turn `Enter` into a queued follow-up, so it submits
/// with the runtime's steering key (`M-m`), which also submits normally when
/// idle. Only a `waiting` session (the agent asked a question) keeps `Enter`.
/// `attention` is resolved lazily so other runtimes pay nothing.
pub(crate) fn input_submit_key(
    runtime: &str,
    attention: impl FnOnce() -> Option<String>,
) -> &'static str {
    choose_input_submit_key(
        seshctl_core::runtime::steering_submit_key(runtime),
        attention,
    )
}

fn choose_input_submit_key(
    steering_key: &'static str,
    attention: impl FnOnce() -> Option<String>,
) -> &'static str {
    if steering_key == seshctl_core::runtime::SUBMIT_KEY_ENTER {
        return steering_key;
    }
    if attention().as_deref() == Some("waiting") {
        return seshctl_core::runtime::SUBMIT_KEY_ENTER;
    }
    steering_key
}

/// Chat-mode text delivery into a hosted pane with steering semantics.
fn submit_input_text(
    backend: &seshctl_core::terminal::TmuxBackend,
    pane: &str,
    text: &str,
    runtime: &str,
    submit: bool,
    attention: impl FnOnce() -> Option<String>,
) -> Result<(), seshctl_core::errors::ControlError> {
    let submit_key = input_submit_key(runtime, attention);
    backend.submit_text_verified_with_key(pane, text, runtime, submit, submit_key)
}

/// Returns true if `method` is a session lifecycle, input, or media action RPC.
pub fn handles_session_action_method(method: &str) -> bool {
    matches!(
        method,
        "input.text"
            | "input.keys"
            | "input.question"
            | "input.image"
            | "input.file"
            | "media.image"
            | "media.file"
            | "session.interrupt"
            | "session.new"
            | "session.resume"
            | "session.restart"
            | "session.restartStatus"
            | "session.copy"
            | "session.handoff"
            | "session.stop"
            | "session.delete"
            | "session.export"
    )
}

fn notify_hosted_sessions_mutated(ctx: Option<&RpcContext>) {
    corral_core::attention::notify_daemon_wake();
    crate::rpc::invalidate_hosted_sessions_cache();
    if let Some(c) = ctx {
        let payload = crate::rpc::session_list::build_sessions_list_payload(&json!({}));
        if let Some(ver) = payload.get("version").and_then(Value::as_str) {
            c.hub.broadcast_sessions_if_changed(ver, payload.clone());
        }
    }
}

pub fn handle_session_action_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Value {
    match method {
        "input.text" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some(text) = params.get("text").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: text");
            };
            let cmd_id = params
                .get("command_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !cmd_id.is_empty() {
                match crate::command_receipts::global_receipts().begin(cmd_id, "input.text", key) {
                    crate::command_receipts::ReceiptBegin::Duplicate(prev) => {
                        return ok_response(req_id, prev);
                    }
                    crate::command_receipts::ReceiptBegin::InFlight => {
                        return ok_response(
                            req_id,
                            json!({ "ok": true, "status": "dispatching", "command_id": cmd_id }),
                        );
                    }
                    crate::command_receipts::ReceiptBegin::New => {}
                }
            }
            let submit = params
                .get("submit")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let theme = crate::rpc::remember_client_theme(ctx, params);
            crate::message_cache::global_message_cache().clear_fresh_placeholder(key);
            // Wait for any in-flight `session.setModel` respawn on the same key
            // and converge any deferred model switch once idle, then release
            // before `ensure_hosted_pane_for_input` (which acquires the same lock).
            let canonical_for_lock = crate::rpc::resolve_canonical_session_key(key);
            crate::rpc::sessions::flush_pending_model_switch_if_idle(
                &canonical_for_lock,
                theme.as_deref(),
            );
            {
                let key_lock = per_key_resume_lock(&canonical_for_lock);
                drop(key_lock.lock().unwrap_or_else(|e| e.into_inner()));
            }
            // Chat-mode ACP fast path: when submitting plain text to an unhosted
            // session whose runtime supports silent ACP resume (e.g. Antigravity
            // `agy acp`, OpenCode `opencode acp`, or installed `codex-acp` /
            // `claude-agent-acp`), execute over persistent warm ACP stdio with
            // live token streaming instead of booting a full tmux PTY. Falls back
            // transparently to tmux if ACP spawn/resume fails.
            if submit
                && !key.starts_with("shell:")
                && !crate::model_switch::has_pending_switch(&canonical_for_lock)
                && find_hosted_pane_for_key(key).is_none()
                && find_hosted_pane_for_key(&canonical_for_lock).is_none()
            {
                if let Some((acp_rt, acp_sid)) = canonical_for_lock.split_once(':') {
                    if is_active_runtime(acp_rt)
                        && crate::acp_chat::is_eligible_for_chat_acp(acp_rt)
                    {
                        let acp_result = {
                            let key_lock = per_key_resume_lock(&canonical_for_lock);
                            let _guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());
                            if find_hosted_pane_for_key(key).is_some()
                                || find_hosted_pane_for_key(&canonical_for_lock).is_some()
                            {
                                None
                            } else {
                                let resolved = corral_core::search_index::global_search_service()
                                    .find_session_info(&canonical_for_lock)
                                    .or_else(|| {
                                        let opts = seshkit_core::parsers::ScanOptions {
                                            limit: 500,
                                            include_missing_cwd: true,
                                            home: corral_core::paths::home_dir(),
                                        };
                                        seshkit_core::commands::resolve_ref(
                                            &canonical_for_lock,
                                            &opts,
                                        )
                                        .ok()
                                    });
                                let default_home =
                                    corral_core::paths::home_dir().display().to_string();
                                let cwd = resolved
                                    .as_ref()
                                    .map(|r| r.cwd.clone())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(default_home);
                                crate::acp_chat::global_acp_chat_manager()
                                    .submit_turn(&canonical_for_lock, acp_rt, acp_sid, &cwd, text)
                                    .ok()
                            }
                        };
                        if let Some(res) = acp_result {
                            let now = corral_core::attention::now_unix_f64();
                            let _ = corral_core::attention::mark_turn_submitted(
                                &corral_core::paths::attention_db_path(),
                                acp_rt,
                                acp_sid,
                                now,
                            );
                            corral_core::attention::notify_daemon_wake();
                            if let Some(c) = ctx {
                                let cmd_id_opt = params.get("command_id").and_then(Value::as_str);
                                c.hub.broadcast_session_input_echo(key, text, cmd_id_opt);
                                let payload = crate::rpc::session_list::build_sessions_list_payload(
                                    &json!({}),
                                );
                                if let Some(ver) = payload
                                    .get("version")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                {
                                    c.hub.broadcast_sessions_if_changed(&ver, payload);
                                }
                            }
                            let payload = json!({
                                "ok": true,
                                "status": "delivered",
                                "backend": "acp",
                                "reused": res.reused_warm,
                                "turn_id": res.turn_id,
                            });
                            if !cmd_id.is_empty() {
                                crate::command_receipts::global_receipts()
                                    .complete(cmd_id, &payload);
                            }
                            return ok_response(req_id, payload);
                        }
                    }
                }
            }
            let (pane, resumed) = match ensure_hosted_pane_for_input(key, ctx, theme.as_deref()) {
                Ok(pair) => pair,
                Err((code, msg)) => {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(cmd_id, code, &msg);
                    }
                    return err_response(req_id, code, &msg);
                }
            };
            if resumed || take_freshly_spawned_pane(&pane) {
                if let Err(msg) = wait_for_resumed_pane_ready(&pane, RESUME_INPUT_SETTLE_MAX_WAIT) {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(
                            cmd_id,
                            "unavailable",
                            &msg,
                        );
                    }
                    return err_response(req_id, "unavailable", &msg);
                }
            }
            let canonical = crate::rpc::resolve_canonical_session_key(key);
            let staged = if submit && canonical.starts_with("pi:") {
                match pi_uploads::take(ctx, &canonical, &pane, text) {
                    Ok(batch) => batch,
                    Err(msg) => {
                        if !cmd_id.is_empty() {
                            crate::command_receipts::global_receipts()
                                .fail(cmd_id, "conflict", msg);
                        }
                        return err_response(req_id, "conflict", msg);
                    }
                }
            } else {
                None
            };
            let display_text = text;
            let text = staged.as_deref().unwrap_or(text);
            let runtime = canonical
                .split_once(':')
                .map(|(rt, _)| rt)
                .unwrap_or_else(|| key.split_once(':').map(|(rt, _)| rt).unwrap_or(""));
            let backend = corral_core::control::bound_asc_backend(&pane);
            let target = if submit && matches!(runtime, "opencode" | "cursor" | "antigravity") {
                crate::rpc::sessions::resolve_input_target(&canonical)
            } else {
                None
            };
            let delivery = if !submit {
                // Interactive terminal paste (`⌘V` / dictation): paste immediately
                // via `tmux paste-buffer -p` under the pane lock without chat-composer
                // readiness waits or dialog heuristics.
                backend.acquire_pane_lock(&pane).and_then(|_lock| {
                    crate::terminal::paste_raw_terminal_text(&pane, text)
                        .map_err(seshctl_core::errors::ControlError::unavailable)
                })
            } else {
                match target {
                    Some((state, id)) if state == "working" => {
                        corral_core::control::steering::steer(&backend, &pane, runtime, &id, text)
                    }
                    other => submit_input_text(&backend, &pane, text, runtime, submit, || {
                        other.map(|(state, _)| state)
                    }),
                }
            };
            match delivery {
                Ok(()) => {
                    if submit {
                        if let Some((rt, sid)) = canonical.split_once(':') {
                            let now = corral_core::attention::now_unix_f64();
                            let _ = corral_core::attention::mark_turn_submitted(
                                &corral_core::paths::attention_db_path(),
                                rt,
                                sid,
                                now,
                            );
                            corral_core::attention::notify_daemon_wake();
                        }
                        if let Some(c) = ctx {
                            let cmd_id = params.get("command_id").and_then(Value::as_str);
                            c.hub
                                .broadcast_session_input_echo(key, display_text, cmd_id);
                            let payload =
                                crate::rpc::session_list::build_sessions_list_payload(&json!({}));
                            if let Some(ver) = payload
                                .get("version")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                            {
                                c.hub.broadcast_sessions_if_changed(&ver, payload);
                            }
                        }
                    }
                    let payload = json!({ "ok": true, "status": "delivered", "pane": pane });
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => {
                    if !cmd_id.is_empty() {
                        if e.code == "uncertain_delivery" {
                            crate::command_receipts::global_receipts()
                                .mark_uncertain(cmd_id, &e.code, &e.message);
                        } else {
                            crate::command_receipts::global_receipts()
                                .fail(cmd_id, &e.code, &e.message);
                        }
                    }
                    err_response(req_id, &e.code, &e.message)
                }
            }
        }
        "input.keys" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let keys: Vec<String> = params
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if keys.is_empty() {
                return err_response(req_id, "usage_error", "keys array must be non-empty");
            }
            let theme = crate::rpc::remember_client_theme(ctx, params);
            let canonical_for_lock = crate::rpc::resolve_canonical_session_key(key);
            crate::rpc::sessions::flush_pending_model_switch_if_idle(
                &canonical_for_lock,
                theme.as_deref(),
            );
            let (pane, resumed) = match ensure_hosted_pane_for_input(key, ctx, theme.as_deref()) {
                Ok(pair) => pair,
                Err((code, msg)) => return err_response(req_id, code, &msg),
            };
            if resumed || take_freshly_spawned_pane(&pane) {
                if let Err(msg) = wait_for_resumed_pane_ready(&pane, RESUME_INPUT_SETTLE_MAX_WAIT) {
                    return err_response(req_id, "unavailable", &msg);
                }
            }
            let backend = corral_core::control::bound_asc_backend(&pane);
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            match backend.send_keys(&pane, &refs) {
                Ok(()) => ok_response(
                    req_id,
                    json!({ "ok": true, "status": "delivered", "pane": pane }),
                ),
                Err(e) => err_response(req_id, &e.code, &e.message),
            }
        }
        "input.question" => {
            let Some(raw_key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let canonical = crate::rpc::resolve_canonical_session_key(raw_key);
            let pane =
                find_hosted_pane_for_key(&canonical).or_else(|| find_hosted_pane_for_key(raw_key));
            if let Some(answers) = params.get("answers").filter(|v| v.is_array()) {
                let request_id = params
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cache = crate::message_cache::global_message_cache();
                let (q_session, prompts) = if let Ok(info) = cache.resolve_session_info(&canonical)
                {
                    let msgs = cache
                        .get_or_load(&info, true)
                        .map(|(m, _)| m)
                        .unwrap_or_default();
                    let qs = crate::questions::QuestionSession {
                        key: info.key(),
                        runtime: info.source.clone(),
                        id: info.id.clone(),
                        cwd: info.cwd.clone(),
                        path: info.path.clone(),
                        live: info.live || pane.is_some(),
                        pane: pane.clone(),
                    };
                    let ps = crate::questions::pending_prompts(&qs, &msgs);
                    (qs, ps)
                } else {
                    let (rt, sid) = canonical.split_once(':').unwrap_or(("", &canonical));
                    let qs = crate::questions::QuestionSession {
                        key: canonical.clone(),
                        runtime: rt.to_string(),
                        id: sid.to_string(),
                        cwd: String::new(),
                        path: String::new(),
                        live: pane.is_some(),
                        pane: pane.clone(),
                    };
                    (qs, Vec::new())
                };
                let resp = crate::questions::answer(&q_session, &prompts, request_id, answers);
                return ok_response(req_id, resp);
            }
            let Some(pane) = pane else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            let answer = params
                .get("text")
                .or_else(|| params.get("answer"))
                .or_else(|| params.get("option"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    params
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|i| (i + 1).to_string())
                })
                .unwrap_or_default();
            let backend = corral_core::control::bound_asc_backend(&pane);
            let res = if answer.is_empty() {
                backend.send_keys(&pane, &["Enter"])
            } else {
                backend.submit_text(&pane, &answer, true)
            };
            match res {
                Ok(()) => ok_response(
                    req_id,
                    json!({ "ok": true, "status": "delivered", "pane": pane }),
                ),
                Err(e) => err_response(req_id, &e.code, &e.message),
            }
        }
        "input.image" | "input.file" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some(b64) = params.get("data").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: data");
            };
            let Ok(chunk_bytes) = BASE64_STD.decode(b64) else {
                return err_response(req_id, "usage_error", "invalid base64 data");
            };
            let default_name = if method == "input.image" {
                "image.jpg"
            } else {
                "attachment.bin"
            };
            let filename = params
                .get("filename")
                .or_else(|| params.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_name);

            let chunk_count = params
                .get("chunk_count")
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            let chunk_index = params
                .get("chunk_index")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let upload_id = params
                .get("upload_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            let cmd_id = params
                .get("command_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            const MAX_UPLOAD_BYTES: usize = 20 * 1024 * 1024;
            const MAX_UPLOAD_CHUNKS: usize = 32;

            let bytes = if chunk_count > 1 && !upload_id.is_empty() {
                if chunk_count > MAX_UPLOAD_CHUNKS || chunk_index >= chunk_count {
                    return err_response(
                        req_id,
                        "usage_error",
                        "invalid chunk_index or chunk_count exceeds limit (32)",
                    );
                }
                type ChunkSlots = Vec<Option<Vec<u8>>>;
                type ChunkBuffer = std::sync::Mutex<std::collections::HashMap<String, ChunkSlots>>;
                static CHUNKS: std::sync::OnceLock<ChunkBuffer> = std::sync::OnceLock::new();
                let map =
                    CHUNKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
                let mut guard = match map.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return err_response(req_id, "unavailable", "upload buffer lock poisoned")
                    }
                };
                let slots = guard
                    .entry(upload_id.to_string())
                    .or_insert_with(|| vec![None; chunk_count]);
                if slots.len() != chunk_count {
                    guard.remove(upload_id);
                    return err_response(
                        req_id,
                        "usage_error",
                        "mismatched chunk_count for upload_id",
                    );
                }
                slots[chunk_index] = Some(chunk_bytes);
                let total_so_far: usize = slots.iter().flatten().map(|c| c.len()).sum();
                if total_so_far > MAX_UPLOAD_BYTES {
                    guard.remove(upload_id);
                    return err_response(req_id, "usage_error", "upload exceeds 20 MiB limit");
                }
                let received = slots.iter().filter(|s| s.is_some()).count();
                if received < chunk_count {
                    return ok_response(
                        req_id,
                        json!({
                            "ok": true,
                            "status": "partial",
                            "upload_id": upload_id,
                            "received": received,
                            "chunk_count": chunk_count,
                        }),
                    );
                }
                let assembled_slots = guard.remove(upload_id).unwrap_or_default();
                let mut full = Vec::with_capacity(total_so_far);
                for part in assembled_slots.into_iter().flatten() {
                    full.extend_from_slice(&part);
                }
                full
            } else {
                if chunk_bytes.len() > MAX_UPLOAD_BYTES {
                    return err_response(req_id, "usage_error", "upload exceeds 20 MiB limit");
                }
                chunk_bytes
            };

            if !cmd_id.is_empty() {
                match crate::command_receipts::global_receipts().begin(cmd_id, method, key) {
                    crate::command_receipts::ReceiptBegin::Duplicate(prev) => {
                        return ok_response(req_id, prev);
                    }
                    crate::command_receipts::ReceiptBegin::InFlight => {
                        return ok_response(
                            req_id,
                            json!({ "ok": true, "status": "dispatching", "command_id": cmd_id }),
                        );
                    }
                    crate::command_receipts::ReceiptBegin::New => {}
                }
            }

            let theme = crate::rpc::remember_client_theme(ctx, params);
            let canonical_for_lock = crate::rpc::resolve_canonical_session_key(key);
            crate::rpc::sessions::flush_pending_model_switch_if_idle(
                &canonical_for_lock,
                theme.as_deref(),
            );
            let (pane, resumed) = match ensure_hosted_pane_for_input(key, ctx, theme.as_deref()) {
                Ok(pair) => pair,
                Err((code, msg)) => {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(cmd_id, code, &msg);
                    }
                    return err_response(req_id, code, &msg);
                }
            };
            if resumed || take_freshly_spawned_pane(&pane) {
                if let Err(msg) = wait_for_resumed_pane_ready(&pane, RESUME_INPUT_SETTLE_MAX_WAIT) {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(
                            cmd_id,
                            "unavailable",
                            &msg,
                        );
                    }
                    return err_response(req_id, "unavailable", &msg);
                }
            }

            let saved = match stage_uploaded_file(filename, &bytes) {
                Ok(p) => p,
                Err(e) => {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(cmd_id, "unavailable", &e);
                    }
                    return err_response(req_id, "unavailable", &e);
                }
            };
            let path_str = saved.display().to_string();
            if canonical_for_lock.starts_with("pi:") {
                if let Err(msg) =
                    pi_uploads::stage(ctx, &canonical_for_lock, &pane, path_str.clone())
                {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(cmd_id, "conflict", msg);
                    }
                    return err_response(req_id, "conflict", msg);
                }
                let payload = json!({"ok":true,"status":"delivered","staged":true,"path":path_str,"pane":pane});
                if !cmd_id.is_empty() {
                    crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                }
                return ok_response(req_id, payload);
            }
            let backend = corral_core::control::bound_asc_backend(&pane);
            match backend.paste_text(&pane, &format!("{path_str} ")) {
                Ok(()) => {
                    let payload = json!({ "ok": true, "status": "delivered", "path": path_str, "pane": pane });
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts()
                            .fail(cmd_id, &e.code, &e.message);
                    }
                    err_response(req_id, &e.code, &e.message)
                }
            }
        }
        "media.image" => match handle_media_image(params) {
            Ok(payload) => ok_response(req_id, payload),
            Err(e) => err_response(req_id, e.code, &e.message),
        },
        "media.file" => match handle_media_file(params) {
            Ok(payload) => ok_response(req_id, payload),
            Err(e) => err_response(req_id, e.code, &e.message),
        },
        "session.interrupt" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let canonical = resolve_canonical_session_key(key);
            let Some(pane) = find_hosted_pane_for_key(key) else {
                if crate::acp_chat::global_acp_chat_manager().interrupt(&canonical) {
                    return ok_response(
                        req_id,
                        json!({
                            "ok": true,
                            "status": "interrupted",
                            "backend": "acp",
                        }),
                    );
                }
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            let runtime = key.split_once(':').map(|(rt, _)| rt).unwrap_or("");
            let keys = interrupt_keys_for_runtime(runtime);
            let backend = corral_core::control::bound_asc_backend(&pane);
            match backend.interrupt(&pane, &keys) {
                Ok(()) => ok_response(
                    req_id,
                    json!({
                        "ok": true,
                        "status": "interrupted",
                        "pane": pane,
                        "keys": keys,
                    }),
                ),
                Err(e) => err_response(req_id, &e.code, &e.message),
            }
        }
        "session.new" => {
            let Some(runtime) = params
                .get("runtime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: runtime");
            };
            let client_req_id = params
                .get("client_request_id")
                .or_else(|| params.get("command_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !client_req_id.is_empty() {
                match crate::command_receipts::global_receipts().begin(
                    client_req_id,
                    "session.new",
                    runtime,
                ) {
                    crate::command_receipts::ReceiptBegin::Duplicate(prev) => {
                        return ok_response(req_id, prev);
                    }
                    crate::command_receipts::ReceiptBegin::InFlight => {
                        return ok_response(
                            req_id,
                            json!({
                                "ok": true,
                                "status": "dispatching",
                                "command_id": client_req_id,
                            }),
                        );
                    }
                    crate::command_receipts::ReceiptBegin::New => {}
                }
            }
            let default_home = corral_core::paths::home_dir().display().to_string();
            let explicit_cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_cwd = explicit_cwd.unwrap_or(&default_home);
            let cwd = if raw_cwd == "~" {
                default_home.clone()
            } else if let Some(rest) = raw_cwd.strip_prefix("~/") {
                format!("{default_home}/{rest}")
            } else {
                raw_cwd.to_string()
            };
            if ctx.is_some() && explicit_cwd.is_some() {
                let state = load_state_from(&remote_dir());
                if !state.host_id.is_empty() {
                    let snap = load_cached_or_fresh_snapshot(200);
                    let known: Vec<String> = snap
                        .sessions
                        .values()
                        .flatten()
                        .filter(|s| is_active_runtime(&s.source) && !s.cwd.trim().is_empty())
                        .map(|s| s.cwd.clone())
                        .collect();
                    if let Err(msg) = assert_cwd_allowed(&cwd, &known, &state.cwd_whitelist) {
                        if !client_req_id.is_empty() {
                            crate::command_receipts::global_receipts().fail(
                                client_req_id,
                                "usage_error",
                                &msg,
                            );
                        }
                        return err_response(req_id, "usage_error", &msg);
                    }
                }
            }
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let prompt = params
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let theme = crate::rpc::remember_client_theme(ctx, params);
            match spawn_session_with_options(runtime, &cwd, model, prompt, theme.as_deref()) {
                Ok(payload) => {
                    if !client_req_id.is_empty() {
                        crate::command_receipts::global_receipts()
                            .complete(client_req_id, &payload);
                    }
                    notify_hosted_sessions_mutated(ctx);
                    ok_response(req_id, payload)
                }
                Err((code, msg)) => {
                    if !client_req_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(client_req_id, code, &msg);
                    }
                    err_response(req_id, code, &msg)
                }
            }
        }
        "session.resume" | "session.restart" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some((runtime, sid)) = key.split_once(':') else {
                return err_response(req_id, "usage_error", "key must be <runtime>:<id>");
            };
            if !is_active_runtime(runtime) {
                return err_response(
                    req_id,
                    "usage_error",
                    &format!("unsupported or dormant runtime: {runtime}"),
                );
            }
            let canonical = resolve_canonical_session_key(key);
            let key_lock = per_key_resume_lock(&canonical);
            let _resume_guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());
            crate::acp_chat::global_acp_chat_manager().release_for_handover(&canonical);
            let existing = (method == "session.resume")
                .then(|| find_hosted_pane_for_key(key))
                .flatten();
            let sid = canonical.split_once(':').map_or(sid, |(_, id)| id);
            let resolved = corral_core::search_index::global_search_service()
                .find_session_info(key)
                .or_else(|| {
                    let opts = seshkit_core::parsers::ScanOptions {
                        limit: 500,
                        include_missing_cwd: true,
                        home: corral_core::paths::home_dir(),
                    };
                    seshkit_core::commands::resolve_ref(key, &opts).ok()
                });
            let default_home = corral_core::paths::home_dir().display().to_string();
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| resolved.as_ref().map(|r| r.cwd.clone()))
                .filter(|s| !s.is_empty())
                .unwrap_or(default_home);
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| resolved.as_ref().map(|r| r.path.clone()))
                .unwrap_or_default();
            let argv = if existing.is_none() {
                match corral_core::control::prepare_resume_argv(runtime, sid, &path, &cwd) {
                    Ok(argv) => argv,
                    Err(error) => return err_response(req_id, &error.code, &error.message),
                }
            } else {
                Vec::new()
            };
            if method == "session.restart" {
                let cleared =
                    crate::live_stream::global_live_stream_broker().clear_session(&canonical);
                for sid in cleared {
                    crate::push::broadcast_global_stream_event(
                        &canonical,
                        json!({ "op": "clear", "stream_id": sid }),
                    );
                }
                if let Some(pane) = find_hosted_pane_for_key(key) {
                    let socket = corral_core::paths::socket_for_session_name(&pane);
                    let _ = corral_core::scanner::kill_tmux_session_and_reap(&socket, &pane);
                }
            }
            let ident: String = sid
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect();
            let titles_map = load_cached_titles();
            let title = resolve_session_title(
                key,
                &titles_map,
                resolved.as_ref().and_then(|r| r.native_title.as_deref()),
                resolved
                    .as_ref()
                    .map(|r| r.resolve_title())
                    .as_deref()
                    .unwrap_or(key),
            );
            let theme = crate::rpc::remember_client_theme(ctx, params);
            let already_hosted = existing.is_some();
            let tmux_name = existing.map_or_else(
                || spawn_hosted_tmux(runtime, &ident, &cwd, &argv, theme.as_deref()),
                Ok,
            );
            match tmux_name {
                Ok(tmux_name) => {
                    notify_hosted_sessions_mutated(ctx);
                    let now = now_unix_f64();
                    let real_mtime = resolved
                        .as_ref()
                        .map(|r| r.mtime)
                        .filter(|&m| m > 0.0 && m.is_finite())
                        .unwrap_or(now);
                    let display_time = resolved
                        .as_ref()
                        .map(|r| r.display_time.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("just now");
                    let size_kb = resolved
                        .as_ref()
                        .map(|r| (r.size_kb * 10.0).round() / 10.0)
                        .unwrap_or(0.0);
                    let status_tag = resolved
                        .as_ref()
                        .map(|r| r.status_tag.as_str())
                        .unwrap_or("");
                    let last_user: String = resolved
                        .as_ref()
                        .map(|r| r.last_user_msg.chars().take(160).collect())
                        .unwrap_or_default();
                    let last_agent: String = resolved
                        .as_ref()
                        .map(|r| r.last_agent_msg.chars().take(160).collect())
                        .unwrap_or_default();
                    // Resuming or restarting a TUI never starts an agent turn on its own;
                    // green dots only appear when an agent is actually executing.
                    let (attention, marker, needs_attention) = if already_hosted
                        && method == "session.resume"
                    {
                        let attention_map = corral_core::attention::load_attention_map(
                            &corral_core::paths::attention_db_path(),
                        );
                        let active_runs = corral_core::control::load_active_runs();
                        let snap = crate::rpc::load_cached_or_fresh_snapshot(200);
                        if let Some(s) = snap.sessions.get(runtime).and_then(|list| {
                            list.iter().find(|s| s.id == sid || s.short_id == ident)
                        }) {
                            let row =
                                corral_core::attention::lookup_attention_row(&attention_map, s);
                            let short_key = format!("{runtime}:{ident}");
                            let run = active_runs
                                .get(&canonical)
                                .or_else(|| active_runs.get(&short_key));
                            let r =
                                corral_core::attention::resolve_session_attention(s, row, run, now);
                            (r.attention, r.marker, r.needs_attention)
                        } else {
                            (
                                "none",
                                "",
                                (now - real_mtime)
                                    <= corral_core::attention::ATTENTION_RECENT_SECONDS,
                            )
                        }
                    } else {
                        (
                            "none",
                            "",
                            (now - real_mtime) <= corral_core::attention::ATTENTION_RECENT_SECONDS,
                        )
                    };
                    ok_response(
                        req_id,
                        json!({
                            "session": {
                                "key": key,
                                "runtime": runtime,
                                "id": sid,
                                "short_id": ident,
                                "corral_id": corral_core::corral_id::derive_corral_id(runtime, sid),
                                "title": title,
                                "cwd": cwd,
                                "cwd_display": cwd_display_for(&cwd),
                                "mtime": real_mtime,
                                "time": display_time,
                                "size_kb": size_kb,
                                "status": status_tag,
                                "status_tag": status_tag,
                                "live": true,
                                "hosted": true,
                                "keepalive_name": tmux_name,
                                "attention": attention,
                                "marker": marker,
                                "needs_attention": needs_attention,
                                "last_user": last_user,
                                "last_agent": last_agent,
                                "completion_id": resolved
                                    .as_ref()
                                    .map(|r| r.completion_id.as_str())
                                    .unwrap_or(""),
                                "rich": true,
                                "pinned": false,
                            }
                        }),
                    )
                }
                Err(msg) => err_response(req_id, "unavailable", &msg),
            }
        }
        "session.restartStatus" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let pane = find_hosted_pane_for_key(key);
            let hosted = pane.is_some();
            ok_response(
                req_id,
                json!({
                    "key": key,
                    "status": if hosted { "ready" } else { "idle" },
                    "live": hosted,
                    "hosted": hosted,
                    "pane": pane,
                }),
            )
        }
        "session.copy" | "session.handoff" => {
            let Some(source_key) = params
                .get("key")
                .or_else(|| params.get("source_key"))
                .and_then(Value::as_str)
            else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let theme = crate::rpc::remember_client_theme(ctx, params);
            let (source_rt, source_sid) = source_key.split_once(':').unwrap_or(("", source_key));
            if method == "session.copy"
                && matches!(source_rt, "claude" | "codex" | "pi" | "opencode" | "cursor")
            {
                let opts = seshkit_core::parsers::ScanOptions {
                    limit: 500,
                    include_missing_cwd: true,
                    home: corral_core::paths::home_dir(),
                };
                if let Ok(info) = seshkit_core::commands::resolve_ref(source_key, &opts) {
                    let cwd = if Path::new(&info.cwd).is_dir() {
                        info.cwd.clone()
                    } else {
                        corral_core::paths::home_dir().display().to_string()
                    };
                    let fork_result = build_native_fork_plan(source_rt, source_sid, &info, &cwd);
                    if let Some((fork_id, argv)) = fork_result {
                        let short: String = fork_id
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric())
                            .take(8)
                            .collect();
                        if let Ok(tmux_name) =
                            spawn_hosted_tmux(source_rt, &short, &cwd, &argv, theme.as_deref())
                        {
                            notify_hosted_sessions_mutated(ctx);
                            return ok_response(
                                req_id,
                                json!({
                                    "session": {
                                        "key": format!("{source_rt}:{fork_id}"),
                                        "runtime": source_rt,
                                        "id": fork_id,
                                        "short_id": short,
                                        "corral_id": corral_core::corral_id::derive_corral_id(source_rt, &fork_id),
                                        "cwd": cwd,
                                        "cwd_display": cwd_display_for(&cwd),
                                        "live": true,
                                        "hosted": true,
                                        "keepalive_name": tmux_name,
                                        "forked_from": source_key,
                                    }
                                }),
                            );
                        }
                    }
                }
            }
            let target_rt = if method == "session.handoff" {
                params
                    .get("target_runtime")
                    .or_else(|| params.get("runtime"))
                    .and_then(Value::as_str)
                    .unwrap_or(source_rt)
            } else {
                source_rt
            };
            let plan = match corral_core::handoff::prepare_handoff(source_key, target_rt, None) {
                Ok(p) => p,
                Err(e) => {
                    let msg = e.to_string();
                    let code = if msg.contains("not found") {
                        "not_found"
                    } else {
                        "usage_error"
                    };
                    return err_response(req_id, code, &msg);
                }
            };
            let cwd = if Path::new(&plan.cwd).is_dir() {
                plan.cwd.clone()
            } else {
                corral_core::paths::home_dir().display().to_string()
            };
            match spawn_session_with_options(
                &plan.target_runtime,
                &cwd,
                None,
                Some(&plan.inline_prompt),
                theme.as_deref(),
            ) {
                Ok(payload) => {
                    if method == "session.handoff" {
                        if let Some(src_pane) = find_hosted_pane_for_key(source_key) {
                            corral_core::handoff::notify_handoff_source(
                                &src_pane,
                                &plan.target_runtime,
                            );
                        }
                    }
                    notify_hosted_sessions_mutated(ctx);
                    ok_response(req_id, payload)
                }
                Err((code, msg)) => err_response(req_id, code, &msg),
            }
        }
        "session.stop" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            if !params
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return err_response(req_id, "usage_error", "session.stop requires confirm: true");
            }
            let canonical = resolve_canonical_session_key(key);
            let stopped_acp =
                crate::acp_chat::global_acp_chat_manager().release_for_handover(&canonical);
            let Some(pane) = find_hosted_pane_for_key(key) else {
                if stopped_acp {
                    let cleared =
                        crate::live_stream::global_live_stream_broker().clear_session(&canonical);
                    for sid in cleared {
                        crate::push::broadcast_global_stream_event(
                            &canonical,
                            json!({ "op": "clear", "stream_id": sid }),
                        );
                    }
                    notify_hosted_sessions_mutated(ctx);
                    return ok_response(
                        req_id,
                        json!({ "ok": true, "stopped": true, "backend": "acp" }),
                    );
                }
                return ok_response(req_id, json!({ "ok": true, "stopped": false }));
            };
            let socket = corral_core::paths::socket_for_session_name(&pane);
            let ok = corral_core::scanner::kill_tmux_session_and_reap(&socket, &pane);
            if ok {
                let canonical = resolve_canonical_session_key(key);
                let cleared =
                    crate::live_stream::global_live_stream_broker().clear_session(&canonical);
                for sid in cleared {
                    crate::push::broadcast_global_stream_event(
                        &canonical,
                        json!({ "op": "clear", "stream_id": sid }),
                    );
                }
                notify_hosted_sessions_mutated(ctx);
                ok_response(req_id, json!({ "ok": true, "stopped": true, "pane": pane }))
            } else {
                err_response(req_id, "unavailable", "failed stopping tmux session")
            }
        }
        "session.delete" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            if !params
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return err_response(
                    req_id,
                    "usage_error",
                    "session.delete requires confirm: true",
                );
            }
            let canonical = resolve_canonical_session_key(key);
            crate::acp_chat::global_acp_chat_manager().release_for_handover(&canonical);
            let cleared = crate::live_stream::global_live_stream_broker().clear_session(&canonical);
            for sid in cleared {
                crate::push::broadcast_global_stream_event(
                    &canonical,
                    json!({ "op": "clear", "stream_id": sid }),
                );
            }
            let tombstone_keys: Vec<&str> = if canonical != key {
                vec![key, canonical.as_str()]
            } else {
                vec![key]
            };
            mark_deleted_tombstones(&tombstone_keys);
            if let Some(pane) =
                find_hosted_pane_for_key(key).or_else(|| find_hosted_pane_for_key(&canonical))
            {
                let socket = corral_core::paths::socket_for_session_name(&pane);
                let _ = corral_core::scanner::kill_tmux_session_and_reap(&socket, &pane);
                if !verify_pane_absent_after_kill(&socket, &pane) {
                    release_deleted_tombstones(&tombstone_keys);
                    return err_response(
                        req_id,
                        "unavailable",
                        "hosted pane is still alive; refused to erase session history",
                    );
                }
            }
            let opts = seshkit_core::parsers::ScanOptions {
                limit: 500,
                include_missing_cwd: true,
                home: corral_core::paths::home_dir(),
            };
            let mut deleted_file = false;
            if let Ok(info) = seshkit_core::commands::resolve_ref(&canonical, &opts)
                .or_else(|_| seshkit_core::commands::resolve_ref(key, &opts))
            {
                match corral_core::delete::delete_session_history(
                    &info.source,
                    &info.id,
                    &info.path,
                ) {
                    Ok(removed) => deleted_file = removed,
                    Err(e) => {
                        release_deleted_tombstones(&tombstone_keys);
                        return err_response(req_id, "unavailable", &e.to_string());
                    }
                }
            }
            let layout_store = corral_core::layout::LayoutStore::default_store();
            let _ = layout_store.remove_session(key);
            if canonical != key {
                let _ = layout_store.remove_session(&canonical);
            }
            notify_hosted_sessions_mutated(ctx);
            ok_response(
                req_id,
                json!({ "ok": true, "deleted": true, "deleted_file": deleted_file }),
            )
        }
        "session.export" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let format = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("path");
            let opts = seshkit_core::parsers::ScanOptions {
                limit: 500,
                include_missing_cwd: true,
                home: corral_core::paths::home_dir(),
            };
            let Ok(info) = seshkit_core::commands::resolve_ref(key, &opts) else {
                return err_response(req_id, "not_found", "session not found");
            };
            if format == "path" {
                let export_dir = corral_core::paths::cache_dir().join("exports");
                let _ = std::fs::create_dir_all(&export_dir);
                let safe_id: String = info
                    .id
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let out_path = export_dir.join(format!("{}-{}.json", info.source, safe_id));
                let msgs = crate::message_cache::global_message_cache()
                    .get_or_load(&info, false)
                    .map(|(m, _)| m)
                    .unwrap_or_default();
                let share_doc = json!({
                    "version": 1,
                    "format": "corral.share.v1",
                    "session": {
                        "key": info.key(),
                        "corral_id": corral_core::corral_id::derive_corral_id(&info.source, &info.id),
                        "runtime": info.source,
                        "id": info.id,
                        "cwd": info.cwd,
                        "title": crate::rpc_helpers::load_cached_titles().get(&info.key()).cloned().unwrap_or_default(),
                    },
                    "messages": *msgs,
                });
                let payload_bytes = serde_json::to_vec_pretty(&share_doc).unwrap_or_default();
                if let Err(e) = std::fs::write(&out_path, payload_bytes) {
                    return err_response(
                        req_id,
                        "unavailable",
                        &format!("failed writing export: {e}"),
                    );
                }
                let out_str = out_path.display().to_string();
                return ok_response(
                    req_id,
                    json!({ "path": out_str, "format": "path", "text": out_str }),
                );
            }
            let msgs = load_session_rich_messages(&info, true)
                .map(|(m, _)| m)
                .unwrap_or_default();
            if format == "json" {
                let content = serde_json::to_string_pretty(&msgs).unwrap_or_default();
                return ok_response(
                    req_id,
                    json!({ "format": "json", "path": info.path, "content": content, "text": content }),
                );
            }
            let md: String = msgs
                .iter()
                .filter_map(|m| {
                    let role = m.get("role")?.as_str()?;
                    let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                    Some(format!("### {role}\n\n{text}\n"))
                })
                .collect::<Vec<_>>()
                .join("\n");
            ok_response(
                req_id,
                json!({ "format": "markdown", "path": info.path, "content": md, "text": md }),
            )
        }
        other => err_response(req_id, "not_found", &format!("unknown method: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn input_submit_key_steers_busy_antigravity_and_keeps_enter_elsewhere() {
        // Antigravity in default `queue` mode: steer with M-m unless answering a question.
        for attention in [Some("working"), Some("none"), Some("unread"), None] {
            assert_eq!(
                choose_input_submit_key("M-m", || attention.map(str::to_string)),
                "M-m",
                "attention {attention:?}"
            );
        }
        assert_eq!(
            choose_input_submit_key("M-m", || Some("waiting".into())),
            "Enter"
        );
        // `send-immediately` mode or any Enter-steering runtime never resolves attention.
        assert_eq!(
            choose_input_submit_key("Enter", || panic!("attention must stay lazy")),
            "Enter"
        );
        for rt in ["claude", "codex", "opencode", "cursor", "pi"] {
            assert_eq!(
                input_submit_key(rt, || panic!("attention must stay lazy for {rt}")),
                "Enter"
            );
        }
        assert_eq!(
            input_submit_key("antigravity", || Some("working".into())),
            seshctl_core::runtime::steering_submit_key("antigravity")
        );
    }

    /// Regression (Rust cutover dropped legacy `_submit_key_for_session`): a
    /// chat-mode message to a busy Antigravity pane must steer into the
    /// running turn instead of landing in agy's follow-up queue.
    #[test]
    fn chat_input_to_busy_antigravity_steers_instead_of_queueing_follow_up() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("corral_agy_steer_{nanos}"));
        std::fs::create_dir_all(&root).expect("temp dir");
        let backend = seshctl_core::terminal::TmuxBackend::new(root.clone(), "agysteer", None);
        if !backend.available() {
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        // Fake agy honoring the same `queuedMessages` mode the host machine has
        // configured: in `queue` mode Enter queues and ESC-m steers; in
        // `send-immediately` mode the keys swap.
        let mode = if seshctl_core::runtime::steering_submit_key("antigravity") == "M-m" {
            "queue"
        } else {
            "send-immediately"
        };
        let script = r#"
import sys, tty, termios, os
out, mode = sys.argv[1], sys.argv[2]
rule = "─" * 60
queued = []
def render(buf):
    sys.stdout.write("\x1b[2J\x1b[H")
    sys.stdout.write("Fake Antigravity\r\n⣾  Running command... 3s\r\n")
    for q in queued:
        sys.stdout.write(f"▸ {q} (alt+m to send immediately)\r\n")
    sys.stdout.write(f"{rule}\r\n> {buf}\r\n{rule}\r\nfake │ Gemini 4 Neon │ Medium │ 1k/1.0M\r\n")
    sys.stdout.flush()
def submit(buf, alternate):
    steer = alternate if mode == "queue" else not alternate
    if steer:
        kind = "STEERED"
    else:
        kind = "QUEUED"
        queued.append(buf)
    with open(out, "a") as fh:
        fh.write(f"{kind}:{buf}\n")
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
buf, pending = "", ""
render(buf)
try:
    while True:
        data = os.read(fd, 4096).decode("utf-8", "ignore")
        if not data:
            break
        data = (pending + data).replace("\x1b[200~", "").replace("\x1b[201~", "")
        pending = ""
        i = 0
        while i < len(data):
            c = data[i]
            if c == "\x1b":
                if i + 1 >= len(data):
                    pending = c
                    break
                if data[i + 1] == "m" and buf:
                    submit(buf, True)
                    buf = ""
                i += 2
                continue
            if c in ("\r", "\n"):
                if buf:
                    submit(buf, False)
                    buf = ""
            else:
                buf += c
            i += 1
        render(buf)
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#;
        let out = root.join("agy-out.txt");
        let (pane, _) = backend
            .host(
                "antigravity",
                &[
                    "python3".into(),
                    "-u".into(),
                    "-c".into(),
                    script.into(),
                    out.to_string_lossy().into_owned(),
                    mode.into(),
                ],
                Some("/tmp"),
                &std::collections::BTreeMap::new(),
                Some("eeee7777"),
            )
            .expect("host fake busy antigravity");

        submit_input_text(
            &backend,
            &pane,
            "改用 steering probe-9031",
            "antigravity",
            true,
            || Some("working".into()),
        )
        .expect("chat input delivery");

        let mut recorded = String::new();
        for _ in 0..40 {
            recorded = std::fs::read_to_string(&out).unwrap_or_default();
            if !recorded.trim().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = backend.close(&pane);
        backend.kill_server();
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(
            recorded.trim(),
            "STEERED:改用 steering probe-9031",
            "busy Antigravity chat input must steer, not queue a follow-up"
        );
    }

    #[test]
    fn assert_cwd_allowed_enforces_known_projects_and_whitelist() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-cwd-check-{nanos}"));
        let known = root.join("KnownRepo");
        let known_sub = known.join("subdir");
        let whitelisted = root.join("AlphaForge");
        let unlisted = root.join("SecretDir");
        std::fs::create_dir_all(&known_sub).unwrap();
        std::fs::create_dir_all(&whitelisted).unwrap();
        std::fs::create_dir_all(&unlisted).unwrap();

        let known_list = vec![known.to_string_lossy().into_owned()];
        let whitelist = vec![whitelisted.to_string_lossy().into_owned()];

        assert!(assert_cwd_allowed(known.to_str().unwrap(), &known_list, &whitelist).is_ok());
        assert!(assert_cwd_allowed(known_sub.to_str().unwrap(), &known_list, &whitelist).is_ok());
        assert!(assert_cwd_allowed(whitelisted.to_str().unwrap(), &known_list, &whitelist).is_ok());
        assert!(assert_cwd_allowed(unlisted.to_str().unwrap(), &known_list, &whitelist).is_err());
        assert!(assert_cwd_allowed(
            root.join("missing").to_str().unwrap(),
            &known_list,
            &whitelist
        )
        .is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_clone_session_dir_duplicates_and_updates_meta() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-cursor-clone-{nanos}"));
        let src_dir = root.join("11111111-1111-4111-8111-111111111111");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("meta.json"), r#"{"title":"Original Chat"}"#).unwrap();
        std::fs::write(src_dir.join("store.db"), b"sqlite-placeholder").unwrap();

        let (new_id, dst_dir) = clone_cursor_session_dir(src_dir.to_str().unwrap()).unwrap();
        assert_ne!(new_id, "11111111-1111-4111-8111-111111111111");
        assert!(dst_dir.join("store.db").is_file());
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(dst_dir.join("meta.json")).unwrap())
                .unwrap();
        assert_eq!(meta["title"], "Original Chat (copy)");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_stop_requires_confirm_true() {
        let resp = handle_session_action_rpc(
            json!(1),
            "session.stop",
            &json!({ "key": "codex:abc" }),
            None,
        );
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["e"]["code"], "usage_error");
    }

    #[test]
    fn input_text_unhosted_shell_returns_not_found_and_fails_receipt() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cmd_id = format!("test-shell-unhosted-{nanos}");
        let resp = handle_session_action_rpc(
            json!(1),
            "input.text",
            &json!({
                "key": "shell:nonexistent-pane",
                "text": "hello",
                "command_id": cmd_id,
            }),
            None,
        );
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["e"]["code"], "not_found");
        assert_eq!(
            crate::command_receipts::global_receipts().status(&cmd_id)["status"],
            "rejected"
        );
    }

    #[test]
    fn input_text_unhosted_dormant_runtime_rejects_and_fails_receipt() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cmd_id = format!("test-dormant-unhosted-{nanos}");
        let resp = handle_session_action_rpc(
            json!(2),
            "input.text",
            &json!({
                "key": "kimi:deadbeef",
                "text": "hello",
                "command_id": cmd_id,
            }),
            None,
        );
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["e"]["code"], "usage_error");
        assert_eq!(
            crate::command_receipts::global_receipts().status(&cmd_id)["status"],
            "rejected"
        );
    }

    #[test]
    fn wait_for_resumed_pane_ready_waits_for_startup_and_fails_on_early_exit() {
        if std::process::Command::new(tmux_bin())
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket = format!("corral-test-settle-{nanos}");
        let pane_ok = "pane-settle-ok";
        let pane_dead = "pane-settle-dead";

        // 1. Pane that prints startup output, updates after 150ms, then settles.
        let status = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "new-session",
                "-d",
                "-s",
                pane_ok,
                "sh",
                "-c",
                "echo booting; sleep 0.15; echo ready-prompt; sleep 5",
            ])
            .status()
            .expect("spawn tmux ok pane");
        assert!(status.success());

        let settled = wait_for_resumed_pane_ready_on_socket(
            &socket,
            pane_ok,
            Duration::from_secs(5),
            Duration::from_millis(80),
        );
        assert!(settled.is_ok(), "expected settled ok, got {settled:?}");
        let cap = std::process::Command::new(tmux_bin())
            .args(["-L", &socket, "capture-pane", "-p", "-t", pane_ok])
            .output()
            .expect("capture ok pane");
        let screen = String::from_utf8_lossy(&cap.stdout);
        assert!(
            screen.contains("ready-prompt"),
            "expected ready-prompt before settling, got: {screen:?}"
        );

        // 2. Pane that exits immediately with non-zero status.
        let status = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "new-session",
                "-d",
                "-s",
                pane_dead,
                "sh",
                "-c",
                "exit 1",
            ])
            .status()
            .expect("spawn tmux dead pane");
        assert!(status.success());
        let _ = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "set-option",
                "-p",
                "-t",
                pane_dead,
                "remain-on-exit",
                "on",
            ])
            .status();
        std::thread::sleep(Duration::from_millis(120));

        let err = wait_for_resumed_pane_ready_on_socket(
            &socket,
            pane_dead,
            Duration::from_secs(2),
            Duration::from_millis(50),
        );
        assert!(err.is_err(), "expected error on dead pane, got {err:?}");

        let _ = std::process::Command::new(tmux_bin())
            .args(["-L", &socket, "kill-server"])
            .status();
    }
}
