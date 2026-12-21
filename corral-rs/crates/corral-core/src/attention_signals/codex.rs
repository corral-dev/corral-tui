use super::*;

// ---------------------------------------------------------------------------
// 3. Codex Inspector (`_inspect_codex`)
// ---------------------------------------------------------------------------

pub(super) fn codex_user_message_text(entry: &Value) -> Option<String> {
    let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");
    let payload = entry.get("payload")?.as_object()?;
    let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if etype == "event_msg" && ptype == "user_message" {
        let msg = payload.get("message").and_then(Value::as_str)?.trim();
        return (!msg.is_empty()).then(|| msg.to_string());
    }
    if etype == "response_item"
        && ptype == "message"
        && payload.get("role").and_then(Value::as_str) == Some("user")
    {
        if let Some(arr) = payload.get("content").and_then(Value::as_array) {
            let mut out = Vec::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                }
            }
            if !out.is_empty() {
                return Some(out.join("\n"));
            }
        }
    }
    None
}

pub(super) fn is_codex_async_acceptance_receipt(output: Option<&Value>) -> bool {
    let Some(val) = output else {
        return false;
    };
    let parsed = if let Some(s) = val.as_str() {
        serde_json::from_str::<Value>(s).ok()
    } else if val.is_object() {
        Some(val.clone())
    } else {
        None
    };
    let Some(obj) = parsed.as_ref().and_then(Value::as_object) else {
        return false;
    };
    obj.get("accepted").and_then(Value::as_bool) == Some(true)
        || obj.get("status").and_then(Value::as_str) == Some("accepted")
}

pub(super) fn parse_codex_question_identity(raw: &str) -> Option<(String, usize)> {
    let trimmed = raw.trim();
    for sep in [":", "#", "__", "/"] {
        if let Some((call_id, idx_str)) = trimmed.rsplit_once(sep) {
            if !call_id.is_empty() {
                if let Ok(idx) = idx_str.parse::<usize>() {
                    return Some((call_id.to_string(), idx));
                }
            }
        }
    }
    None
}

/// Settle matching Codex async question indices from `<send_user_message_question_reply>`
/// envelopes; if ordinary user steering text remains outside reply tags, clear all pending.
pub(super) fn settle_codex_async_user_text(
    text: &str,
    async_pending: &mut HashMap<String, HashSet<usize>>,
) {
    if async_pending.is_empty() || text.trim().is_empty() {
        return;
    }
    const OPEN: &str = "<send_user_message_question_reply>";
    const CLOSE: &str = "</send_user_message_question_reply>";
    let mut remainder = String::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = text[cursor..].find(OPEN) {
        let start = cursor + rel_start;
        remainder.push_str(&text[cursor..start]);
        let body_start = start + OPEN.len();
        let Some(rel_end) = text[body_start..].find(CLOSE) else {
            remainder.push_str(&text[start..]);
            cursor = text.len();
            break;
        };
        let body_end = body_start + rel_end;
        let body = text[body_start..body_end].trim();
        let mut parsed_ok = false;
        if let Ok(val) = serde_json::from_str::<Value>(body) {
            let items: Vec<&Value> = if let Some(arr) = val.as_array() {
                arr.iter().collect()
            } else if let Some(arr) = val
                .get("answers")
                .or_else(|| val.get("items"))
                .or_else(|| val.get("responses"))
                .and_then(Value::as_array)
            {
                arr.iter().collect()
            } else if val.is_object() {
                vec![&val]
            } else {
                Vec::new()
            };
            if !items.is_empty() {
                parsed_ok = true;
                for item in items {
                    if let Some(qid) = item
                        .get("questionItemId")
                        .or_else(|| item.get("question_item_id"))
                        .and_then(Value::as_str)
                    {
                        if let Some((call_id, idx)) = parse_codex_question_identity(qid) {
                            if let Some(rem) = async_pending.get_mut(&call_id) {
                                rem.remove(&idx);
                                if rem.is_empty() {
                                    async_pending.remove(&call_id);
                                }
                            }
                        } else if async_pending.contains_key(qid) {
                            async_pending.remove(qid);
                        }
                    } else if let Some(call_id) = item
                        .get("callId")
                        .or_else(|| item.get("call_id"))
                        .or_else(|| item.get("requestId"))
                        .and_then(Value::as_str)
                    {
                        if let Some(idx) = item
                            .get("index")
                            .or_else(|| item.get("questionIndex"))
                            .or_else(|| item.get("question_index"))
                            .and_then(Value::as_u64)
                        {
                            if let Some(rem) = async_pending.get_mut(call_id) {
                                rem.remove(&(idx as usize));
                                if rem.is_empty() {
                                    async_pending.remove(call_id);
                                }
                            }
                        } else {
                            async_pending.remove(call_id);
                        }
                    }
                }
            }
        }
        if !parsed_ok {
            remainder.push_str(&text[start..body_end + CLOSE.len()]);
        }
        cursor = body_end + CLOSE.len();
    }
    if cursor < text.len() {
        remainder.push_str(&text[cursor..]);
    }
    if !remainder.trim().is_empty() {
        async_pending.clear();
    }
}

