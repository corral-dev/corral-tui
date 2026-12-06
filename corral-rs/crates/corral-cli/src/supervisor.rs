//! Detached pure-Rust run supervisor (`corral internal run-supervisor <run_id>`).
//!
//! Owns run delivery to hosted tmux panes via `corral_core::control::bound_asc_backend`,
//! processes queued `answer` / `steer` (`run message`) / `interrupt` rows in
//! `runs.sqlite3`, correlates native history via `seshctl_core::history::HistoryObserver`,
//! settles terminal outcomes, and fires `--ask` report-back once on settlement.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use corral_core::a2a::read_a2a_pause_state;
use corral_core::control::{bound_asc_backend, build_resume_argv};
use corral_core::identity::hosted_identity_bindings;
use corral_core::paths::{
    control_root, home_dir, pane_lock_path, sidebar_snapshot_path, socket_for_session_name,
};
use corral_core::scanner::{find_hosted_pane_via_claims_or_snapshot, list_hosted_tmux_sessions};
use corral_core::snapshot::SidebarSnapshot;
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use seshctl_core::controller::LocalController;
use seshctl_core::correlation::wire_prompt;
use seshctl_core::history::HistoryObserver;
use seshctl_core::runtime::default_registry;
use seshctl_core::store::{is_settled, RunStore};
use seshctl_core::supervisor::observation_changes;
use seshctl_core::terminal::{PaneInputLockGuard, ServerBinding};
use seshkit_core::parsers::ScanOptions;

use crate::envelope::{now_unix, CliError};

const REPORT_BACK_MAX_CHARS: usize = 3000;
const SUPERVISOR_CONFIRM_SECS: f64 = 2.0;

pub fn make_keepalive_controller() -> LocalController {
    let mut ctrl = LocalController::new(Some(control_root()), Some("default"));
    ctrl.auto_approve = true;
    let socket = socket_for_session_name("corral-keepalive");
    let mut binding = ServerBinding::new(socket);
    binding.call_timeout_secs = 1.5;
    binding.lock_path = Some(std::sync::Arc::new(pane_lock_path));
    ctrl.binding = Some(binding);
    ctrl
}

fn supervisor_lock_path(root: &Path, run_id: &str) -> std::path::PathBuf {
    let safe: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    root.join("locks").join(format!("run-{safe}.lock"))
}

