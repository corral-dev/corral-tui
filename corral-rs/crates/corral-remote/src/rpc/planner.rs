//! Planner RPCs (`planner.list`, `planner.get`, `planner.run`, `planner.abort`, `planner.rerun`,
//! `planner.gate.approve`, `planner.gate.reject`, `planner.models`) backing the embedded
//! responsive DAG Canvas WebView on Mac and iPhone.

use corral_core::corral_id::equivalent_session_refs;
use corral_core::model_profiles::load_effective_profiles;
use corral_planner::store::{PlanStore, RunStatus};
use serde_json::{json, Value};
use std::process::{Command, Stdio};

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
                Ok(snapshot) => ok_response(
                    req_id,
                    serde_json::to_value(snapshot).unwrap_or(Value::Null),
                ),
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
