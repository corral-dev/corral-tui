use super::*;

// ---------------------------------------------------------------------------
// 2. Claude Code Inspector (`_inspect_claude`)
// ---------------------------------------------------------------------------

pub(super) fn is_claude_interrupted_marker(text: &str) -> bool {
    let t = text.trim();
    t == "[Request interrupted by user]" || t == "[Request interrupted by user for tool use]"
}

pub(super) fn claude_extract_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for block in arr {
            if let Some(t) = block
                .get("type")
                .and_then(Value::as_str)
                .filter(|&ty| ty == "text")
                .and_then(|_| block.get("text").and_then(Value::as_str))
            {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed);
                }
            } else if let Some(s) = block.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed);
                }
            }
        }
        return parts.join("\n");
    }
    String::new()
}

pub(super) fn is_human_claude_user(entry: &Value) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(msg) = entry.get("message").and_then(Value::as_object) else {
        return false;
    };
    if let Some(role) = msg.get("role").and_then(Value::as_str) {
        if role != "user" {
            return false;
        }
    }
    let origin = entry.get("origin").or_else(|| msg.get("origin"));
    if let Some(kind) = origin
        .and_then(Value::as_object)
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
    {
        if kind != "human" {
            return false;
        }
    }
    match msg.get("content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(arr)) => arr
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("text")),
        _ => false,
    }
}

pub fn inspect_claude(session: &SnapshotSession) -> AttentionEvidence {
    let entries = read_jsonl_tail(Path::new(&session.path));
    let mut phase = "unknown";
    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_map: HashMap<String, String> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut observed_at = stable_observed_at(session);
    let mut seen_any = false;

    for entry in &entries {
        seen_any = true;
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let native = event_native(entry, &["uuid", "id", "timestamp"]);
        let ts_val = entry.get("timestamp");

        if is_human_claude_user(entry) {
            observed_at = advance_observed(observed_at, &[ts_val]);
            let text = claude_extract_text(entry.get("message").and_then(|m| m.get("content")));
            if is_claude_interrupted_marker(&text) {
                pending_map.clear();
                pending_order.clear();
                phase = "idle";
                activity_token = native
                    .as_deref()
                    .and_then(|n| make_token("claude", "interrupted", n));
            }
        }

        if entry_type == "assistant" {
            let is_api_err = entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true);
            let stop_reason = entry
                .get("message")
                .and_then(|m| m.get("stop_reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut has_agent_output = false;
            let mut has_tool_use = false;
            for part in content_parts(entry) {
                let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    ptype,
                    "text" | "thinking" | "redacted_thinking" | "tool_use"
                ) {
                    has_agent_output = true;
                }
                if ptype == "tool_use" {
                    has_tool_use = true;
                }
                if ptype == "tool_use"
                    && part.get("name").and_then(Value::as_str) == Some("AskUserQuestion")
                {
                    if let Some(call_id) = part
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let tok = make_token("claude", "question", call_id)
                            .unwrap_or_else(|| call_id.to_string());
                        if !pending_map.contains_key(call_id) {
                            pending_order.push(call_id.to_string());
                        }
                        pending_map.insert(call_id.to_string(), tok);
                        has_agent_output = true;
                    }
                } else if ptype == "tool_result" {
                    if let Some(tid) = part.get("tool_use_id").and_then(Value::as_str) {
                        pending_map.remove(tid);
                    }
                }
            }
            if is_api_err {
                pending_map.clear();
                pending_order.clear();
                phase = "idle";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("claude", "error", n))
                {
                    activity_token = Some(tok);
                }
                observed_at = advance_observed(observed_at, &[ts_val]);
            } else if has_agent_output {
                // Claude Code 2.1+ omits `system/turn_duration` on many completed turns,
                // ending cleanly on terminal stop reasons with no tool calls.
                let terminal_stop = matches!(
                    stop_reason,
                    "end_turn" | "max_tokens" | "stop_sequence" | "refusal"
                );
                phase = if terminal_stop && !has_tool_use && pending_map.is_empty() {
                    "idle"
                } else {
                    "working"
                };
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("claude", "assistant", n))
                {
                    activity_token = Some(tok);
                }
                observed_at = advance_observed(observed_at, &[ts_val]);
            }
        }

        // `tool_result` in Claude history is usually nested inside `type=user` content arrays.
        for part in content_parts(entry) {
            if part.get("type").and_then(Value::as_str) == Some("tool_result") {
                if let Some(tid) = part.get("tool_use_id").and_then(Value::as_str) {
                    if pending_map.remove(tid).is_some() {
                        phase = "working";
                        observed_at = advance_observed(observed_at, &[ts_val]);
                    }
                }
            }
        }

        let subtype = entry.get("subtype").and_then(Value::as_str).unwrap_or("");
        let hook_name = entry
            .get("hook_name")
            .or_else(|| entry.get("hookName"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_system_err = entry_type == "system"
            && (matches!(subtype, "api_error" | "error")
                || entry.get("error").is_some_and(|e| !e.is_null()));
        if (entry_type == "system" && subtype == "turn_duration")
            || matches!(hook_name, "Stop" | "StopFailure")
            || is_system_err
        {
            pending_map.clear();
            pending_order.clear();
            phase = "idle";
            let kind = if is_system_err { "error" } else { "stop" };
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("claude", kind, n))
            {
                activity_token = Some(tok);
            }
            observed_at = advance_observed(observed_at, &[ts_val]);
        }
    }

    if !seen_any {
        return AttentionEvidence::unknown(stable_observed_at(session));
    }
    if session.live {
        if let Some(qtok) = pending_order
            .iter()
            .rev()
            .find_map(|id| pending_map.get(id).cloned())
        {
            return AttentionEvidence::history("waiting", activity_token, Some(qtok), observed_at);
        }
    }
    let final_phase = finalize_history_phase(phase, session.live);
    AttentionEvidence::history(final_phase, activity_token, None, observed_at)
}
