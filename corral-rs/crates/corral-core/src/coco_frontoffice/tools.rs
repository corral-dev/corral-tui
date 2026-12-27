use super::messages::{collapse_single_line, parse_flexible_due_iso, truncate_chars};
use super::snapshots::{
    read_cached_quota_snapshot, read_cached_sessions_snapshot, read_session_tail_snapshot,
    search_coding_sessions_recall,
};
use super::*;

pub(super) fn frontoffice_tools_schema() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "remember_memory",
                "description": "Save or update a durable personal identity, preference, standing decision, person, or temporary plan (with expires_in_days). NEVER save coding-session changelogs, commit hashes, or fix/build completion statuses — those live in Git and search_coding_sessions. Non-profile items are auto-recalled without pinning.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Stable dotted key, e.g. user.name or pref.reply_style" },
                        "kind": { "type": "string", "enum": ["profile", "preference", "fact", "decision", "person", "note"] },
                        "content": { "type": "string" },
                        "pinned": { "type": "boolean", "description": "Only honored for kind=profile or updating an already-pinned record; omit for ordinary preferences/facts." },
                        "expires_in_days": { "type": "integer", "description": "Optional TTL in days for temporary facts/notes (1..365)" }
                    },
                    "required": ["id", "kind", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "forget_memory",
                "description": "Soft-delete a stored memory by id.",
                "parameters": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_memory",
                "description": "Search stored personal memories.",
                "parameters": {
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "recall_history",
                "description": "Search past Coco conversation events.",
                "parameters": {
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_sessions_snapshot",
                "description": "Read cached coding sessions snapshot instantly (<15ms, no shell scan).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "runtime": { "type": "string" },
                        "status": { "type": "string", "description": "Optional: working, waiting, unread, aborted, live" },
                        "query": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_quota_snapshot",
                "description": "Read cached AI provider quota snapshot (<5ms). Call ONLY when the user explicitly asks about AI quota, limits, or usage—never call for generic catch-up checks.",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_session_tail",
                "description": "Read the latest messages and error/tool snippets of a specific coding session (<30ms, read-only).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "session_key": { "type": "string", "description": "Session key like pi:abc123 or antigravity:uuid" },
                        "limit": { "type": "integer", "description": "Number of tail messages (1..12, default 6)" }
                    },
                    "required": ["session_key"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_coding_sessions",
                "description": "Search across past coding sessions (hybrid FTS + semantic recall, <50ms, read-only) for commits, bugs, or decisions.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "runtime": { "type": "string" },
                        "project": { "type": "string" },
                        "limit": { "type": "integer", "description": "Max hits (1..10, default 5)" }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "add_matter",
                "description": "Create a passive human reminder, commitment, or session watch. NEVER use this for automated coding/execution tasks — use `spawn_background_job` for immediate tasks or `schedule_background_job` for future timed tasks.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["reminder", "commitment", "session_watch"] },
                        "title": { "type": "string", "description": "Timeless short action title (NO relative words like 今天/明天/今晚/下周五/10点; time goes in in_minutes/due_at_iso)" },
                        "body": { "type": "string", "description": "Optional extra details NOT already in title (leave empty if title is complete; never repeat relative dates/times)" },
                        "in_minutes": { "type": "integer", "description": "Relative delay in minutes from now" },
                        "due_at_iso": { "type": "string", "description": "Optional ISO-8601 timestamp" },
                        "watch_session_key": { "type": "string" },
                        "watch_cwd_match": { "type": "string" }
                    },
                    "required": ["kind", "title"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "schedule_background_job",
                "description": "Schedule an automated background worker task to execute automatically at a future time (never use a passive reminder for actions you must execute later).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "Short human-readable task title" },
                        "prompt": { "type": "string", "description": "Complete self-contained instructions for the background worker to execute when due" },
                        "in_minutes": { "type": "integer", "description": "Relative delay in minutes from now" },
                        "due_at_iso": { "type": "string", "description": "ISO-8601 timestamp when the worker should start" },
                        "cwd": { "type": "string", "description": "Optional working directory" },
                        "runtime": { "type": "string", "description": "Optional runtime preference: pi, claude, codex, opencode" }
                    },
                    "required": ["title", "prompt"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "manage_matter",
                "description": "List, update in place, snooze, complete, or dismiss reminders/watches/scheduled jobs.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "update", "snooze", "done", "dismiss"] },
                        "matter_id": { "type": "string" },
                        "title": { "type": "string", "description": "Updated title (for action=update)" },
                        "body": { "type": "string", "description": "Updated body / worker prompt (for action=update)" },
                        "due_at_local": { "type": "string", "description": "Updated local due time like '2026-12-27 02:30' (for action=update)" },
                        "in_minutes": { "type": "integer", "description": "Relative minutes from now (for action=snooze or action=update)" }
                    },
                    "required": ["action"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "add_mute",
                "description": "Mute proactive notifications matching a topic.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "topic": { "type": "string" },
                        "reason": { "type": "string" },
                        "expires_in_hours": { "type": "integer", "description": "Optional mute duration in hours (1..720) for temporary deferrals like 'later' or 'skip for now'; omit for permanent mute." }
                    },
                    "required": ["topic"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "spawn_background_job",
                "description": "Dispatch ANY slow, multi-step, shell, coding, investigation, or monitoring task to an async background worker and return immediately.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "Short human-readable task title" },
                        "prompt": { "type": "string", "description": "Complete self-contained instructions for the background worker" },
                        "cwd": { "type": "string", "description": "Optional working directory" },
                        "runtime": { "type": "string", "description": "Optional runtime preference: pi, claude, codex, opencode" }
                    },
                    "required": ["title", "prompt"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_background_jobs",
                "description": "List active or recent background jobs.",
                "parameters": {
                    "type": "object",
                    "properties": { "active_only": { "type": "boolean" } }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "cancel_background_job",
                "description": "Cancel a queued or running background job.",
                "parameters": {
                    "type": "object",
                    "properties": { "job_id": { "type": "string" } },
                    "required": ["job_id"]
                }
            }
        }),
    ]
}

