use super::*;
use seshkit_core::parsers::antigravity::{
    decode_raw_summary_activity, merge_turn_errors, AntigravityTurnTracker, SummaryActivityDetail,
};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// 6. Antigravity Inspector (`_inspect_antigravity`)
// ---------------------------------------------------------------------------

pub(super) fn antigravity_root_from_path(path: &Path) -> Option<PathBuf> {
    // Support `<root>/conversations/<cid>.pb` or `.db` directly as well as
    // `<root>/brain/<cid>/.system_generated/logs/transcript.jsonl`.
    if let Some(parent) = path.parent() {
        if parent.file_name().is_some_and(|n| n == "conversations") {
            return parent.parent().map(Path::to_path_buf);
        }
    }
    let logs = path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "logs"))?;
    let sys = logs
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == ".system_generated"))?;
    let conv = sys.parent()?;
    let brain = conv
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "brain"))?;
    brain.parent().map(Path::to_path_buf)
}

#[derive(Clone, Debug)]
pub(super) struct AntigravitySummaryRow {
    pub(super) status: String,
    pub(super) not_fully_idle: bool,
    pub(super) killed: bool,
    pub(super) last_modified_time: Option<Value>,
    pub(super) step_count: Option<i64>,
    pub(super) activity_detail: SummaryActivityDetail,
}

pub(super) type AntigravitySummaryCacheMap =
    HashMap<PathBuf, (SqliteFileSig, Arc<HashMap<String, AntigravitySummaryRow>>)>;

pub(super) fn antigravity_summary_cache() -> &'static Mutex<AntigravitySummaryCacheMap> {
    static CACHE: OnceLock<Mutex<AntigravitySummaryCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn load_antigravity_summary_map(
    root: &Path,
) -> Arc<HashMap<String, AntigravitySummaryRow>> {
    let db = root.join("conversation_summaries.db");
    let Some(sig) = sqlite_file_sig(&db) else {
        return Arc::new(HashMap::new());
    };
    {
        let guard = antigravity_summary_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, cached_map)) = guard.get(&db) {
            if *cached_sig == sig {
                return Arc::clone(cached_map);
            }
        }
    }

    let mut map = HashMap::new();
    if let Some(conn) = open_sqlite_ro(&db, false) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, status, not_fully_idle, killed, last_modified_time, step_count, has_waiting_steps, raw_summary \
             FROM conversation_summaries",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let cid: String = r.get(0)?;
                let lmt = r
                    .get::<_, Option<String>>(4)
                    .ok()
                    .flatten()
                    .map(Value::String)
                    .or_else(|| {
                        r.get::<_, Option<f64>>(4)
                            .ok()
                            .flatten()
                            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
                    });
                let step_count = r.get::<_, Option<i64>>(5).ok().flatten();
                let has_waiting = r.get::<_, Option<i64>>(6).ok().flatten().unwrap_or(0) != 0;
                let raw_summary = r.get::<_, Option<Vec<u8>>>(7).ok().flatten();
                let mut activity_detail = raw_summary
                    .as_deref()
                    .and_then(decode_raw_summary_activity)
                    .unwrap_or_default();
                if has_waiting {
                    activity_detail.has_waiting_steps = true;
                }
                Ok((
                    cid,
                    AntigravitySummaryRow {
                        status: r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .unwrap_or_default(),
                        not_fully_idle: r.get::<_, i64>(2).unwrap_or(0) != 0,
                        killed: r.get::<_, i64>(3).unwrap_or(0) != 0,
                        last_modified_time: lmt,
                        step_count,
                        activity_detail,
                    },
                ))
            }) {
                for (cid, row) in rows.flatten() {
                    map.insert(cid, row);
                }
            }
        } else if let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, status, not_fully_idle, killed, last_modified_time, step_count \
             FROM conversation_summaries",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let cid: String = r.get(0)?;
                let lmt = r
                    .get::<_, Option<String>>(4)
                    .ok()
                    .flatten()
                    .map(Value::String)
                    .or_else(|| {
                        r.get::<_, Option<f64>>(4)
                            .ok()
                            .flatten()
                            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
                    });
                let step_count = r.get::<_, Option<i64>>(5).ok().flatten();
                Ok((
                    cid,
                    AntigravitySummaryRow {
                        status: r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .unwrap_or_default(),
                        not_fully_idle: r.get::<_, i64>(2).unwrap_or(0) != 0,
                        killed: r.get::<_, i64>(3).unwrap_or(0) != 0,
                        last_modified_time: lmt,
                        step_count,
                        activity_detail: SummaryActivityDetail::default(),
                    },
                ))
            }) {
                for (cid, row) in rows.flatten() {
                    map.insert(cid, row);
                }
            }
        } else if let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, status, not_fully_idle, killed, last_modified_time \
             FROM conversation_summaries",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let cid: String = r.get(0)?;
                let lmt = r
                    .get::<_, Option<String>>(4)
                    .ok()
                    .flatten()
                    .map(Value::String)
                    .or_else(|| {
                        r.get::<_, Option<f64>>(4)
                            .ok()
                            .flatten()
                            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
                    });
                Ok((
                    cid,
                    AntigravitySummaryRow {
                        status: r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .unwrap_or_default(),
                        not_fully_idle: r.get::<_, i64>(2).unwrap_or(0) != 0,
                        killed: r.get::<_, i64>(3).unwrap_or(0) != 0,
                        last_modified_time: lmt,
                        step_count: None,
                        activity_detail: SummaryActivityDetail::default(),
                    },
                ))
            }) {
                for (cid, row) in rows.flatten() {
                    map.insert(cid, row);
                }
            }
        }
    }

    let arc = Arc::new(map);
    {
        let mut guard = antigravity_summary_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 8 && !guard.contains_key(&db) {
            guard.clear();
        }
        guard.insert(db, (sig, Arc::clone(&arc)));
    }
    arc
}

