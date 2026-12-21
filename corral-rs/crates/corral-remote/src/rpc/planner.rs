//! Planner RPCs (`planner.list`, `planner.get`, `planner.run`, `planner.abort`, `planner.rerun`)
//! backing the embedded responsive DAG Canvas WebView on Mac and iPhone.

use corral_core::corral_id::equivalent_session_refs;
use corral_planner::scheduler::{run_plan_sync, RunOptions};
use corral_planner::store::{PlanStore, RunStatus};
use serde_json::{json, Value};

use crate::protocol::{err_response, ok_response};
use crate::worker::RpcContext;

pub fn handles_planner_method(method: &str) -> bool {
    matches!(
        method,
        "planner.list" | "planner.get" | "planner.run" | "planner.abort" | "planner.rerun"
    )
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

            if let Err(err) = store.get_summary(plan_id) {
                return err_response(req_id, "not_found", &err.to_string());
            }
            if let Err(err) = store.set_plan_status(plan_id, RunStatus::Running) {
                return err_response(req_id, "internal_error", &err.to_string());
            }

            let plan_id_owned = plan_id.to_string();
            let opts = RunOptions {
                dry_run,
                max_parallel,
                use_worktree,
                ..RunOptions::default()
            };
            std::thread::spawn(move || {
                if let Ok(bg_store) = PlanStore::default_root() {
                    let _ = run_plan_sync(&bg_store, &plan_id_owned, &opts);
                }
            });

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
            let reset_nodes = match store.reset_from_node(plan_id, node_id) {
                Ok(nodes) => nodes,
                Err(err) => return err_response(req_id, "not_found", &err.to_string()),
            };
            if let Err(err) = store.set_plan_status(plan_id, RunStatus::Running) {
                return err_response(req_id, "internal_error", &err.to_string());
            }

            let plan_id_owned = plan_id.to_string();
            let opts = RunOptions::default();
            std::thread::spawn(move || {
                if let Ok(bg_store) = PlanStore::default_root() {
                    let _ = run_plan_sync(&bg_store, &plan_id_owned, &opts);
                }
            });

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
        _ => err_response(req_id, "not_found", &format!("unknown method: {method}")),
    }
}
