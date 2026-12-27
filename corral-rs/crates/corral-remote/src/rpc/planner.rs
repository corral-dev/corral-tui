//! Planner RPCs (`planner.list`, `planner.get`, `planner.run`, `planner.abort`, `planner.rerun`,
//! `planner.gate.approve`, `planner.gate.reject`, `planner.models`) backing the embedded
//! responsive DAG Canvas WebView on Mac and iPhone.

use corral_core::corral_id::equivalent_session_refs;
use corral_core::model_profiles::load_effective_profiles;
use corral_planner::store::{PlanSnapshot, PlanStore, RunStatus};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::protocol::{err_response, ok_response};
use crate::worker::RpcContext;

pub fn handles_planner_method(method: &str) -> bool {
    matches!(
        method,
        "planner.list"
            | "planner.get"
            | "planner.run"
            | "planner.abort"
            | "planner.rerun"
            | "planner.gate.approve"
            | "planner.gate.reject"
            | "planner.models"
    )
}

fn spawn_detached_planner_run(
    plan_id: &str,
    parallel: usize,
    use_worktree: bool,
    dry_run: bool,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("failed to resolve executable: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.args([
        "internal",
        "planner-dispatch",
        "run",
        plan_id,
        "--parallel",
        &parallel.clamp(1, 8).to_string(),
        "--compact",
    ]);
    if !use_worktree {
        cmd.arg("--no-worktree");
    }
    if dry_run {
        cmd.arg("--dry-run");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to spawn detached planner run: {e}"))
}

