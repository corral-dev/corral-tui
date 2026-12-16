//! Pure-Rust `corral internal a2a-dispatch` compatibility dispatcher.
//!
//! Serves `~/.config/corral/plugins/a2a/bin/corral-a2a` (`status`, `ledger`,
//! `pause`, `resume`, `send`) directly in-process over Corral's `runs.sqlite3`
//! control store and embedded `seshctl-core` (no external `seshctl` binary fork).

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use seshctl_core::controller::{LocalController, SessionController};
use seshctl_core::store::digest;
use seshctl_core::terminal::ServerBinding;

use crate::control::load_active_runs_from;
use crate::paths::{control_root, pane_lock_path, socket_for_session_name};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct A2aPauseState {
    pub paused: bool,
    pub updated_at: f64,
    #[serde(default)]
    pub reason: Option<String>,
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn pause_state_path(root: &Path) -> PathBuf {
    root.join("a2a-pause.json")
}

pub fn legacy_pause_state_path(root: &Path) -> PathBuf {
    root.join("a2a-state.json")
}

/// Read canonical `a2a-pause.json`, falling back to legacy `a2a-state.json`.
pub fn read_a2a_pause_state(root: &Path) -> A2aPauseState {
    fs::read_to_string(pause_state_path(root))
        .or_else(|_| fs::read_to_string(legacy_pause_state_path(root)))
        .ok()
        .and_then(|raw| serde_json::from_str::<A2aPauseState>(&raw).ok())
        .unwrap_or_default()
}

/// Write canonical `a2a-pause.json` atomically and remove any legacy `a2a-state.json`
/// so all callers (`corral a2a`, `corral-a2a`, `corral send`) share one source of truth.
pub fn write_a2a_pause_state(
    root: &Path,
    paused: bool,
    reason: Option<&str>,
) -> Result<A2aPauseState> {
    fs::create_dir_all(root)
        .with_context(|| format!("failed creating control root {}", root.display()))?;
    let clean_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| paused.then(|| "paused via corral a2a pause".to_string()));
    let state = A2aPauseState {
        paused,
        updated_at: now_unix_f64(),
        reason: clean_reason,
    };
    let path = pause_state_path(root);
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&state)?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path)?;
    let legacy = legacy_pause_state_path(root);
    if legacy.exists() {
        let _ = fs::remove_file(&legacy);
    }
    Ok(state)
}

