//! Delegation (`corral run`), A2A peer messaging (`corral send`, `corral a2a`),
//! and `corral flex` passthrough.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use corral_core::a2a::{read_a2a_pause_state, write_a2a_pause_state};
use corral_core::attention::load_attention_map;
use corral_core::corral_id::{derive_corral_id, equivalent_session_refs, normalize_corral_id};
use corral_core::deep_link::{session_link, session_link_from_ref};
use corral_core::paths::{
    attention_db_path, control_root, corral_env, home_dir, sidebar_snapshot_path,
};
use corral_core::scanner::{
    find_hosted_pane_via_claims_or_snapshot, find_hosted_pane_via_owner_lock,
    list_hosted_tmux_sessions, ACTIVE_RUNTIMES,
};
use corral_core::snapshot::SidebarSnapshot;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use seshctl_core::controller::SessionController;
use seshctl_core::runtime::{build_create_plan, CreatePlanOptions};
use seshctl_core::store::{digest, is_settled, run_version, RunStore, MAX_ACTIVE_RUNS};
use seshkit_core::parsers::ScanOptions;

use crate::envelope::{
    now_unix, ok_envelope, print_json, resolve_format, tsv_cell, CliError, OutFmt,
};
use crate::supervisor::{make_keepalive_controller, spawn_supervisor, supervisor_is_alive};

const DEFAULT_ACTOR: &str = "local-user";
const A2A_MAX_QUEUE_TIMEOUT_SECS: u64 = 10_800;
const MAX_A2A_ACTOR_RUNS: usize = 4;
const MAX_A2A_TARGET_RUNS: usize = 4;
const MAX_A2A_HOPS: i64 = 4;
const SEND_BURST_LIMIT: usize = 12;
const SEND_BURST_WINDOW_SECS: f64 = 600.0;

#[derive(Clone, Debug)]
struct CallerIdentity {
    actor: String,
    detected_sender: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RunOutputOpts {
    pub format: Option<String>,
    pub json: bool,
    pub compact: bool,
}

fn detect_caller_identity() -> CallerIdentity {
    let mut rt = corral_env("RUNTIME");
    let mut sid = corral_env("SESSION_ID");

    if rt.is_none() || sid.is_none() {
        for (r, var) in [
            ("claude", "CLAUDE_CODE_SESSION_ID"),
            ("codex", "CODEX_THREAD_ID"),
            ("opencode", "OPENCODE_SESSION_ID"),
            ("pi", "PI_SESSION_ID"),
            ("antigravity", "ANTIGRAVITY_CONVERSATION_ID"),
        ] {
            if let Ok(val) = std::env::var(var) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    if rt.is_none() {
                        rt = Some(r.to_string());
                    }
                    if sid.is_none() {
                        sid = Some(trimmed.to_string());
                    }
                    break;
                }
            }
        }
    }

    let detected_sender = match (&rt, &sid) {
        (Some(r), Some(s)) => {
            let cid = derive_corral_id(r, s);
            if cid.is_empty() {
                Some(format!("{r}:{s}"))
            } else {
                Some(cid)
            }
        }
        _ => None,
    };

    let actor = corral_env("ACTOR")
        .or_else(|| detected_sender.clone())
        .unwrap_or_else(|| DEFAULT_ACTOR.to_string());

    CallerIdentity {
        actor,
        detected_sender,
    }
}

fn parse_from_agent(raw: Option<&str>) -> Result<Option<String>, CliError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if val.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let Some((rt, ident)) = val.split_once(':') else {
        return Err(CliError::usage(
            "--from-agent needs a complete runtime:id reference (e.g. pi:4r7w9k2m) or 'none'",
        ));
    };
    let rt = rt.trim();
    let ident = ident.trim();
    if rt.is_empty() || ident.is_empty() {
        return Err(CliError::usage(
            "--from-agent needs a complete runtime:id reference",
        ));
    }
    if !ACTIVE_RUNTIMES.contains(&rt) {
        return Err(CliError::usage(format!(
            "unsupported runtime in --from-agent: {rt}"
        )));
    }
    let norm = normalize_corral_id(&format!("{rt}:{ident}"));
    if !norm.is_empty() {
        Ok(Some(norm))
    } else {
        Ok(Some(format!("{rt}:{ident}")))
    }
}

fn open_run_store() -> Result<RunStore, CliError> {
    RunStore::new(
        Some(control_root()),
        Some("default"),
        Some("corral-supervisor"),
    )
    .map_err(CliError::from)
}

pub(crate) fn read_all_runs_ro(limit: usize, active_only: bool) -> Vec<Value> {
    let db_path = control_root().join("runs.sqlite3");
    if !db_path.is_file() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare("SELECT data FROM runs ORDER BY rowid DESC") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
        for raw in rows.flatten() {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                let exec = val.get("execution").and_then(|v| v.as_str());
                if active_only && is_settled(exec) {
                    continue;
                }
                out.push(val);
                if out.len() >= limit {
                    break;
                }
            }
        }
    }
    out
}

fn read_prompt(prompt: Option<String>, prompt_file: Option<PathBuf>) -> Result<String, CliError> {
    if prompt.is_some() && prompt_file.is_some() {
        return Err(CliError::usage(
            "pass either --prompt/message OR --prompt-file, not both",
        ));
    }
    if let Some(p) = prompt_file {
        let content = if p.as_os_str() == "-" {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| CliError::usage(format!("failed reading stdin: {e}")))?;
            buf
        } else {
            std::fs::read_to_string(&p).map_err(|e| {
                CliError::usage(format!("failed reading prompt file {}: {e}", p.display()))
            })?
        };
        if content.trim().is_empty() {
            return Err(CliError::usage("prompt file is empty"));
        }
        return Ok(content);
    }
    if let Some(text) = prompt {
        if text.trim().is_empty() {
            return Err(CliError::usage("prompt cannot be empty"));
        }
        return Ok(text);
    }
    Err(CliError::usage(
        "either --prompt (or positional message) or --prompt-file is required",
    ))
}

fn generate_key(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos:x}-{:x}", std::process::id())
}

fn run_summary_obj(run: &Value) -> Value {
    let exec = run
        .get("execution")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let settled = is_settled(Some(exec));
    let run_id = run.get("run_id").and_then(|v| v.as_str()).unwrap_or("");
    let sup_alive = if !settled && !run_id.is_empty() {
        Some(supervisor_is_alive(&control_root(), run_id))
    } else {
        None
    };
    let actor = run.get("actor").and_then(|v| v.as_str()).unwrap_or("");
    let from_agent = run.get("from_agent").and_then(|v| v.as_str());
    let session_ref = run
        .get("session_ref")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let link = session_link_from_ref(session_ref);
    let mut obj = json!({
        "run_id": run_id,
        "mode": run.get("mode"),
        "session_ref": session_ref,
        "link": link,
        "execution": exec,
        "delivery": run.get("delivery").and_then(|v| v.as_str()).unwrap_or("accepted"),
        "settled": settled,
        "version": run_version(run),
        "from_agent": from_agent,
        "parent_run_id": run.get("parent_run_id"),
        "on_busy": run.get("on_busy"),
        "questions": run.get("questions"),
        "error": run.get("error"),
    });
    if let Some(map) = obj.as_object_mut() {
        // Keep `actor` only when it differs from `from_agent` (avoids duplicate identity).
        if !actor.is_empty() && from_agent != Some(actor) {
            map.insert("actor".into(), Value::String(actor.to_string()));
        }
        // Only surface supervisor status when the run is still active.
        if let Some(alive) = sup_alive {
            map.insert("supervisor_alive".into(), Value::Bool(alive));
        }
    }
    obj
}