#[derive(Default)]
pub(super) struct CodexReaderState {
    offset: u64,
    mtime_ns: u128,
    size: u64,
    checkpoint: Vec<u8>,
    phase: String,
    pending_order: Vec<String>,
    pending_map: HashMap<String, String>,
    async_order: Vec<String>,
    async_pending: HashMap<String, HashSet<usize>>,
    async_questions: HashMap<String, Vec<Value>>,
    activity_token: Option<String>,
    observed_at: f64,
    initialized: bool,
}

/// Active Codex `request_user_input_async` prompt state for `session.prompts`.
#[derive(Clone, Debug)]
pub struct CodexAsyncQuestionState {
    pub request_id: String,
    pub questions: Vec<Value>,
    pub remaining: HashSet<usize>,
}

pub(super) type CodexReaderCache = Mutex<(VecDeque<String>, HashMap<String, CodexReaderState>)>;

pub(super) static CODEX_ATTENTION_READERS: OnceLock<CodexReaderCache> = OnceLock::new();

pub(super) fn compact_codex_entry(entry: &Value) -> Option<Value> {
    let payload = entry.get("payload")?.as_object()?;
    if let Some(text) = codex_user_message_text(entry) {
        let kept = if text.contains("<send_user_message_question_reply>") {
            text
        } else {
            "steering".to_string()
        };
        return Some(serde_json::json!({
            "type": "event_msg",
            "timestamp": entry.get("timestamp"),
            "payload": {"type": "user_message", "message": kept}
        }));
    }
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "item_completed" {
        let item = payload.get("item").and_then(Value::as_object)?;
        if item.get("type").and_then(Value::as_str) != Some("AgentMessage")
            || item.get("delivery").and_then(Value::as_str) != Some("async")
            || item
                .get("questions")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            return None;
        }
    } else if !matches!(
        kind,
        "user_message"
            | "task_started"
            | "task_complete"
            | "turn_aborted"
            | "error"
            | "agent_message"
            | "function_call"
            | "custom_tool_call"
            | "function_call_output"
            | "custom_tool_call_output"
            | "message"
            | "reasoning"
    ) {
        return None;
    }
    let mut compact = serde_json::Map::new();
    for key in [
        "type",
        "turn_id",
        "call_id",
        "id",
        "completed_at",
        "started_at",
        "name",
        "role",
        "channel",
        "phase",
    ] {
        if let Some(v) = payload.get(key) {
            compact.insert(key.to_string(), v.clone());
        }
    }
    if kind == "item_completed" {
        if let Some(item) = payload.get("item").and_then(Value::as_object) {
            compact.insert(
                "item".to_string(),
                serde_json::json!({
                    "type": item.get("type"),
                    "id": item.get("id"),
                    "delivery": "async",
                    "questions": item.get("questions")
                }),
            );
        }
    } else if kind == "function_call"
        && payload.get("name").and_then(Value::as_str) == Some("request_user_input_async")
    {
        let args = payload.get("arguments").and_then(|v| {
            if let Some(s) = v.as_str() {
                serde_json::from_str::<Value>(s).ok()
            } else {
                Some(v.clone())
            }
        });
        let raw_questions = args
            .as_ref()
            .and_then(|a| a.get("questions"))
            .and_then(Value::as_array);
        let q_count = raw_questions.map(Vec::len).unwrap_or(1).max(1);
        compact.insert("question_count".to_string(), Value::from(q_count));
        if let Some(qs) = raw_questions {
            compact.insert("questions".to_string(), Value::Array(qs.clone()));
        }
    } else if matches!(kind, "function_call_output" | "custom_tool_call_output") {
        compact.insert(
            "output".to_string(),
            serde_json::json!({"accepted": is_codex_async_acceptance_receipt(payload.get("output"))}),
        );
    }
    Some(serde_json::json!({
        "type": entry.get("type"),
        "timestamp": entry.get("timestamp"),
        "payload": Value::Object(compact)
    }))
}

