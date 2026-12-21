//! Daemon-owned proactive tick for Coco:
//! - Ingests completed Coco assistant replies into `coco_events` (FTS5 episode recall, UC-14)
//! - Surfaces unnotified finished background sub-loop jobs (UC-2)
//! - Evaluates coding-session watches (strictly skipping Coco's own workspace, UC-16)
//! - Evaluates due reminders/commitments with mutes, quiet hours, and sleep coalescing (UC-17/18)
//! - Optional Tier-1 `budget-chat` digest polish with graceful Tier-0 fallback

use std::collections::HashMap;
use std::path::Path;

use corral_core::attention::AttentionRow;
use corral_core::coco_timeline::{
    CocoTimelineStore, NewCocoEvent, ProactiveCandidate, DEFAULT_THREAD_ID,
};
use corral_core::snapshot::SidebarSnapshot;

use crate::push::{LocalNotificationEvent, KIND_COCO_PROACTIVE};
use crate::titlegen;

const MAX_NOTIFICATION_BODY_BYTES: usize = 320;

/// Runs a single proactive pass against the default Coco workspace directory.
/// Errors are logged and swallowed so the host daemon tick never crashes.
pub fn run_coco_proactive_tick(
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
) -> Vec<LocalNotificationEvent> {
    let dir = corral_core::paths::coco_workspace_dir();
    run_coco_proactive_tick_in_dir(&dir, snapshot, attention_map, now_ms, true)
}

