use super::messages::{build_frontoffice_messages_with_stats, truncate_chars};
use super::projection::{persist_turn_trace, redact_trace_text};
use super::tools::{execute_frontoffice_tool, select_frontoffice_tools};
use super::*;

/// Runs a front-office turn against the default configured LLM gateway.
/// Assumes caller may already have recorded `user_message` if `existing_user_seq` is `Some`.
pub fn run_frontoffice_turn(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    cancel: Arc<AtomicBool>,
) -> Result<FrontOfficeTurnOutcome> {
    run_frontoffice_turn_streaming(
        coco_dir,
        thread_id,
        user_text,
        command_id,
        existing_user_seq,
        actor,
        &[],
        cancel,
        |_| {},
    )
}

/// Runs a streaming front-office turn against the default configured LLM gateway,
/// invoking `on_text_delta` for live progressive rendering and immediately killing
/// the in-flight HTTP request when `cancel` flips true.
#[allow(clippy::too_many_arguments)]
pub fn run_frontoffice_turn_streaming<D>(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    attachments: &[StagedCocoAttachment],
    cancel: Arc<AtomicBool>,
    on_text_delta: D,
) -> Result<FrontOfficeTurnOutcome>
where
    D: FnMut(&str),
{
    run_frontoffice_turn_streaming_with_clear(
        coco_dir,
        thread_id,
        user_text,
        command_id,
        existing_user_seq,
        actor,
        attachments,
        cancel,
        on_text_delta,
        || {},
    )
}

/// Runs a streaming front-office turn against the default configured LLM gateway,
/// invoking `on_text_delta` for live progressive rendering, `on_stream_clear` if leaked
/// internal markup must be retracted mid-stream, and immediately killing the in-flight
/// HTTP request when `cancel` flips true.
#[allow(clippy::too_many_arguments)]
pub fn run_frontoffice_turn_streaming_with_clear<D, C>(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    attachments: &[StagedCocoAttachment],
    cancel: Arc<AtomicBool>,
    mut on_text_delta: D,
    mut on_stream_clear: C,
) -> Result<FrontOfficeTurnOutcome>
where
    D: FnMut(&str),
    C: FnMut(),
{
    let route = resolve_coco_route(FRONTOFFICE_TIMEOUT_SECS)
        .ok_or_else(|| anyhow::anyhow!("LLM backend not configured for Coco front-office"))?;
    let requested_model = route.display_model();
    let cancel_for_llm = Arc::clone(&cancel);
    let mut markup_guard = StreamMarkupGuard::new();
    run_frontoffice_turn_with_attachments_and_llm(
        coco_dir,
        thread_id,
        user_text,
        command_id,
        existing_user_seq,
        actor,
        &requested_model,
        attachments,
        cancel,
        |messages, tools| {
            markup_guard.reset();
            let res = call_coco_chat_tools_stream(
                &route,
                messages,
                tools,
                FRONTOFFICE_MAX_TOKENS,
                FRONTOFFICE_TIMEOUT_SECS,
                thread_id,
                Some(&cancel_for_llm),
                |delta| markup_guard.push(delta, &mut on_text_delta, &mut on_stream_clear),
            );
            markup_guard.flush(&mut on_text_delta);
            res
        },
        spawn_detached_coco_worker,
    )
}

/// Core front-office loop with injectable LLM caller and worker spawner for deterministic tests.
#[allow(clippy::too_many_arguments)]
pub fn run_frontoffice_turn_with_llm<F, S>(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    model_name: &str,
    cancel: Arc<AtomicBool>,
    llm_call: F,
    spawn_job: S,
) -> Result<FrontOfficeTurnOutcome>
where
    F: FnMut(&[Value], &[Value]) -> Result<GatewayChatResult, String>,
    S: FnMut(&str) -> Result<()>,
{
    run_frontoffice_turn_with_attachments_and_llm(
        coco_dir,
        thread_id,
        user_text,
        command_id,
        existing_user_seq,
        actor,
        model_name,
        &[],
        cancel,
        llm_call,
        spawn_job,
    )
}

pub(super) struct TurnLeaseGuard {
    coco_dir: PathBuf,
    thread_id: String,
}