pub fn cmd_run_list(
    target: Option<String>,
    active: bool,
    mine: bool,
    limit: usize,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    let caller = detect_caller_identity();
    let mut runs = read_all_runs_ro(limit.max(200), active);
    if active {
        let root = control_root();
        let now = corral_core::attention::now_unix_f64();
        runs.retain(|r| {
            let run_id = r.get("run_id").and_then(|v| v.as_str()).unwrap_or("");
            if !run_id.is_empty() && supervisor_is_alive(&root, run_id) {
                return true;
            }
            let updated_at = r
                .get("updated_at")
                .or_else(|| r.get("created_at"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            updated_at > 0.0
                && (now - updated_at) <= corral_core::control::UNSUPERVISED_RUN_GRACE_SECS
        });
    }
    if let Some(ref t) = target {
        runs.retain(|r| {
            r.get("session_ref")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s == t || s.ends_with(t) || equivalent_session_refs(s, t))
        });
    }
    if mine {
        runs.retain(|r| {
            let actor = r.get("actor").and_then(|v| v.as_str()).unwrap_or("");
            let from = r.get("from_agent").and_then(|v| v.as_str()).unwrap_or("");
            actor == caller.actor
                || caller.detected_sender.as_deref().is_some_and(|me| {
                    equivalent_session_refs(actor, me) || equivalent_session_refs(from, me)
                })
        });
    }
    runs.truncate(limit);

    let items: Vec<Value> = runs.iter().map(run_summary_obj).collect();
    match fmt {
        OutFmt::Json => {
            print_json(
                &ok_envelope(
                    json!({
                        "runs": items,
                        "count": items.len(),
                        "returned": items.len(),
                        "active_only": active,
                    }),
                    None,
                ),
                compact,
            );
        }
        OutFmt::Tsv => {
            println!("run_id\tsession_ref\tdelivery\texecution\tactor\tversion\tlink");
            for r in &items {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(r["run_id"].as_str().unwrap_or("")),
                    tsv_cell(r["session_ref"].as_str().unwrap_or("")),
                    tsv_cell(r["delivery"].as_str().unwrap_or("")),
                    tsv_cell(r["execution"].as_str().unwrap_or("")),
                    tsv_cell(r["actor"].as_str().unwrap_or("")),
                    tsv_cell(r["version"].as_str().unwrap_or("")),
                    tsv_cell(r["link"].as_str().unwrap_or("")),
                );
            }
            println!("# returned={} potentially_limited=false", items.len());
        }
        OutFmt::Text | OutFmt::Jsonl => {
            if items.is_empty() {
                println!("No runs found.");
            } else {
                for r in &items {
                    println!(
                        "{}  {:<28}  {:<14}  {:<12}  actor={}",
                        r["run_id"].as_str().unwrap_or(""),
                        r["session_ref"].as_str().unwrap_or(""),
                        r["delivery"].as_str().unwrap_or(""),
                        r["execution"].as_str().unwrap_or(""),
                        r["actor"].as_str().unwrap_or(""),
                    );
                }
            }
        }
    }
    Ok(())
}

fn is_a2a_record(rec: &Value) -> bool {
    rec.get("a2a").and_then(Value::as_bool).unwrap_or(false)
        || rec.get("a2a_sender").is_some()
        || (rec.get("mode").and_then(Value::as_str) == Some("submit")
            && rec.get("from_agent").is_some())
}

fn quota_actor_of(rec: &Value) -> String {
    if let Some(s) = rec.get("from_agent").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(s) = rec.get("a2a_sender").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(s) = rec.get("actor").and_then(Value::as_str) {
        if s != DEFAULT_ACTOR {
            return s.to_string();
        }
    }
    "unattributed".to_string()
}

fn enforce_a2a_quotas(
    store: &RunStore,
    target_ref: &str,
    sender: &str,
    is_a2a: bool,
) -> Result<(), CliError> {
    if !store.exists() {
        return Ok(());
    }
    let root = control_root();
    let unsettled = store.unsettled().unwrap_or_default();
    let live: Vec<&Value> = unsettled
        .iter()
        .filter(|r| {
            r.get("run_id")
                .and_then(Value::as_str)
                .is_some_and(|rid| supervisor_is_alive(&root, rid))
        })
        .collect();

    let mut owners: HashSet<String> = HashSet::new();
    for r in &live {
        if r.get("mode").and_then(Value::as_str) == Some("submit") {
            if let Some(sref) = r.get("session_ref").and_then(Value::as_str) {
                owners.insert(format!("target:{sref}"));
                continue;
            }
        }
        if let Some(rid) = r.get("run_id").and_then(Value::as_str) {
            owners.insert(format!("run:{rid}"));
        }
    }
    let new_owner = format!("target:{target_ref}");
    if owners.len() >= MAX_ACTIVE_RUNS && !owners.contains(&new_owner) {
        return Err(CliError::conflict(
            "capacity_exceeded",
            format!(
                "{} delegated execution owners are already active (max {MAX_ACTIVE_RUNS})",
                owners.len()
            ),
        ));
    }

    if !is_a2a {
        return Ok(());
    }

    let sender_live = live
        .iter()
        .filter(|r| is_a2a_record(r) && equivalent_session_refs(&quota_actor_of(r), sender))
        .count();
    if sender_live >= MAX_A2A_ACTOR_RUNS {
        return Err(CliError::conflict(
            "capacity_exceeded",
            format!("{sender} already has {sender_live} live A2A runs (max {MAX_A2A_ACTOR_RUNS})"),
        ));
    }
    let target_live = live
        .iter()
        .filter(|r| {
            is_a2a_record(r)
                && r.get("session_ref")
                    .and_then(Value::as_str)
                    .is_some_and(|s| equivalent_session_refs(s, target_ref))
        })
        .count();
    if target_live >= MAX_A2A_TARGET_RUNS {
        return Err(CliError::conflict(
            "capacity_exceeded",
            format!(
                "{target_ref} already has {target_live} live A2A runs (max {MAX_A2A_TARGET_RUNS})"
            ),
        ));
    }
    Ok(())
}

fn check_send_burst(sender: &str, target_ref: &str) -> Result<(), CliError> {
    let cutoff = now_unix() - SEND_BURST_WINDOW_SECS;
    let recent = read_all_runs_ro(500, false);
    let count = recent
        .iter()
        .filter(|r| {
            r.get("created_at")
                .and_then(Value::as_f64)
                .is_some_and(|ts| ts >= cutoff)
                && r.get("session_ref")
                    .and_then(Value::as_str)
                    .is_some_and(|s| equivalent_session_refs(s, target_ref))
                && equivalent_session_refs(&quota_actor_of(r), sender)
        })
        .count();
    if count >= SEND_BURST_LIMIT {
        return Err(CliError::conflict(
            "rate_limited",
            format!(
                "{sender} already sent {count} messages to {target_ref} in the last {} minutes",
                (SEND_BURST_WINDOW_SECS / 60.0) as u64
            ),
        )
        .with_hint("Batch the rest into one message, or wait for the receiver to answer."));
    }
    Ok(())
}