fn emit_json(value: &Value, compact: bool) -> Result<()> {
    if compact {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

pub fn build_a2a_status(root: &Path) -> Value {
    let pause = read_a2a_pause_state(root);
    let active = load_active_runs_from(root);
    let mut by_execution: BTreeMap<String, usize> = BTreeMap::new();
    let mut active_targets: Vec<Value> = Vec::new();
    for (session_ref, run) in &active {
        *by_execution.entry(run.execution.clone()).or_insert(0) += 1;
        active_targets.push(json!({
            "run_id": run.run_id,
            "session_ref": session_ref,
            "execution": run.execution,
            "delivery": run.delivery,
            "actor": run.actor,
            "has_questions": run.has_questions,
        }));
    }
    json!({
        "ok": true,
        "data": {
            "paused": pause.paused,
            "pause_reason": pause.reason,
            "paused_updated_at": pause.updated_at,
            "control_root": root,
            "store_exists": root.join("runs.sqlite3").is_file(),
            "active_runs_count": active.len(),
            "by_execution": by_execution,
            "active_runs": active_targets,
            "limits": {
                "max_live_per_sender": 4,
                "max_live_per_target": 4,
                "burst_per_10m": 12,
                "max_concurrent_runs": 16,
                "queue_timeout_max_secs": 10800,
                "default_chain_hops": 4,
            }
        },
        "error": Value::Null,
        "meta": { "version": 1 }
    })
}

pub fn build_a2a_ledger(root: &Path, hours: u64) -> Value {
    let clamped_hours = hours.clamp(1, 720);
    let cutoff = now_unix_f64() - (clamped_hours as f64) * 3600.0;
    let db_path = root.join("runs.sqlite3");

    let mut total_runs = 0usize;
    let mut by_actor: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_target: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_execution: BTreeMap<String, usize> = BTreeMap::new();
    let mut pair_counts: BTreeMap<(String, String), (usize, usize)> = BTreeMap::new();

    if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        // Inspect table defensively; seshctl-core stores JSON records in `runs.data`.
        if let Ok(mut stmt) = conn.prepare(
            "SELECT data FROM runs WHERE created_at >= ?1 ORDER BY created_at DESC LIMIT 2000",
        ) {
            if let Ok(rows) = stmt.query_map([cutoff], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        total_runs += 1;
                        let actor = val
                            .get("from_agent")
                            .or_else(|| val.get("a2a_sender"))
                            .or_else(|| val.get("actor"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let target = val
                            .get("session_ref")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let exec = val
                            .get("execution")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        *by_actor.entry(actor.clone()).or_insert(0) += 1;
                        *by_target.entry(target.clone()).or_insert(0) += 1;
                        *by_execution.entry(exec.clone()).or_insert(0) += 1;
                        let entry = pair_counts.entry((actor, target)).or_insert((0, 0));
                        entry.0 += 1;
                        if exec == "completed" {
                            entry.1 += 1;
                        }
                    }
                }
            }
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

    json!({
        "ok": true,
        "data": {
            "hours": clamped_hours,
            "total_runs": total_runs,
            "pairs": pairs,
            "returned": pairs.len(),
            "by_actor": by_actor,
            "by_target": by_target,
            "by_execution": by_execution,
        },
        "error": Value::Null,
        "meta": { "version": 1 }
    })
}

fn handle_send(root: &Path, args: &[String]) -> Result<i32> {
    let pause = read_a2a_pause_state(root);
    let compact = args.iter().any(|a| a == "--compact");
    if pause.paused {
        emit_json(
            &json!({
                "ok": false,
                "data": Value::Null,
                "error": {
                    "code": "a2a_paused",
                    "message": "A2A messaging is currently paused. Run `corral a2a resume` first."
                },
                "meta": { "version": 1 }
            }),
            compact,
        )?;
        return Ok(1);
    }

    let mut target: Option<String> = None;
    let mut message: Option<String> = None;
    let mut prompt_file: Option<String> = None;
    let mut on_busy = "reject".to_string();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--prompt-file" if i + 1 < args.len() => {
                prompt_file = Some(args[i + 1].clone());
                i += 2;
            }
            "--on-busy" if i + 1 < args.len() => {
                on_busy = args[i + 1].clone();
                i += 2;
            }
            "--from-agent" | "--queue-timeout" | "--idempotency-key" | "--reply-to"
                if i + 1 < args.len() =>
            {
                i += 2;
            }
            "--compact" | "--ask" | "--report-back" | "--no-report-back" | "--no-reply-footer"
            | "--new-chain" => {
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: corral send <runtime:id> [message] [--prompt-file PATH] [--on-busy reject|queue|steer] [--ask] [--compact]"
                );
                return Ok(0);
            }
            other if !other.starts_with('-') => {
                if target.is_none() {
                    target = Some(other.to_string());
                } else if message.is_none() {
                    message = Some(other.to_string());
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(target) = target else {
        bail!("corral send requires a target <runtime:id>");
    };
    let body = if let Some(pf) = prompt_file {
        if pf == "-" {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf)?;
            buf
        } else {
            fs::read_to_string(&pf).with_context(|| format!("failed reading --prompt-file {pf}"))?
        }
    } else if let Some(m) = message {
        m
    } else {
        bail!("corral send requires a message or --prompt-file");
    };

    let mut ctrl = LocalController::new(Some(root.to_path_buf()), Some("default"));
    ctrl.auto_approve = true;
    ctrl.marker_namespace = "Corral".to_string();
    let socket = socket_for_session_name("corral-keepalive");
    let mut binding = ServerBinding::new(socket);
    binding.call_timeout_secs = 1.5;
    binding.lock_path = Some(std::sync::Arc::new(pane_lock_path));
    ctrl.binding = Some(binding);

    let req_key = format!(
        "a2a-{}",
        &digest(&json!([&target, &body, now_unix_f64()]))[..16]
    );
    match ctrl.start_turn(
        &target,
        &[json!({"type": "text", "text": body})],
        &req_key,
        &on_busy,
        "corral-a2a",
    ) {
        Ok(run_id) => {
            emit_json(
                &json!({
                    "ok": true,
                    "data": {
                        "run_id": run_id,
                        "session": target,
                        "on_busy": on_busy,
                    },
                    "error": Value::Null,
                    "meta": { "version": 1 }
                }),
                compact,
            )?;
            Ok(0)
        }
        Err(err) => {
            emit_json(
                &json!({
                    "ok": false,
                    "data": Value::Null,
                    "error": {
                        "code": err.code,
                        "message": err.message,
                        "hint": err.hint,
                        "next_commands": err.next_commands,
                    },
                    "meta": { "version": 1 }
                }),
                compact,
            )?;
            Ok(err.exit_code)
        }
    }
}

/// Dispatches `corral internal a2a-dispatch <args...>` using `control_root()`.
pub fn dispatch_a2a(args: &[String]) -> Result<i32> {
    dispatch_a2a_in(&control_root(), args)
}

pub fn dispatch_a2a_in(root: &Path, args: &[String]) -> Result<i32> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        println!(
            "Usage: corral-a2a <status|ledger|pause|resume|send> [OPTIONS]\n\
             Commands:\n\
               status   Show A2A pause state, active runs, and capacity limits\n\
               ledger   Aggregate recent A2A run records\n\
               pause    Pause new A2A sends\n\
               resume   Resume A2A sends\n\
               send     Send a message to a peer agent session"
        );
        return Ok(0);
    }

    // Support both `["a2a", "status", ...]` and `["status", ...]`
    let slice: &[String] = if args[0] == "a2a" { &args[1..] } else { args };
    if slice.is_empty() || matches!(slice[0].as_str(), "-h" | "--help" | "help") {
        println!("Usage: corral a2a <status|ledger|pause|resume> [--compact]");
        return Ok(0);
    }

    let compact = slice.iter().any(|a| a == "--compact");
    match slice[0].as_str() {
        "status" => {
            let payload = build_a2a_status(root);
            emit_json(&payload, compact)?;
            Ok(0)
        }
        "ledger" => {
            let mut hours = 24u64;
            for idx in 1..slice.len() {
                if slice[idx] == "--hours" && idx + 1 < slice.len() {
                    hours = slice[idx + 1].parse::<u64>().unwrap_or(24);
                } else if let Some(v) = slice[idx].strip_prefix("--hours=") {
                    hours = v.parse::<u64>().unwrap_or(24);
                }
            }
            let payload = build_a2a_ledger(root, hours);
            emit_json(&payload, compact)?;
            Ok(0)
        }
        "pause" => {
            let mut reason: Option<String> = None;
            let mut idx = 1usize;
            while idx < slice.len() {
                if slice[idx] == "--reason" && idx + 1 < slice.len() {
                    reason = Some(slice[idx + 1].clone());
                    idx += 2;
                } else if let Some(v) = slice[idx].strip_prefix("--reason=") {
                    reason = Some(v.to_string());
                    idx += 1;
                } else {
                    idx += 1;
                }
            }
            let state = write_a2a_pause_state(root, true, reason.as_deref())?;
            emit_json(
                &json!({
                    "ok": true,
                    "data": { "paused": state.paused, "reason": state.reason, "updated_at": state.updated_at },
                    "error": Value::Null,
                    "meta": { "version": 1 }
                }),
                compact,
            )?;
            Ok(0)
        }
        "resume" => {
            let state = write_a2a_pause_state(root, false, None)?;
            emit_json(
                &json!({
                    "ok": true,
                    "data": { "paused": state.paused, "reason": state.reason, "updated_at": state.updated_at },
                    "error": Value::Null,
                    "meta": { "version": 1 }
                }),
                compact,
            )?;
            Ok(0)
        }
        "send" => handle_send(root, &slice[1..]),
        other => {
            bail!("unknown a2a subcommand '{other}' (expected status, ledger, pause, resume, or send)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a2a_status_pause_resume_and_ledger_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-a2a-test-{nanos}"));

        let st0 = build_a2a_status(&dir);
        assert_eq!(st0["ok"], true);
        assert_eq!(st0["data"]["paused"], false);

        assert_eq!(
            dispatch_a2a_in(&dir, &["pause".into(), "--compact".into()]).unwrap(),
            0
        );
        assert_eq!(build_a2a_status(&dir)["data"]["paused"], true);

        assert_eq!(
            dispatch_a2a_in(&dir, &["a2a".into(), "resume".into()]).unwrap(),
            0
        );
        assert_eq!(build_a2a_status(&dir)["data"]["paused"], false);

        let ledger = build_a2a_ledger(&dir, 24);
        assert_eq!(ledger["ok"], true);
        assert_eq!(ledger["data"]["hours"], 24);
        assert!(ledger["data"]["pairs"].is_array());

        // Legacy a2a-state.json fallback + migration on write
        let legacy_path = legacy_pause_state_path(&dir);
        fs::remove_file(pause_state_path(&dir)).unwrap();
        fs::write(
            &legacy_path,
            r#"{"paused":true,"updated_at":123.0,"reason":"legacy"}"#,
        )
        .unwrap();
        let st_legacy = build_a2a_status(&dir);
        assert_eq!(st_legacy["data"]["paused"], true);
        assert_eq!(st_legacy["data"]["pause_reason"], "legacy");

        write_a2a_pause_state(&dir, false, None).unwrap();
        assert!(!legacy_path.exists());
        assert!(pause_state_path(&dir).is_file());

        let _ = fs::remove_dir_all(dir);
    }
}