impl TurnLeaseGuard {
    fn acquire(coco_dir: &Path, thread_id: &str) -> Self {
        let pid = std::process::id() as i64;
        if let Ok(mut tl) = CocoTimelineStore::open_in_dir(coco_dir) {
            let _ = tl.set_active_turn_lease(thread_id, Some(pid), now_unix_ms());
        }
        Self {
            coco_dir: coco_dir.to_path_buf(),
            thread_id: thread_id.to_string(),
        }
    }
}

impl Drop for TurnLeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut tl) = CocoTimelineStore::open_in_dir(&self.coco_dir) {
            let _ = tl.set_active_turn_lease(&self.thread_id, None, now_unix_ms());
        }
    }
}

pub(super) fn is_mutating_or_dispatch_tool(name: &str) -> bool {
    matches!(
        name,
        "spawn_background_job"
            | "schedule_background_job"
            | "add_matter"
            | "manage_matter"
            | "remember_memory"
            | "forget_memory"
            | "add_mute"
            | "cancel_background_job"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_frontoffice_turn_with_attachments_and_llm<F, S>(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    model_name: &str,
    attachments: &[StagedCocoAttachment],
    cancel: Arc<AtomicBool>,
    mut llm_call: F,
    mut spawn_job: S,
) -> Result<FrontOfficeTurnOutcome>
where
    F: FnMut(&[Value], &[Value]) -> Result<GatewayChatResult, String>,
    S: FnMut(&str) -> Result<()>,
{
    let t0 = Instant::now();
    let _lease = TurnLeaseGuard::acquire(coco_dir, thread_id);
    let user_seq = match existing_user_seq {
        Some(seq) => seq,
        None => record_user_message(coco_dir, thread_id, user_text, command_id, actor)?.seq,
    };

    if cancel.load(Ordering::SeqCst) {
        return Ok(FrontOfficeTurnOutcome {
            reply: String::new(),
            user_event_seq: user_seq,
            assistant_event_seq: 0,
            spawned_job_ids: Vec::new(),
            tool_calls_executed: Vec::new(),
            latency_ms: t0.elapsed().as_millis() as u64,
            model: model_name.to_string(),
            canceled: true,
            trace_id: None,
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            correction_triggered: false,
        });
    }

    let (mut messages, mut ctx_stats) = build_frontoffice_messages_with_stats(
        coco_dir,
        thread_id,
        user_seq,
        user_text,
        attachments,
    )?;
    let recent_user_texts: Vec<&str> = messages
        .iter()
        .rev()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .skip(1)
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .take(1)
        .collect();
    let active_jobs_count = ctx_stats
        .get("active_jobs")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let tools = select_frontoffice_tools(user_text, &recent_user_texts, active_jobs_count);
    if let Some(obj) = ctx_stats.as_object_mut() {
        obj.insert("tools_offered".to_string(), json!(tools.len()));
    }
    let mut spawned_job_ids = Vec::new();
    let mut spawned_job_keys: HashMap<(String, String), String> = HashMap::new();
    let mut tool_calls_executed = Vec::new();
    let mut action_tools_succeeded: usize = 0;
    let mut final_reply = String::new();
    let mut last_finish_reason: Option<String> = None;
    let mut correction_attempted = false;
    let mut actual_model = model_name.to_string();
    let mut prompt_tokens: u64 = 0;
    let mut completion_tokens: u64 = 0;
    let mut total_tokens: u64 = 0;
    let mut trace_steps: Vec<Value> = Vec::new();
    let mut total_rounds: i64 = 0;

    loop {
        for round in 0..=MAX_TOOL_ROUNDS {
            if cancel.load(Ordering::SeqCst) {
                let trace_id = persist_turn_trace(
                    coco_dir,
                    thread_id,
                    user_seq,
                    None,
                    model_name,
                    &actual_model,
                    "canceled",
                    total_rounds,
                    t0.elapsed().as_millis() as i64,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    correction_attempted,
                    &ctx_stats,
                    &trace_steps,
                );
                return Ok(FrontOfficeTurnOutcome {
                    reply: String::new(),
                    user_event_seq: user_seq,
                    assistant_event_seq: 0,
                    spawned_job_ids,
                    tool_calls_executed,
                    latency_ms: t0.elapsed().as_millis() as u64,
                    model: actual_model,
                    canceled: true,
                    trace_id,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    correction_triggered: correction_attempted,
                });
            }
            if round == MAX_TOOL_ROUNDS {
                messages.push(json!({
                    "role": "user",
                    "content": "Tool call budget for this turn has been reached. Do NOT call any more tools or output raw tool XML/DSML markup. Write a clear, concise plain-language reply summarizing what has been completed and what (if anything) remains.",
                }));
            }
            // Keep `tools` stable across all tool-eligible rounds so provider prefix KV caching
            // stays warm and multi-step write sequences never hit an unexpected tool-less wall.
            let active_tools: &[Value] = if round < MAX_TOOL_ROUNDS { &tools } else { &[] };
            let r_t0 = Instant::now();
            let res = match llm_call(&messages, active_tools) {
                Ok(r) => r,
                Err(e) if e == "canceled" || cancel.load(Ordering::SeqCst) => {
                    let trace_id = persist_turn_trace(
                        coco_dir,
                        thread_id,
                        user_seq,
                        None,
                        model_name,
                        &actual_model,
                        "canceled",
                        total_rounds,
                        t0.elapsed().as_millis() as i64,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        correction_attempted,
                        &ctx_stats,
                        &trace_steps,
                    );
                    return Ok(FrontOfficeTurnOutcome {
                        reply: String::new(),
                        user_event_seq: user_seq,
                        assistant_event_seq: 0,
                        spawned_job_ids,
                        tool_calls_executed,
                        latency_ms: t0.elapsed().as_millis() as u64,
                        model: actual_model,
                        canceled: true,
                        trace_id,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        correction_triggered: correction_attempted,
                    });
                }
                Err(e) => {
                    let _ = persist_turn_trace(
                        coco_dir,
                        thread_id,
                        user_seq,
                        None,
                        model_name,
                        &actual_model,
                        "failed",
                        total_rounds + 1,
                        t0.elapsed().as_millis() as i64,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        correction_attempted,
                        &ctx_stats,
                        &trace_steps,
                    );
                    return Err(anyhow::anyhow!("Coco front-office LLM call failed: {e}"));
                }
            };
            total_rounds += 1;
            let llm_ms = r_t0.elapsed().as_millis() as u64;
            if let Some(ref m) = res.model {
                if !m.trim().is_empty() {
                    actual_model = m.trim().to_string();
                }
            }
            if let Some(ref u) = res.usage {
                prompt_tokens = prompt_tokens.saturating_add(u.prompt_tokens);
                completion_tokens = completion_tokens.saturating_add(u.completion_tokens);
                total_tokens = total_tokens.saturating_add(u.total_tokens);
            }
            last_finish_reason = res.finish_reason.clone();

            if res.tool_calls.is_empty() || round >= MAX_TOOL_ROUNDS {
                final_reply = res.content.unwrap_or_default().trim().to_string();
                trace_steps.push(json!({
                    "round": total_rounds,
                    "llm_ms": llm_ms,
                    "correction_pass": correction_attempted,
                    "finish_reason": last_finish_reason,
                    "tool_calls": [],
                    "reply_preview": truncate_chars(&final_reply, 240),
                }));
                break;
            }

            // Preserve assistant tool_calls turn in message history for follow-up round.
            let tc_json: Vec<Value> = res
                .tool_calls
                .iter()
                .map(|tc| {
                    json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments,
                        }
                    })
                })
                .collect();
            let mut assistant_msg = json!({
                "role": "assistant",
                "tool_calls": tc_json,
            });
            if let Some(ref c) = res.content {
                if !c.trim().is_empty() {
                    assistant_msg["content"] = Value::String(c.clone());
                }
            }
            if let Some(ref rc) = res.reasoning_content {
                if !rc.is_empty() {
                    assistant_msg["reasoning_content"] = Value::String(rc.clone());
                }
            }
            messages.push(assistant_msg);

            let mut step_tools = Vec::new();
            for tc in &res.tool_calls {
                tool_calls_executed.push(tc.name.clone());
                let args: Value = serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                let tc_t0 = Instant::now();
                let tool_output = execute_frontoffice_tool(
                    coco_dir,
                    thread_id,
                    &tc.name,
                    &args,
                    actor,
                    &mut spawn_job,
                    &mut spawned_job_ids,
                    &mut spawned_job_keys,
                );
                let tc_ms = tc_t0.elapsed().as_millis() as u64;
                let parsed_out = serde_json::from_str::<Value>(&tool_output).ok();
                let tool_ok = parsed_out
                    .as_ref()
                    .and_then(|v| v.get("ok").and_then(Value::as_bool))
                    .unwrap_or(true);
                if is_mutating_or_dispatch_tool(&tc.name) && tool_ok {
                    action_tools_succeeded += 1;
                }
                step_tools.push(json!({
                    "name": tc.name,
                    "ok": tool_ok,
                    "latency_ms": tc_ms,
                    "args": truncate_chars(&redact_trace_text(&tc.arguments), 360),
                    "output": truncate_chars(&redact_trace_text(&tool_output), 500),
                }));
                let bounded_tool_output = if tool_output.chars().count() > MAX_TOOL_OUTPUT_CHARS {
                    format!(
                        "{}\n...(truncated {} chars)",
                        truncate_chars(&tool_output, MAX_TOOL_OUTPUT_CHARS),
                        tool_output.chars().count() - MAX_TOOL_OUTPUT_CHARS
                    )
                } else {
                    tool_output
                };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "content": bounded_tool_output,
                }));
            }
            trace_steps.push(json!({
                "round": total_rounds,
                "llm_ms": llm_ms,
                "correction_pass": correction_attempted,
                "tool_calls": step_tools,
            }));
        }

        // Empty-reply / leaked-tool-markup recovery: never silently fall back to `"收到。"` or
        // commit raw `<｜DSML｜` markup into the user transcript.
        if (final_reply.is_empty() || contains_leaked_tool_markup(&final_reply))
            && !cancel.load(Ordering::SeqCst)
        {
            let reason = if contains_leaked_tool_markup(&final_reply) {
                "leaked_tool_markup"
            } else if last_finish_reason.as_deref() == Some("length") {
                "length_truncated"
            } else {
                "empty_reply"
            };
            let executed_summary = if tool_calls_executed.is_empty() {
                "none".to_string()
            } else {
                tool_calls_executed.join(", ")
            };
            let mut recovery_msgs = messages.clone();
            recovery_msgs.push(json!({
                "role": "user",
                "content": format!(
                    "RECOVERY ({reason}): Your previous response produced no valid user-facing text (or leaked raw tool markup). \
                     Tools already executed in this turn: [{executed_summary}] (mutating actions succeeded: {action_tools_succeeded}). \
                     Do NOT output any tool calls or XML/DSML markup. Reply directly in concise, clear natural language summarizing what was actually done and what still needs to be done."
                ),
            }));
            let rec_t0 = Instant::now();
            if let Ok(rec_res) = llm_call(&recovery_msgs, &[]) {
                total_rounds += 1;
                if let Some(ref m) = rec_res.model {
                    if !m.trim().is_empty() {
                        actual_model = m.trim().to_string();
                    }
                }
                if let Some(ref u) = rec_res.usage {
                    prompt_tokens = prompt_tokens.saturating_add(u.prompt_tokens);
                    completion_tokens = completion_tokens.saturating_add(u.completion_tokens);
                    total_tokens = total_tokens.saturating_add(u.total_tokens);
                }
                let candidate = rec_res.content.unwrap_or_default().trim().to_string();
                trace_steps.push(json!({
                    "round": total_rounds,
                    "llm_ms": rec_t0.elapsed().as_millis() as u64,
                    "recovery_pass": true,
                    "recovery_reason": reason,
                    "finish_reason": rec_res.finish_reason,
                    "tool_calls": [],
                    "reply_preview": truncate_chars(&candidate, 240),
                }));
                if !candidate.is_empty() && !contains_leaked_tool_markup(&candidate) {
                    final_reply = candidate;
                } else {
                    final_reply.clear();
                }
            } else {
                final_reply.clear();
            }
        }

        // Sanitize echoed timestamps / metadata footers before guardrail checks and storage.
        if !contains_leaked_tool_markup(&final_reply) {
            final_reply = sanitize_assistant_reply(&final_reply);
        }

        // Action-scoped anti-hallucination guardrail: triggers whenever zero mutating/dispatch
        // tools succeeded in the turn (not bypassed by prior read-only lookups).
        if action_tools_succeeded == 0
            && spawned_job_ids.is_empty()
            && claims_unexecuted_action(&final_reply)
        {
            if !correction_attempted {
                correction_attempted = true;
                messages.push(json!({
                    "role": "assistant",
                    "content": final_reply,
                }));
                messages.push(json!({
                    "role": "user",
                    "content": "VERIFICATION FAILED: Your draft claimed you are executing, scheduling, or sending an action, yet NO action/dispatch tool (`spawn_background_job`, `schedule_background_job`, `add_matter`, etc.) succeeded in this turn. You MUST either call the appropriate action tool right now, OR reply honestly explaining what could not be done without promising unexecuted work.",
                }));
                continue;
            }
            final_reply = HONEST_UNEXECUTED_FALLBACK.to_string();
        }
        break;
    }

    if final_reply.is_empty() || contains_leaked_tool_markup(&final_reply) {
        final_reply = if !spawned_job_ids.is_empty() {
            "已在后台启动任务，完成后我会在这里告诉你。".to_string()
        } else if action_tools_succeeded > 0 {
            format!(
                "本轮已执行 {} 项任务操作（{}），但最终总结生成异常，建议核对一下最新任务列表或告诉我需要补充的内容。",
                action_tools_succeeded,
                tool_calls_executed.join(" / ")
            )
        } else {
            HONEST_EMPTY_OR_MALFORMED_FALLBACK.to_string()
        };
    }

    if cancel.load(Ordering::SeqCst) {
        let trace_id = persist_turn_trace(
            coco_dir,
            thread_id,
            user_seq,
            None,
            model_name,
            &actual_model,
            "canceled",
            total_rounds,
            t0.elapsed().as_millis() as i64,
            prompt_tokens,
            completion_tokens,
            total_tokens,
            correction_attempted,
            &ctx_stats,
            &trace_steps,
        );
        return Ok(FrontOfficeTurnOutcome {
            reply: String::new(),
            user_event_seq: user_seq,
            assistant_event_seq: 0,
            spawned_job_ids,
            tool_calls_executed,
            latency_ms: t0.elapsed().as_millis() as u64,
            model: actual_model,
            canceled: true,
            trace_id,
            prompt_tokens,
            completion_tokens,
            total_tokens,
            correction_triggered: correction_attempted,
        });
    }

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
    let assistant_ev = tl.append_event(NewCocoEvent {
        thread_id,
        command_id: None,
        kind: "assistant_message",
        visibility: "user",
        role: "assistant",
        text: &final_reply,
        payload_json: Some(
            &json!({
                "frontoffice": true,
                "model": actual_model,
                "requested_model": model_name,
                "latency_ms": elapsed_ms,
                "rounds": total_rounds,
                "tokens": {
                    "prompt": prompt_tokens,
                    "completion": completion_tokens,
                    "total": total_tokens,
                },
                "correction_triggered": correction_attempted,
                "tools": tool_calls_executed,
                "spawned_jobs": spawned_job_ids,
            })
            .to_string(),
        ),
        source_loop_id: None,
        source_job_id: None,
        source_turn_id: None,
        actor: "coco-frontoffice",
    })?;
    let trace_id = persist_turn_trace(
        coco_dir,
        thread_id,
        user_seq,
        Some(assistant_ev.seq),
        model_name,
        &actual_model,
        "completed",
        total_rounds,
        elapsed_ms as i64,
        prompt_tokens,
        completion_tokens,
        total_tokens,
        correction_attempted,
        &ctx_stats,
        &trace_steps,
    );
    // Advance read cursor when the user just received an interactive response.
    let _ = tl.mark_thread_read(thread_id, assistant_ev.seq);
    crate::attention::notify_daemon_wake();

    Ok(FrontOfficeTurnOutcome {
        reply: final_reply,
        user_event_seq: user_seq,
        assistant_event_seq: assistant_ev.seq,
        spawned_job_ids,
        tool_calls_executed,
        latency_ms: elapsed_ms,
        model: actual_model,
        canceled: false,
        trace_id,
        prompt_tokens,
        completion_tokens,
        total_tokens,
        correction_triggered: correction_attempted,
    })
}