pub fn supervisor_is_alive(root: &Path, run_id: &str) -> bool {
    let db_path = root.join("runs.sqlite3");
    if !db_path.is_file() {
        return false;
    }
    let Ok(conn) =
        Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let row: Option<(i64, f64)> = conn
        .query_row(
            "SELECT pid, heartbeat_at FROM supervisors WHERE run_id=?",
            params![run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((pid, hb)) = row else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    if (now_unix() - hb) > 30.0 {
        return false;
    }
    pid_alive(pid as u32)
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn upsert_supervisor_row(root: &Path, run_id: &str) {
    let db_path = root.join("runs.sqlite3");
    let Ok(conn) = Connection::open(&db_path) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let now = now_unix();
    let _ = conn.execute(
        "INSERT OR REPLACE INTO supervisors(run_id, pid, started_at, heartbeat_at) VALUES(?,?,?,?)",
        params![run_id, std::process::id() as i64, now, now],
    );
}

fn remove_supervisor_row(root: &Path, run_id: &str) {
    let db_path = root.join("runs.sqlite3");
    let Ok(conn) = Connection::open(&db_path) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let _ = conn.execute("DELETE FROM supervisors WHERE run_id=?", params![run_id]);
}

/// Spawn detached `corral internal run-supervisor <run_id>` and wait briefly
/// for its supervisor heartbeat row to appear.
pub fn spawn_supervisor(root: &Path, run_id: &str) -> bool {
    if corral_core::paths::corral_env_disabled("SUPERVISOR") {
        return false;
    }
    if supervisor_is_alive(root, run_id) {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let logs_dir = root.join("logs");
    let _ = std::fs::create_dir_all(&logs_dir);
    let log_path = logs_dir.join(format!("{run_id}.log"));
    let log_file = OpenOptions::new().create(true).append(true).open(&log_path);
    let mut cmd = Command::new(exe);
    cmd.args(["internal", "run-supervisor", run_id])
        .stdin(Stdio::null())
        .current_dir(root)
        .env_remove("CORRAL_SESSION_ID")
        .env_remove("SC_SESSION_ID")
        .env_remove("CORRAL_RUNTIME")
        .env_remove("SC_RUNTIME")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("OPENCODE_SESSION_ID")
        .env_remove("PI_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID");
    if let Ok(file) = log_file {
        if let Ok(dup) = file.try_clone() {
            cmd.stdout(Stdio::from(file));
            cmd.stderr(Stdio::from(dup));
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    if cmd.spawn().is_err() {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs_f64(SUPERVISOR_CONFIRM_SECS);
    while Instant::now() < deadline {
        if supervisor_is_alive(root, run_id) {
            return true;
        }
        if let Ok(store) = RunStore::new(
            Some(root.to_path_buf()),
            Some("default"),
            Some("corral-supervisor"),
        ) {
            if let Ok(rec) = store.get(run_id, false) {
                if is_settled(rec.get("execution").and_then(Value::as_str)) {
                    return true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    supervisor_is_alive(root, run_id)
}

fn find_or_host_pane(
    runtime: &str,
    session_id: &str,
    history_path: &str,
    cwd: &str,
    session_ref: &str,
    ctrl: &LocalController,
) -> Result<String, String> {
    if let Ok(row) = ctrl.sessions().get(session_ref) {
        if let Some(ref pane) = row.pane {
            let backend = bound_asc_backend(pane);
            if backend.live_owned(pane) {
                return Ok(pane.clone());
            }
        }
    }
    let hosted = list_hosted_tmux_sessions();
    let cached_snap = SidebarSnapshot::read_from(&sidebar_snapshot_path()).ok();
    if let Some(pane) = hosted
        .iter()
        .find(|h| {
            h.runtime == runtime && (h.ident == session_id || session_id.starts_with(&h.ident))
        })
        .map(|h| h.tmux_name.clone())
        .or_else(|| {
            find_hosted_pane_via_claims_or_snapshot(
                &hosted,
                runtime,
                session_id,
                cached_snap.as_ref(),
            )
        })
    {
        return Ok(pane);
    }

    let Some(argv) = build_resume_argv(runtime, session_id, history_path, cwd) else {
        return Err(format!(
            "cannot build resume argv for {runtime}:{session_id}"
        ));
    };
    let pane_probe = format!(
        "corral-{runtime}-{}",
        session_id.chars().take(8).collect::<String>()
    );
    let backend = bound_asc_backend(&pane_probe);
    let ident = backend.new_ident();
    let (bound_argv, env_pairs) = hosted_identity_bindings(runtime, &argv, cwd, &ident);
    let env_map: std::collections::BTreeMap<String, String> = env_pairs
        .into_iter()
        .filter_map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    let (pane, _) = backend
        .host(
            runtime,
            &bound_argv,
            (!cwd.is_empty()).then_some(cwd),
            &env_map,
            Some(&ident),
        )
        .map_err(|e| e.message)?;
    std::thread::sleep(Duration::from_millis(600));
    Ok(pane)
}

fn fetch_queued_messages(root: &Path, run_id: &str) -> Vec<(String, String, Value)> {
    let db_path = root.join("runs.sqlite3");
    let Ok(conn) =
        Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, actor, body FROM messages WHERE run_id=? AND state='queued' ORDER BY rowid ASC",
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(rows) = stmt.query_map(params![run_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    }) {
        for (id, actor, raw) in rows.flatten() {
            if let Ok(body) = serde_json::from_str::<Value>(&raw) {
                out.push((id, actor, body));
            }
        }
    }
    out
}

fn mark_message_state(root: &Path, msg_id: &str, state: &str, detail: Option<&str>) {
    let db_path = root.join("runs.sqlite3");
    let Ok(conn) = Connection::open(&db_path) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let _ = conn.execute(
        "UPDATE messages SET state=?, detail=? WHERE id=?",
        params![state, detail, msg_id],
    );
}

fn format_answer_text(answers: &Value) -> String {
    if let Some(arr) = answers.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                parts.push(text.to_string());
            } else if let Some(sel) = item.get("selected").and_then(Value::as_array) {
                let joined: Vec<&str> = sel.iter().filter_map(Value::as_str).collect();
                if !joined.is_empty() {
                    parts.push(joined.join(", "));
                }
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    answers.to_string()
}

fn send_report_back(root: &Path, store: &RunStore, run_id: &str) {
    let Ok(record) = store.get(run_id, true) else {
        return;
    };
    let spec = record.get("spec").cloned().unwrap_or(Value::Null);
    let Some(sender) = spec.get("from_agent").and_then(Value::as_str) else {
        return;
    };
    if !spec
        .get("report_back")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return;
    }
    let exec = record
        .get("execution")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_settled(Some(exec)) {
        return;
    }
    if record.get("report_back").is_some_and(|v| !v.is_null()) {
        return;
    }
    if read_a2a_pause_state(root).paused {
        return;
    }
    let receiver = record
        .get("session_ref")
        .and_then(Value::as_str)
        .unwrap_or("the receiving agent");

    if !matches!(exec, "completed" | "failed") {
        let mut patch = Map::new();
        patch.insert(
            "report_back".into(),
            json!({ "state": "suppressed", "reason": format!("execution_{exec}") }),
        );
        let _ = store.update(run_id, &patch, None, None, true, None);
        return;
    }

    let answer = record
        .get("result")
        .and_then(|r| r.get("final_response"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let body = if exec == "completed" && !answer.is_empty() {
        let trimmed = if answer.chars().count() > REPORT_BACK_MAX_CHARS {
            let prefix: String = answer.chars().take(REPORT_BACK_MAX_CHARS).collect();
            format!("{prefix}\n… (truncated; corral run result {run_id})")
        } else {
            answer.to_string()
        };
        format!("[Corral] {receiver} answered your message (run {run_id}):\n\n{trimmed}")
    } else if exec == "failed" {
        let reason = record
            .get("error")
            .and_then(|e| e.get("message").or_else(|| e.get("code")))
            .and_then(Value::as_str)
            .unwrap_or("no final answer was recorded");
        format!("[Corral] Your message to {receiver} ended as {exec} (run {run_id}): {reason}")
    } else {
        let mut patch = Map::new();
        patch.insert(
            "report_back".into(),
            json!({ "state": "suppressed", "reason": "no_final_answer" }),
        );
        let _ = store.update(run_id, &patch, None, None, true, None);
        return;
    };

    let outcome = match crate::runs::submit_report_back(
        sender,
        &body,
        receiver,
        run_id,
        &format!("report-{run_id}"),
    ) {
        Ok(reply_run_id) => json!({ "state": "sent", "run_id": reply_run_id }),
        Err(err) => json!({ "state": "failed", "error": err.message }),
    };
    let mut patch = Map::new();
    patch.insert("report_back".into(), outcome);
    let _ = store.update(run_id, &patch, None, None, true, None);
}

/// Entrypoint for `corral internal run-supervisor <run_id>`.
pub fn run_supervisor_main(run_id: &str) -> Result<(), CliError> {
    let root = control_root();
    let lock_path = supervisor_lock_path(&root, run_id);
    let Ok(_guard) = PaneInputLockGuard::acquire(&lock_path) else {
        return Ok(());
    };
    let store = RunStore::new(
        Some(root.clone()),
        Some("default"),
        Some("corral-supervisor"),
    )?;
    let ctrl = make_keepalive_controller();
    upsert_supervisor_row(&root, run_id);

    let res = supervise_run(&root, &store, &ctrl, run_id);
    remove_supervisor_row(&root, run_id);
    if let Ok(rec) = store.get(run_id, true) {
        if is_settled(rec.get("execution").and_then(Value::as_str)) {
            send_report_back(&root, &store, run_id);
        }
    }
    res
}

fn supervise_run(
    root: &Path,
    store: &RunStore,
    ctrl: &LocalController,
    run_id: &str,
) -> Result<(), CliError> {
    let mut record = store.get(run_id, true)?;
    let mut settled_msgs: HashSet<String> = HashSet::new();

    if is_settled(record.get("execution").and_then(Value::as_str)) {
        return Ok(());
    }

    // 1. Wait while queued behind an earlier run or check queue timeout
    loop {
        upsert_supervisor_row(root, run_id);
        let _ = ctrl.expire_queued_runs(now_unix());
        record = store.get(run_id, true)?;
        let exec = record.get("execution").and_then(Value::as_str);
        if is_settled(exec) {
            return Ok(());
        }
        if exec != Some("queued") {
            break;
        }
        let session_ref = record
            .get("session_ref")
            .and_then(Value::as_str)
            .unwrap_or("");
        let unsettled = store.unsettled().unwrap_or_default();
        let blocked = unsettled.iter().any(|r| {
            let rid = r.get("run_id").and_then(Value::as_str).unwrap_or("");
            let sref = r.get("session_ref").and_then(Value::as_str).unwrap_or("");
            rid != run_id
                && sref == session_ref
                && !matches!(r.get("execution").and_then(Value::as_str), Some("queued"))
        });
        if !blocked {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    // 2. Dispatch prompt if still queued
    record = store.get(run_id, true)?;
    let spec = record.get("spec").cloned().unwrap_or(Value::Null);
    let session_ref = record
        .get("session_ref")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let runtime = record
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cwd = record
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut history_path = record
        .get("history_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut native_id = session_ref
        .split_once(':')
        .map(|(_, id)| id.to_string())
        .unwrap_or_default();

    let pane = match find_or_host_pane(
        &runtime,
        &native_id,
        &history_path,
        &cwd,
        &session_ref,
        ctrl,
    ) {
        Ok(p) => p,
        Err(msg) => {
            let mut patch = Map::new();
            patch.insert("delivery".into(), Value::String("rejected".into()));
            patch.insert("execution".into(), Value::String("failed".into()));
            patch.insert(
                "error".into(),
                json!({ "code": "host_failed", "message": msg }),
            );
            let _ = store.update(run_id, &patch, None, None, false, None);
            return Ok(());
        }
    };

    let backend = bound_asc_backend(&pane);
    if record.get("execution").and_then(Value::as_str) == Some("queued") {
        let prompt_text = spec
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let wired = wire_prompt(run_id, "initial", &prompt_text, "Corral");
        match backend.submit_text_verified(&pane, &wired, &runtime, true) {
            Ok(()) => {
                let mut patch = Map::new();
                patch.insert("delivery".into(), Value::String("input_submitted".into()));
                patch.insert("execution".into(), Value::String("running".into()));
                patch.insert("host".into(), Value::String(pane.clone()));
                let _ = store.update(run_id, &patch, None, None, false, None);
            }
            Err(err) if err.code == "uncertain_delivery" => {
                let mut patch = Map::new();
                patch.insert("delivery".into(), Value::String("uncertain".into()));
                patch.insert("execution".into(), Value::String("unknown".into()));
                patch.insert(
                    "error".into(),
                    json!({ "code": err.code, "message": err.message }),
                );
                let _ = store.update(run_id, &patch, None, None, false, None);
                return Ok(());
            }
            Err(err) => {
                let mut patch = Map::new();
                patch.insert("delivery".into(), Value::String("rejected".into()));
                patch.insert("execution".into(), Value::String("failed".into()));
                patch.insert(
                    "error".into(),
                    json!({ "code": err.code, "message": err.message }),
                );
                let _ = store.update(run_id, &patch, None, None, false, None);
                return Ok(());
            }
        }
    }

    // 3. Observation & message queue loop
    let observer = HistoryObserver::new("Corral");
    let deadline = Instant::now() + Duration::from_secs(1800);
    while Instant::now() < deadline {
        upsert_supervisor_row(root, run_id);
        record = store.get(run_id, true)?;
        let exec = record.get("execution").and_then(Value::as_str);
        if is_settled(exec) {
            break;
        }

        for (msg_id, _actor, body) in fetch_queued_messages(root, run_id) {
            let action = body.get("action").and_then(Value::as_str).unwrap_or("");
            match action {
                "interrupt" => {
                    let keys = default_registry()
                        .get(&runtime)
                        .map(|p| p.interrupt_keys.clone())
                        .unwrap_or_else(|_| vec!["Escape".into()]);
                    let _ = backend.interrupt(&pane, &keys);
                    mark_message_state(root, &msg_id, "applied", Some("interrupt sent"));
                    settled_msgs.insert(msg_id);
                    let mut patch = Map::new();
                    patch.insert("execution".into(), Value::String("interrupted".into()));
                    let _ = store.update(run_id, &patch, None, None, false, Some(&settled_msgs));
                    return Ok(());
                }
                "answer" => {
                    let answers = body.get("answers").unwrap_or(&Value::Null);
                    let ans_text = format_answer_text(answers);
                    if !ans_text.is_empty() {
                        let _ = backend.submit_text(&pane, &ans_text, true);
                    }
                    mark_message_state(root, &msg_id, "applied", Some("answer submitted"));
                    settled_msgs.insert(msg_id);
                    let mut patch = Map::new();
                    patch.insert("questions".into(), json!([]));
                    patch.insert("execution".into(), Value::String("running".into()));
                    let _ = store.update(run_id, &patch, None, None, false, None);
                }
                "steer" => {
                    let text = body.get("prompt").and_then(Value::as_str).unwrap_or("");
                    let wired = wire_prompt(run_id, &msg_id, text, "Corral");
                    match backend.submit_text_verified(&pane, &wired, &runtime, true) {
                        Ok(()) => {
                            mark_message_state(root, &msg_id, "applied", Some("message delivered"));
                            settled_msgs.insert(msg_id);
                        }
                        Err(e) => {
                            mark_message_state(root, &msg_id, "rejected", Some(&e.message));
                        }
                    }
                }
                _ => {
                    mark_message_state(root, &msg_id, "rejected", Some("unknown action"));
                }
            }
        }

        // Bind native history for `create` runs if needed
        if history_path.is_empty() {
            if let Ok(Some(bound)) = ctrl.bind_native_session(&session_ref, "corral-supervisor") {
                if let Some(nid) = bound.native_id {
                    native_id = nid;
                }
                if let Some(hp) = bound.history_path {
                    history_path = hp;
                    let mut patch = Map::new();
                    patch.insert("history_path".into(), Value::String(history_path.clone()));
                    let _ = store.update(run_id, &patch, None, None, false, None);
                }
            } else if !session_ref.starts_with("ses_") {
                let opts = ScanOptions {
                    limit: 50,
                    include_missing_cwd: true,
                    home: home_dir(),
                };
                if let Ok(info) = crate::queries::resolve_session_ref(&session_ref, &opts) {
                    native_id = info.id;
                    history_path = info.path;
                }
            }
        }

        if !history_path.is_empty() && !native_id.is_empty() {
            if let Ok(obs) = observer.read_activity(&runtime, &native_id, Path::new(&history_path))
            {
                let baseline = record
                    .get("baseline_seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let correlated = observer.correlate_observation(&obs, run_id, baseline);
                let mut changes = observation_changes(&correlated, false);
                let matched_initial = correlated
                    .get("matched_message_ids")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().any(|m| m.as_str() == Some("initial")))
                    .unwrap_or(false);
                if matched_initial
                    && record.get("delivery").and_then(Value::as_str) != Some("native_recorded")
                {
                    changes.insert("delivery".into(), Value::String("native_recorded".into()));
                }
                if !changes.is_empty() {
                    let updated =
                        store.update(run_id, &changes, None, None, false, Some(&settled_msgs))?;
                    if is_settled(updated.get("execution").and_then(Value::as_str)) {
                        break;
                    }
                }
            }
        }

        if !backend.live_owned(&pane) {
            let mut patch = Map::new();
            patch.insert("execution".into(), Value::String("unknown".into()));
            patch.insert(
                "error".into(),
                json!({
                    "code": "pane_exited",
                    "message": "Hosted pane exited before run settled."
                }),
            );
            let _ = store.update(run_id, &patch, None, None, false, None);
            break;
        }

        std::thread::sleep(Duration::from_millis(500));
    }

    Ok(())
}