pub fn handle_planner_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    _ctx: Option<&RpcContext>,
) -> Value {
    let store = match PlanStore::default_root() {
        Ok(s) => s,
        Err(err) => {
            return err_response(
                req_id,
                "internal_error",
                &format!("failed to open planner store: {err}"),
            );
        }
    };

    match method {
        "planner.list" => {
            let mut filters: Vec<String> = Vec::new();
            for key in ["initiator_session_ref", "session_ref"] {
                if let Some(s) = params
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !filters.iter().any(|existing| existing == s) {
                        filters.push(s.to_string());
                    }
                }
            }
            if let Some(arr) = params.get("session_refs").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if !filters.iter().any(|existing| existing == s) {
                            filters.push(s.to_string());
                        }
                    }
                }
            }
            match store.list_plans(None) {
                Ok(mut plans) => {
                    if !filters.is_empty() {
                        plans.retain(|p| {
                            p.initiator_session_ref.as_deref().is_some_and(|pref| {
                                filters
                                    .iter()
                                    .any(|q| pref == q || equivalent_session_refs(pref, q))
                            })
                        });
                    }
                    ok_response(req_id, json!({ "plans": plans }))
                }
                Err(err) => err_response(req_id, "internal_error", &err.to_string()),
            }
        }
        "planner.get" => {
            let Some(plan_id) = params
                .get("plan_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: plan_id");
            };
            match store.snapshot(plan_id) {
                Ok(mut snapshot) => {
                    resolve_managed_session_refs(&mut snapshot);
                    ok_response(
                        req_id,
                        serde_json::to_value(snapshot).unwrap_or(Value::Null),
                    )
                }
                Err(err) => err_response(req_id, "not_found", &err.to_string()),
            }
        }
        "planner.models" => {
            let include_all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
            match load_effective_profiles(None, None, include_all) {
                Ok(profiles) => ok_response(req_id, json!({ "profiles": profiles })),
                Err(err) => err_response(req_id, "internal_error", &err.to_string()),
            }
        }
        "planner.run" => {
            let Some(plan_id) = params
                .get("plan_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: plan_id");
            };
            let dry_run = params
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let max_parallel = params
                .get("parallel")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, 8))
                .unwrap_or(2);
            let use_worktree = params
                .get("worktree")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            match store.is_plan_actively_running(plan_id) {
                Ok(true) => {
                    return err_response(
                        req_id,
                        "conflict",
                        &format!("plan '{plan_id}' is already running"),
                    );
                }
                Ok(false) => {}
                Err(err) => return err_response(req_id, "not_found", &err.to_string()),
            }
            if let Err(err) =
                spawn_detached_planner_run(plan_id, max_parallel, use_worktree, dry_run)
            {
                return err_response(req_id, "internal_error", &err);
            }

            ok_response(
                req_id,
                json!({ "ok": true, "plan_id": plan_id, "status": "running" }),
            )
        }
        "planner.abort" => {
            let Some(plan_id) = params
                .get("plan_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: plan_id");
            };
            if let Err(err) = store.get_summary(plan_id) {
                return err_response(req_id, "not_found", &err.to_string());
            }
            if let Err(err) = store.set_plan_status(plan_id, RunStatus::Aborted) {
                return err_response(req_id, "internal_error", &err.to_string());
            }
            ok_response(
                req_id,
                json!({ "ok": true, "plan_id": plan_id, "status": "aborted" }),
            )
        }
        "planner.rerun" => {
            let Some(plan_id) = params
                .get("plan_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: plan_id");
            };
            let Some(node_id) = params
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: node_id");
            };
            let reset_session = params
                .get("reset_session")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match store.is_plan_actively_running(plan_id) {
                Ok(true) => {
                    return err_response(
                        req_id,
                        "conflict",
                        &format!("plan '{plan_id}' is already running"),
                    );
                }
                Ok(false) => {}
                Err(err) => return err_response(req_id, "not_found", &err.to_string()),
            }
            let reset_nodes = match store.reset_from_node(plan_id, node_id, reset_session) {
                Ok(nodes) => nodes,
                Err(err) => return err_response(req_id, "not_found", &err.to_string()),
            };
            if let Err(err) = spawn_detached_planner_run(plan_id, 2, true, false) {
                return err_response(req_id, "internal_error", &err);
            }

            ok_response(
                req_id,
                json!({
                    "ok": true,
                    "plan_id": plan_id,
                    "reset_nodes": reset_nodes,
                    "status": "running"
                }),
            )
        }
        "planner.gate.approve" => {
            let Some(plan_id) = params
                .get("plan_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: plan_id");
            };
            let Some(node_id) = params
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: node_id");
            };
            let note = params.get("note").and_then(Value::as_str);
            let auto_resume = params
                .get("run_now")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if let Err(err) = store.approve_gate(plan_id, node_id, note) {
                return err_response(req_id, "usage_error", &err.to_string());
            }
            let mut status = "draft";
            if auto_resume && matches!(store.is_plan_actively_running(plan_id), Ok(false)) {
                if let Err(err) = spawn_detached_planner_run(plan_id, 2, true, false) {
                    return err_response(req_id, "internal_error", &err);
                }
                status = "running";
            }
            ok_response(
                req_id,
                json!({
                    "ok": true,
                    "plan_id": plan_id,
                    "status": status
                }),
            )
        }
        "planner.gate.reject" => {
            let Some(plan_id) = params
                .get("plan_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: plan_id");
            };
            let Some(node_id) = params
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: node_id");
            };
            let Some(note) = params
                .get("note")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: note");
            };
            let auto_resume = params
                .get("run_now")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let reset_nodes = match store.reject_gate(plan_id, node_id, note) {
                Ok(nodes) => nodes,
                Err(err) => return err_response(req_id, "usage_error", &err.to_string()),
            };
            let mut status = "draft";
            if auto_resume && matches!(store.is_plan_actively_running(plan_id), Ok(false)) {
                if let Err(err) = spawn_detached_planner_run(plan_id, 2, true, false) {
                    return err_response(req_id, "internal_error", &err);
                }
                status = "running";
            }
            ok_response(
                req_id,
                json!({
                    "ok": true,
                    "plan_id": plan_id,
                    "reset_nodes": reset_nodes,
                    "status": status
                }),
            )
        }
        _ => err_response(req_id, "not_found", &format!("unknown method: {method}")),
    }
}

/// Resolves `ses_*` SeshCtl session IDs inside a `PlanSnapshot` into `<runtime>:<native_id>`
/// strictly read-only so Apple clients' `Open session` (`session.get`) opens the real history.
fn resolve_managed_session_refs(snapshot: &mut PlanSnapshot) {
    let db_path = corral_core::paths::control_root().join("sessions.sqlite3");
    resolve_managed_session_refs_from(&db_path, snapshot);
}