/// Always exposes the full stable front-office tool set so natural-language action requests
/// never suffer keyword-pruning false negatives (which previously hid `spawn_background_job`
/// and forced 1-minute `add_matter(kind="scheduled_job")` workarounds) and provider prefix
/// KV caching stays warm across turns.
pub(super) fn select_frontoffice_tools(
    _user_text: &str,
    _recent_user_texts: &[&str],
    _active_jobs_count: usize,
) -> Vec<Value> {
    frontoffice_tools_schema()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_frontoffice_tool<S>(
    coco_dir: &Path,
    thread_id: &str,
    name: &str,
    args: &Value,
    actor: &str,
    spawn_job: &mut S,
    spawned_job_ids: &mut Vec<String>,
    spawned_job_keys: &mut HashMap<(String, String), String>,
) -> String
where
    S: FnMut(&str) -> Result<()>,
{
    let result: Result<Value> = (|| match name {
        "remember_memory" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("").trim();
            let kind_str = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("note")
                .trim();
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let kind = crate::coco_memory::MemoryKind::parse(kind_str)
                .ok()
                .unwrap_or(crate::coco_memory::MemoryKind::Note);
            let requested_pinned = args.get("pinned").and_then(Value::as_bool);
            let expires_at = args
                .get("expires_in_days")
                .and_then(Value::as_i64)
                .filter(|&d| d > 0)
                .map(|d| now_unix_ms() + d.clamp(1, 365) * 86_400_000);
            let mut store = CocoMemoryStore::open_in_dir(coco_dir)?;
            let existing_pinned = (!id.is_empty())
                .then(|| store.get(id, false).ok().flatten())
                .flatten()
                .is_some_and(|r| r.pinned);
            // Align with sleep consolidation: prevent ordinary preferences/facts from crowding
            // out the 15-slot Core Memory budget unless updating an already-pinned record.
            let allow_pin =
                matches!(kind, crate::coco_memory::MemoryKind::Profile) || existing_pinned;
            let pinned = if allow_pin {
                requested_pinned.unwrap_or(
                    matches!(kind, crate::coco_memory::MemoryKind::Profile) || existing_pinned,
                )
            } else {
                false
            };
            let rec = store.upsert(MemoryUpsert {
                id: (!id.is_empty()).then(|| id.to_string()),
                kind,
                pinned: Some(pinned),
                content: content.to_string(),
                tags: Vec::new(),
                source: actor.to_string(),
                actor: "coco-frontoffice".to_string(),
                expected_revision: None,
                expires_at,
            })?;
            Ok(
                json!({ "ok": true, "id": rec.id, "pinned": rec.pinned, "expires_at": rec.expires_at }),
            )
        }
        "forget_memory" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("").trim();
            let mut store = CocoMemoryStore::open_in_dir(coco_dir)?;
            let deleted = store.delete(id, actor)?;
            Ok(json!({ "ok": deleted, "id": id }))
        }
        "search_memory" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let store = CocoMemoryStore::open_in_dir(coco_dir)?;
            let hits = store.search(query, None, 10)?;
            let items: Vec<Value> = hits
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.id,
                        "kind": r.kind.as_str(),
                        "pinned": r.pinned,
                        "content": r.content,
                    })
                })
                .collect();
            Ok(json!({ "count": items.len(), "items": items }))
        }
        "recall_history" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let hits = tl.search_events(thread_id, query, 10)?;
            let items: Vec<Value> = hits
                .into_iter()
                .map(|ev| {
                    json!({
                        "seq": ev.seq,
                        "role": ev.role,
                        "kind": ev.kind,
                        "text": truncate_chars(&ev.text, 240),
                        "created_at_ms": ev.created_at_ms,
                    })
                })
                .collect();
            Ok(json!({ "count": items.len(), "items": items }))
        }
        "list_sessions_snapshot" => Ok(read_cached_sessions_snapshot(args)),
        "read_quota_snapshot" => Ok(read_cached_quota_snapshot()),
        "read_session_tail" => Ok(read_session_tail_snapshot(args)),
        "search_coding_sessions" => Ok(search_coding_sessions_recall(args)),
        "add_matter" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("reminder");
            if kind == "scheduled_job" {
                return Ok(json!({
                    "ok": false,
                    "error": "Use `spawn_background_job` for immediate tasks or `schedule_background_job` for future timed tasks; `add_matter` is only for reminder/commitment/session_watch."
                }));
            }
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let body = args.get("body").and_then(Value::as_str).unwrap_or("");
            let due_at_ms = if let Some(mins) = args.get("in_minutes").and_then(Value::as_i64) {
                Some(now_unix_ms() + mins.max(1) * 60_000)
            } else if let Some(iso) = args.get("due_at_iso").and_then(Value::as_str) {
                parse_flexible_due_iso(iso)
            } else {
                None
            };
            let watch_key = args.get("watch_session_key").and_then(Value::as_str);
            let watch_cwd = args.get("watch_cwd_match").and_then(Value::as_str);
            let action_cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let action_runtime = args
                .get("runtime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let matter = tl.add_matter(NewCocoMatter {
                thread_id,
                kind,
                title,
                body,
                due_at_ms,
                window_minutes: None,
                watch_session_key: watch_key,
                watch_cwd_contains: watch_cwd,
                action_cwd,
                action_runtime,
                dedupe_key: None,
                actor,
            })?;
            Ok(json!({
                "ok": true,
                "matter_id": matter.matter_id,
                "kind": matter.kind,
                "title": matter.title,
                "due_at_ms": matter.due_at_ms,
            }))
        }
        "schedule_background_job" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if prompt.is_empty() {
                return Ok(json!({ "ok": false, "error": "prompt is required" }));
            }
            let due_at_ms = parse_due_ms_from_args(args);
            let Some(due_ms) = due_at_ms else {
                return Ok(json!({ "ok": false, "error": "in_minutes or due_at_iso is required" }));
            };
            let action_cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let action_runtime = args
                .get("runtime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let matter = tl.add_matter(NewCocoMatter {
                thread_id,
                kind: "scheduled_job",
                title,
                body: prompt,
                due_at_ms: Some(due_ms),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd,
                action_runtime,
                dedupe_key: None,
                actor,
            })?;
            crate::attention::notify_daemon_wake();
            Ok(json!({
                "ok": true,
                "matter_id": matter.matter_id,
                "kind": matter.kind,
                "title": matter.title,
                "due_at_ms": matter.due_at_ms,
            }))
        }
        "manage_matter" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            let matter_id = args
                .get("matter_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            match action {
                "list" => {
                    let list = tl.list_active_matters(thread_id, 20)?;
                    Ok(json!({ "count": list.len(), "matters": list }))
                }
                "update" => {
                    let title = args.get("title").and_then(Value::as_str);
                    let body = args.get("body").and_then(Value::as_str);
                    let due_ms = parse_due_ms_from_args(args);
                    let m = tl.update_matter(matter_id, title, body, due_ms, actor)?;
                    crate::attention::notify_daemon_wake();
                    Ok(json!({ "ok": m.is_some(), "matter": m }))
                }
                "snooze" => {
                    let mins = args
                        .get("in_minutes")
                        .and_then(Value::as_i64)
                        .unwrap_or(30)
                        .max(1);
                    let until = now_unix_ms() + mins * 60_000;
                    let m = tl.snooze_matter(matter_id, until, actor)?;
                    Ok(json!({ "ok": m.is_some(), "matter": m }))
                }
                "done" => {
                    let m = tl.complete_matter(matter_id, "done", None, actor)?;
                    Ok(json!({ "ok": m.is_some(), "matter": m }))
                }
                "dismiss" => {
                    let m = tl.complete_matter(matter_id, "dismissed", None, actor)?;
                    Ok(json!({ "ok": m.is_some(), "matter": m }))
                }
                other => Ok(json!({ "ok": false, "error": format!("unknown action: {other}") })),
            }
        }
        "add_mute" => {
            let topic = args
                .get("topic")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let reason = args.get("reason").and_then(Value::as_str);
            let expires_at_ms = args
                .get("expires_in_hours")
                .and_then(Value::as_i64)
                .filter(|&h| h > 0)
                .map(|h| now_unix_ms() + h.clamp(1, 720) * 3_600_000);
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let mute = tl.add_mute(thread_id, topic, reason, expires_at_ms, actor)?;
            Ok(json!({
                "ok": true,
                "mute_id": mute.mute_id,
                "topic": mute.topic_pattern,
                "expires_at_ms": mute.expires_at_ms,
            }))
        }
        "spawn_background_job" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Background task")
                .trim();
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if prompt.is_empty() {
                return Ok(json!({ "ok": false, "error": "prompt is required" }));
            }
            let dedupe_key = (
                collapse_single_line(title).to_ascii_lowercase(),
                collapse_single_line(prompt).to_ascii_lowercase(),
            );
            if let Some(existing_id) = spawned_job_keys.get(&dedupe_key) {
                return Ok(json!({
                    "ok": true,
                    "job_id": existing_id,
                    "title": title,
                    "status": "queued",
                    "deduplicated": true,
                }));
            }
            let runtime = args
                .get("runtime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| coco_dir.display().to_string());
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let job = tl.create_job(thread_id, title, prompt, runtime, &cwd, actor)?;
            if let Err(err) = spawn_job(&job.job_id) {
                let _ = tl.finish_job(
                    &job.job_id,
                    "failed",
                    &format!("Failed to launch worker: {err}"),
                    "coco-frontoffice",
                );
                return Ok(json!({ "ok": false, "error": err.to_string() }));
            }
            spawned_job_ids.push(job.job_id.clone());
            spawned_job_keys.insert(dedupe_key, job.job_id.clone());
            crate::attention::notify_daemon_wake();
            Ok(json!({
                "ok": true,
                "job_id": job.job_id,
                "title": job.title,
                "status": job.status,
            }))
        }
        "list_background_jobs" => {
            let active_only = args
                .get("active_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let jobs = tl.list_jobs(thread_id, active_only, 20)?;
            Ok(json!({ "count": jobs.len(), "jobs": jobs }))
        }
        "cancel_background_job" => {
            let job_id = args
                .get("job_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let updated = cancel_coco_job(coco_dir, job_id, "Canceled via Coco.", actor)?;
            Ok(json!({ "ok": updated.is_some(), "job_id": job_id }))
        }
        other => Ok(json!({ "ok": false, "error": format!("unknown tool: {other}") })),
    })();

    match result {
        Ok(v) => v.to_string(),
        Err(e) => json!({ "ok": false, "error": e.to_string() }).to_string(),
    }
}

pub(super) fn parse_due_ms_from_args(args: &Value) -> Option<i64> {
    if let Some(mins) = args.get("in_minutes").and_then(Value::as_i64) {
        return Some(now_unix_ms() + mins.max(1) * 60_000);
    }
    args.get("due_at_iso")
        .or_else(|| args.get("due_at_local"))
        .and_then(Value::as_str)
        .and_then(parse_flexible_due_iso)
}
