use super::*;

// ---------------------------------------------------------------------------
// 4. OpenCode Inspector (`_inspect_opencode` + `_inspect_opencode_v2_tail`)
// ---------------------------------------------------------------------------

pub(super) struct OpenCodeV2Row {
    row_type: String,
    time_created: Option<f64>,
    time_updated: Option<f64>,
    id: String,
    data: Value,
}

pub(super) fn inspect_opencode_v2_tail(
    tail: &[OpenCodeV2Row],
    live: bool,
    mut observed_at: f64,
) -> Option<AttentionEvidence> {
    let mut skipped_idle_failed = false;
    let mut newest_idx: Option<usize> = None;
    let mut relevant_times: Vec<f64> = Vec::new();

    for (idx, row) in tail.iter().enumerate() {
        match row.row_type.as_str() {
            "system" | "synthetic" | "compaction" | "agent-switched" | "model-switched" => {
                continue;
            }
            "idle" => {
                if row.data.get("outcome").and_then(Value::as_str) == Some("failed")
                    || row.data.get("reason").and_then(Value::as_str) == Some("failed")
                    || row.data.get("status").and_then(Value::as_str) == Some("failed")
                {
                    skipped_idle_failed = true;
                }
                continue;
            }
            "user" | "assistant" => {
                if let Some(t) = row.time_updated.or(row.time_created) {
                    relevant_times.push(t);
                }
                newest_idx = Some(idx);
                // Stop at the newest non-skipped row so older historical `idle(failed)` rows
                // never poison subsequent turns!
                break;
            }
            _ => continue,
        }
    }
    let newest = &tail[newest_idx?];
    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_map: HashMap<String, String> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut phase: &str;

    if newest.row_type == "user" {
        phase = "idle";
    } else if newest.row_type == "assistant" {
        let native = if !newest.id.is_empty() {
            newest.id.clone()
        } else {
            newest
                .time_updated
                .or(newest.time_created)
                .map(|t| format!("{t}"))
                .unwrap_or_default()
        };
        activity_token = make_token("opencode", "assistant", &native);
        let msg = &newest.data;
        if msg
            .get("error")
            .is_some_and(|e| !e.is_null() && e != &Value::Bool(false))
            || msg.get("finish").and_then(Value::as_str) == Some("stop")
        {
            phase = "idle";
        } else if msg.get("finish").and_then(Value::as_str) == Some("tool-calls") {
            phase = if live { "working" } else { "idle" };
        } else {
            let has_signal = msg
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                        (ty == "text"
                            && item
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty()))
                            || ty == "tool"
                    })
                });
            phase = if live && has_signal {
                "working"
            } else if !live {
                "idle"
            } else {
                "unknown"
            };
        }

        for row in tail {
            if row.row_type == "user" {
                break;
            }
            if row.row_type != "assistant" {
                continue;
            }
            if let Some(items) = row.data.get("content").and_then(Value::as_array) {
                for item in items {
                    if item.get("type").and_then(Value::as_str) != Some("tool") {
                        continue;
                    }
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    if !QUESTION_TOOLS.contains(&name) {
                        continue;
                    }
                    let state = item.get("state").and_then(Value::as_object);
                    let status = state
                        .and_then(|s| s.get("status"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let call_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&row.id);
                    if matches!(status, "pending" | "running") && !call_id.is_empty() {
                        let tok = make_token("opencode", "question", call_id)
                            .unwrap_or_else(|| call_id.to_string());
                        if !pending_map.contains_key(call_id) {
                            pending_order.push(call_id.to_string());
                        }
                        pending_map.insert(call_id.to_string(), tok);
                    } else if status == "completed" {
                        let has_answers = state
                            .and_then(|s| s.get("metadata"))
                            .and_then(Value::as_object)
                            .and_then(|m| m.get("answers"))
                            .is_some_and(|a| !a.is_null() && a != &Value::Array(vec![]));
                        if has_answers {
                            pending_map.remove(call_id);
                        } else if !call_id.is_empty() {
                            let tok = make_token("opencode", "question", call_id)
                                .unwrap_or_else(|| call_id.to_string());
                            if !pending_map.contains_key(call_id) {
                                pending_order.push(call_id.to_string());
                            }
                            pending_map.insert(call_id.to_string(), tok);
                        }
                    }
                }
            }
            if row.data.get("finish").and_then(Value::as_str) == Some("stop")
                || row
                    .data
                    .get("error")
                    .is_some_and(|e| !e.is_null() && e != &Value::Bool(false))
            {
                break;
            }
        }
    } else {
        phase = "unknown";
    }

    if skipped_idle_failed && phase == "working" {
        phase = "idle";
    }
    if let Some(max_t) = relevant_times.into_iter().reduce(f64::max) {
        observed_at = max_t;
    }
    if live {
        // `tail` is ordered `seq DESC`, so `pending_order.first()` is the newest pending question.
        if let Some(qtok) = pending_order
            .iter()
            .find_map(|id| pending_map.get(id).cloned())
        {
            return Some(AttentionEvidence::history(
                "waiting",
                activity_token,
                Some(qtok),
                observed_at,
            ));
        }
    }
    if !live {
        phase = "idle";
    }
    Some(AttentionEvidence::history(
        phase,
        activity_token,
        None,
        observed_at,
    ))
}

