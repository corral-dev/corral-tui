//! Remote RPC endpoints for Coco's canonical timeline, loop rotation, and
//! concurrent background sub-loop jobs (`coco.thread.*`, `coco.jobs.*`).

use corral_core::coco_memory::CocoMemoryStore;
use corral_core::coco_timeline::{
    now_unix_ms, CocoTimelineStore, NewCocoEvent, NewCocoMatter, DEFAULT_THREAD_ID,
};
use serde_json::{json, Value};

use crate::protocol::{err_response, ok_response};
use crate::worker::RpcContext;

pub fn handles_coco_timeline_method(method: &str) -> bool {
    matches!(
        method,
        "coco.jobs.list"
            | "coco.jobs.get"
            | "coco.jobs.spawn"
            | "coco.jobs.cancel"
            | "coco.thread.status"
            | "coco.thread.events"
            | "coco.thread.rotate"
            | "coco.thread.recall"
            | "coco.thread.traces"
            | "coco.matters.list"
            | "coco.matters.add"
            | "coco.matters.snooze"
            | "coco.matters.done"
            | "coco.matters.dismiss"
            | "coco.mutes.list"
            | "coco.mutes.add"
            | "coco.mutes.remove"
            | "coco.settings.get"
            | "coco.settings.set"
    )
}

