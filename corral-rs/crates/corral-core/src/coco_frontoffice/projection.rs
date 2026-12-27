use super::messages::collapse_single_line;
use super::*;

/// Computes a lightweight summary snapshot for Coco's pinned sidebar row.
pub fn coco_summary_snapshot(coco_dir: &Path, is_working: bool) -> CocoSummarySnapshot {
    let Ok(tl) = CocoTimelineStore::open_in_dir(coco_dir) else {
        return CocoSummarySnapshot {
            working: is_working,
            ..Default::default()
        };
    };
    let thread = tl.get_thread(DEFAULT_THREAD_ID).ok().flatten();
    let active_jobs_count = tl
        .list_jobs(DEFAULT_THREAD_ID, true, 50)
        .map(|v| v.len())
        .unwrap_or(0);
    let recent = tl.list_recent_events(DEFAULT_THREAD_ID, 20).ok();
    let last_ev = recent.and_then(|v| {
        v.into_iter()
            .rev()
            .find(|ev| ev.role == "user" || ev.role == "assistant")
    });
    let (latest_seq, read_seq, generation, updated_ms) = match thread {
        Some(t) => (t.latest_seq, t.read_seq, t.generation, t.updated_at_ms),
        None => (0, 0, 1, 0),
    };
    let (last_visible_seq, last_text, last_role, last_event_kind, mtime_ms) = match last_ev {
        Some(ev) => (
            ev.seq,
            collapse_single_line(&ev.text),
            ev.role,
            ev.kind,
            ev.created_at_ms,
        ),
        None => (0, String::new(), String::new(), String::new(), updated_ms),
    };
    CocoSummarySnapshot {
        latest_seq,
        read_seq,
        generation,
        unread: last_visible_seq > read_seq && last_role == "assistant",
        working: is_working,
        active_jobs_count,
        last_text,
        last_role,
        last_event_kind,
        mtime_secs: if mtime_ms > 0 {
            mtime_ms as f64 / 1000.0
        } else {
            0.0
        },
    }
}

/// Projects user-visible `coco_events` into a canonical message list shared by
/// `corral-remote` (`session.messages`) and `corral-tui`.
pub fn project_coco_conversation(
    coco_dir: &Path,
    thread_id: &str,
    limit: usize,
) -> Result<(Vec<CocoMessageItem>, i64, i64)> {
    let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
    let thread = tl.ensure_thread(thread_id)?;
    let events = tl.list_recent_events(thread_id, limit.clamp(1, 500))?;
    let items = events
        .into_iter()
        .filter(|ev| ev.role == "user" || ev.role == "assistant")
        .map(|ev| CocoMessageItem {
            seq: ev.seq,
            event_id: ev.event_id,
            role: ev.role,
            kind: ev.kind,
            text: ev.text,
            ts_secs: ev.created_at_ms as f64 / 1000.0,
            created_at_ms: ev.created_at_ms,
            source_job_id: ev.source_job_id,
        })
        .collect();
    Ok((items, thread.latest_seq, thread.generation))
}

/// Records the user's message idempotently (by `command_id`) and advances `read_seq`
/// so the user's own send never marks Coco unread.
pub fn record_user_message(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    actor: &str,
) -> Result<CocoEvent> {
    let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
    let ev = tl.append_event(NewCocoEvent {
        thread_id,
        command_id: command_id.filter(|s| !s.trim().is_empty()),
        kind: "user_message",
        visibility: "user",
        role: "user",
        text: user_text,
        payload_json: None,
        source_loop_id: None,
        source_job_id: None,
        source_turn_id: None,
        actor,
    })?;
    let _ = tl.mark_thread_read(thread_id, ev.seq);
    Ok(ev)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persist_turn_trace(
    coco_dir: &Path,
    thread_id: &str,
    user_seq: i64,
    assistant_seq: Option<i64>,
    model_requested: &str,
    model_actual: &str,
    status: &str,
    rounds: i64,
    latency_ms: i64,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    correction_triggered: bool,
    ctx_stats: &Value,
    steps: &[Value],
) -> Option<String> {
    let mut tl = CocoTimelineStore::open_in_dir(coco_dir).ok()?;
    let ctx_json = serde_json::to_string(ctx_stats).unwrap_or_else(|_| "{}".to_string());
    let steps_json = serde_json::to_string(steps).unwrap_or_else(|_| "[]".to_string());
    tl.record_trace_at(
        NewCocoTrace {
            thread_id,
            user_event_seq: user_seq,
            assistant_event_seq: assistant_seq,
            model_requested,
            model_actual,
            status,
            rounds,
            latency_ms,
            prompt_tokens: prompt_tokens as i64,
            completion_tokens: completion_tokens as i64,
            total_tokens: total_tokens as i64,
            correction_triggered,
            context_stats_json: &ctx_json,
            steps_json: &steps_json,
        },
        now_unix_ms(),
    )
    .ok()
    .map(|r| r.trace_id)
}

pub(super) fn redact_trace_text(raw: &str) -> String {
    let mut out = raw.to_string();
    for prefix in ["sk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        while let Some(pos) = out.find(prefix) {
            let tail = &out[pos..];
            let len = tail
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'))
                .unwrap_or(tail.len());
            if len >= 20 {
                out.replace_range(pos..pos + len, "<REDACTED>");
            } else {
                break;
            }
        }
    }
    out
}