/// Runs a proactive pass inside `workspace_dir` (used by both the daemon and isolated tests).
pub fn run_coco_proactive_tick_in_dir(
    workspace_dir: &Path,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
    allow_tier1_llm: bool,
) -> Vec<LocalNotificationEvent> {
    let Ok(mut tl) = CocoTimelineStore::open_in_dir(workspace_dir) else {
        return Vec::new();
    };
    let mut events = Vec::new();

    // Step A: Ingest completed Coco assistant replies into canonical events for UC-14 recall.
    for sess in snapshot.sessions.values().flatten() {
        if !corral_core::paths::is_coco_workspace_cwd(&sess.cwd) {
            continue;
        }
        let reply = sess.last_agent_msg.trim();
        let completion = sess.completion_id.trim();
        if reply.is_empty() || completion.is_empty() {
            continue;
        }
        let key = sess.key();
        let _ = tl.append_event_at(
            NewCocoEvent {
                thread_id: DEFAULT_THREAD_ID,
                command_id: None,
                kind: "assistant_message",
                visibility: "user",
                role: "assistant",
                text: reply,
                payload_json: None,
                source_loop_id: Some(&key),
                source_job_id: None,
                source_turn_id: Some(completion),
                actor: "daemon-ingest",
            },
            now_ms,
        );
    }

    // Step B: Emit proactive push events for newly finished background sub-loop jobs (UC-2).
    if let Ok(jobs) = tl.list_unnotified_finished_jobs(DEFAULT_THREAD_ID, 20) {
        for job in jobs {
            let status_label = if job.status == "completed" {
                "已完成"
            } else {
                "执行失败"
            };
            let summary = job
                .result_summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("无输出");
            let body = truncate_utf8(
                &format!("{}（{}）：{}", job.title, status_label, summary),
                MAX_NOTIFICATION_BODY_BYTES,
            );
            let completion_id = format!("coco-job:{}:{}", job.job_id, job.status);
            let cand = ProactiveCandidate {
                source_kind: "job_finished".to_string(),
                source_id: job.job_id.clone(),
                dedupe_key: completion_id.clone(),
                title: "Coco".to_string(),
                body: body.clone(),
                session_key: None,
                matter_ids: Vec::new(),
                tier: 0,
                // `finish_job_at` already appends the visible `job_completed`/`job_failed`
                // event; log delivery in `coco_outreach_ledger` without adding a duplicate banner.
                decision: "job_notified".to_string(),
            };
            let _ = tl.record_outreach_and_event(DEFAULT_THREAD_ID, &cand, now_ms, "daemon");
            let _ = tl.mark_job_notified(&job.job_id, now_ms);
            events.push(LocalNotificationEvent {
                key: format!("coco:job:{}", job.job_id),
                title: "Coco".to_string(),
                runtime: "coco".to_string(),
                cwd: String::new(),
                body,
                kind: KIND_COCO_PROACTIVE.to_string(),
                completion_id,
                ts: now_ms as f64 / 1000.0,
            });
        }
    }

    // Step C: Evaluate session watches (UC-16) and due matters / sleep coalescing (UC-17/18).
    let quiet_hours = std::env::var("CORRAL_COCO_QUIET_HOURS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut candidates = Vec::new();
    if let Ok(watches) =
        tl.evaluate_session_watches_at(DEFAULT_THREAD_ID, snapshot, attention_map, now_ms, "daemon")
    {
        candidates.extend(watches);
    }
    if let Ok(due) =
        tl.evaluate_due_matters_at(DEFAULT_THREAD_ID, now_ms, quiet_hours.as_deref(), "daemon")
    {
        candidates.extend(due);
    }

    // Step D: Optional Tier-1 budget-chat polish for coalesced sleep digests only.
    let disable_llm = std::env::var("CORRAL_COCO_DISABLE_TIER1_LLM")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let gateway_cfg = if allow_tier1_llm && !disable_llm {
        titlegen::GatewayConfig::load()
    } else {
        None
    };

    for mut cand in candidates {
        if cand.source_kind == "sleep_digest" {
            if let Some(ref cfg) = gateway_cfg {
                let prompt = format!(
                    "Rewrite this short personal reminder summary into one warm, concise message (<= 140 chars, same language, preserve every item):\n{}",
                    cand.body
                );
                if let Some(polished) = titlegen::call_gateway_chat(cfg, &prompt, 5) {
                    let clean = polished.trim();
                    if !clean.is_empty() {
                        cand.body = clean.to_string();
                        cand.tier = 1;
                    }
                }
            }
        }
        let recorded = tl
            .record_outreach_and_event(DEFAULT_THREAD_ID, &cand, now_ms, "daemon")
            .ok()
            .flatten();
        if recorded.is_some() {
            events.push(LocalNotificationEvent {
                key: "coco:main".to_string(),
                title: cand.title,
                runtime: "coco".to_string(),
                cwd: cand.session_key.unwrap_or_default(),
                body: truncate_utf8(&cand.body, MAX_NOTIFICATION_BODY_BYTES),
                kind: KIND_COCO_PROACTIVE.to_string(),
                completion_id: cand.dedupe_key,
                ts: now_ms as f64 / 1000.0,
            });
        }
    }

    events
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use corral_core::coco_timeline::NewCocoMatter;
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "corral-coco-tick-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mk_session(
        id: &str,
        cwd: &str,
        status_tag: &str,
        reply: &str,
        cmp: &str,
    ) -> corral_core::snapshot::SnapshotSession {
        corral_core::snapshot::SnapshotSession {
            source: "pi".to_string(),
            id: id.to_string(),
            short_id: id.to_string(),
            keepalive_name: None,
            path: format!("/tmp/{id}.jsonl"),
            cwd: cwd.to_string(),
            cwd_display: "proj".to_string(),
            mtime: 30.0,
            display_time: "00:00".to_string(),
            time_source: "event".to_string(),
            event_time: Some(30.0),
            file_mtime: 30.0,
            size_bytes: 100,
            size_kb: 0.1,
            native_title: Some("Build check".to_string()),
            fallback_title: "Build check".to_string(),
            status_tag: status_tag.to_string(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: "hi".to_string(),
            last_user_msg: "hi".to_string(),
            last_agent_msg: reply.to_string(),
            last_msg_role: Some("assistant".to_string()),
            loop_count: None,
            viewed_at: None,
            completion_id: cmp.to_string(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        }
    }

    #[test]
    fn tick_ingests_replies_notifies_jobs_and_fires_matters_once() {
        let dir = temp_dir("all");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let job = tl
            .create_job_at(
                DEFAULT_THREAD_ID,
                "Audit links",
                "Check",
                Some("pi"),
                "/tmp",
                "coco",
                1000,
            )
            .unwrap();
        tl.finish_job_at(&job.job_id, "completed", "All green", "worker", 2000)
            .unwrap();
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "reminder",
                title: "Send standup note",
                body: "",
                due_at_ms: Some(5000),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                dedupe_key: None,
                actor: "coco",
            },
            1500,
        )
        .unwrap();
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "session_watch",
                title: "Watch release",
                body: "",
                due_at_ms: None,
                window_minutes: None,
                watch_session_key: Some("pi:build-1"),
                watch_cwd_contains: None,
                dedupe_key: None,
                actor: "coco",
            },
            1600,
        )
        .unwrap();

        let coco_cwd = corral_core::paths::coco_workspace_dir()
            .display()
            .to_string();
        let mut sessions = BTreeMap::new();
        sessions.insert(
            "pi".to_string(),
            vec![
                mk_session(
                    "coco-1",
                    &coco_cwd,
                    "✅已完成",
                    "东京新宿酒店方案已记录",
                    "cmp-coco-1",
                ),
                mk_session(
                    "build-1",
                    "/Users/dev/Codes/App",
                    "✅已完成",
                    "All tests pass",
                    "cmp-b1",
                ),
            ],
        );
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions,
        };

        let first = run_coco_proactive_tick_in_dir(&dir, &snap, &HashMap::new(), 10_000, false);
        assert_eq!(first.len(), 3);
        assert!(first.iter().all(|e| e.kind == KIND_COCO_PROACTIVE));
        assert!(first.iter().any(|e| e.cwd == "pi:build-1"));

        let second = run_coco_proactive_tick_in_dir(&dir, &snap, &HashMap::new(), 15_000, false);
        assert!(
            second.is_empty(),
            "second tick must not duplicate notifications"
        );

        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let recalled = tl.search_events(DEFAULT_THREAD_ID, "新宿酒店", 5).unwrap();
        assert_eq!(recalled.len(), 1);
        assert!(recalled[0].text.contains("东京新宿酒店方案"));

        let _ = fs::remove_dir_all(&dir);
    }
}
