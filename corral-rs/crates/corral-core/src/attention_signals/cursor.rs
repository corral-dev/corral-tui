use super::*;

// ---------------------------------------------------------------------------
// 5. Cursor Inspector (`_inspect_cursor` + minimal protobuf decoder)
// ---------------------------------------------------------------------------

pub(super) fn cursor_store_path(path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_dir() {
        p.join("store.db")
    } else {
        p.to_path_buf()
    }
}

pub(super) fn pb_read_varint(data: &[u8], mut index: usize) -> Option<(u64, usize)> {
    let mut shift = 0u32;
    let mut value = 0u64;
    while index < data.len() {
        let byte = data[index];
        index += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((value, index));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

pub(super) fn pb_bytes_fields(data: &[u8]) -> HashMap<u64, Vec<&[u8]>> {
    let mut fields: HashMap<u64, Vec<&[u8]>> = HashMap::new();
    let mut index = 0usize;
    while index < data.len() {
        let Some((tag, next)) = pb_read_varint(data, index) else {
            break;
        };
        index = next;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                let Some((_, next)) = pb_read_varint(data, index) else {
                    break;
                };
                index = next;
            }
            2 => {
                let Some((len, next)) = pb_read_varint(data, index) else {
                    break;
                };
                index = next;
                let end = index.saturating_add(len as usize);
                if end > data.len() {
                    break;
                }
                fields.entry(field).or_default().push(&data[index..end]);
                index = end;
            }
            1 => {
                if index + 8 > data.len() {
                    break;
                }
                index += 8;
            }
            5 => {
                if index + 4 > data.len() {
                    break;
                }
                index += 4;
            }
            _ => break,
        }
    }
    fields
}

pub(super) fn cursor_ask_question_id(data: &[u8]) -> Option<String> {
    if data.is_empty() || data[0] == b'{' {
        return None;
    }
    let from_fields = |fields: &HashMap<u64, Vec<&[u8]>>| -> Option<String> {
        let questions = fields.get(&23)?;
        let call_ids = fields.get(&57)?;
        if questions.is_empty() || call_ids.is_empty() {
            return None;
        }
        let raw = *call_ids.last()?;
        let s = String::from_utf8_lossy(raw).trim_matches('\0').to_string();
        (!s.is_empty()).then_some(s)
    };
    let fields = pb_bytes_fields(data);
    if let Some(found) = from_fields(&fields) {
        return Some(found);
    }
    if let Some(wrapped_list) = fields.get(&2) {
        for wrapped in wrapped_list {
            if let Some(found) = from_fields(&pb_bytes_fields(wrapped)) {
                return Some(found);
            }
        }
    }
    None
}

