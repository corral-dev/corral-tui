use super::spawn::*;
use super::*;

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

pub(super) fn notify_hosted_sessions_mutated(ctx: Option<&RpcContext>) {
    corral_core::attention::notify_daemon_wake();
    crate::rpc::invalidate_hosted_sessions_cache();
    if let Some(c) = ctx {
        let payload = crate::rpc::session_list::build_sessions_list_payload(&json!({}));
        if let Some(ver) = payload.get("version").and_then(Value::as_str) {
            c.hub.broadcast_sessions_if_changed(ver, payload.clone());
        }
    }
}

/// Appends ACP-staged upload paths to tmux chat input using the same
/// path-plus-trailing-space convention as `input.image` / `input.file`.
pub(super) fn format_tmux_input_with_attachments(
    text: &str,
    attachments: &[crate::acp_chat::StagedAttachment],
) -> Option<String> {
    if attachments.is_empty() {
        return None;
    }
    let mut combined = String::new();
    for attachment in attachments {
        combined.push_str(&attachment.path);
        combined.push(' ');
    }
    combined.push_str(text);
    Some(combined)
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
            if corral_core::coco_frontoffice::is_coco_main_key(key) {
                if !corral_core::coco_frontoffice::coco_enabled() {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(
                            cmd_id,
                            "feature_disabled",
                            "Coco is disabled in Settings.",
                        );
                    }
                    return err_response(
                        req_id,
                        "feature_disabled",
                        "Coco is disabled in Settings.",
                    );
                }
                let submit = params
                    .get("submit")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !submit {
                    let payload =
                        json!({ "ok": true, "status": "ignored", "backend": "coco_frontoffice" });
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                    }
                    return ok_response(req_id, payload);
                }
                let coco_dir = corral_core::paths::ensure_coco_workspace();
                let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                let cmd_id_opt = (!cmd_id.is_empty()).then_some(cmd_id);
                let actor = ctx
                    .map(|c| {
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
                    .unwrap_or_else(|| "remote".to_string());
                let attachments = corral_core::coco_frontoffice::CocoTurnRegistry::global()
                    .take_staged_attachments(tid);
                let recorded_text = if attachments.is_empty() {
                    text.to_string()
                } else {
                    let paths_prefix = attachments
                        .iter()
                        .map(|a| a.path.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if text.trim().is_empty() {
                        paths_prefix
                    } else {
                        format!("{paths_prefix}\n{text}")
                    }
                };
                let user_ev = match corral_core::coco_frontoffice::record_user_message(
                    &coco_dir,
                    tid,
                    &recorded_text,
                    cmd_id_opt,
                    &actor,
                ) {
                    Ok(ev) => ev,
                    Err(e) => {
                        let msg = e.to_string();
                        if !cmd_id.is_empty() {
                            crate::command_receipts::global_receipts().fail(
                                cmd_id,
                                "internal_error",
                                &msg,
                            );
                        }
                        return err_response(req_id, "internal_error", &msg);
                    }
                };
                if let Some(c) = ctx {
                    c.hub
                        .broadcast_session_input_echo(key, &recorded_text, cmd_id_opt);
                }
                let cancel = corral_core::coco_frontoffice::CocoTurnRegistry::global().begin(tid);
                crate::push::notify_global_session_activity(
                    corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                );
                crate::push::notify_global_sessions_changed();
                let text_owned = text.to_string();
                let cmd_owned = cmd_id_opt.map(ToString::to_string);
                let user_seq = user_ev.seq;
                let stream_id = format!("coco-turn-{user_seq}");
                std::thread::spawn(move || {
                    struct FinishGuard {
                        tid: &'static str,
                        token: std::sync::Arc<std::sync::atomic::AtomicBool>,
                        stream_id: String,
                    }
                    impl Drop for FinishGuard {
                        fn drop(&mut self) {
                            corral_core::coco_frontoffice::CocoTurnRegistry::global()
                                .finish(self.tid, &self.token);
                            crate::live_stream::global_live_stream_broker().ingest_direct_complete(
                                corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                &self.stream_id,
                            );
                            corral_core::attention::notify_daemon_wake();
                            crate::push::notify_global_session_activity(
                                corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                            );
                            crate::push::notify_global_sessions_changed();
                        }
                    }
                    let _guard = FinishGuard {
                        tid: corral_core::coco_timeline::DEFAULT_THREAD_ID,
                        token: std::sync::Arc::clone(&cancel),
                        stream_id: stream_id.clone(),
                    };
                    let stream_id_cb = stream_id.clone();
                    let turn_res =
                        corral_core::coco_frontoffice::run_frontoffice_turn_streaming_with_clear(
                            &coco_dir,
                            corral_core::coco_timeline::DEFAULT_THREAD_ID,
                            &text_owned,
                            cmd_owned.as_deref(),
                            Some(user_seq),
                            &actor,
                            &attachments,
                            cancel,
                            move |delta| {
                                crate::live_stream::global_live_stream_broker()
                                    .ingest_direct_chunk(
                                        corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                        &stream_id_cb,
                                        delta,
                                    );
                            },
                            || {
                                let cleared = crate::live_stream::global_live_stream_broker()
                                    .clear_session(
                                        corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                    );
                                for sid in cleared {
                                    crate::push::broadcast_global_stream_event(
                                        corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                        json!({ "op": "clear", "stream_id": sid }),
                                    );
                                }
                            },
                        );
                    match turn_res {
                        Ok(out) if out.canceled => {
                            let cleared = crate::live_stream::global_live_stream_broker()
                                .clear_session(
                                    corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                );
                            for sid in cleared {
                                crate::push::broadcast_global_stream_event(
                                    corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                    json!({ "op": "clear", "stream_id": sid }),
                                );
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            eprintln!("[coco-frontoffice] turn failed: {err}");
                            let cleared = crate::live_stream::global_live_stream_broker()
                                .clear_session(
                                    corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                );
                            for sid in cleared {
                                crate::push::broadcast_global_stream_event(
                                    corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                                    json!({ "op": "clear", "stream_id": sid }),
                                );
                            }
                            let friendly =
                                corral_core::coco_frontoffice::format_friendly_frontoffice_error(
                                    &err.to_string(),
                                );
                            let _ = corral_core::coco_timeline::CocoTimelineStore::open_in_dir(
                                &coco_dir,
                            )
                            .and_then(|mut tl| {
                                tl.append_event(corral_core::coco_timeline::NewCocoEvent {
                                    thread_id: corral_core::coco_timeline::DEFAULT_THREAD_ID,
                                    command_id: None,
                                    kind: "assistant_message",
                                    visibility: "user",
                                    role: "assistant",
                                    text: &friendly,
                                    payload_json: None,
                                    source_loop_id: None,
                                    source_job_id: None,
                                    source_turn_id: None,
                                    actor: "coco-frontoffice",
                                })
                            });
                        }
                    }
                });
                let payload = json!({
                    "ok": true,
                    "status": "delivered",
                    "backend": "coco_frontoffice",
                    "seq": user_seq,
                });
                if !cmd_id.is_empty() {
                    crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                }
                return ok_response(req_id, payload);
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
            // Chat-mode ACP fast path: default ON for Antigravity (`agy acp`),
            // opt-in for other silent-resume ACP runtimes. Executes over the shared
            // multiplexed warm ACP process with live streaming, model/effort sync,
            // native image attachments, and native mid-turn steering.
            if submit && !key.starts_with("shell:") {
                if crate::acp_chat::global_acp_chat_manager()
                    .is_active_in_unrelated_process(&canonical_for_lock)
                {
                    let msg = "Session is currently finishing an ACP turn in another Corral process. Wait for it to settle before sending.";
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(cmd_id, "busy", msg);
                    }
                    return err_response(req_id, "busy", msg);
                }
                let existing_tmux = find_hosted_pane_for_key(key)
                    .or_else(|| find_hosted_pane_for_key(&canonical_for_lock));
                if existing_tmux.is_some() {
                    let acp_mgr = crate::acp_chat::global_acp_chat_manager();
                    if acp_mgr.has_warm_session(&canonical_for_lock)
                        && !acp_mgr.has_active_turn(&canonical_for_lock)
                    {
                        acp_mgr.release_for_handover(&canonical_for_lock);
                    }
                }
            }
            // Take staged uploads exactly once for this submitted turn before any
            // handover/fallback path can drop them from the ACP manager. They either
            // travel with the ACP prompt or with the tmux fallback, never both and
            // never into a later turn.
            let acp_staged = if submit && !key.starts_with("shell:") {
                crate::acp_chat::global_acp_chat_manager()
                    .take_staged_attachments(&canonical_for_lock)
            } else {
                Vec::new()
            };
            if submit
                && !key.starts_with("shell:")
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
                                let acp_cwd = crate::acp_chat::global_acp_chat_manager()
                                    .warm_session_meta(&canonical_for_lock)
                                    .map(|m| m.cwd)
                                    .filter(|s| !s.is_empty());
                                let resolved = if acp_cwd.is_some() {
                                    None
                                } else {
                                    corral_core::search_index::global_search_service()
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
                                        })
                                };
                                let default_home =
                                    corral_core::paths::home_dir().display().to_string();
                                let cwd = acp_cwd
                                    .or_else(|| {
                                        resolved
                                            .as_ref()
                                            .map(|r| r.cwd.clone())
                                            .filter(|s| !s.is_empty())
                                    })
                                    .unwrap_or(default_home);
                                let delivered_text =
                                    crate::rpc::coco_timeline::prepare_turn_injection(
                                        &canonical_for_lock,
                                        acp_rt,
                                        &cwd,
                                        text,
                                        cmd_id,
                                    );
                                let prompt_text = delivered_text.as_deref().unwrap_or(text);
                                Some(
                                    crate::acp_chat::global_acp_chat_manager()
                                        .submit_turn_with_attachments(
                                            &canonical_for_lock,
                                            acp_rt,
                                            acp_sid,
                                            &cwd,
                                            prompt_text,
                                            acp_staged.clone(),
                                        ),
                                )
                            }
                        };
                        match acp_result {
                            Some(Ok(res)) => {
                                let now = corral_core::attention::now_unix_f64();
                                let _ = corral_core::attention::mark_turn_submitted(
                                    &corral_core::paths::attention_db_path(),
                                    acp_rt,
                                    acp_sid,
                                    now,
                                );
                                corral_core::attention::notify_daemon_wake();
                                if let Some(c) = ctx {
                                    let cmd_id_opt =
                                        params.get("command_id").and_then(Value::as_str);
                                    c.hub.broadcast_session_input_echo(key, text, cmd_id_opt);
                                    let payload =
                                        crate::rpc::session_list::build_sessions_list_payload(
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
                            Some(Err(crate::acp_chat::AcpSubmitFailure::Ambiguous(msg))) => {
                                let detail = format!(
                                    "ACP prompt dispatch outcome is ambiguous; not retrying over tmux to avoid duplicate delivery or misrouted attachments: {msg}"
                                );
                                if !cmd_id.is_empty() {
                                    crate::command_receipts::global_receipts().mark_uncertain(
                                        cmd_id,
                                        "uncertain_delivery",
                                        &detail,
                                    );
                                }
                                return err_response(req_id, "uncertain_delivery", &detail);
                            }
                            Some(Err(crate::acp_chat::AcpSubmitFailure::PreDispatch(_))) | None => {
                            }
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
            let canonical = crate::rpc::resolve_canonical_session_key(key);
            let runtime = canonical
                .split_once(':')
                .map(|(rt, _)| rt)
                .unwrap_or_else(|| key.split_once(':').map(|(rt, _)| rt).unwrap_or(""));
            let freshly_spawned = take_freshly_spawned_pane(&pane);
            if resumed || freshly_spawned {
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
            let base_text = staged.as_deref().unwrap_or(text);
            let tmux_with_attachments = format_tmux_input_with_attachments(base_text, &acp_staged);
            let base_text = tmux_with_attachments.as_deref().unwrap_or(base_text);
            let coco_synced_text = if submit && staged.is_none() {
                corral_core::search_index::global_search_service()
                    .find_session_info(&canonical)
                    .and_then(|info| {
                        crate::rpc::coco_timeline::prepare_turn_injection(
                            &canonical, runtime, &info.cwd, base_text, cmd_id,
                        )
                    })
            } else {
                None
            };
            let text = coco_synced_text.as_deref().unwrap_or(base_text);
            let backend = corral_core::control::bound_asc_backend(&pane);
            let target = if submit && matches!(runtime, "opencode" | "cursor" | "antigravity") {
                crate::rpc::sessions::resolve_input_target(&canonical)
            } else {
                None
            };
            // Mark the pane busy before `deliver_chat_text` so neither
            // concurrent `session.setModel` nor background idle-switch flushes
            // can kill the pane while a turn is being submitted or starting.
            let mut input_busy_guard = submit.then(|| begin_pane_input_busy(&pane));
            let delivery = if !submit {
                // Interactive terminal paste (`⌘V` / dictation): paste immediately
                // via `tmux paste-buffer -p` under the pane lock without chat-composer
                // readiness waits or dialog heuristics.
                backend.acquire_pane_lock(&pane).and_then(|_lock| {
                    crate::terminal::paste_raw_terminal_text(&pane, text)
                        .map_err(seshctl_core::errors::ControlError::unavailable)
                })
            } else {
                let target_id = target
                    .as_ref()
                    .map(|(_, id)| id.as_str())
                    .unwrap_or_else(|| {
                        canonical
                            .split_once(':')
                            .map(|(_, id)| id)
                            .unwrap_or(canonical.as_str())
                    });
                corral_core::control::steering::deliver_chat_text(
                    &backend,
                    &pane,
                    runtime,
                    target_id,
                    text,
                    submit,
                    || target.as_ref().map(|(state, _)| state.clone()),
                )
            };
            match delivery {
                Ok(()) => {
                    if let Some(guard) = input_busy_guard.as_mut() {
                        guard.mark_submitted();
                    }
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

            if corral_core::coco_frontoffice::is_coco_main_key(key) {
                if !corral_core::coco_frontoffice::coco_enabled() {
                    if !cmd_id.is_empty() {
                        crate::command_receipts::global_receipts().fail(
                            cmd_id,
                            "feature_disabled",
                            "Coco is disabled in Settings.",
                        );
                    }
                    return err_response(
                        req_id,
                        "feature_disabled",
                        "Coco is disabled in Settings.",
                    );
                }
                let saved = match stage_uploaded_file(filename, &bytes) {
                    Ok(p) => p,
                    Err(e) => {
                        if !cmd_id.is_empty() {
                            crate::command_receipts::global_receipts().fail(
                                cmd_id,
                                "unavailable",
                                &e,
                            );
                        }
                        return err_response(req_id, "unavailable", &e);
                    }
                };
                let path_str = saved.display().to_string();
                corral_core::coco_frontoffice::CocoTurnRegistry::global().stage_attachment(
                    corral_core::coco_timeline::DEFAULT_THREAD_ID,
                    path_str.clone(),
                    method == "input.image",
                );
                let payload = json!({
                    "ok": true,
                    "status": "delivered",
                    "staged": true,
                    "backend": "coco_frontoffice",
                    "path": path_str,
                });
                if !cmd_id.is_empty() {
                    crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                }
                return ok_response(req_id, payload);
            }

            let theme = crate::rpc::remember_client_theme(ctx, params);
            let canonical_for_lock = crate::rpc::resolve_canonical_session_key(key);
            // Unhosted ACP-eligible sessions (Antigravity default-on): stage the
            // uploaded image/file for the next ACP `session/prompt` instead of
            // booting a tmux PTY just to paste a path.
            if !key.starts_with("shell:")
                && find_hosted_pane_for_key(key).is_none()
                && find_hosted_pane_for_key(&canonical_for_lock).is_none()
            {
                if let Some((acp_rt, _)) = canonical_for_lock.split_once(':') {
                    if is_active_runtime(acp_rt)
                        && crate::acp_chat::is_eligible_for_chat_acp(acp_rt)
                    {
                        let saved = match stage_uploaded_file(filename, &bytes) {
                            Ok(p) => p,
                            Err(e) => {
                                if !cmd_id.is_empty() {
                                    crate::command_receipts::global_receipts().fail(
                                        cmd_id,
                                        "unavailable",
                                        &e,
                                    );
                                }
                                return err_response(req_id, "unavailable", &e);
                            }
                        };
                        let path_str = saved.display().to_string();
                        crate::acp_chat::global_acp_chat_manager().stage_attachment(
                            &canonical_for_lock,
                            path_str.clone(),
                            method == "input.image",
                        );
                        let payload = json!({
                            "ok": true,
                            "status": "delivered",
                            "staged": true,
                            "backend": "acp",
                            "path": path_str,
                        });
                        if !cmd_id.is_empty() {
                            crate::command_receipts::global_receipts().complete(cmd_id, &payload);
                        }
                        return ok_response(req_id, payload);
                    }
                }
            }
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
            if corral_core::coco_frontoffice::is_coco_main_key(key) {
                if !corral_core::coco_frontoffice::coco_enabled() {
                    return err_response(
                        req_id,
                        "feature_disabled",
                        "Coco is disabled in Settings.",
                    );
                }
                let canceled = corral_core::coco_frontoffice::CocoTurnRegistry::global()
                    .cancel(corral_core::coco_timeline::DEFAULT_THREAD_ID);
                let cleared = crate::live_stream::global_live_stream_broker()
                    .clear_session(corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY);
                for sid in cleared {
                    crate::push::broadcast_global_stream_event(
                        corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                        json!({ "op": "clear", "stream_id": sid }),
                    );
                }
                crate::push::notify_global_session_activity(
                    corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                );
                return ok_response(
                    req_id,
                    json!({
                        "ok": true,
                        "status": if canceled { "interrupted" } else { "idle" },
                        "backend": "coco_frontoffice",
                    }),
                );
            }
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
            let scope = params
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let is_coco_scope = scope.eq_ignore_ascii_case("coco");
            if is_coco_scope && !corral_core::coco_frontoffice::coco_enabled() {
                if !client_req_id.is_empty() {
                    crate::command_receipts::global_receipts().fail(
                        client_req_id,
                        "feature_disabled",
                        "Coco is disabled in Settings.",
                    );
                }
                return err_response(req_id, "feature_disabled", "Coco is disabled in Settings.");
            }
            if is_coco_scope && corral_core::coco_frontoffice::frontoffice_available() {
                let payload = json!({
                    "ok": true,
                    "session": crate::rpc::session_list::coco_main_wire_payload(),
                });
                if !client_req_id.is_empty() {
                    crate::command_receipts::global_receipts().complete(client_req_id, &payload);
                }
                return ok_response(req_id, payload);
            }
            let default_home = corral_core::paths::home_dir().display().to_string();
            let explicit_cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let cwd = if is_coco_scope {
                let coco_dir = corral_core::paths::ensure_coco_workspace();
                coco_dir.display().to_string()
            } else {
                let raw_cwd = explicit_cwd.unwrap_or(&default_home);
                if raw_cwd == "~" {
                    default_home.clone()
                } else if let Some(rest) = raw_cwd.strip_prefix("~/") {
                    format!("{default_home}/{rest}")
                } else {
                    raw_cwd.to_string()
                }
            };
            if ctx.is_some() && explicit_cwd.is_some() && !is_coco_scope {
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
            let effort = params
                .get("effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let prompt = params
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let force_tmux = params
                .get("hosted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || params
                    .get("backend")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.eq_ignore_ascii_case("tmux"));
            let theme = crate::rpc::remember_client_theme(ctx, params);
            // Create new eligible ACP sessions directly over the shared multiplexed
            // ACP process unless the caller explicitly requested a tmux PTY (`hosted: true`
            // / `backend: "tmux"`). Returns the canonical UUID immediately with zero TUI
            // trust/survey modals and falls back cleanly to tmux on error.
            let acp_created = if !is_coco_scope && !force_tmux {
                corral_core::custom_runtimes::resolve_runtime_target(None, runtime)
                    .ok()
                    .and_then(|resolved| {
                        let base_rt = resolved.base_runtime.as_str();
                        let has_custom_extra = resolved
                            .custom
                            .as_ref()
                            .is_some_and(|c| !c.extra_args.is_empty());
                        if has_custom_extra
                            || !is_active_runtime(base_rt)
                            || !crate::acp_chat::is_eligible_for_chat_acp(base_rt)
                        {
                            return None;
                        }
                        let eff_model =
                            model.or_else(|| resolved.custom.as_ref().map(|c| c.model.as_str()));
                        let eff_effort = effort
                            .or_else(|| resolved.custom.as_ref().and_then(|c| c.effort.as_deref()));
                        let created = crate::acp_chat::global_acp_chat_manager()
                            .create_session(base_rt, &cwd, eff_model, eff_effort, prompt)
                            .ok()?;
                        let has_prompt = created.turn_id.is_some();
                        if has_prompt {
                            let now_att = corral_core::attention::now_unix_f64();
                            let _ = corral_core::attention::mark_turn_submitted(
                                &corral_core::paths::attention_db_path(),
                                base_rt,
                                &created.native_id,
                                now_att,
                            );
                            corral_core::attention::notify_daemon_wake();
                        }
                        crate::message_cache::global_message_cache()
                            .mark_fresh_placeholder(&created.canonical_key);
                        let short_id: String = created.native_id.chars().take(8).collect();
                        let now = now_unix_f64();
                        // Ownership contract: idle warm ACP reports `live: false, hosted: false`
                        // (so Mac/iPhone never misread it as `runsElsewhere`), while an active
                        // prompted turn reports `live: true, hosted: true`.
                        let mut session = json!({
                            "key": created.canonical_key,
                            "runtime": base_rt,
                            "id": created.native_id,
                            "short_id": short_id,
                            "corral_id": format!("{base_rt}:{short_id}"),
                            "title": format!("{} · 新会话", runtime_display_name(base_rt)),
                            "cwd": created.cwd,
                            "cwd_display": cwd_display_for(&created.cwd),
                            "mtime": now,
                            "time": "just now",
                            "size_kb": 0.0,
                            "status": if has_prompt { "🔄思考中" } else { "⏳待回复" },
                            "status_tag": if has_prompt { "🔄思考中" } else { "⏳待回复" },
                            "live": has_prompt,
                            "hosted": has_prompt,
                            "backend": "acp",
                            "attention": if has_prompt { "working" } else { "none" },
                            "marker": if has_prompt { "working" } else { "" },
                            "needs_attention": has_prompt,
                            "last_user": prompt.unwrap_or(""),
                            "last_agent": "",
                            "completion_id": "",
                            "model": created.model,
                            "reasoning_level": created.effort,
                            "rich": true,
                            "pinned": false,
                        });
                        if let Some(ref cr) = resolved.custom {
                            session
                                .as_object_mut()
                                .unwrap()
                                .insert("custom_runtime".into(), Value::String(cr.id.clone()));
                        }
                        Some(json!({ "session": session, "backend": "acp" }))
                    })
            } else {
                None
            };
            if let Some(payload) = acp_created {
                if !client_req_id.is_empty() {
                    crate::command_receipts::global_receipts().complete(client_req_id, &payload);
                }
                notify_hosted_sessions_mutated(ctx);
                return ok_response(req_id, payload);
            }
            match spawn_session_with_options(
                runtime,
                &cwd,
                model,
                effort,
                &[],
                prompt,
                theme.as_deref(),
            ) {
                Ok(mut payload) => {
                    if is_coco_scope {
                        if let Some(sess) =
                            payload.get_mut("session").and_then(Value::as_object_mut)
                        {
                            sess.insert("scope".to_string(), json!("coco"));
                        }
                    }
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
            let released_acp_meta = if method == "session.resume" {
                match crate::acp_chat::global_acp_chat_manager()
                    .release_if_idle_for_terminal_with_meta(&canonical)
                {
                    Ok(meta) => meta,
                    Err(msg) => return err_response(req_id, "busy", &msg),
                }
            } else {
                if crate::acp_chat::global_acp_chat_manager()
                    .is_active_in_unrelated_process(&canonical)
                {
                    return err_response(
                        req_id,
                        "busy",
                        "Session is currently finishing an ACP turn in another Corral process. Wait for it to settle before restarting.",
                    );
                }
                let meta = crate::acp_chat::global_acp_chat_manager().warm_session_meta(&canonical);
                crate::acp_chat::global_acp_chat_manager().release_for_handover(&canonical);
                meta
            };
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
                .or_else(|| released_acp_meta.as_ref().map(|m| m.cwd.clone()))
                .filter(|s| !s.is_empty())
                .unwrap_or(default_home);
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| resolved.as_ref().map(|r| r.path.clone()))
                .unwrap_or_default();
            let (argv, resume_sw_model, resume_sw_effort, resume_from_pending) = if existing
                .is_none()
            {
                let base_res = if resolved.is_none() && released_acp_meta.is_some() {
                    // Brand-new empty ACP session (0 turns, not persisted on disk yet)
                    // switching to Terminal view: spawn a fresh CLI session in `cwd`.
                    let abs_cwd = std::path::Path::new(&cwd)
                        .is_absolute()
                        .then_some(cwd.as_str());
                    seshctl_core::runtime::build_create_plan(
                        runtime,
                        abs_cwd,
                        &seshctl_core::runtime::CreatePlanOptions {
                            auto_approve: true,
                            ..Default::default()
                        },
                    )
                    .ok()
                    .map(|p| p.argv)
                    .or_else(|| corral_core::control::build_create_argv(runtime, &cwd))
                    .ok_or_else(|| format!("unsupported or unavailable runtime: {runtime}"))
                    .map_err(|msg| ("unavailable".to_string(), msg))
                } else {
                    corral_core::control::prepare_resume_argv(runtime, sid, &path, &cwd)
                        .map_err(|error| (error.code, error.message))
                };
                let mut base = match base_res {
                    Ok(argv) => argv,
                    Err((code, msg)) => return err_response(req_id, &code, &msg),
                };
                let (sw_extra, sw_m, sw_e, from_pending) =
                    crate::model_switch::resolve_resume_switch_flags(runtime, sid, &path);
                if !sw_extra.is_empty() {
                    base = crate::model_switch::apply_switch_argv_to_plan(runtime, base, &sw_extra);
                }
                (base, sw_m, sw_e, from_pending)
            } else {
                (Vec::new(), None, None, false)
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
            let ident = if existing.is_none() {
                disambiguated_tmux_ident(runtime, sid)
            } else {
                sid.chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .take(8)
                    .collect()
            };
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
                    if resume_from_pending {
                        crate::model_switch::clear_pending_switch(runtime, sid);
                        crate::model_switch::record_switch_override(
                            runtime,
                            sid,
                            resume_sw_model.as_deref(),
                            resume_sw_effort.as_deref(),
                        );
                    }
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
                target_rt,
                &cwd,
                plan.target_model.as_deref(),
                plan.target_effort.as_deref(),
                &plan.target_extra_args,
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
            crate::message_cache::global_message_cache().clear_fresh_placeholder(key);
            crate::message_cache::global_message_cache().clear_fresh_placeholder(&canonical);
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
            crate::message_cache::global_message_cache().clear_fresh_placeholder(key);
            crate::message_cache::global_message_cache().clear_fresh_placeholder(&canonical);
            crate::acp_chat::global_acp_chat_manager().delete_session(&canonical);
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
