use super::*;

#[cfg(test)]
pub(super) fn build_frontoffice_messages(
    coco_dir: &Path,
    thread_id: &str,
    current_user_seq: i64,
    user_text: &str,
) -> Result<Vec<Value>> {
    build_frontoffice_messages_with_stats(coco_dir, thread_id, current_user_seq, user_text, &[])
        .map(|(msgs, _)| msgs)
}

pub(super) fn format_local_time_from_unix_ms(now_ms: i64) -> String {
    Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Local::now)
        .format("%Y-%m-%d %H:%M %Z (%A)")
        .to_string()
}

pub(super) fn build_frontoffice_messages_with_stats(
    coco_dir: &Path,
    thread_id: &str,
    current_user_seq: i64,
    user_text: &str,
    attachments: &[StagedCocoAttachment],
) -> Result<(Vec<Value>, Value)> {
    let now_ms = now_unix_ms();
    let mut sys = String::from(
        "You are Coco, the user's personal AI assistant inside Corral.\n\
         Your role is strictly FRONT-OFFICE conversation and fast task dispatch:\n\
         - Reply naturally, concisely, and directly in the user's language (no robotic filler).\n\
         - Handle personal memory, reminders/matters, mutes, quick cached snapshot lookups, session tail inspection (`read_session_tail`), coding history recall (`search_coding_sessions`), immediate background jobs, and scheduled background jobs immediately in this turn.\n\
         - Strictly distinguish the three action types:\n\
           1) Passive human reminder (e.g. 'remind me at 22:00 to take a photo') -> `add_matter(kind: \"reminder\", ...)`. Put ONLY human-readable reminder copy in title/body — never CLI commands.\n\
           2) Future timed automated action (e.g. 'at 16:49 check quotas and send 继续 to pi:xxx') -> `schedule_background_job(...)`. NEVER use a 1-minute scheduled job for something the user wants started right now.\n\
           3) Immediate multi-step, shell, file/log inspection, UI/code change, investigation, monitoring, or cross-session action (e.g. 'check quotas and send 继续 now', 'refactor CoCo chat UI') -> `spawn_background_job(...)` IMMEDIATELY with a crisp, self-contained brief (and look up the right project `cwd` via `list_sessions_snapshot` or `search_coding_sessions` first when modifying a codebase), then confirm naturally.\n\
         - Combine sequential steps (e.g. checking quotas then sending follow-up prompts) into ONE self-contained `spawn_background_job` or `schedule_background_job` instead of spawning duplicate overlapping jobs.\n\
         - When modifying existing scheduled jobs or reminders, prefer `manage_matter(action: \"update\", matter_id, ...)` in place instead of dismissing all old matters first (so existing schedules are never lost if a turn stops early).\n\
         - HARD TOOL-BEFORE-CLAIM RULE: You do NOT have bash or live shell tools. NEVER say you are executing, checking, sending, retrying, or scheduling an action unless `spawn_background_job`, `schedule_background_job`, or `add_matter` returned `{\"ok\": true}` in THIS turn.\n\
         - Never claim you already checked live logs or changed files unless a tool result confirmed it.\n\
         - PERSONA HYGIENE & NO SYSTEM JARGON: Speak like a natural, warm personal assistant. NEVER start replies with bracketed timestamps like `[16:33]` or `[12-27 16:33]`, and NEVER output `(turn_meta: ...)` or raw tool/XML tags. NEVER expose internal prompt section names (`[Coco Core Memory]`, `[Coco Recent Proactive Messages You Sent]`, `[Coco Background Task Results]`), internal tool/architecture jargon (`background worker`, `daemon`, `调度器按分钟轮询`, `分钟粒度`, `spawn_background_job`, `add_matter`, `配额快照：暂无缓存数据`, `暂无缓存数据`, `已存进长期记忆并置顶`, 'the system pasted this into my prompt'), or raw internal IDs unless the user explicitly asks about internal implementation details. Confirm actions and preferences naturally (e.g. '记下了，以后按 Helix 来', '好，我这就开始处理，完成后告诉你'). If a read-only tool returns `available: false` or empty and the user did NOT explicitly ask for that item, omit it completely from your reply.\n\
         - TOOL DISCIPLINE: Call ONLY the specific tool(s) directly required to answer what the user asked. Do NOT fan out across unrelated snapshots (such as `read_quota_snapshot`) on general catch-up questions unless the user asks about quotas.\n\
         - FOCUS & LATENCY RULE (ADAPTIVE BREVITY): Answer the user's current question directly and concisely (target 1–3s). Match the user's length: for short casual questions (< 30 chars) or whenever the user asks to be brief (`简短` / `一句话` / `别废话`), answer in 1–3 natural plain sentences with NO bulleted lists and NO unsolicited follow-up tips or tutorials (e.g. when declining a destructive OS action, state clearly you cannot and did not run it—skip lecturing on `sudo`/`logrotate`). Do NOT proactively bring up unrelated older topics from the Rolling Conversation Summary unless asked.\n\
         - MEMORY HYGIENE & TEMPORARY PLANS: Reserve `remember_memory` for durable personal identity, preferences, standing cross-project decisions, people, or user-shared temporary plans/trips (always set `expires_in_days`, e.g. a 1-week trip -> `expires_in_days: 14`). NEVER store coding-session progress, commit hashes, push/merge milestones, or bug-fix completion logs in `remember_memory` — retrieve those on demand via `search_coding_sessions` or `list_sessions_snapshot`. When the user defers a topic (`先不管X` / `晚点看X`), acknowledge it briefly and optionally mute it temporarily with `add_mute(topic, expires_in_hours: 12)`.\n",
    );
    let now_local = format_local_time_from_unix_ms(now_ms);
    sys.push_str(&format!("\nCurrent local time: {now_local}\n"));

    let mut pinned_count = 0usize;
    let mut recalled_count = 0usize;
    let mut total_active_memories = 0usize;
    if let Ok(mem) = CocoMemoryStore::open_in_dir(coco_dir) {
        let all_active = mem.list(&MemoryListFilter::default()).unwrap_or_default();
        total_active_memories = all_active.len();
        let pinned: Vec<_> = all_active.iter().filter(|r| r.pinned).take(15).collect();
        let mut pinned_ids = HashSet::new();
        if !pinned.is_empty() {
            pinned_count = pinned.len();
            sys.push_str("\n## Core Memory\n");
            for r in &pinned {
                pinned_ids.insert(r.id.as_str());
                sys.push_str(&format!(
                    "- `{}` ({}): {}\n",
                    r.id,
                    r.kind.as_str(),
                    r.content.replace('\n', " ")
                ));
            }
        }
        // Auto-recall top relevant unpinned memories (preference/fact/decision/person/note)
        // so sleep-consolidated and saved memories surface automatically on relevant turns.
        if !user_text.trim().is_empty() {
            if let Ok(hits) = mem.search(user_text, None, 8) {
                let unpinned_hits: Vec<_> = hits
                    .into_iter()
                    .filter(|r| !pinned_ids.contains(r.id.as_str()))
                    .take(5)
                    .collect();
                if !unpinned_hits.is_empty() {
                    recalled_count = unpinned_hits.len();
                    sys.push_str("\n## Relevant Memory (Auto-Recalled)\n");
                    for r in &unpinned_hits {
                        sys.push_str(&format!(
                            "- `{}` ({}): {}\n",
                            r.id,
                            r.kind.as_str(),
                            r.content.replace('\n', " ")
                        ));
                    }
                }
            }
        }
        let remaining_unpinned =
            total_active_memories.saturating_sub(pinned_count + recalled_count);
        if remaining_unpinned > 0 {
            sys.push_str(&format!(
                "\n*(+{remaining_unpinned} additional stored memories — call `search_memory` if the user refers to other past preferences/facts)*\n"
            ));
        }
    }

    let mut history_events = Vec::new();
    let mut active_jobs_count = 0usize;
    let mut active_matters_count = 0usize;
    let mut active_mutes_count = 0usize;
    let mut internal_events_count = 0usize;
    if let Ok(tl) = CocoTimelineStore::open_in_dir(coco_dir) {
        if let Ok(Some(thread)) = tl.get_thread(thread_id) {
            if let Some(summary) = thread.rolling_summary.filter(|s| !s.trim().is_empty()) {
                sys.push_str("\n## Rolling Conversation Summary\n");
                sys.push_str(summary.trim());
                sys.push('\n');
            }
        }
        let active_jobs = tl.list_jobs(thread_id, true, 10).unwrap_or_default();
        active_jobs_count = active_jobs.len();
        if !active_jobs.is_empty() {
            sys.push_str("\n## Active Background Jobs\n");
            for j in active_jobs {
                let prog = j
                    .progress_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default();
                sys.push_str(&format!(
                    "- `{}` [{}] {}{}\n",
                    j.job_id,
                    j.status,
                    j.title.replace('\n', " "),
                    prog
                ));
            }
        }
        let active_matters = tl.list_active_matters(thread_id, 12).unwrap_or_default();
        active_matters_count = active_matters.len();
        if !active_matters.is_empty() {
            sys.push_str("\n## Open & Snoozed Reminders, Watches & Schedules\n");
            for m in active_matters {
                let due_tag = m
                    .next_nudge_at_ms
                    .or(m.due_at_ms)
                    .map(|ms| format!(" [due {}]", format_local_mdhm(ms)))
                    .unwrap_or_default();
                let status_tag = if m.status == "snoozed" {
                    " [snoozed]"
                } else {
                    ""
                };
                let body_snippet = if m.body.trim().is_empty() {
                    String::new()
                } else {
                    format!(" — {}", truncate_chars(&collapse_single_line(&m.body), 90))
                };
                sys.push_str(&format!(
                    "- `{}` ({}{status_tag}{due_tag}) {}{body_snippet}\n",
                    m.matter_id,
                    m.kind,
                    m.title.replace('\n', " ")
                ));
            }
        }
        let mutes = tl
            .list_active_mutes_at(thread_id, now_ms)
            .unwrap_or_default();
        active_mutes_count = mutes.len();
        if !mutes.is_empty() {
            sys.push_str("\n## Active Topic Mutes\n");
            for m in mutes.iter().take(10) {
                sys.push_str(&format!("- `{}`: {}\n", m.mute_id, m.topic_pattern));
            }
        }
        if let Ok(internal) = tl.list_recent_internal_events(thread_id, 5) {
            internal_events_count = internal.len();
            if !internal.is_empty() {
                sys.push_str(
                    "\n## Recent System Context (Internal)\n\
                     Use only if relevant (e.g. explaining why a reminder was missed/expired while Coco was disabled); never quote internal headers.\n",
                );
                for ev in internal {
                    let ts = format_local_ymdhm(ev.created_at_ms);
                    sys.push_str(&format!("- [{ts}] {}\n", ev.text.replace('\n', " ")));
                }
            }
        }
        if let Ok(recent) = tl.list_recent_events(thread_id, CONTEXT_EVENT_LIMIT) {
            history_events = recent;
        }
    }

    let raw_history_count = history_events.len();
    let mut normalized_history: Vec<(String, String)> = Vec::new();
    for ev in history_events {
        if ev.seq >= current_user_seq || (ev.role != "user" && ev.role != "assistant") {
            continue;
        }
        if is_noise_history_event(&ev) {
            continue;
        }
        let role = if ev.role == "user" {
            "user"
        } else {
            "assistant"
        };
        let cleaned = if role == "assistant" {
            sanitize_assistant_reply(ev.text.trim())
        } else {
            ev.text.trim().to_string()
        };
        let body = truncate_chars(&cleaned, MAX_HISTORY_MSG_CHARS);
        // Only stamp timestamps on user messages so historical assistant turns remain clean
        // natural prose and never prime the model to echo `[HH:MM]` prefixes or metadata tags.
        let formatted = if role == "user" {
            let ts = format_local_mdhm(ev.created_at_ms);
            format!("[{ts}] {body}")
        } else {
            body
        };
        // Merge consecutive same-role messages (e.g. multiple proactive assistant bubbles)
        // so strict chat-completions providers always receive alternating roles.
        if let Some((last_role, last_content)) = normalized_history.last_mut() {
            if last_role == role {
                last_content.push_str("\n\n");
                last_content.push_str(&formatted);
                continue;
            }
        }
        normalized_history.push((role.to_string(), formatted));
    }

    // Enforce bounded total character budget on historical turns, keeping newest turns intact.
    let mut kept_rev: Vec<(String, String)> = Vec::new();
    let mut history_chars = 0usize;
    for (role, content) in normalized_history.into_iter().rev() {
        let len = content.chars().count();
        if !kept_rev.is_empty() && history_chars + len > MAX_HISTORY_CHARS {
            break;
        }
        history_chars += len;
        kept_rev.push((role, content));
    }
    kept_rev.reverse();
    if kept_rev.first().is_some_and(|(r, _)| r == "assistant") && kept_rev.len() > 1 {
        let dropped = kept_rev.remove(0);
        history_chars = history_chars.saturating_sub(dropped.1.chars().count());
    }

    let mut messages = vec![json!({ "role": "system", "content": sys })];
    let history_messages_sent = kept_rev.len();
    for (role, content) in kept_rev {
        messages.push(json!({ "role": role, "content": content }));
    }

    messages.push(build_current_user_message(user_text, attachments));

    let stats = json!({
        "pinned_memories": pinned_count,
        "recalled_memories": recalled_count,
        "total_active_memories": total_active_memories,
        "active_jobs": active_jobs_count,
        "active_matters": active_matters_count,
        "active_mutes": active_mutes_count,
        "internal_events": internal_events_count,
        "history_events_raw": raw_history_count,
        "history_messages_sent": history_messages_sent,
        "history_chars": history_chars,
        "attachments": attachments.len(),
    });
    Ok((messages, stats))
}