pub fn handle_coco_timeline_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Value {
    if !matches!(method, "coco.settings.get" | "coco.settings.set")
        && !corral_core::coco_frontoffice::coco_enabled()
    {
        return err_response(req_id, "feature_disabled", "Coco is disabled in Settings.");
    }

    let thread_id = params
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_THREAD_ID);

    match method {
        "coco.jobs.list" => {
            let active_only = params
                .get("active_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 200))
                .unwrap_or(30);
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.list_jobs(thread_id, active_only, limit) {
                Ok(jobs) => {
                    let active_count = jobs.iter().filter(|j| j.is_active()).count();
                    ok_response(
                        req_id,
                        json!({
                            "count": jobs.len(),
                            "active_count": active_count,
                            "jobs": jobs,
                        }),
                    )
                }
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.jobs.get" => {
            let Some(job_id) = params
                .get("job_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: job_id");
            };
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.get_job(job_id) {
                Ok(Some(job)) => ok_response(req_id, json!({ "job": job })),
                Ok(None) => err_response(req_id, "not_found", &format!("job not found: {job_id}")),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.jobs.spawn" => {
            let Some(title) = params
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: title");
            };
            let Some(prompt) = params
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: prompt");
            };
            let runtime = params
                .get("runtime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    corral_core::paths::coco_workspace_dir()
                        .display()
                        .to_string()
                });
            let actor = rpc_actor(ctx);

            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            let job = match tl.create_job(thread_id, title, prompt, runtime, &cwd, &actor) {
                Ok(j) => j,
                Err(e) => return err_response(req_id, "usage_error", &e.to_string()),
            };
            if let Err(err) = corral_core::coco_frontoffice::spawn_detached_coco_worker(&job.job_id)
            {
                let _ = tl.finish_job(
                    &job.job_id,
                    "failed",
                    &format!("Failed to launch worker: {err}"),
                    "corral-remote",
                );
                return err_response(req_id, "internal_error", &err.to_string());
            }
            ok_response(req_id, json!({ "job": job }))
        }
        "coco.jobs.cancel" => {
            let Some(job_id) = params
                .get("job_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: job_id");
            };
            let actor = rpc_actor(ctx);
            let coco_dir = corral_core::paths::coco_workspace_dir();
            match corral_core::coco_frontoffice::cancel_coco_job(
                &coco_dir,
                job_id,
                "Canceled by user.",
                &actor,
            ) {
                Ok(Some(job)) => ok_response(req_id, json!({ "job": job })),
                Ok(None) => err_response(req_id, "not_found", &format!("job not found: {job_id}")),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.thread.status" => {
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            let thread = match tl.ensure_thread(thread_id) {
                Ok(t) => t,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            let active_loop = tl.active_loop(thread_id).ok().flatten();
            let active_jobs = tl.list_jobs(thread_id, true, 50).unwrap_or_default();
            let recent_handoff = tl.latest_handoff(thread_id).ok().flatten();
            ok_response(
                req_id,
                json!({
                    "thread": thread,
                    "active_loop": active_loop,
                    "active_jobs": active_jobs,
                    "recent_handoff": recent_handoff,
                }),
            )
        }
        "coco.thread.events" => {
            let after_seq = params.get("after_seq").and_then(Value::as_i64).unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 500))
                .unwrap_or(100);
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.list_events(thread_id, after_seq, limit) {
                Ok(events) => ok_response(
                    req_id,
                    json!({
                        "count": events.len(),
                        "events": events,
                    }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.thread.rotate" => {
            let runtime = params
                .get("runtime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("rpc_rotate");
            let completed_effects: Vec<String> = params
                .get("completed_effects")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mem_seq = CocoMemoryStore::open_default()
                .ok()
                .and_then(|s| s.latest_audit_seq().ok())
                .unwrap_or(0);
            let actor = rpc_actor(ctx);
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.rotate_loop(
                thread_id,
                runtime,
                model,
                reason,
                mem_seq,
                &completed_effects,
                &actor,
            ) {
                Ok((lp, handoff, brief)) => ok_response(
                    req_id,
                    json!({
                        "loop": lp,
                        "handoff": handoff,
                        "rollover_brief": brief,
                    }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.thread.recall" => {
            let query = params.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(10);
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.search_events(thread_id, query, limit) {
                Ok(events) => {
                    ok_response(req_id, json!({ "count": events.len(), "events": events }))
                }
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.thread.traces" => {
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(20);
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.list_traces(thread_id, limit) {
                Ok(traces) => {
                    ok_response(req_id, json!({ "count": traces.len(), "traces": traces }))
                }
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.matters.list" => {
            let status = params
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 200))
                .unwrap_or(50);
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.list_matters(thread_id, status, limit) {
                Ok(matters) => ok_response(
                    req_id,
                    json!({ "count": matters.len(), "matters": matters }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.matters.add" => {
            let Some(kind) = params.get("kind").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: kind");
            };
            let Some(title) = params.get("title").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: title");
            };
            let body = params.get("body").and_then(Value::as_str).unwrap_or("");
            let due_at_ms = params.get("due_at_ms").and_then(Value::as_i64);
            let window_minutes = params.get("window_minutes").and_then(Value::as_i64);
            let watch_session_key = params.get("watch_session_key").and_then(Value::as_str);
            let watch_cwd_contains = params.get("watch_cwd_contains").and_then(Value::as_str);
            let action_cwd = params.get("cwd").and_then(Value::as_str);
            let action_runtime = params.get("runtime").and_then(Value::as_str);
            let actor = rpc_actor(ctx);
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.add_matter(NewCocoMatter {
                thread_id,
                kind,
                title,
                body,
                due_at_ms,
                window_minutes,
                watch_session_key,
                watch_cwd_contains,
                action_cwd,
                action_runtime,
                dedupe_key: None,
                actor: &actor,
            }) {
                Ok(matter) => ok_response(req_id, json!({ "matter": matter })),
                Err(e) => err_response(req_id, "usage_error", &e.to_string()),
            }
        }
        "coco.matters.snooze" => {
            let Some(matter_id) = params
                .get("matter_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: matter_id");
            };
            let next_ms = params
                .get("next_nudge_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| now_unix_ms() + 3_600_000);
            let actor = rpc_actor(ctx);
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.snooze_matter(matter_id, next_ms, &actor) {
                Ok(Some(matter)) => ok_response(req_id, json!({ "matter": matter })),
                Ok(None) => err_response(
                    req_id,
                    "not_found",
                    &format!("matter not found: {matter_id}"),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.matters.done" | "coco.matters.dismiss" => {
            let Some(matter_id) = params
                .get("matter_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: matter_id");
            };
            let note = params.get("note").and_then(Value::as_str);
            let status = if method.ends_with(".done") {
                "done"
            } else {
                "dismissed"
            };
            let actor = rpc_actor(ctx);
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.complete_matter(matter_id, status, note, &actor) {
                Ok(Some(matter)) => ok_response(req_id, json!({ "matter": matter })),
                Ok(None) => err_response(
                    req_id,
                    "not_found",
                    &format!("matter not found: {matter_id}"),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.mutes.list" => {
            let tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.list_mutes(thread_id) {
                Ok(mutes) => ok_response(req_id, json!({ "count": mutes.len(), "mutes": mutes })),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.mutes.add" => {
            let Some(topic) = params.get("topic_pattern").and_then(Value::as_str) else {
                return err_response(
                    req_id,
                    "usage_error",
                    "missing required param: topic_pattern",
                );
            };
            let reason = params.get("reason").and_then(Value::as_str);
            let expires_at_ms = params.get("expires_at_ms").and_then(Value::as_i64);
            let actor = rpc_actor(ctx);
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.add_mute(thread_id, topic, reason, expires_at_ms, &actor) {
                Ok(mute) => ok_response(req_id, json!({ "mute": mute })),
                Err(e) => err_response(req_id, "usage_error", &e.to_string()),
            }
        }
        "coco.mutes.remove" => {
            let Some(mute_id) = params
                .get("mute_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: mute_id");
            };
            let actor = rpc_actor(ctx);
            let mut tl = match CocoTimelineStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match tl.remove_mute(mute_id, &actor) {
                Ok(ok) => ok_response(req_id, json!({ "ok": ok, "mute_id": mute_id })),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.settings.get" => {
            let settings = corral_core::coco_frontoffice::load_coco_settings();
            ok_response(
                req_id,
                json!({
                    "enabled": corral_core::coco_frontoffice::coco_enabled(),
                    "model": settings.model,
                    "frontoffice_available": corral_core::coco_frontoffice::frontoffice_available(),
                }),
            )
        }
        "coco.settings.set" => {
            let Some(enabled) = params.get("enabled").and_then(Value::as_bool) else {
                return err_response(
                    req_id,
                    "usage_error",
                    "missing required bool param: enabled",
                );
            };
            let settings = match corral_core::coco_frontoffice::set_coco_enabled(enabled) {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            if let Some(c) = ctx {
                c.hub.broadcast_capabilities_changed(
                    crate::plugin_rpc::global_plugin_rpc_manager().capabilities_plugins(),
                );
            }
            ok_response(
                req_id,
                json!({
                    "enabled": settings.enabled,
                    "model": settings.model,
                    "frontoffice_available": corral_core::coco_frontoffice::frontoffice_available(),
                }),
            )
        }
        _ => err_response(req_id, "not_found", &format!("unknown method: {method}")),
    }
}

/// Best-effort live turn hook for Coco sessions: updates the active foreground
/// loop, logs the user turn in `coco_events` (idempotently), and returns a
/// compact memory-delta + finished-job-results prefix to prepend to the prompt
/// delivered to the runtime. Never alters the user-visible echo.
pub fn prepare_turn_injection(
    session_key: &str,
    runtime: &str,
    cwd: &str,
    user_text: &str,
    command_id: &str,
) -> Option<String> {
    if !corral_core::paths::is_coco_workspace_cwd(cwd) {
        return None;
    }
    let mut tl = CocoTimelineStore::open_default().ok()?;
    let lp = tl
        .touch_foreground_loop(DEFAULT_THREAD_ID, session_key, runtime, cwd)
        .ok()?;
    let cmd_opt = if command_id.trim().is_empty() {
        None
    } else {
        Some(command_id.trim())
    };
    let _ = tl.append_event(NewCocoEvent {
        thread_id: DEFAULT_THREAD_ID,
        command_id: cmd_opt,
        kind: "user_message",
        visibility: "user",
        role: "user",
        text: user_text,
        payload_json: None,
        source_loop_id: Some(&lp.loop_id),
        source_job_id: None,
        source_turn_id: None,
        actor: "rpc-client",
    });
    let mem = CocoMemoryStore::open_default().ok()?;
    let mem_seq = mem.latest_audit_seq().unwrap_or(0);
    let sync = tl
        .build_turn_sync_prefix(DEFAULT_THREAD_ID, session_key, &mem)
        .ok()
        .flatten();
    let _ = tl.maybe_auto_rotate_if_budget_exceeded(
        DEFAULT_THREAD_ID,
        session_key,
        mem_seq,
        now_unix_ms(),
    );
    let sync = sync?;
    Some(format!("{}\n---\n{}", sync.prefix.trim(), user_text))
}

fn rpc_actor(ctx: Option<&RpcContext>) -> String {
    ctx.map(|c| {
        if let Some(pk) = c.device_pubkey {
            let mut hex = String::with_capacity(12);
            for b in &pk[..6] {
                hex.push_str(&format!("{b:02x}"));
            }
            format!("rpc:{hex}")
        } else {
            let mut hex = String::with_capacity(12);
            for b in &c.channel_id[..6] {
                hex.push_str(&format!("{b:02x}"));
            }
            format!("rpc-ch:{hex}")
        }
    })
    .unwrap_or_else(|| "rpc-client".to_string())
}

#[cfg(test)]
pub(crate) static COCO_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    struct RestoreCocoEnv(Option<std::ffi::OsString>);

    impl Drop for RestoreCocoEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("CORRAL_COCO_ENABLED", v),
                None => std::env::remove_var("CORRAL_COCO_ENABLED"),
            }
        }
    }

    #[test]
    fn disabled_coco_gates_timeline_and_jobs_but_allows_settings_get() {
        let _lock = COCO_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreCocoEnv(std::env::var_os("CORRAL_COCO_ENABLED"));
        std::env::set_var("CORRAL_COCO_ENABLED", "0");

        for method in [
            "coco.thread.events",
            "coco.thread.status",
            "coco.thread.traces",
            "coco.jobs.list",
        ] {
            let resp = handle_coco_timeline_rpc(json!(1), method, &json!({}), None);
            assert_eq!(resp["ok"], false, "expected failure for {method}");
            assert_eq!(
                resp["e"]["code"], "feature_disabled",
                "expected feature_disabled for {method}"
            );
        }

        let settings = handle_coco_timeline_rpc(json!(2), "coco.settings.get", &json!({}), None);
        assert_eq!(settings["ok"], true);
        assert_eq!(settings["d"]["enabled"], false);
    }
}