pub(super) fn read_codex_attention_delta(
    path: &Path,
    state: &mut CodexReaderState,
) -> Option<Vec<Value>> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut file = File::open(path).ok()?;

    if state.initialized
        && (size < state.offset || (size == state.offset && mtime_ns != state.mtime_ns))
    {
        *state = CodexReaderState::default();
    }
    if state.initialized && !state.checkpoint.is_empty() {
        let start = state.offset.saturating_sub(64);
        let len = (state.offset - start) as usize;
        if file.seek(SeekFrom::Start(start)).is_ok() {
            let mut chk = vec![0u8; len];
            if file.read_exact(&mut chk).is_err() || chk != state.checkpoint {
                *state = CodexReaderState::default();
            }
        } else {
            *state = CodexReaderState::default();
        }
    }

    let mut entries: Vec<Value> = Vec::new();
    let mut offset = state.offset;
    if state.initialized {
        if file.seek(SeekFrom::Start(state.offset)).is_err() {
            return None;
        }
        let mut reader = BufReader::new(&file);
        let mut line = Vec::new();
        loop {
            let start_pos = offset;
            line.clear();
            let n = reader.read_until(b'\n', &mut line).ok()?;
            if n == 0 || !line.ends_with(b"\n") {
                offset = start_pos;
                break;
            }
            offset += n as u64;
            if let Ok(val) = serde_json::from_slice::<Value>(&line) {
                if let Some(c) = compact_codex_entry(&val) {
                    entries.push(c);
                }
            }
        }
    } else {
        // Cold open backward to the latest turn boundary so huge tool tails (>512KB) never
        // evict pending async questions or task_started.
        offset = size;
        let mut search_end = size;
        while search_end > 0 {
            let start = search_end.saturating_sub(JSONL_TAIL_BYTES);
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut buf = vec![0u8; (search_end - start) as usize];
            file.read_exact(&mut buf).ok()?;
            if let Some(nl) = buf.iter().rposition(|&b| b == b'\n') {
                offset = start + nl as u64 + 1;
                break;
            }
            offset = start;
            search_end = start;
        }
        let mut position = offset;
        let mut remainder: Vec<u8> = Vec::new();
        let mut stopped = false;
        while position > 0 && !stopped {
            let start = position.saturating_sub(JSONL_TAIL_BYTES);
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut chunk = vec![0u8; (position - start) as usize];
            file.read_exact(&mut chunk).ok()?;
            chunk.extend_from_slice(&remainder);
            let mut lines: Vec<&[u8]> = chunk.split(|&b| b == b'\n').collect();
            remainder = if start > 0 && !lines.is_empty() {
                lines.remove(0).to_vec()
            } else {
                Vec::new()
            };
            for raw in lines.into_iter().rev() {
                if raw.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_slice::<Value>(raw) {
                    if let Some(c) = compact_codex_entry(&val) {
                        let is_boundary = matches!(
                            c["payload"]["type"].as_str(),
                            Some("task_started" | "task_complete" | "turn_aborted")
                        );
                        entries.push(c);
                        if is_boundary {
                            stopped = true;
                            break;
                        }
                    }
                }
            }
            position = start;
        }
        entries.reverse();
    }

    let chk_start = offset.saturating_sub(64);
    let chk_len = (offset - chk_start) as usize;
    let mut checkpoint = vec![0u8; chk_len];
    if chk_len > 0 && file.seek(SeekFrom::Start(chk_start)).is_ok() {
        let _ = file.read_exact(&mut checkpoint);
    }
    state.offset = offset;
    state.mtime_ns = mtime_ns;
    state.size = size;
    state.checkpoint = checkpoint;
    Some(entries)
}