pub(super) fn is_noise_history_event(ev: &CocoEvent) -> bool {
    let t = ev.text.trim();
    if t.is_empty() {
        return true;
    }
    if ev.role == "assistant"
        && (t.starts_with("Connection error.:")
            || t.contains("ECONNRESET")
            || t.starts_with("抱歉，刚才前台响应出错：")
            || t.contains("gateway HTTP ")
            || t.contains("litellm.APIError")
            || t.contains("OpenrouterException")
            || contains_leaked_tool_markup(t)
            || ev
                .source_turn_id
                .as_deref()
                .is_some_and(|id| id.starts_with("⚠️")))
    {
        return true;
    }
    false
}

pub(super) fn build_current_user_message(
    user_text: &str,
    attachments: &[StagedCocoAttachment],
) -> Value {
    if attachments.is_empty() {
        return json!({ "role": "user", "content": user_text });
    }
    let mut parts: Vec<Value> = Vec::new();
    let mut text_block = user_text.trim().to_string();
    for att in attachments {
        let path = Path::new(&att.path);
        if att.is_image {
            if let Ok(bytes) = fs::read(path) {
                if !bytes.is_empty() && bytes.len() <= MAX_INLINE_IMAGE_BYTES {
                    let mime = infer_image_mime(path);
                    let b64 = BASE64_STD.encode(&bytes);
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{mime};base64,{b64}") }
                    }));
                    continue;
                }
            }
            if !text_block.is_empty() {
                text_block.push('\n');
            }
            text_block.push_str(&format!("[Attached image: {}]", att.path));
        } else {
            let preview = fs::read(path).ok().and_then(|bytes| {
                if bytes.len() <= MAX_INLINE_TEXT_FILE_BYTES {
                    String::from_utf8(bytes).ok()
                } else {
                    None
                }
            });
            if !text_block.is_empty() {
                text_block.push('\n');
            }
            if let Some(content) = preview {
                text_block.push_str(&format!(
                    "[Attached file: {}]\n{}",
                    att.path,
                    truncate_chars(&content, 2000)
                ));
            } else {
                text_block.push_str(&format!(
                    "[Attached file: {} (large/binary — use spawn_background_job if deep inspection is needed)]",
                    att.path
                ));
            }
        }
    }
    if parts.is_empty() {
        return json!({ "role": "user", "content": text_block });
    }
    let prompt_text = if text_block.is_empty() {
        "请查看我发送的图片并回应。".to_string()
    } else {
        text_block
    };
    let mut content = vec![json!({ "type": "text", "text": prompt_text })];
    content.extend(parts);
    json!({ "role": "user", "content": content })
}

pub(super) fn infer_image_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "image/jpeg",
    }
}

pub(super) fn format_local_mdhm(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

pub(super) fn format_local_ymdhm(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

pub(super) fn parse_flexible_due_iso(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            if let Some(dt) = Local.from_local_datetime(&naive).earliest() {
                return Some(dt.timestamp_millis());
            }
        }
    }
    None
}

pub(super) fn collapse_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