pub fn inspect_opencode(session: &SnapshotSession) -> AttentionEvidence {
    let mut observed_at = stable_observed_at(session);
    if session.path.is_empty() || session.id.is_empty() {
        return AttentionEvidence::unknown(observed_at);
    }
    let Some(conn) = open_sqlite_ro(Path::new(&session.path), false) else {
        return AttentionEvidence::unknown(observed_at);
    };
    let live = session.live;

    // Prefer v1 if session exists in v1 `session` table; otherwise try v2 `session_message`.
    let has_v1 = conn
        .query_row(
            "SELECT 1 FROM session WHERE id = ?1 LIMIT 1",
            [&session.id],
            |_| Ok(()),
        )
        .is_ok();
    if !has_v1 {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT type, time_created, time_updated, id, data FROM session_message \
             WHERE session_id = ?1 ORDER BY seq DESC, id DESC LIMIT ?2",
        ) {
            if let Ok(iter) = stmt.query_map(rusqlite::params![&session.id, DB_TAIL_ROWS], |r| {
                let tc = r.get::<_, Option<f64>>(1).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                let tu = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                Ok(OpenCodeV2Row {
                    row_type: r.get::<_, String>(0).unwrap_or_default(),
                    time_created: tc,
                    time_updated: tu,
                    id: r.get::<_, String>(3).unwrap_or_default(),
                    data: parse_json_str(r.get::<_, Option<String>>(4).ok().flatten()),
                })
            }) {
                let mut tail: Vec<OpenCodeV2Row> = iter.flatten().collect();
                if !tail.is_empty() {
                    let has_session_part = conn
                        .query_row(
                            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_part' LIMIT 1",
                            [],
                            |_| Ok(()),
                        )
                        .is_ok();
                    if has_session_part {
                        let mut parts_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
                        let mut part_max_t: HashMap<String, f64> = HashMap::new();
                        if let Ok(mut pstmt) = conn.prepare(
                            "SELECT message_id, time_created, time_updated, data FROM session_part \
                             WHERE session_id = ?1 ORDER BY message_id ASC, ordinal ASC",
                        ) {
                            if let Ok(piter) = pstmt.query_map([&session.id], |r| {
                                let mid = r.get::<_, String>(0).unwrap_or_default();
                                let tc = r.get::<_, Option<f64>>(1).ok().flatten().map(|n| {
                                    if n > 10_000_000_000.0 {
                                        n / 1000.0
                                    } else {
                                        n
                                    }
                                });
                                let tu = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                                    if n > 10_000_000_000.0 {
                                        n / 1000.0
                                    } else {
                                        n
                                    }
                                });
                                let data =
                                    parse_json_str(r.get::<_, Option<String>>(3).ok().flatten());
                                Ok((mid, tu.or(tc), data))
                            }) {
                                for (mid, ts, pdata) in piter.flatten() {
                                    if mid.is_empty() {
                                        continue;
                                    }
                                    if let Some(t) = ts {
                                        part_max_t
                                            .entry(mid.clone())
                                            .and_modify(|cur| *cur = cur.max(t))
                                            .or_insert(t);
                                    }
                                    parts_by_msg.entry(mid).or_default().push(pdata);
                                }
                            }
                        }
                        for row in &mut tail {
                            if row.row_type != "assistant" {
                                continue;
                            }
                            let inline_nonempty = row
                                .data
                                .get("content")
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty());
                            if !inline_nonempty {
                                if let Some(ext) = parts_by_msg.remove(&row.id) {
                                    if let Some(obj) = row.data.as_object_mut() {
                                        obj.insert("content".to_string(), Value::Array(ext));
                                    }
                                    if let Some(pt) = part_max_t.get(&row.id).copied() {
                                        row.time_updated =
                                            Some(row.time_updated.map_or(pt, |cur| cur.max(pt)));
                                    }
                                }
                            }
                        }
                    }
                    if let Some(ev) = inspect_opencode_v2_tail(&tail, live, observed_at) {
                        return ev;
                    }
                }
            }
        }
    }

    // v1 tables (`message` + `part`)
    let messages: Vec<(String, Option<f64>, Option<f64>, Value)> = conn
        .prepare(
            "SELECT id, time_created, time_updated, data FROM message \
             WHERE session_id = ?1 ORDER BY time_created DESC, id DESC LIMIT ?2",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map(rusqlite::params![&session.id, DB_TAIL_ROWS], |r| {
                let tc = r.get::<_, Option<f64>>(1).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                let tu = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    tc,
                    tu,
                    parse_json_str(r.get::<_, Option<String>>(3).ok().flatten()),
                ))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    type OpenCodePartRow = (String, String, Option<f64>, Option<f64>, Value);
    let parts: Vec<OpenCodePartRow> = conn
        .prepare(
            "SELECT id, message_id, time_created, time_updated, data FROM part \
             WHERE session_id = ?1 ORDER BY time_created DESC, id DESC LIMIT ?2",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map(rusqlite::params![&session.id, DB_TAIL_ROWS], |r| {
                let tc = r.get::<_, Option<f64>>(2).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                let tu = r.get::<_, Option<f64>>(3).ok().flatten().map(|n| {
                    if n > 10_000_000_000.0 {
                        n / 1000.0
                    } else {
                        n
                    }
                });
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    tc,
                    tu,
                    parse_json_str(r.get::<_, Option<String>>(4).ok().flatten()),
                ))
            })
            .ok()
            .map(|it| it.flatten().collect())
        })
        .unwrap_or_default();

    if messages.is_empty() && parts.is_empty() {
        return AttentionEvidence::unknown(observed_at);
    }

    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_map: HashMap<String, String> = HashMap::new();
    let mut activity_token: Option<String> = None;
    let mut relevant_times: Vec<f64> = Vec::new();
    let newest_id = messages.first().map(|m| m.0.as_str()).unwrap_or("");
    let mut newest_has_parts = false;
    let mut newest_open_step = false;
    let mut running_tools = false;

    for (pid, mid, tc, tu, part) in parts.iter().rev() {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        if !newest_id.is_empty() && mid == newest_id {
            newest_has_parts = true;
            if ptype == "step-start" {
                newest_open_step = true;
            } else if ptype == "step-finish" {
                newest_open_step = false;
            }
        }
        if ptype != "tool" {
            continue;
        }
        if let Some(t) = tu.or(*tc) {
            relevant_times.push(t);
        }
        let call_id = part
            .get("callID")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(pid);
        let status = part
            .get("state")
            .and_then(Value::as_object)
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let tool_name = part.get("tool").and_then(Value::as_str).unwrap_or("");
        if QUESTION_TOOLS.contains(&tool_name) {
            if matches!(status, "pending" | "running") && !call_id.is_empty() {
                let tok = make_token("opencode", "question", call_id)
                    .unwrap_or_else(|| call_id.to_string());
                if !pending_map.contains_key(call_id) {
                    pending_order.push(call_id.to_string());
                }
                pending_map.insert(call_id.to_string(), tok);
            } else if !call_id.is_empty() {
                pending_map.remove(call_id);
            }
        } else if matches!(status, "pending" | "running")
            && (newest_id.is_empty() || mid == newest_id)
        {
            running_tools = true;
        }
    }

    let mut phase = "unknown";
    let mut newest_terminal = false;
    if let Some((mid, tc, tu, msg)) = messages.first() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if matches!(role, "assistant" | "user") {
            if let Some(t) = tu.or(*tc) {
                relevant_times.push(t);
            }
        }
        if role == "assistant" {
            let native = if !mid.is_empty() {
                mid.clone()
            } else {
                tu.or(*tc).map(|t| format!("{t}")).unwrap_or_default()
            };
            activity_token = make_token("opencode", "assistant", &native);
            let completed = msg
                .get("time")
                .and_then(Value::as_object)
                .and_then(|t| t.get("completed"))
                .is_some_and(|v| !v.is_null());
            let finish = msg.get("finish").and_then(Value::as_str).unwrap_or("");
            let has_err = msg
                .get("error")
                .is_some_and(|e| !e.is_null() && e != &Value::Bool(false));
            if has_err || finish == "stop" || completed {
                phase = "idle";
                newest_terminal = true;
            } else if live && (running_tools || newest_open_step || newest_has_parts) {
                phase = "working";
            } else {
                phase = "idle";
            }
        } else if role == "user" {
            phase = "idle";
        }
    }

    if live && !newest_terminal && (running_tools || newest_open_step) && phase != "waiting" {
        phase = "working";
    }
    if let Some(max_t) = relevant_times.into_iter().reduce(f64::max) {
        observed_at = max_t;
    }
    if live {
        if let Some(qtok) = pending_order
            .iter()
            .rev()
            .find_map(|id| pending_map.get(id).cloned())
        {
            return AttentionEvidence::history("waiting", activity_token, Some(qtok), observed_at);
        }
    }
    let final_phase = finalize_history_phase(phase, live);
    AttentionEvidence::history(final_phase, activity_token, None, observed_at)
}