pub(super) fn inspect_codex_entries(
    live: bool,
    fallback_observed_at: f64,
    entries: &[Value],
    state: &mut CodexReaderState,
) -> AttentionEvidence {
    let mut phase = if state.initialized && !state.phase.is_empty() {
        state.phase.clone()
    } else {
        "unknown".to_string()
    };
    let mut observed_at = if state.initialized && state.observed_at > 0.0 {
        state.observed_at
    } else {
        fallback_observed_at
    };
    let mut seen_any = state.initialized;

    for entry in entries {
        seen_any = true;
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let payload_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let native = event_native(
            &entry["payload"],
            &["turn_id", "call_id", "id", "completed_at", "started_at"],
        )
        .or_else(|| entry.get("timestamp").and_then(value_to_native_string));

        let mut relevant = false;
        if let Some(text) = codex_user_message_text(entry) {
            settle_codex_async_user_text(&text, &mut state.async_pending);
            state
                .async_questions
                .retain(|id, _| state.async_pending.contains_key(id));
            relevant = true;
        } else if payload_type == "task_started" {
            state.async_pending.clear();
            state.async_questions.clear();
            phase = "working".to_string();
            relevant = true;
        } else if payload_type == "task_complete" {
            state.async_pending.clear();
            state.async_questions.clear();
            state.pending_map.clear();
            phase = "idle".to_string();
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "complete", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if payload_type == "turn_aborted" {
            state.async_pending.clear();
            state.async_questions.clear();
            state.pending_map.clear();
            phase = "idle".to_string();
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "aborted", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if payload_type == "error" {
            state.async_pending.clear();
            state.async_questions.clear();
            phase = "idle".to_string();
            relevant = true;
        } else if payload_type == "item_completed" {
            if let Some(item) = payload.get("item").and_then(Value::as_object) {
                let raw_qs = item.get("questions").and_then(Value::as_array);
                let q_len = raw_qs.map(Vec::len).unwrap_or(0);
                let is_async_q = item.get("type").and_then(Value::as_str) == Some("AgentMessage")
                    && item.get("delivery").and_then(Value::as_str) == Some("async")
                    && q_len > 0;
                if is_async_q {
                    if let Some(id) = item.get("id").and_then(value_to_native_string) {
                        if !state.async_pending.contains_key(&id) {
                            state.async_order.push(id.clone());
                        }
                        if let Some(qs) = raw_qs {
                            state.async_questions.insert(id.clone(), qs.clone());
                        }
                        state
                            .async_pending
                            .insert(id, (0..q_len).collect::<HashSet<usize>>());
                        relevant = true;
                    }
                }
            }
        } else if payload_type == "function_call"
            && payload.get("name").and_then(Value::as_str) == Some("request_user_input_async")
        {
            if let Some(call_id) = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(value_to_native_string)
            {
                let parsed_questions: Option<Vec<Value>> = payload
                    .get("questions")
                    .and_then(Value::as_array)
                    .cloned()
                    .or_else(|| {
                        let args = payload.get("arguments").and_then(|v| {
                            if let Some(s) = v.as_str() {
                                serde_json::from_str::<Value>(s).ok()
                            } else {
                                Some(v.clone())
                            }
                        });
                        args.as_ref()
                            .and_then(|a| a.get("questions"))
                            .and_then(Value::as_array)
                            .cloned()
                    });
                let q_len = payload
                    .get("question_count")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .or_else(|| parsed_questions.as_ref().map(Vec::len))
                    .unwrap_or(1)
                    .max(1);
                if !state.async_pending.contains_key(&call_id) {
                    state.async_order.push(call_id.clone());
                }
                if let Some(qs) = parsed_questions {
                    state.async_questions.insert(call_id.clone(), qs);
                }
                state
                    .async_pending
                    .insert(call_id, (0..q_len).collect::<HashSet<usize>>());
                relevant = true;
            }
        } else if payload_type == "agent_message" {
            phase = "working".to_string();
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "assistant", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if payload_type == "function_call"
            && payload.get("name").and_then(Value::as_str) == Some("request_user_input")
        {
            if let Some(call_id) = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(value_to_native_string)
            {
                let tok =
                    make_token("codex", "question", &call_id).unwrap_or_else(|| call_id.clone());
                if !state.pending_map.contains_key(&call_id) {
                    state.pending_order.push(call_id.clone());
                }
                state.pending_map.insert(call_id, tok);
                relevant = true;
            }
        } else if entry_type == "response_item"
            && matches!(
                payload_type,
                "reasoning"
                    | "function_call"
                    | "custom_tool_call"
                    | "function_call_output"
                    | "custom_tool_call_output"
            )
        {
            if let Some(call_id) = payload.get("call_id").and_then(Value::as_str) {
                state.pending_map.remove(call_id);
                if matches!(
                    payload_type,
                    "function_call_output" | "custom_tool_call_output"
                ) && state.async_pending.contains_key(call_id)
                    && !is_codex_async_acceptance_receipt(payload.get("output"))
                {
                    state.async_pending.remove(call_id);
                    state.async_questions.remove(call_id);
                }
            }
            phase = "working".to_string();
            relevant = true;
        } else if entry_type == "response_item"
            && payload_type == "message"
            && payload.get("role").and_then(Value::as_str) == Some("assistant")
        {
            let is_final = payload.get("channel").and_then(Value::as_str) == Some("final")
                || payload.get("phase").and_then(Value::as_str) == Some("final_answer");
            phase = if is_final {
                "idle".to_string()
            } else {
                "working".to_string()
            };
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("codex", "assistant", n))
            {
                state.activity_token = Some(tok);
            }
            relevant = true;
        } else if matches!(
            payload_type,
            "function_call_output" | "custom_tool_call_output"
        ) {
            if let Some(call_id) = payload.get("call_id").and_then(Value::as_str) {
                if state.pending_map.remove(call_id).is_some() {
                    phase = "working".to_string();
                    relevant = true;
                }
            }
        }

        if relevant {
            observed_at = advance_observed(
                observed_at,
                &[
                    entry.get("timestamp"),
                    payload.get("completed_at"),
                    payload.get("started_at"),
                ],
            );
        }
    }

    if !seen_any {
        return AttentionEvidence::unknown(fallback_observed_at);
    }
    state.initialized = true;
    state.phase = phase.clone();
    state.observed_at = observed_at;

    if live {
        if let Some(call_id) = state
            .async_order
            .iter()
            .rev()
            .find(|id| state.async_pending.contains_key(*id))
        {
            return AttentionEvidence::history(
                "waiting",
                state.activity_token.clone(),
                make_token("codex", "question", call_id),
                observed_at,
            );
        }
        if let Some(qtok) = state
            .pending_order
            .iter()
            .rev()
            .find_map(|id| state.pending_map.get(id).cloned())
        {
            return AttentionEvidence::history(
                "waiting",
                state.activity_token.clone(),
                Some(qtok),
                observed_at,
            );
        }
    }
    let final_phase = finalize_history_phase(&phase, live);
    AttentionEvidence::history(final_phase, state.activity_token.clone(), None, observed_at)
}

pub fn inspect_codex(session: &SnapshotSession) -> AttentionEvidence {
    if session.path.trim().is_empty() {
        return AttentionEvidence::unknown(stable_observed_at(session));
    }
    let path = Path::new(&session.path);
    if !session.live {
        let entries = read_jsonl_tail(path);
        let mut ephemeral = CodexReaderState::default();
        return inspect_codex_entries(false, stable_observed_at(session), &entries, &mut ephemeral);
    }
    let cache =
        CODEX_ATTENTION_READERS.get_or_init(|| Mutex::new((VecDeque::new(), HashMap::new())));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let key = session.path.clone();
    if !guard.1.contains_key(&key) {
        // Keep `VecDeque` and `HashMap` strictly synchronized so evicted keys never
        // collide with a newly inserted key.
        guard.0.retain(|k| k != &key);
        guard.0.push_back(key.clone());
        guard.1.insert(key.clone(), CodexReaderState::default());
        while guard.0.len() > 32 {
            if let Some(old) = guard.0.pop_front() {
                if old != key {
                    guard.1.remove(&old);
                }
            }
        }
    }
    let entries = {
        let state = guard.1.entry(key.clone()).or_default();
        read_codex_attention_delta(path, state)
    };
    let Some(entries) = entries else {
        guard.1.remove(&key);
        guard.0.retain(|k| k != &key);
        return AttentionEvidence::unknown(stable_observed_at(session));
    };
    let state = guard.1.entry(key).or_default();
    inspect_codex_entries(true, stable_observed_at(session), &entries, state)
}

/// Returns the active pending Codex `request_user_input_async` prompt state
/// (request id, native question list, and remaining unanswered indices) for `path`.
pub fn codex_async_question_state(path_str: &str) -> Option<CodexAsyncQuestionState> {
    if path_str.trim().is_empty() {
        return None;
    }
    let path = Path::new(path_str);
    if !path.is_file() {
        return None;
    }
    let cache =
        CODEX_ATTENTION_READERS.get_or_init(|| Mutex::new((VecDeque::new(), HashMap::new())));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let key = path_str.to_string();
    if !guard.1.contains_key(&key) {
        guard.0.retain(|k| k != &key);
        guard.0.push_back(key.clone());
        guard.1.insert(key.clone(), CodexReaderState::default());
        while guard.0.len() > 32 {
            if let Some(old) = guard.0.pop_front() {
                if old != key {
                    guard.1.remove(&old);
                }
            }
        }
    }
    let entries = {
        let state = guard.1.entry(key.clone()).or_default();
        read_codex_attention_delta(path, state)
    };
    let Some(entries) = entries else {
        guard.1.remove(&key);
        guard.0.retain(|k| k != &key);
        return None;
    };
    let state = guard.1.entry(key).or_default();
    let _ = inspect_codex_entries(true, 0.0, &entries, state);
    let req_id = state
        .async_order
        .iter()
        .rev()
        .find(|id| {
            state
                .async_pending
                .get(*id)
                .is_some_and(|rem| !rem.is_empty())
        })?
        .clone();
    let remaining = state.async_pending.get(&req_id)?.clone();
    let questions = state.async_questions.get(&req_id)?.clone();
    if questions.is_empty() {
        return None;
    }
    Some(CodexAsyncQuestionState {
        request_id: req_id,
        questions,
        remaining,
    })
}