fn resolve_managed_session_refs_from(db_path: &Path, snapshot: &mut PlanSnapshot) {
    let needs_lookup = snapshot.node_runs.values().any(|r| {
        r.session_ref
            .as_deref()
            .is_some_and(|s| s.starts_with("ses_"))
    }) || snapshot.plan_sessions.values().any(|r| {
        r.session_ref
            .as_deref()
            .is_some_and(|s| s.starts_with("ses_"))
    });
    if !needs_lookup || !db_path.is_file() {
        return;
    }
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_millis(500));
    let lookup = |ses_id: &str| -> Option<String> {
        conn.query_row(
            "SELECT runtime, native_id FROM sessions WHERE id = ?1",
            params![ses_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .ok()
        .and_then(|(rt, nid)| {
            let nid = nid?;
            let rt = rt.trim();
            let nid = nid.trim();
            if rt.is_empty() || nid.is_empty() {
                None
            } else {
                Some(format!("{rt}:{nid}"))
            }
        })
    };
    for rec in snapshot.node_runs.values_mut() {
        if let Some(ref sref) = rec.session_ref {
            if sref.starts_with("ses_") {
                if let Some(native) = lookup(sref) {
                    rec.session_ref = Some(native);
                }
            }
        }
    }
    for rec in snapshot.plan_sessions.values_mut() {
        if let Some(ref sref) = rec.session_ref {
            if sref.starts_with("ses_") {
                if let Some(native) = lookup(sref) {
                    rec.session_ref = Some(native);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corral_planner::schema::PlanGraph;
    use corral_planner::store::{NodeRunRecord, NodeStatus, PlanSessionRecord, PlanSummary};
    use std::collections::HashMap;

    #[test]
    fn resolves_ses_ids_to_native_runtime_keys_readonly() {
        let dir =
            std::env::temp_dir().join(format!("corral-planner-rpc-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("sessions.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, runtime TEXT NOT NULL, native_id TEXT);
             INSERT OR REPLACE INTO sessions (id, runtime, native_id) VALUES ('ses_demo1', 'pi', '01a2ac3f-5404');",
        )
        .unwrap();
        drop(conn);

        let mut node_runs = HashMap::new();
        node_runs.insert(
            "n1".to_string(),
            NodeRunRecord {
                node_id: "n1".into(),
                status: NodeStatus::Passed,
                retry_count: 0,
                session_ref: Some("ses_demo1".into()),
                run_id: None,
                worktree_path: None,
                last_error: None,
                gate_note: None,
                updated_at: String::new(),
            },
        );
        let mut plan_sessions = HashMap::new();
        plan_sessions.insert(
            "slot1".to_string(),
            PlanSessionRecord {
                plan_id: "p1".into(),
                slot_id: "slot1".into(),
                session_ref: Some("ses_demo1".into()),
                runtime: Some("pi".into()),
                model: None,
                worktree_path: None,
                worktree_branch: None,
                busy_node_id: None,
                updated_at: String::new(),
            },
        );
        let mut snap = PlanSnapshot {
            summary: PlanSummary {
                plan_id: "p1".into(),
                project_slug: "demo".into(),
                title: "Demo".into(),
                repo_path: "/tmp".into(),
                initiator_session_ref: None,
                status: RunStatus::Completed,
                plan_dir: "/tmp".into(),
                updated_at: String::new(),
                node_count: 1,
                passed_nodes: 1,
                e2e_total: 0,
                e2e_passed: 0,
            },
            graph: PlanGraph {
                plan_id: "p1".into(),
                title: "Demo".into(),
                repo_path: "/tmp".into(),
                initiator_session_ref: None,
                nodes: vec![],
                edges: vec![],
            },
            spec_md: String::new(),
            e2e_cases: vec![],
            node_runs,
            node_artifacts: HashMap::new(),
            plan_sessions,
        };

        resolve_managed_session_refs_from(&db_path, &mut snap);
        assert_eq!(
            snap.node_runs["n1"].session_ref.as_deref(),
            Some("pi:01a2ac3f-5404")
        );
        assert_eq!(
            snap.plan_sessions["slot1"].session_ref.as_deref(),
            Some("pi:01a2ac3f-5404")
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