pub fn inspect_cursor(session: &SnapshotSession) -> AttentionEvidence {
    let store_path = cursor_store_path(&session.path);
    let wal_path = PathBuf::from(format!("{}-wal", store_path.display()));
    let observed_at = stable_observed_at(session)
        .max(path_mtime(&store_path))
        .max(path_mtime(&wal_path));
    if !store_path.is_file() {
        return AttentionEvidence::unknown(observed_at);
    }
    let has_wal = std::fs::metadata(&wal_path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false);
    let Some(conn) = open_sqlite_ro(&store_path, !session.live && !has_wal) else {
        return AttentionEvidence::unknown(observed_at);
    };

    let json_rows: Vec<(i64, Vec<u8>)> = conn
        .prepare(
            "SELECT rowid, data FROM blobs WHERE substr(data, 1, 1) = X'7B' \
             ORDER BY rowid DESC LIMIT ?1",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map([DB_TAIL_ROWS], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    let proto_rows: Vec<(i64, Vec<u8>)> = conn
        .prepare(
            "SELECT rowid, data FROM blobs WHERE substr(data, 1, 1) = X'12' \
             ORDER BY rowid DESC LIMIT ?1",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map([DB_TAIL_ROWS], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    let mut answered: HashSet<String> = HashSet::new();
    let mut tool_calls: HashSet<String> = HashSet::new();
    let mut question_order: Vec<String> = Vec::new();
    let mut questions: HashMap<String, String> = HashMap::new();
    let mut question_rowids: HashMap<String, i64> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut continuation_max = 0i64;
    let mut last_output_rowid = 0i64;
    let mut last_tool_activity_rowid = 0i64;
    let mut last_work_tool_rowid = 0i64;
    let min_json_rowid = json_rows.iter().map(|(r, _)| *r).min().unwrap_or(0);

    let mut note_question = |call_id: &str, rowid: i64| {
        if !questions.contains_key(call_id) {
            question_order.push(call_id.to_string());
        }
        let tok = make_token("cursor", "question", call_id).unwrap_or_else(|| call_id.to_string());
        questions.insert(call_id.to_string(), tok);
        let entry = question_rowids.entry(call_id.to_string()).or_insert(0);
        *entry = (*entry).max(rowid);
    };

    for (rowid, raw) in json_rows.iter().rev() {
        let Ok(msg) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg
            .get("content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut has_text = false;
        let mut has_ask_question = false;

        for part in content {
            let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
            let tool_name = part.get("toolName").and_then(Value::as_str).unwrap_or("");
            let call_id = part.get("toolCallId").and_then(Value::as_str).unwrap_or("");
            if ptype == "tool-result" && !call_id.is_empty() {
                answered.insert(call_id.to_string());
                last_tool_activity_rowid = last_tool_activity_rowid.max(*rowid);
                if tool_name != "AskQuestion" {
                    continuation_max = continuation_max.max(*rowid);
                    last_work_tool_rowid = last_work_tool_rowid.max(*rowid);
                }
            } else if ptype == "tool-call" && tool_name == "AskQuestion" && !call_id.is_empty() {
                has_ask_question = true;
                note_question(call_id, *rowid);
            } else if ptype == "tool-call" && !call_id.is_empty() {
                tool_calls.insert(call_id.to_string());
                last_tool_activity_rowid = last_tool_activity_rowid.max(*rowid);
                last_work_tool_rowid = last_work_tool_rowid.max(*rowid);
                continuation_max = continuation_max.max(*rowid);
                activity_token =
                    make_token("cursor", "tool", &rowid.to_string()).or(activity_token);
            } else if ptype == "text"
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                has_text = true;
            }
        }
        if has_text && !has_ask_question {
            continuation_max = continuation_max.max(*rowid);
            last_output_rowid = last_output_rowid.max(*rowid);
        }
        let terminal = msg
            .get("stopReason")
            .or_else(|| msg.get("finishReason"))
            .or_else(|| msg.get("stop_reason"))
            .or_else(|| msg.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_terminal = matches!(
            terminal,
            "stop" | "stopped" | "error" | "abort" | "aborted" | "cancelled"
        );
        let has_err = msg
            .get("error")
            .is_some_and(|e| !e.is_null() && e != &Value::Bool(false));
        if role == "assistant" && (has_text || has_err || is_terminal) {
            let kind = if has_err || is_terminal {
                "terminal"
            } else {
                "assistant"
            };
            activity_token = make_token("cursor", kind, &rowid.to_string());
            if has_err || is_terminal {
                last_output_rowid = last_output_rowid.max(*rowid);
            }
        }
    }

    for (rowid, raw) in proto_rows.iter().rev() {
        if let Some(call_id) = cursor_ask_question_id(raw) {
            note_question(&call_id, *rowid);
        } else {
            continuation_max = continuation_max.max(*rowid);
            last_tool_activity_rowid = last_tool_activity_rowid.max(*rowid);
            last_work_tool_rowid = last_work_tool_rowid.max(*rowid);
            activity_token = make_token("cursor", "tool", &rowid.to_string()).or(activity_token);
        }
    }

    if session.live {
        let mut pending: Vec<String> = Vec::new();
        for call_id in &question_order {
            if answered.contains(call_id) {
                continue;
            }
            let qrow = question_rowids.get(call_id).copied().unwrap_or(0);
            if !json_rows.is_empty() && qrow < min_json_rowid {
                continue;
            }
            if qrow < continuation_max {
                continue;
            }
            if let Some(tok) = questions.get(call_id) {
                pending.push(tok.clone());
            }
        }
        if let Some(last_q) = pending.pop() {
            return AttentionEvidence::history(
                "waiting",
                activity_token,
                Some(last_q),
                observed_at,
            );
        }
    }

    let has_open_tools = tool_calls.iter().any(|id| !answered.contains(id));
    let tools_newest = last_work_tool_rowid > 0 && last_work_tool_rowid >= last_output_rowid;
    if session.live && (has_open_tools || tools_newest) {
        let tok = activity_token
            .or_else(|| make_token("cursor", "tool", &last_work_tool_rowid.to_string()));
        return AttentionEvidence::history("working", tok, None, observed_at);
    }
    if last_output_rowid > last_tool_activity_rowid {
        return AttentionEvidence::history("idle", activity_token, None, observed_at);
    }
    AttentionEvidence::history("unknown", activity_token, None, observed_at)
}