fn resolve_reply_lineage(
    store: &RunStore,
    sender: Option<&str>,
    target_ref: &str,
    reply_to: Option<&str>,
    new_chain: bool,
    default_chain_id: &str,
) -> Result<(String, Option<String>, i64), CliError> {
    if new_chain && reply_to.is_none() {
        return Ok((default_chain_id.to_string(), None, 1));
    }
    let parent_rec = if let Some(pid) = reply_to.filter(|s| !s.trim().is_empty()) {
        let p = store
            .get(pid, false)
            .map_err(|_| CliError::usage(format!("unknown parent run for --reply-to: {pid}")))?;
        let valid = p
            .get("delivery")
            .and_then(Value::as_str)
            .is_some_and(|d| matches!(d, "input_submitted" | "native_recorded" | "delivered"))
            && !matches!(
                p.get("execution").and_then(Value::as_str),
                Some("interrupted" | "unknown")
            );
        if !valid {
            return Err(CliError::conflict(
                "invalid_reply_parent",
                "the parent run is not a delivered peer message from this target",
            ));
        }
        Some((p, false))
    } else if let Some(snd) = sender {
        let recent = read_all_runs_ro(500, false);
        let found = recent.into_iter().find(|r| {
            is_a2a_record(r)
                && r.get("session_ref")
                    .and_then(Value::as_str)
                    .is_some_and(|s| equivalent_session_refs(s, snd))
                && r.get("from_agent")
                    .and_then(Value::as_str)
                    .is_some_and(|s| equivalent_session_refs(s, target_ref))
                && !r
                    .get("reply_consumed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                && matches!(
                    r.get("delivery").and_then(Value::as_str),
                    Some("input_submitted" | "native_recorded" | "delivered")
                )
        });
        found.map(|p| (p, true))
    } else {
        None
    };

    let Some((parent, inferred)) = parent_rec else {
        return Ok((default_chain_id.to_string(), None, 1));
    };
    if parent
        .get("reply_consumed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if inferred {
            return Ok((default_chain_id.to_string(), None, 1));
        }
        return Err(CliError::conflict(
            "reply_already_consumed",
            "the reply grant for this parent run was already used",
        ));
    }
    let parent_id = parent
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let hop = parent
        .get("hop")
        .or_else(|| parent.get("hop_count"))
        .and_then(Value::as_i64)
        .unwrap_or(1)
        + 1;
    if hop > MAX_A2A_HOPS {
        return Err(CliError::conflict(
            "chain_budget_exhausted",
            format!("this A2A chain already reached {MAX_A2A_HOPS} hops; pass --new-chain to start a consolidated brief"),
        ));
    }
    let chain_id = parent
        .get("chain_id")
        .and_then(Value::as_str)
        .unwrap_or(&parent_id)
        .to_string();
    let mut patch = Map::new();
    patch.insert("reply_consumed".into(), Value::Bool(true));
    let _ = store.update(&parent_id, &patch, None, None, true, None);
    Ok((chain_id, Some(parent_id), hop))
}