pub(super) fn read_antigravity_summary(cid: &str, path: &Path) -> Option<AntigravitySummaryRow> {
    let root = antigravity_root_from_path(path)?;
    load_antigravity_summary_map(&root).get(cid).cloned()
}

pub(super) fn is_antigravity_compact_user_input(entry: &Value) -> bool {
    let Some(raw) = entry.get("content").and_then(Value::as_str) else {
        return false;
    };
    let body = if let Some(start) = raw.find("<USER_REQUEST>") {
        let rest = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = rest.find("</USER_REQUEST>") {
            rest[..end].trim()
        } else {
            rest.trim()
        }
    } else {
        raw.trim()
    };
    body == "/compact"
        || body
            .strip_prefix("/compact")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// Returns active non-synthetic Antigravity async tokens for control-plane diffing.
pub fn antigravity_pending_async(session: &SnapshotSession) -> HashSet<String> {
    if session.source != "antigravity" || session.path.is_empty() || session.path.ends_with(".db") {
        return HashSet::new();
    }
    let path = Path::new(&session.path);
    let raw_entries = read_jsonl_tail(path);
    let mut tracker = AntigravityTurnTracker::new();
    for (idx, entry) in merge_turn_errors(path, raw_entries.into_iter()).enumerate() {
        tracker.observe(&entry, idx + 1);
    }
    tracker.reconcile_pending_async_with_db(path);
    if let Some(proc_start) = effective_process_start_secs(session) {
        tracker.prune_async_before(proc_start - PROCESS_BIRTH_SLACK_SECS);
    }
    tracker.real_pending_async().into_iter().collect()
}

pub fn inspect_antigravity(session: &SnapshotSession) -> AttentionEvidence {
    let path = Path::new(&session.path);
    let cid = session.id.trim();
    let db_row = if !cid.is_empty() && !session.path.is_empty() {
        read_antigravity_summary(cid, path)
    } else {
        None
    };

    let raw_entries = if !session.path.is_empty() && !session.path.ends_with(".db") {
        read_jsonl_tail(path)
    } else {
        Vec::new()
    };
    let entries: Vec<Value> = if !session.path.is_empty() {
        merge_turn_errors(path, raw_entries.into_iter()).collect()
    } else {
        raw_entries
    };

    let mut phase = "unknown";
    let mut activity_token: Option<String> = None;
    let mut observed_at = stable_observed_at(session);
    let mut pending_question: Option<String> = None;
    let mut open_tools = 0usize;
    let proc_birth_cutoff =
        effective_process_start_secs(session).map(|ts| ts - PROCESS_BIRTH_SLACK_SECS);
    let mut tracker = AntigravityTurnTracker::new();
    let mut last_entry: Option<&Value> = None;
    let mut last_user_was_compact = false;
    let mut tail_compact_checkpoint = false;
    let mut working_only_due_to_async = false;
    let mut tail_done_token: Option<String> = None;

    for (idx, entry) in entries.iter().enumerate() {
        last_entry = Some(entry);
        working_only_due_to_async = false;
        tail_done_token = None;
        tracker.observe(entry, idx + 1);
        let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let step_str = entry.get("step_index").and_then(value_to_native_string);
        let created_at = entry.get("created_at").or_else(|| entry.get("timestamp"));
        let native = event_native(entry, &["step_index", "created_at", "timestamp"]);
        observed_at = advance_observed(observed_at, &[created_at]);

        if etype == "USER_INPUT" {
            pending_question = None;
            open_tools = 0;
            last_user_was_compact = is_antigravity_compact_user_input(entry);
            tail_compact_checkpoint = false;
            if matches!(status.as_str(), "ERROR" | "CANCELED" | "CANCELLED") {
                phase = "idle";
                last_user_was_compact = false;
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "error", n))
                {
                    activity_token = Some(tok);
                }
            } else {
                phase = "working";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "user", n))
                {
                    activity_token = Some(tok);
                }
            }
        } else if etype == "PLANNER_RESPONSE" {
            last_user_was_compact = false;
            tail_compact_checkpoint = false;
            let tool_calls = entry
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if !tool_calls.is_empty() {
                let has_question = tool_calls
                    .iter()
                    .any(|tc| tc.get("name").and_then(Value::as_str) == Some("ask_question"));
                pending_question = if has_question {
                    let qid = format!(
                        "{cid}:{}",
                        step_str.as_deref().or(native.as_deref()).unwrap_or("")
                    );
                    make_token("antigravity", "question", &qid)
                } else {
                    None
                };
                open_tools = tool_calls.len();
                phase = if has_question { "waiting" } else { "working" };
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "planner_tools", n))
                {
                    activity_token = Some(tok);
                }
            } else {
                pending_question = None;
                open_tools = 0;
                let has_real_async = tracker.has_real_pending_async_since(proc_birth_cutoff);
                if status == "RUNNING" {
                    phase = "working";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "planner_running", n))
                    {
                        activity_token = Some(tok);
                    }
                } else if has_real_async {
                    phase = "working";
                    if status == "DONE" {
                        working_only_due_to_async = true;
                        tail_done_token = native
                            .as_deref()
                            .and_then(|n| make_token("antigravity", "done", n));
                    } else if matches!(
                        status.as_str(),
                        "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
                    ) {
                        working_only_due_to_async = true;
                        tail_done_token = native
                            .as_deref()
                            .and_then(|n| make_token("antigravity", "error", n));
                    }
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "async_pending", n))
                    {
                        activity_token = Some(tok);
                    }
                } else if matches!(
                    status.as_str(),
                    "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
                ) {
                    phase = "idle";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "error", n))
                    {
                        activity_token = Some(tok);
                    }
                } else if status == "DONE" {
                    phase = "idle";
                    if let Some(tok) = native
                        .as_deref()
                        .and_then(|n| make_token("antigravity", "done", n))
                    {
                        activity_token = Some(tok);
                    }
                }
            }
        } else if etype == "GENERIC" {
            last_user_was_compact = false;
            tail_compact_checkpoint = false;
            if status == "RUNNING" {
                phase = "working";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "generic_running", n))
                {
                    activity_token = Some(tok);
                }
            } else if matches!(status.as_str(), "DONE" | "ERROR" | "INVALID") {
                open_tools = open_tools.saturating_sub(1);
                if open_tools == 0 {
                    pending_question = None;
                }
                phase = "working";
                if let Some(tok) = native
                    .as_deref()
                    .and_then(|n| make_token("antigravity", "generic_done", n))
                {
                    activity_token = Some(tok);
                }
            }
        } else if etype == "ERROR_MESSAGE" {
            last_user_was_compact = false;
            tail_compact_checkpoint = false;
            pending_question = None;
            open_tools = 0;
            phase = "idle";
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("antigravity", "error", n))
            {
                activity_token = Some(tok);
            }
        } else if etype == "CHECKPOINT" {
            let terminal = matches!(
                status.as_str(),
                "DONE" | "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
            );
            if last_user_was_compact && terminal {
                pending_question = None;
                open_tools = 0;
                last_user_was_compact = false;
                tail_compact_checkpoint = true;
                if !tracker.has_real_pending_async_since(proc_birth_cutoff) {
                    phase = "idle";
                } else {
                    working_only_due_to_async = true;
                }
            } else {
                tail_compact_checkpoint = false;
            }
        } else {
            tail_compact_checkpoint = false;
        }
    }

    if last_entry.is_none() && db_row.is_none() {
        return AttentionEvidence::unknown(stable_observed_at(session));
    }
    let killed = db_row.as_ref().is_some_and(|r| r.killed);
    if let Some(qtok) = pending_question {
        if session.live && !killed {
            return AttentionEvidence::history("waiting", activity_token, Some(qtok), observed_at);
        }
    }

    tracker.reconcile_pending_async_with_db(path);
    if let Some(cutoff) = proc_birth_cutoff {
        tracker.prune_async_before(cutoff);
    }
    let has_pending_async = tracker.has_real_pending_async();
    if working_only_due_to_async && !has_pending_async {
        phase = "idle";
        if let Some(tok) = tail_done_token {
            activity_token = Some(tok);
        }
    }
    let tail_ended = tail_compact_checkpoint
        || last_entry.is_some_and(|e| {
            let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
            let has_tools = e
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let st = e
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            (ty == "PLANNER_RESPONSE"
                && !has_tools
                && matches!(
                    st.as_str(),
                    "DONE" | "ERROR" | "INVALID" | "CANCELED" | "CANCELLED"
                ))
                || ty == "ERROR_MESSAGE"
        });
    let mut background_only = tail_ended && has_pending_async && phase == "working";

    if let Some(ref row) = db_row {
        let db_ts = parse_timestamp_value(row.last_modified_time.as_ref()).unwrap_or(0.0);
        if db_ts > observed_at {
            observed_at = db_ts;
        }
        let tail_ts = last_entry
            .and_then(|e| parse_timestamp_value(e.get("created_at").or_else(|| e.get("timestamp"))))
            .unwrap_or(0.0);
        let tail_step_index = last_entry.and_then(|e| e.get("step_index").and_then(Value::as_i64));
        let db_covers_tail = row
            .step_count
            .is_some_and(|cnt| tail_step_index.is_some_and(|si| cnt > si));
        let db_lagging = !db_covers_tail
            && (db_ts <= 0.0
                || (tail_ts > 0.0 && (tail_ts > db_ts || (!tail_ended && tail_ts + 1.0 > db_ts))));
        let stale_running_db = tail_ended
            && !has_pending_async
            && phase == "idle"
            && tail_ts > 0.0
            && (db_ts <= 0.0 || tail_ts + 1.0 > db_ts);
        let db_native = row
            .last_modified_time
            .as_ref()
            .and_then(value_to_native_string)
            .unwrap_or_else(|| cid.to_string());

        if row.killed {
            phase = "idle";
            background_only = false;
            if let Some(tok) = make_token("antigravity", "killed", &db_native) {
                activity_token = Some(tok);
            }
        } else if stale_running_db {
            // Keep newer idle transcript over lagging summary DB.
            background_only = false;
        } else if row.status == "CASCADE_RUN_STATUS_RUNNING" {
            phase = "working";
            background_only =
                tail_ended && has_pending_async && (db_ts <= 0.0 || tail_ts + 1.0 > db_ts);
            if activity_token.is_none() {
                activity_token = make_token("antigravity", "db_running", &db_native);
            }
        } else if row.status == "CASCADE_RUN_STATUS_IDLE" {
            if row.not_fully_idle && row.activity_detail.corroborates_not_fully_idle() {
                phase = "working";
                background_only = tail_ended;
                if activity_token.is_none() {
                    activity_token = make_token("antigravity", "db_not_idle", &db_native);
                }
            } else if has_pending_async
                && last_entry.and_then(|e| e.get("type").and_then(Value::as_str))
                    != Some("ERROR_MESSAGE")
            {
                // Active non-daemon background task/subagent keeps working even when
                // summaries DB flips to IDLE (`not_fully_idle = 0`).
                phase = "working";
                background_only = tail_ended;
                if activity_token.is_none() {
                    activity_token = make_token("antigravity", "async_pending", &db_native);
                }
            } else if db_lagging && matches!(phase, "working" | "waiting") {
                // Keep fresher transcript phase.
            } else {
                phase = "idle";
                background_only = false;
                if !tail_ended && activity_token.is_none() {
                    activity_token = make_token("antigravity", "db_idle", &db_native);
                }
            }
        } else if row.not_fully_idle {
            phase = "working";
            background_only = false;
            if activity_token.is_none() {
                activity_token = make_token("antigravity", "db_not_idle", &db_native);
            }
        }
    }

    let final_phase = finalize_history_phase(phase, session.live);
    if final_phase != "working" {
        background_only = false;
    }
    let ev = AttentionEvidence::history(final_phase, activity_token, None, observed_at)
        .with_background_only(background_only);
    apply_process_birth_guard(session, ev)
}
