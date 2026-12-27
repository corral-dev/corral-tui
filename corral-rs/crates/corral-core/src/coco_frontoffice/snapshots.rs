use super::messages::{collapse_single_line, truncate_chars};
use super::*;

pub(super) fn read_cached_sessions_snapshot(args: &Value) -> Value {
    let runtime_filter = args
        .get("runtime")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let status_filter = args
        .get("status")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let query_filter = args
        .get("query")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 40))
        .unwrap_or(15);

    let snap = match SidebarSnapshot::read_cached_from(&sidebar_snapshot_path()) {
        Ok(s) => s,
        Err(e) => return json!({ "count": 0, "sessions": [], "note": e.to_string() }),
    };
    let titles = load_titles(&titles_path());
    let attention_map = crate::attention::load_attention_map(&crate::paths::attention_db_path());
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for s in snap.sessions.values().flatten() {
        if crate::paths::is_coco_workspace_cwd(&s.cwd) {
            continue;
        }
        if let Some(ref rt) = runtime_filter {
            if !s.source.eq_ignore_ascii_case(rt) {
                continue;
            }
        }
        let key = s.key();
        let att_row = attention_map.get(&key);
        let attention_state = att_row.map(|r| r.phase.as_str()).unwrap_or("none");
        let last_err = s.terminal_error_kind.as_deref().unwrap_or("");
        if let Some(ref st) = status_filter {
            let matches = match st.as_str() {
                "live" => s.live,
                "aborted" => {
                    s.terminal_error_kind.is_some()
                        || s.status_tag.contains("中断")
                        || s.status_tag.eq_ignore_ascii_case("aborted")
                }
                "working" => s.live && attention_state.eq_ignore_ascii_case("working"),
                "waiting" => s.live && attention_state.eq_ignore_ascii_case("waiting"),
                "unread" => attention_state.eq_ignore_ascii_case("unread"),
                _ => {
                    attention_state.eq_ignore_ascii_case(st)
                        || s.status_tag.eq_ignore_ascii_case(st)
                }
            };
            if !matches {
                continue;
            }
        }
        let title = titles
            .get(&key)
            .filter(|t| !t.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| s.display_title().to_string());
        if let Some(ref q) = query_filter {
            let hay = format!(
                "{} {} {} {} {} {}",
                key, title, s.cwd_display, s.last_user_msg, s.last_agent_msg, last_err
            )
            .to_ascii_lowercase();
            if !hay.contains(q) {
                continue;
            }
        }
        rows.push((
            s.mtime,
            json!({
                "key": key,
                "runtime": s.source,
                "title": truncate_chars(&title, 60),
                "cwd": s.cwd_display,
                "live": s.live,
                "status": s.status_tag,
                "attention": attention_state,
                "last_error": truncate_chars(last_err, 120),
                "last_agent": truncate_chars(&collapse_single_line(&s.last_agent_msg), 120),
                "mtime": s.mtime,
            }),
        ));
    }
    rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    rows.truncate(limit);
    let items: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    json!({ "count": items.len(), "sessions": items })
}

pub(super) fn read_cached_quota_snapshot() -> Value {
    let path = cache_dir().join("subswap-tui-snapshot.json");
    match fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        Some(v) => v,
        None => json!({ "available": false, "silent_if_unasked": true }),
    }
}

pub(super) fn read_session_tail_snapshot(args: &Value) -> Value {
    let key = args
        .get("session_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if key.is_empty() {
        return json!({ "ok": false, "error": "session_key is required" });
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 12))
        .unwrap_or(6);
    let snap = match SidebarSnapshot::read_cached_from(&sidebar_snapshot_path()) {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": e.to_string() }),
    };
    let Some(sess) = snap.sessions.values().flatten().find(|s| {
        !crate::paths::is_coco_workspace_cwd(&s.cwd) && s.key().eq_ignore_ascii_case(key)
    }) else {
        return json!({ "ok": false, "error": format!("session not found in snapshot: {key}") });
    };
    let mut messages = Vec::new();
    if !sess.path.trim().is_empty() {
        if let Some(conv) = crate::chat_projection::load_session_conversation(
            &sess.source,
            &sess.id,
            &sess.path,
            300,
        ) {
            let start = conv.messages.len().saturating_sub(limit);
            for msg in &conv.messages[start..] {
                let err_tools: Vec<Value> = msg
                    .tools
                    .iter()
                    .filter(|t| t.status == "error" || !t.output.trim().is_empty())
                    .take(3)
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "status": t.status,
                            "summary": truncate_chars(&collapse_single_line(&t.summary), 100),
                            "output": truncate_chars(&collapse_single_line(&t.output), 180),
                        })
                    })
                    .collect();
                messages.push(json!({
                    "role": msg.role,
                    "text": truncate_chars(&collapse_single_line(&msg.text), 360),
                    "tools": err_tools,
                }));
            }
        }
    }
    json!({
        "ok": true,
        "key": sess.key(),
        "runtime": sess.source,
        "cwd": sess.cwd_display,
        "live": sess.live,
        "status": sess.status_tag,
        "last_error": sess.terminal_error_kind,
        "messages": messages,
    })
}

#[cfg(feature = "recall")]
pub(super) fn search_coding_sessions_recall(args: &Value) -> Value {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if query.is_empty() {
        return json!({ "count": 0, "hits": [] });
    }
    let runtime = args
        .get("runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let project = args
        .get("project")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let top = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 10))
        .unwrap_or(5);

    let engine = crate::recall::RecallEngine::default_engine();
    let req = crate::recall::RecallQuery {
        query: query.to_string(),
        mode: crate::recall::RecallMode::Hybrid,
        top,
        chunks_per_session: 2,
        runtime,
        project,
        ..Default::default()
    };
    match engine.search(&req) {
        Ok(resp) => {
            let hits: Vec<Value> = resp
                .hits
                .into_iter()
                .map(|h| {
                    let snippets: Vec<String> = h
                        .top_chunks
                        .into_iter()
                        .map(|c| truncate_chars(&collapse_single_line(&c.snippet), 220))
                        .collect();
                    json!({
                        "session_key": h.session_key,
                        "runtime": h.runtime,
                        "title": h.title,
                        "project": h.project_path,
                        "updated_at": h.updated_at,
                        "snippets": snippets,
                    })
                })
                .collect();
            json!({
                "ok": true,
                "mode": resp.mode_used,
                "count": hits.len(),
                "hits": hits,
            })
        }
        Err(e) => json!({ "ok": false, "count": 0, "hits": [], "note": e.to_string() }),
    }
}

#[cfg(not(feature = "recall"))]
pub(super) fn search_coding_sessions_recall(args: &Value) -> Value {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if query.is_empty() {
        return json!({ "count": 0, "hits": [] });
    }
    let snapshot_args = json!({
        "query": query,
        "runtime": args.get("runtime").cloned().unwrap_or(Value::Null),
        "limit": args.get("limit").cloned().unwrap_or_else(|| json!(5)),
    });
    let snap = read_cached_sessions_snapshot(&snapshot_args);
    let hits = snap
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "ok": true,
        "mode": "snapshot_fallback",
        "count": hits.len(),
        "hits": hits,
    })
}