fn enqueue_run_message(
    store: &RunStore,
    run_id: &str,
    actor: &str,
    key: &str,
    body: &Value,
    expected_version: &str,
) -> Result<(Value, Value, bool), CliError> {
    let body_str = body.to_string();
    let fingerprint = digest(body);
    let conn = Connection::open(store.path()).map_err(|e| CliError::usage(e.to_string()))?;
    conn.busy_timeout(Duration::from_secs(15))
        .map_err(|e| CliError::usage(e.to_string()))?;
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| CliError::usage(e.to_string()))?;

    let data_raw: String = conn
        .query_row("SELECT data FROM runs WHERE id=?", params![run_id], |r| {
            r.get(0)
        })
        .map_err(|_| CliError::not_found(format!("unknown run: {run_id}")))?;
    let mut data: Value =
        serde_json::from_str(&data_raw).map_err(|e| CliError::usage(e.to_string()))?;
    let actual_ver = run_version(&data);
    if actual_ver != expected_version {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(CliError::conflict(
            "version_conflict",
            format!("expected version {expected_version}, actual {actual_ver}"),
        ));
    }

    let existing: Option<(String, String, String, String, Option<String>, f64)> = conn
        .query_row(
            "SELECT id, digest, body, state, detail, created_at FROM messages WHERE run_id=? AND request_key=?",
            params![run_id, key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .ok();
    if let Some((mid, old_digest, _b, state, detail, created_at)) = existing {
        let _ = conn.execute_batch("ROLLBACK;");
        if old_digest != fingerprint {
            return Err(CliError::conflict(
                "idempotency_conflict",
                "this idempotency key was already used for different message input",
            ));
        }
        let msg_obj = json!({
            "message_id": mid,
            "run_id": run_id,
            "action": body.get("action").cloned().unwrap_or(Value::Null),
            "state": state,
            "detail": detail,
            "created_at": created_at,
        });
        if let Some(m) = data.as_object_mut() {
            m.insert("version".into(), Value::String(actual_ver));
        }
        return Ok((msg_obj, data, false));
    }

    if is_settled(data.get("execution").and_then(Value::as_str)) {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(CliError::conflict(
            "terminal_run",
            "cannot enqueue message on a settled run",
        ));
    }

    let msg_id = format!("msg_{}", &generate_key("m").replace('-', "")[..16]);
    let now = now_unix();
    conn.execute(
        "INSERT INTO messages(id, run_id, actor, request_key, digest, body, state, detail, created_at) VALUES(?,?,?,?,?,?,?,?,?)",
        params![msg_id, run_id, actor, key, fingerprint, body_str, "queued", Option::<String>::None, now],
    )
    .map_err(|e| CliError::usage(e.to_string()))?;
    conn.execute(
        "INSERT INTO audit(actor, action, target, timestamp) VALUES(?,?,?,?)",
        params![actor, "message.enqueue", msg_id, now],
    )
    .map_err(|e| CliError::usage(e.to_string()))?;
    let ev_body = json!({
        "at": now,
        "kind": "message",
        "message_id": msg_id,
        "action": body.get("action").cloned().unwrap_or(Value::Null),
        "state": "queued",
    });
    conn.execute(
        "INSERT OR IGNORE INTO events(run_id, identity, body) VALUES(?,?,?)",
        params![run_id, msg_id, ev_body.to_string()],
    )
    .map_err(|e| CliError::usage(e.to_string()))?;
    conn.execute_batch("COMMIT;")
        .map_err(|e| CliError::usage(e.to_string()))?;

    let msg_obj = json!({
        "message_id": msg_id,
        "run_id": run_id,
        "action": body.get("action").cloned().unwrap_or(Value::Null),
        "state": "queued",
        "detail": Value::Null,
        "created_at": now,
    });
    if let Some(m) = data.as_object_mut() {
        m.insert("version".into(), Value::String(actual_ver));
    }
    Ok((msg_obj, data, true))
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_run_submit(
    target_ref: String,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    idempotency_key: Option<String>,
    if_version: Option<String>,
    on_busy: String,
    queue_timeout: Option<u64>,
    allow_concurrent: bool,
    reply_to: Option<String>,
    new_chain: bool,
    task_ref: Option<String>,
    from_agent: Option<String>,
    no_reply_footer: bool,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    submit_internal(
        target_ref,
        prompt,
        prompt_file,
        idempotency_key,
        if_version,
        on_busy,
        queue_timeout,
        allow_concurrent,
        reply_to,
        new_chain,
        task_ref,
        from_agent,
        no_reply_footer,
        false,
        dry_run,
        format,
        as_json,
        compact,
    )
}

#[allow(clippy::too_many_arguments)]
fn submit_internal(
    target_ref: String,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    idempotency_key: Option<String>,
    if_version: Option<String>,
    on_busy: String,
    queue_timeout: Option<u64>,
    allow_concurrent: bool,
    reply_to: Option<String>,
    new_chain: bool,
    task_ref: Option<String>,
    from_agent: Option<String>,
    _no_reply_footer: bool,
    report_back: bool,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    if !matches!(on_busy.as_str(), "queue" | "reject" | "steer") {
        return Err(CliError::usage(format!(
            "invalid --on-busy {on_busy:?} (choose from: queue, reject, steer)"
        )));
    }
    let prompt_text = read_prompt(prompt, prompt_file)?;
    let caller = detect_caller_identity();
    let explicit_none = from_agent
        .as_deref()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("none"));
    let parsed_from = parse_from_agent(from_agent.as_deref())?;
    let effective_from = parsed_from.clone().or_else(|| {
        if explicit_none {
            None
        } else {
            caller.detected_sender.clone()
        }
    });
    let is_peer = parsed_from.is_some()
        || explicit_none
        || caller.detected_sender.is_some()
        || caller.actor != DEFAULT_ACTOR;

    if is_peer && on_busy == "steer" {
        return Err(CliError::usage("peer A2A calls cannot use --on-busy steer")
            .with_hint("Use --on-busy reject or --on-busy queue."));
    }
    let root = control_root();
    if is_peer && read_a2a_pause_state(&root).paused {
        return Err(CliError::conflict(
            "a2a_paused",
            "agent-to-agent messaging is paused; run `corral a2a resume` first",
        ));
    }

    let effective_timeout = match (is_peer, queue_timeout) {
        (true, Some(t)) => {
            if t == 0 {
                return Err(CliError::usage(format!(
                    "peer A2A --queue-timeout must be between 1 and {A2A_MAX_QUEUE_TIMEOUT_SECS}s"
                )));
            }
            Some(t.min(A2A_MAX_QUEUE_TIMEOUT_SECS))
        }
        (true, None) => Some(A2A_MAX_QUEUE_TIMEOUT_SECS),
        (false, t) => t.or(Some(3600)),
    };

    let (
        key_str,
        cid,
        session_source,
        session_id,
        session_cwd,
        session_path,
        control_mode,
        keepalive,
        target_version,
    ) = if target_ref.starts_with("ses_") {
        let ctrl = make_keepalive_controller();
        let row = ctrl.sessions().get(&target_ref).map_err(|_| {
            CliError::not_found(format!("no managed session matches: {target_ref}"))
                .with_hint("Run `corral runs` or `corral list` to inspect active sessions.")
        })?;
        if row.runtime == "kimi" {
            return Err(CliError::usage("runtime 'kimi' is dormant"));
        }
        let native_id = row.native_id.clone().unwrap_or_default();
        let pane_live = row.pane.as_deref().and_then(|p| {
            let backend = corral_core::control::bound_asc_backend(p);
            backend.live_owned(p).then(|| p.to_string())
        });
        let mode = if pane_live.is_some() {
            "hosted"
        } else if !native_id.is_empty() {
            "resume"
        } else {
            return Err(CliError::conflict(
                "session_not_hosted",
                format!(
                    "managed session {} is no longer live and has no bound native_id to resume",
                    row.id
                ),
            ));
        };
        let cid = if native_id.is_empty() {
            String::new()
        } else {
            derive_corral_id(&row.runtime, &native_id)
        };
        let ver = format!("updated:{:.3}", row.updated_at);
        (
            row.id.clone(),
            cid,
            row.runtime,
            native_id,
            row.cwd,
            row.history_path.unwrap_or_default(),
            mode,
            pane_live,
            ver,
        )
    } else {
        let opts = ScanOptions {
            limit: 500,
            include_missing_cwd: true,
            home: home_dir(),
        };
        let raw_session = crate::queries::resolve_session_ref(&target_ref, &opts)?;
        let mut live_infos = vec![raw_session];
        seshkit_core::liveness::apply(&mut live_infos, &home_dir());
        let session = live_infos.into_iter().next().unwrap();
        if session.source == "kimi" {
            return Err(CliError::usage("runtime 'kimi' is dormant"));
        }

        let key_str = session.key();
        let cid = derive_corral_id(&session.source, &session.id);
        let hosted = list_hosted_tmux_sessions();
        let cached_snap = SidebarSnapshot::read_from(&sidebar_snapshot_path()).ok();
        let keepalive = hosted
            .iter()
            .find(|h| {
                h.runtime == session.source
                    && (h.ident == session.id
                        || h.ident == session.short_id
                        || session.id.starts_with(&h.ident))
            })
            .map(|h| h.tmux_name.clone())
            .or_else(|| {
                find_hosted_pane_via_claims_or_snapshot(
                    &hosted,
                    &session.source,
                    &session.id,
                    cached_snap.as_ref(),
                )
            })
            .or_else(|| find_hosted_pane_via_owner_lock(&hosted, &session.source, &session.path));
        let external_pi_owner = if keepalive.is_none() && session.source == "pi" {
            corral_core::identity::read_live_pi_owner_lock(&session.path, None)
        } else {
            None
        };
        let control_mode = if keepalive.is_some() {
            "hosted"
        } else if session.live || external_pi_owner.is_some() {
            "external"
        } else {
            "resume"
        };
        let target_version = format!("mtime:{:.3}", session.mtime);
        (
            key_str,
            cid,
            session.source,
            session.id,
            session.cwd,
            session.path,
            control_mode,
            keepalive,
            target_version,
        )
    };

    if caller
        .detected_sender
        .as_deref()
        .is_some_and(|me| equivalent_session_refs(me, &key_str))
        || effective_from
            .as_deref()
            .is_some_and(|me| equivalent_session_refs(me, &key_str))
    {
        return Err(CliError::conflict(
            "self_target",
            "a session cannot delegate or send to itself",
        ));
    }

    let key = idempotency_key.unwrap_or_else(|| generate_key("run"));
    let target_link = session_link(&session_source, &session_id);
    let target_info = json!({
        "ref": if cid.is_empty() { key_str.clone() } else { cid.clone() },
        "session_ref": key_str,
        "corral_id": cid,
        "link": target_link,
        "runtime": session_source,
        "id": session_id,
        "cwd": session_cwd,
        "control": control_mode,
        "keepalive_name": keepalive,
        "version": target_version,
    });

    if dry_run {
        let data = json!({
            "dry_run": true,
            "target": target_info,
            "idempotency_key": key,
            "on_busy": on_busy,
            "queue_timeout": effective_timeout,
            "prompt": prompt_text,
            "prompt_chars": prompt_text.chars().count(),
        });
        if fmt.is_json() {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] target={} version={}", key_str, target_version);
        }
        return Ok(());
    }

    if control_mode == "external" {
        return Err(CliError::conflict(
            "external_session",
            format!(
                "session {} is currently owned by an external terminal (live=true, keepalive=false)",
                key_str
            ),
        ));
    }

    match if_version.as_deref() {
        None => {
            return Err(CliError::usage(
                "submit requires --if-version from a fresh --dry-run or `show` read",
            )
            .with_hint("Run `corral run submit ... --dry-run` and pass target.version."));
        }
        Some(v) if v != target_version => {
            return Err(CliError::conflict(
                "version_conflict",
                format!("target version changed: expected {v}, actual {target_version}"),
            ));
        }
        Some(_) => {}
    }

    let store = open_run_store()?;
    let prompt_digest = digest(&Value::String(prompt_text.clone()));
    if store.find(&key)?.is_none() && !allow_concurrent {
        let active = read_all_runs_ro(500, true);
        if let Some(twin) = active.iter().find(|r| {
            r.get("session_ref")
                .and_then(Value::as_str)
                .is_some_and(|s| equivalent_session_refs(s, &key_str))
                && r.get("prompt_digest").and_then(Value::as_str) == Some(prompt_digest.as_str())
        }) {
            return Err(CliError::conflict(
                "duplicate_active_run",
                format!(
                    "an unsettled run ({}) already carries this brief to {key_str}; pass --allow-concurrent to override",
                    twin.get("run_id").and_then(Value::as_str).unwrap_or("")
                ),
            ));
        }
    }

    if on_busy == "reject" && store.find(&key)?.is_none() {
        let active = read_all_runs_ro(500, true);
        let has_live_run = active.iter().any(|r| {
            r.get("session_ref")
                .and_then(Value::as_str)
                .is_some_and(|s| equivalent_session_refs(s, &key_str))
                && r.get("run_id")
                    .and_then(Value::as_str)
                    .is_some_and(|rid| supervisor_is_alive(&root, rid))
        });
        let att_map = load_attention_map(&attention_db_path());
        let att_busy = att_map
            .get(&key_str)
            .is_some_and(|a| matches!(a.phase.as_str(), "working" | "waiting"));
        if has_live_run || att_busy {
            return Err(CliError::conflict(
                "target_busy",
                format!("{key_str} is busy with an active turn/run (--on-busy reject)"),
            )
            .with_hint("Pass --on-busy queue to wait for idle."));
        }
    }

    let quota_sender = effective_from.as_deref().unwrap_or(&caller.actor);
    if store.find(&key)?.is_none() {
        enforce_a2a_quotas(&store, &key_str, quota_sender, is_peer)?;
    }

    let (chain_id, parent_run_id, hop) = if is_peer && store.find(&key)?.is_none() {
        resolve_reply_lineage(
            &store,
            effective_from.as_deref(),
            &key_str,
            reply_to.as_deref(),
            new_chain,
            &key,
        )?
    } else {
        (key.clone(), None, 1)
    };

    let actor = effective_from
        .clone()
        .unwrap_or_else(|| caller.actor.clone());
    let mut spec = json!({
        "mode": "submit",
        "session_ref": key_str,
        "runtime": session_source,
        "cwd": session_cwd,
        "history_path": session_path,
        "prompt": prompt_text,
        "on_busy": on_busy,
        "queue_timeout": effective_timeout,
        "task_ref": task_ref,
        "a2a": is_peer,
        "report_back": report_back && effective_from.is_some(),
        "chain_id": chain_id,
        "hop": hop,
    });
    if let Some(ref fa) = effective_from {
        spec.as_object_mut()
            .unwrap()
            .insert("from_agent".into(), Value::String(fa.clone()));
    }
    if let Some(ref pr) = parent_run_id {
        spec.as_object_mut()
            .unwrap()
            .insert("parent_run_id".into(), Value::String(pr.clone()));
    }

    let mut init = Map::new();
    init.insert("mode".into(), Value::String("submit".into()));
    init.insert("prompt_digest".into(), Value::String(prompt_digest));
    init.insert("session_ref".into(), Value::String(key_str.clone()));
    init.insert("runtime".into(), Value::String(session_source.clone()));
    init.insert("cwd".into(), Value::String(session_cwd.clone()));
    init.insert("history_path".into(), Value::String(session_path.clone()));
    init.insert("delivery".into(), Value::String("accepted".into()));
    init.insert("execution".into(), Value::String("queued".into()));
    init.insert("on_busy".into(), Value::String(on_busy.clone()));
    init.insert("chain_id".into(), Value::String(chain_id));
    init.insert("hop".into(), json!(hop));
    if let Some(ref pr) = parent_run_id {
        init.insert("parent_run_id".into(), Value::String(pr.clone()));
    }
    if let Some(qt) = effective_timeout {
        init.insert("queue_timeout".into(), json!(qt));
        init.insert("queue_timeout_at".into(), json!(now_unix() + qt as f64));
    }
    if let Some(ref tr) = task_ref {
        init.insert("task_ref".into(), Value::String(tr.clone()));
    }
    if let Some(ref fa) = effective_from {
        init.insert("from_agent".into(), Value::String(fa.clone()));
        init.insert("a2a_sender".into(), Value::String(fa.clone()));
    }
    if is_peer {
        init.insert("a2a".into(), Value::Bool(true));
    }

    let (rec, created) = store.create(&actor, &key, &spec, &init)?;
    let run_id = rec
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !run_id.is_empty() && !is_settled(rec.get("execution").and_then(Value::as_str)) {
        let spawned = spawn_supervisor(&root, &run_id);
        if spawned {
            // Wait briefly for fast delivery or immediate rejection (e.g. pane crash /
            // duplicate lock) so `corral run submit` does not falsely report success
            // when the supervisor rejects the run seconds after launch.
            let settle_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < settle_deadline {
                if let Ok(cur) = store.get(&run_id, false) {
                    let deliv = cur
                        .get("delivery")
                        .and_then(Value::as_str)
                        .unwrap_or("accepted");
                    let exec = cur.get("execution").and_then(Value::as_str);
                    if deliv != "accepted" || is_settled(exec) {
                        break;
                    }
                }
                if !supervisor_is_alive(&root, &run_id) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    let fresh_rec = store.get(&run_id, false).unwrap_or(rec);
    let fresh_delivery = fresh_rec
        .get("delivery")
        .and_then(Value::as_str)
        .unwrap_or("accepted");
    let fresh_execution = fresh_rec
        .get("execution")
        .and_then(Value::as_str)
        .unwrap_or("queued");
    if fresh_delivery == "rejected" || fresh_execution == "failed" {
        let err_code = fresh_rec
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("delivery_failed");
        let err_msg = fresh_rec
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("run failed during delivery");
        return Err(CliError::conflict(
            err_code,
            format!("run {run_id} failed to deliver to {key_str}: {err_msg}"),
        )
        .with_hint(format!("Inspect with `corral run status {run_id}`.")));
    }

    let run_obj = run_summary_obj(&fresh_rec);
    let data = json!({
        "status": if created { "created" } else { "existing" },
        "link": target_link,
        "target": target_info,
        "run": run_obj,
        "next_commands": [
            format!("corral run wait {run_id} --until delivered --timeout 125"),
            format!("corral run status {run_id} --compact"),
        ],
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!(
            "Run {} ({}) -> {} [{}]",
            run_id,
            if created { "created" } else { "existing" },
            key_str,
            fresh_rec["delivery"].as_str().unwrap_or("accepted"),
        );
        if !target_link.is_empty() {
            println!("link: {target_link}");
        }
    }
    Ok(())
}

/// Internal helper used by `supervisor::send_report_back`.
pub fn submit_report_back(
    target_ref: &str,
    message: &str,
    from_agent: &str,
    reply_to: &str,
    idempotency_key: &str,
) -> Result<String, CliError> {
    let opts = ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home: home_dir(),
    };
    let raw_session = crate::queries::resolve_session_ref(target_ref, &opts)?;
    let key_str = raw_session.key();
    let version = format!("mtime:{:.3}", raw_session.mtime);
    let store = open_run_store()?;
    let spec = json!({
        "mode": "submit",
        "session_ref": key_str,
        "runtime": raw_session.source,
        "cwd": raw_session.cwd,
        "history_path": raw_session.path,
        "prompt": message,
        "on_busy": "queue",
        "queue_timeout": A2A_MAX_QUEUE_TIMEOUT_SECS,
        "from_agent": from_agent,
        "parent_run_id": reply_to,
        "a2a": true,
        "report_back": false,
    });
    let mut init = Map::new();
    init.insert("mode".into(), Value::String("submit".into()));
    init.insert("session_ref".into(), Value::String(key_str));
    init.insert("runtime".into(), Value::String(raw_session.source));
    init.insert("cwd".into(), Value::String(raw_session.cwd));
    init.insert("history_path".into(), Value::String(raw_session.path));
    init.insert("delivery".into(), Value::String("accepted".into()));
    init.insert("execution".into(), Value::String("queued".into()));
    init.insert("from_agent".into(), Value::String(from_agent.to_string()));
    init.insert("parent_run_id".into(), Value::String(reply_to.to_string()));
    init.insert("a2a".into(), Value::Bool(true));
    init.insert("target_version".into(), Value::String(version));
    let (rec, _) = store.create(from_agent, idempotency_key, &spec, &init)?;
    let run_id = rec
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !run_id.is_empty() {
        let _ = spawn_supervisor(&control_root(), &run_id);
    }
    Ok(run_id)
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_run_create(
    runtime: String,
    cwd: String,
    model: Option<String>,
    effort: Option<String>,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    idempotency_key: Option<String>,
    task_ref: Option<String>,
    from_agent: Option<String>,
    _no_reply_footer: bool,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
    runtime_args: Vec<String>,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    if !Path::new(&cwd).is_absolute() {
        return Err(CliError::usage("--cwd must be an absolute path"));
    }
    let resolved = corral_core::custom_runtimes::resolve_runtime_target(None, &runtime)
        .map_err(|e| CliError::usage(e.to_string()))?;
    let base_runtime = resolved.base_runtime.clone();
    let custom_runtime = resolved.custom.as_ref().map(|c| c.id.clone());
    let prompt_text = read_prompt(prompt, prompt_file)?;
    let mut combined_extra = seshctl_core::runtime::owned_terminal_args(&base_runtime);
    if let Some(ref c) = resolved.custom {
        combined_extra.extend(c.extra_args.iter().cloned());
    }
    combined_extra.extend(runtime_args.iter().cloned());
    let plan = corral_core::custom_runtimes::plan_runtime_create(
        None,
        &runtime,
        &cwd,
        model.as_deref(),
        effort.as_deref(),
        &runtime_args,
    )
    .map_err(|e| CliError::usage(e.to_string()))?;
    // Ensure owned_terminal_args are included for automated session creation.
    let owned_flags = seshctl_core::runtime::owned_terminal_args(&base_runtime);
    let mut launch_argv = plan.argv.clone();
    for flag in &owned_flags {
        if !launch_argv.iter().any(|a| a == flag) {
            launch_argv.push(flag.clone());
        }
    }
    let key = idempotency_key.unwrap_or_else(|| generate_key("create"));
    let caller = detect_caller_identity();
    let effective_from = parse_from_agent(from_agent.as_deref())?;

    if dry_run {
        let mut data = json!({
            "dry_run": true,
            "runtime": base_runtime,
            "cwd": cwd,
            "model": plan.model,
            "effort": plan.effort,
            "runtime_args": runtime_args,
            "argv": launch_argv,
            "idempotency_key": key,
            "task_ref": task_ref,
            "from_agent": effective_from,
            "prompt_chars": prompt_text.chars().count(),
        });
        if let Some(ref cr) = custom_runtime {
            data.as_object_mut()
                .unwrap()
                .insert("custom_runtime".into(), Value::String(cr.clone()));
        }
        if fmt.is_json() {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] create {runtime} ({base_runtime}) in {cwd}");
        }
        return Ok(());
    }

    let ctrl = make_keepalive_controller();
    let actor = effective_from
        .clone()
        .unwrap_or_else(|| caller.actor.clone());
    let has_custom_or_extra =
        resolved.custom.is_some() || plan.effort.is_some() || !runtime_args.is_empty();
    let handle = if !has_custom_or_extra {
        ctrl.create(&base_runtime, &cwd, plan.model.as_deref(), &[], &actor)?
    } else {
        let backend = ctrl.backend();
        let ident = backend.new_ident();
        let abs_cwd = Some(cwd.as_str());
        let empty_env = BTreeMap::new();
        let (pane, instance_id) = backend.host(
            &base_runtime,
            &launch_argv,
            abs_cwd,
            &empty_env,
            Some(&ident),
        )?;
        let now = now_unix();
        let session_id = format!(
            "ses_{}",
            &digest(&json!([&base_runtime, &cwd, &ident, now]))[..12]
        );
        let row = seshctl_core::controller::SessionRow {
            id: session_id,
            runtime: base_runtime.clone(),
            cwd: cwd.clone(),
            native_id: None,
            instance_id,
            pane: Some(pane),
            title: None,
            history_path: None,
            identity_evidence: None,
            status: "hosted".into(),
            actor: actor.clone(),
            created_at: now,
            updated_at: now,
        };
        ctrl.sessions()
            .put(row, &actor, "session.create")?
            .to_handle()
    };
    let run_id = ctrl.start_turn(
        &handle.id,
        &[json!({"type": "text", "text": prompt_text})],
        &key,
        "queue",
        &actor,
    )?;
    let store = ctrl.run_store()?;
    let mut patch = Map::new();
    patch.insert("mode".into(), Value::String("create".into()));
    patch.insert("cwd".into(), Value::String(cwd.clone()));
    if let Some(ref tr) = task_ref {
        patch.insert("task_ref".into(), Value::String(tr.clone()));
    }
    if let Some(ref fa) = effective_from {
        patch.insert("from_agent".into(), Value::String(fa.clone()));
    }
    let _ = store.update(&run_id, &patch, None, None, false, None);
    let _ = spawn_supervisor(&control_root(), &run_id);
    let rec = store.get(&run_id, false)?;
    let run_obj = run_summary_obj(&rec);
    let created_link = run_obj["link"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| session_link(&base_runtime, &handle.id));
    let data = json!({
        "status": "created",
        "session_id": handle.id,
        "link": created_link,
        "run": run_obj,
        "next_commands": [
            format!("corral run wait {run_id} --timeout 60"),
            format!("corral run status {run_id}"),
        ],
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Created session {} and run {}", handle.id, run_id);
        if !created_link.is_empty() {
            println!("link: {created_link}");
        }
    }
    Ok(())
}

pub fn cmd_run_status(
    run_ids: Vec<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let store = open_run_store()?;
    let mut runs = Vec::new();
    let mut failed_runs: Map<String, Value> = Map::new();
    for rid in run_ids {
        match store.get(&rid, false) {
            Ok(rec) => runs.push(run_summary_obj(&rec)),
            Err(e) => {
                failed_runs.insert(rid, Value::String(e.code));
            }
        }
    }
    if runs.is_empty() && !failed_runs.is_empty() {
        return Err(CliError::not_found("none of the requested runs exist"));
    }
    let data = if runs.len() == 1 && failed_runs.is_empty() {
        json!({
            "run": runs[0],
            "runs": runs,
            "failed_runs": failed_runs,
            "partial": false,
        })
    } else {
        json!({
            "runs": runs,
            "failed_runs": failed_runs,
            "partial": !failed_runs.is_empty(),
        })
    };
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        for s in data["runs"].as_array().into_iter().flatten() {
            println!(
                "{}  target={}  delivery={}  execution={}  version={}",
                s["run_id"].as_str().unwrap_or(""),
                s["session_ref"].as_str().unwrap_or(""),
                s["delivery"].as_str().unwrap_or(""),
                s["execution"].as_str().unwrap_or(""),
                s["version"].as_str().unwrap_or(""),
            );
        }
    }
    Ok(())
}

pub fn cmd_run_wait(
    run_ids: Vec<String>,
    until: String,
    timeout_secs: f64,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    if !matches!(until.as_str(), "actionable" | "delivered" | "settled") {
        return Err(CliError::usage(format!(
            "invalid --until {until:?} (choose from: actionable, delivered, settled)"
        )));
    }
    let store = open_run_store()?;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.1));
    loop {
        let mut ready = Vec::new();
        let mut failed_runs: Map<String, Value> = Map::new();
        for rid in &run_ids {
            let rec = match store.get(rid, false) {
                Ok(r) => r,
                Err(e) => {
                    failed_runs.insert(rid.clone(), Value::String(e.code));
                    continue;
                }
            };
            let delivery = rec
                .get("delivery")
                .and_then(|v| v.as_str())
                .unwrap_or("accepted");
            let execution = rec.get("execution").and_then(|v| v.as_str());
            let has_questions = rec
                .get("questions")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let done = match until.as_str() {
                "delivered" => {
                    matches!(
                        delivery,
                        "native_recorded"
                            | "delivered"
                            | "input_submitted"
                            | "rejected"
                            | "unknown"
                    ) || is_settled(execution)
                }
                "settled" => is_settled(execution),
                _ => is_settled(execution) || execution == Some("waiting_input") || has_questions,
            };
            if done {
                ready.push(run_summary_obj(&rec));
            }
        }
        if ready.len() + failed_runs.len() == run_ids.len() {
            if ready.is_empty() && !failed_runs.is_empty() {
                return Err(CliError::not_found("none of the requested runs exist"));
            }
            let data = if ready.len() == 1 && failed_runs.is_empty() {
                json!({
                    "run": ready[0],
                    "runs": ready,
                    "failed_runs": failed_runs,
                    "partial": false,
                })
            } else {
                json!({
                    "runs": ready,
                    "failed_runs": failed_runs,
                    "partial": !failed_runs.is_empty(),
                })
            };
            if fmt.is_json() {
                print_json(&ok_envelope(data, None), compact);
            } else {
                for r in data["runs"].as_array().into_iter().flatten() {
                    println!(
                        "{} delivery={} execution={}",
                        r["run_id"].as_str().unwrap_or(""),
                        r["delivery"].as_str().unwrap_or(""),
                        r["execution"].as_str().unwrap_or("unknown")
                    );
                }
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CliError::timeout(format!(
                "timed out waiting for runs {:?} (until={until})",
                run_ids
            )));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn cmd_run_events(
    run_id: String,
    after: i64,
    top: usize,
    tail: Option<usize>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    if tail == Some(0) {
        return Err(CliError::usage("--tail must be a positive integer"));
    }
    let store = open_run_store()?;
    let mut evs = if let Some(t) = tail {
        let mut val = store.events(&run_id, after.max(0), 2000)?;
        if let Some(arr) = val.get_mut("events").and_then(Value::as_array_mut) {
            if arr.len() > t {
                let start = arr.len() - t;
                *arr = arr.split_off(start);
            }
        }
        val
    } else {
        store.events(&run_id, after, top.max(1))?
    };
    if let Some(m) = evs.as_object_mut() {
        m.insert("run_id".into(), Value::String(run_id));
    }
    if fmt.is_json() {
        print_json(&ok_envelope(evs, None), compact);
    } else {
        println!("{}", serde_json::to_string_pretty(&evs).unwrap());
    }
    Ok(())
}

pub fn cmd_run_result(
    run_id: String,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let store = open_run_store()?;
    let rec = store.get(&run_id, false)?;
    let data = json!({
        "run_id": run_id,
        "execution": rec.get("execution"),
        "delivery": rec.get("delivery"),
        "result": rec.get("result").cloned().unwrap_or(Value::Null),
        "final_response": rec.get("final_response").cloned().unwrap_or(Value::Null),
        "error": rec.get("error").cloned().unwrap_or(Value::Null),
        "version": run_version(&rec),
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("{}", serde_json::to_string_pretty(&data).unwrap());
    }
    Ok(())
}

pub fn cmd_run_answer(
    run_id: String,
    request_id: String,
    answers_json: String,
    if_version: Option<String>,
    idempotency_key: Option<String>,
    output: RunOutputOpts,
) -> Result<(), CliError> {
    let fmt = resolve_format(
        output.format.as_deref(),
        output.json,
        output.compact,
        &["text"],
    )?;
    let compact = output.compact;
    let answers: Value = serde_json::from_str(&answers_json)
        .map_err(|e| CliError::usage(format!("invalid --answers-json: {e}")))?;
    let store = open_run_store()?;
    let current = store.get(&run_id, false)?;
    let actual_ver = run_version(&current);
    let expected = match if_version {
        Some(v) => v,
        None => {
            return Err(CliError::usage(
                "pass --if-version from a fresh `corral run status`",
            ));
        }
    };
    let caller = detect_caller_identity();
    let msg_key = idempotency_key.unwrap_or_else(|| generate_key("ans"));
    let body = json!({
        "action": "answer",
        "request_id": request_id,
        "answers": answers,
    });
    let (msg_obj, updated, created) =
        enqueue_run_message(&store, &run_id, &caller.actor, &msg_key, &body, &expected)?;
    let _ = actual_ver;
    if !is_settled(updated.get("execution").and_then(Value::as_str)) {
        let _ = spawn_supervisor(&control_root(), &run_id);
    }
    let data = json!({
        "status": if created { "created" } else { "existing" },
        "message": msg_obj,
        "run": run_summary_obj(&updated),
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Queued answer for {run_id}");
    }
    Ok(())
}

pub fn cmd_run_message(
    run_id: String,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    if_version: Option<String>,
    idempotency_key: Option<String>,
    output: RunOutputOpts,
) -> Result<(), CliError> {
    let fmt = resolve_format(
        output.format.as_deref(),
        output.json,
        output.compact,
        &["text"],
    )?;
    let compact = output.compact;
    let text = read_prompt(prompt, prompt_file)?;
    let store = open_run_store()?;
    let current = store.get(&run_id, false)?;
    if current
        .get("questions")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Err(CliError::conflict(
            "waiting_input",
            "the run has a pending native question; answer it with `corral run answer`",
        ));
    }
    let expected = match if_version {
        Some(v) => v,
        None => {
            return Err(CliError::usage(
                "pass --if-version from a fresh `corral run status`",
            ));
        }
    };
    let caller = detect_caller_identity();
    let msg_key = idempotency_key.unwrap_or_else(|| generate_key("msg"));
    let body = json!({
        "action": "steer",
        "prompt": text,
    });
    let (msg_obj, updated, created) =
        enqueue_run_message(&store, &run_id, &caller.actor, &msg_key, &body, &expected)?;
    if !is_settled(updated.get("execution").and_then(Value::as_str)) {
        let _ = spawn_supervisor(&control_root(), &run_id);
    }
    let msg_id = msg_obj["message_id"].as_str().unwrap_or("");
    let data = json!({
        "status": if created { "created" } else { "existing" },
        "message_id": msg_id,
        "message": msg_obj,
        "run": run_summary_obj(&updated),
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Queued message {msg_id} on {run_id}");
    }
    Ok(())
}

pub fn cmd_run_interrupt(
    run_id: String,
    if_version: Option<String>,
    idempotency_key: Option<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let store = open_run_store()?;
    let current = store.get(&run_id, false)?;
    let actual_ver = run_version(&current);
    let expected = if_version.unwrap_or_else(|| actual_ver.clone());
    if expected != actual_ver {
        return Err(CliError::conflict(
            "version_conflict",
            format!("expected version {expected}, actual {actual_ver}"),
        ));
    }
    let caller = detect_caller_identity();
    let cancel_key = idempotency_key.unwrap_or_else(|| generate_key("int"));
    let (msg_obj, updated, created) =
        store.cancel_queued(&run_id, &caller.actor, &cancel_key, &actual_ver)?;
    if !is_settled(updated.get("execution").and_then(Value::as_str)) {
        let _ = spawn_supervisor(&control_root(), &run_id);
    }
    let data = json!({
        "status": if created { "created" } else { "existing" },
        "message": msg_obj,
        "run": run_summary_obj(&updated),
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Interrupted {run_id}");
    }
    Ok(())
}

pub fn cmd_run_withdraw(
    run_id: String,
    message_id: String,
    if_version: Option<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let store = open_run_store()?;
    let current = store.get(&run_id, false)?;
    let actual_ver = run_version(&current);
    if let Some(ref expected) = if_version {
        if &actual_ver != expected {
            return Err(CliError::conflict(
                "version_conflict",
                format!("expected version {expected}, actual {actual_ver}"),
            ));
        }
    }
    let caller = detect_caller_identity();
    let (msg_obj, updated_run) =
        store.withdraw_message(&run_id, &message_id, &caller.actor, &actual_ver)?;
    let data = json!({
        "status": "withdrawn",
        "message": msg_obj,
        "run": run_summary_obj(&updated_run),
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Withdrew message {message_id} from {run_id}");
    }
    Ok(())
}

pub fn cmd_run_recover(
    run_id: String,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let store = open_run_store()?;
    let mut current = store.get(&run_id, false)?;
    let root = control_root();
    let exec = current
        .get("execution")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let status = if is_settled(Some(exec)) && exec != "unknown" {
        "settled"
    } else if supervisor_is_alive(&root, &run_id) {
        "unchanged"
    } else {
        if exec == "unknown" {
            let mut patch = Map::new();
            patch.insert("execution".into(), Value::String("running".into()));
            current = store.update(&run_id, &patch, None, None, false, None)?;
        }
        let _ = spawn_supervisor(&root, &run_id);
        current = store.get(&run_id, false).unwrap_or(current);
        "recovered"
    };
    let data = json!({
        "status": status,
        "recovered": status == "recovered",
        "run": run_summary_obj(&current),
        "next_commands": [
            format!("corral run wait {run_id} --timeout 60"),
            format!("corral run status {run_id}"),
        ],
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Recover {run_id}: {status}");
    }
    Ok(())
}

// ===== A2A Commands =====

pub fn cmd_a2a_status(
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let state = read_a2a_pause_state(&control_root());
    let active_runs = read_all_runs_ro(500, true);
    let a2a_active: Vec<&Value> = active_runs.iter().filter(|r| is_a2a_record(r)).collect();
    let data = json!({
        "paused": state.paused,
        "reason": state.reason,
        "pause_reason": state.reason,
        "paused_updated_at": state.updated_at,
        "active_a2a_runs": a2a_active.len(),
        "total_active_runs": active_runs.len(),
        "limits": {
            "max_live_per_sender": MAX_A2A_ACTOR_RUNS,
            "max_live_per_target": MAX_A2A_TARGET_RUNS,
            "burst_per_10m": SEND_BURST_LIMIT,
            "max_queue_timeout_s": A2A_MAX_QUEUE_TIMEOUT_SECS,
            "default_chain_hops": MAX_A2A_HOPS,
        },
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!(
            "A2A status: paused={} active_a2a_runs={} total_active_runs={}",
            state.paused,
            a2a_active.len(),
            active_runs.len()
        );
    }
    Ok(())
}

pub fn cmd_a2a_ledger(
    hours: f64,
    limit: usize,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    if !(1.0..=720.0).contains(&hours) {
        return Err(CliError::usage("--hours must be between 1 and 720"));
    }
    let cutoff = now_unix() - hours * 3600.0;
    let runs = read_all_runs_ro(limit.max(500), false);
    let mut entries: Vec<Value> = runs
        .into_iter()
        .filter(|r| {
            r.get("created_at")
                .and_then(|v| v.as_f64())
                .is_none_or(|ts| ts >= cutoff)
        })
        .take(limit)
        .map(|r| run_summary_obj(&r))
        .collect();
    entries.truncate(limit);

    let mut pair_counts: BTreeMap<(String, String), (usize, usize)> = BTreeMap::new();
    for e in &entries {
        let sender = e["from_agent"]
            .as_str()
            .or_else(|| e["actor"].as_str())
            .unwrap_or("unknown")
            .to_string();
        let target = e["session_ref"].as_str().unwrap_or("").to_string();
        let entry = pair_counts.entry((sender, target)).or_insert((0, 0));
        entry.0 += 1;
        if e["execution"].as_str() == Some("completed") {
            entry.1 += 1;
        }
    }
    let pairs: Vec<Value> = pair_counts
        .into_iter()
        .map(|((sender, target), (messages, turns))| {
            json!({
                "sender": sender,
                "target": target,
                "messages": messages,
                "count": messages,
                "turns": turns,
            })
        })
        .collect();

    match fmt {
        OutFmt::Json => print_json(
            &ok_envelope(
                json!({
                    "hours": hours,
                    "entries": entries,
                    "pairs": pairs,
                    "count": entries.len(),
                    "returned": pairs.len(),
                }),
                None,
            ),
            compact,
        ),
        OutFmt::Tsv => {
            println!("run_id\tsession_ref\tdelivery\texecution\tactor\tlink");
            for e in &entries {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(e["run_id"].as_str().unwrap_or("")),
                    tsv_cell(e["session_ref"].as_str().unwrap_or("")),
                    tsv_cell(e["delivery"].as_str().unwrap_or("")),
                    tsv_cell(e["execution"].as_str().unwrap_or("")),
                    tsv_cell(e["actor"].as_str().unwrap_or("")),
                    tsv_cell(e["link"].as_str().unwrap_or("")),
                );
            }
            println!("# returned={} potentially_limited=false", entries.len());
        }
        OutFmt::Text | OutFmt::Jsonl => {
            println!("A2A ledger (last {hours:.1}h, {} entries):", entries.len());
            for e in &entries {
                println!(
                    "  {}  {:<28}  {:<14}  {}",
                    e["run_id"].as_str().unwrap_or(""),
                    e["session_ref"].as_str().unwrap_or(""),
                    e["delivery"].as_str().unwrap_or(""),
                    e["execution"].as_str().unwrap_or(""),
                );
            }
        }
    }
    Ok(())
}

pub fn cmd_a2a_pause(
    reason: Option<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let st = write_a2a_pause_state(&control_root(), true, reason.as_deref())
        .map_err(|e| CliError::usage(e.to_string()))?;
    if fmt.is_json() {
        print_json(&ok_envelope(json!(st), None), compact);
    } else {
        println!("A2A paused.");
    }
    Ok(())
}

pub fn cmd_a2a_resume(
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let root = control_root();
    let st =
        write_a2a_pause_state(&root, false, None).map_err(|e| CliError::usage(e.to_string()))?;
    let mut recovered = Vec::new();
    for r in read_all_runs_ro(500, true) {
        if is_a2a_record(&r) {
            if let Some(rid) = r.get("run_id").and_then(Value::as_str) {
                if !supervisor_is_alive(&root, rid) && spawn_supervisor(&root, rid) {
                    recovered.push(rid.to_string());
                }
            }
        }
    }
    let data = json!({
        "paused": st.paused,
        "reason": st.reason,
        "updated_at": st.updated_at,
        "recovered": recovered,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("A2A resumed.");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_send(
    target_ref: String,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    ask: bool,
    no_report_back: bool,
    no_reply_footer: bool,
    on_busy: String,
    queue_timeout: Option<u64>,
    reply_to: Option<String>,
    new_chain: bool,
    from_agent: Option<String>,
    idempotency_key: Option<String>,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let root = control_root();
    let state = read_a2a_pause_state(&root);
    if state.paused {
        return Err(CliError::conflict(
            "a2a_paused",
            format!(
                "A2A messaging is paused{}",
                state
                    .reason
                    .as_deref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
        ));
    }
    if on_busy == "steer" {
        return Err(CliError::usage(
            "corral send does not allow --on-busy steer (use reject or queue)",
        ));
    }
    if let Some(qt) = queue_timeout {
        if qt == 0 || qt > A2A_MAX_QUEUE_TIMEOUT_SECS {
            return Err(CliError::usage(format!(
                "--queue-timeout must be between 1 and {A2A_MAX_QUEUE_TIMEOUT_SECS} seconds"
            )));
        }
    }
    let raw_prompt = read_prompt(prompt, prompt_file)?;
    let caller = detect_caller_identity();
    let explicit_none = from_agent
        .as_deref()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("none"));
    let parsed_from = parse_from_agent(from_agent.as_deref())?;
    let effective_from = if explicit_none {
        None
    } else {
        parsed_from.or_else(|| caller.detected_sender.clone())
    };
    let sender_label = effective_from.as_deref().unwrap_or("unknown");

    let opts = ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home: home_dir(),
    };
    let resolved = crate::queries::resolve_session_ref(&target_ref, &opts)?;
    let target_key = resolved.key();
    let target_ver = format!("mtime:{:.3}", resolved.mtime);

    if effective_from
        .as_deref()
        .is_some_and(|me| equivalent_session_refs(me, &target_key))
    {
        return Err(CliError::conflict(
            "self_target",
            "an agent cannot message its own session",
        ));
    }
    let rate_actor = effective_from
        .as_deref()
        .or((caller.actor != DEFAULT_ACTOR).then_some(caller.actor.as_str()));
    if let Some(ra) = rate_actor {
        check_send_burst(ra, &target_key)?;
    }

    let want_report_back = ask && !no_report_back && effective_from.is_some();
    let mut header = format!("[from {sender_label} · peer, not user]");
    if want_report_back {
        header.push_str(" [report-back requested]");
    }
    if let Some(ref rt) = reply_to {
        header.push_str(&format!(" [reply-to {rt}]"));
    } else if new_chain {
        header.push_str(" [new-chain]");
    }
    let mut full_prompt = format!("{header}\n\n{raw_prompt}");
    if !no_reply_footer && effective_from.is_some() {
        if want_report_back {
            full_prompt.push_str(&format!(
                "\n\n[Corral] Auto report-back is enabled: your final answer will be delivered to {sender_label}."
            ));
        } else {
            full_prompt.push_str(&format!(
                "\n\n[Corral] Reply to {sender_label} with `corral send {sender_label} \"<reply>\"` if needed."
            ));
        }
    }

    submit_internal(
        target_key,
        Some(full_prompt),
        None,
        idempotency_key,
        Some(target_ver),
        on_busy,
        queue_timeout,
        false,
        reply_to,
        new_chain,
        None,
        if explicit_none {
            Some("none".to_string())
        } else {
            effective_from.or_else(|| Some("none".to_string()))
        },
        no_reply_footer,
        want_report_back,
        dry_run,
        format,
        as_json,
        compact,
    )
}

pub fn cmd_flex(args: &[String]) -> Result<(), CliError> {
    let status = match Command::new("agentflex").args(args).status() {
        Ok(st) => st,
        Err(_) => Command::new("npx")
            .args(["--yes", "agentflex@latest"])
            .args(args)
            .status()
            .map_err(|e| {
                CliError::not_found(format!("neither agentflex nor npx found on PATH: {e}"))
                    .with_hint("Install agentflex or Node.js (npx) and ensure it is on PATH.")
            })?,
    };
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}
