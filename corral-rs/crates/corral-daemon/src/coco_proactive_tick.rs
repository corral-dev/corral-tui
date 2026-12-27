//! Daemon-owned proactive tick for Coco:
//! - Ingests completed Coco assistant replies into `coco_events` (FTS5 episode recall, UC-14)
//! - Surfaces unnotified finished background sub-loop jobs (UC-2)
//! - Evaluates coding-session watches (strictly skipping Coco's own workspace, UC-16)
//! - Evaluates due reminders/commitments with mutes, quiet hours, and sleep coalescing (UC-17/18)
//! - Optional Tier-1 `budget-chat` digest polish with graceful Tier-0 fallback
//! - Autonomous Tier-1 silent heartbeat triage (`HEARTBEAT_OK` default, replan-before-send)
//! - Tier-2 read-only evidence verification (`verify` escalation, max depth 1)
//! - Idle-window sleep-time consolidation (`coco_sleep_consolidation`)

use std::collections::HashMap;
use std::path::Path;

use chrono::{Local, TimeZone};
use corral_core::attention::AttentionRow;
use corral_core::coco_memory::{CocoMemoryStore, MemoryListFilter};
use corral_core::coco_timeline::{
    AutonomousGateStatus, AutonomousPolicyConfig, CocoTimelineStore, NewCocoEvent,
    ProactiveCandidate, SleepConsolidationConfig, DEFAULT_THREAD_ID,
};
use corral_core::snapshot::SidebarSnapshot;
use serde::Deserialize;

use crate::push::{LocalNotificationEvent, KIND_COCO_PROACTIVE};

const MAX_NOTIFICATION_BODY_BYTES: usize = 320;
const AUTONOMOUS_TOPIC_DEDUPE_MS: i64 = 12 * 3_600_000;
const AUTONOMOUS_DEDUPE_BUCKET_MS: i64 = 12 * 3_600_000;

/// Runs a single proactive pass against the default Coco workspace directory.
/// Immediately returns empty when Coco is disabled in Settings (`coco.json`).
/// Errors are logged and swallowed so the host daemon tick never crashes.
pub fn run_coco_proactive_tick(
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
) -> Vec<LocalNotificationEvent> {
    if !corral_core::coco_frontoffice::coco_enabled() {
        return Vec::new();
    }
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
    let disable_llm = std::env::var("CORRAL_COCO_DISABLE_TIER1_LLM")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let disable_autonomous = std::env::var("CORRAL_COCO_DISABLE_AUTONOMOUS")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let cfg = AutonomousPolicyConfig::from_env();
    let llm_ready =
        allow_tier1_llm && !disable_llm && corral_core::llm_gateway::coco_llm_available();
    let explicit_quiet_hours = std::env::var("CORRAL_COCO_QUIET_HOURS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty() && !s.eq_ignore_ascii_case("off") && !s.eq_ignore_ascii_case("none")
        });
    let allow_auto = llm_ready && !disable_autonomous;
    let disable_sleep = std::env::var("CORRAL_COCO_DISABLE_SLEEP_CONSOLIDATION")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let run_sleep = allow_auto && !disable_sleep;

    run_coco_proactive_tick_inner(
        workspace_dir,
        snapshot,
        attention_map,
        now_ms,
        explicit_quiet_hours.as_deref(),
        llm_ready,
        allow_auto,
        run_sleep,
        &cfg,
        |prompt| {
            if !llm_ready {
                return None;
            }
            corral_core::llm_gateway::call_coco_chat_with_budget(prompt, 2048, 20).ok()
        },
        corral_core::coco_frontoffice::spawn_detached_coco_worker,
    )
}

/// Runs a proactive pass with an injectable Tier-1/Tier-2 autonomous heartbeat triage function
/// (used by deterministic unit tests and CLI manual ticks).
#[allow(clippy::too_many_arguments)]
pub fn run_coco_proactive_tick_with_triage<F>(
    workspace_dir: &Path,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
    allow_tier1_llm: bool,
    cfg: &AutonomousPolicyConfig,
    triage_fn: F,
) -> Vec<LocalNotificationEvent>
where
    F: FnMut(&str) -> Option<String>,
{
    run_coco_proactive_tick_inner(
        workspace_dir,
        snapshot,
        attention_map,
        now_ms,
        None,
        false,
        allow_tier1_llm,
        false,
        cfg,
        triage_fn,
        |_job_id| Ok(()),
    )
}

/// Runs a proactive pass with injectable triage AND scheduled-job worker spawner (for tests).
#[allow(clippy::too_many_arguments)]
pub fn run_coco_proactive_tick_with_handlers<F, S>(
    workspace_dir: &Path,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
    allow_tier1_llm: bool,
    cfg: &AutonomousPolicyConfig,
    triage_fn: F,
    spawn_fn: S,
) -> Vec<LocalNotificationEvent>
where
    F: FnMut(&str) -> Option<String>,
    S: FnMut(&str) -> anyhow::Result<()>,
{
    run_coco_proactive_tick_inner(
        workspace_dir,
        snapshot,
        attention_map,
        now_ms,
        None,
        false,
        allow_tier1_llm,
        false,
        cfg,
        triage_fn,
        spawn_fn,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_coco_proactive_tick_inner<F, S>(
    workspace_dir: &Path,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
    explicit_quiet_hours: Option<&str>,
    allow_sleep_digest_polish: bool,
    allow_autonomous_triage: bool,
    run_sleep_consolidation: bool,
    cfg: &AutonomousPolicyConfig,
    mut triage_fn: F,
    mut spawn_job_fn: S,
) -> Vec<LocalNotificationEvent>
where
    F: FnMut(&str) -> Option<String>,
    S: FnMut(&str) -> anyhow::Result<()>,
{
    let Ok(mut tl) = CocoTimelineStore::open_in_dir(workspace_dir) else {
        return Vec::new();
    };
    let mut events = Vec::new();

    // Step A: Ingest completed legacy foreground Coco assistant replies into canonical events.
    // Skip detached workers in front-office mode (job_finished already reports their output),
    // skip transient/aborted/in-progress turns, and load full assistant text rather than the
    // truncated sidebar preview `last_agent_msg`.
    let frontoffice_on = corral_core::coco_frontoffice::frontoffice_available();
    let active_loop_key = tl
        .active_loop(DEFAULT_THREAD_ID)
        .ok()
        .flatten()
        .and_then(|l| l.session_key);
    for sess in snapshot.sessions.values().flatten() {
        if !corral_core::paths::is_coco_workspace_cwd(&sess.cwd) {
            continue;
        }
        let key = sess.key();
        if frontoffice_on
            && active_loop_key
                .as_deref()
                .is_none_or(|ak| !ak.eq_ignore_ascii_case(&key))
        {
            continue;
        }
        let completion = sess.completion_id.trim();
        if completion.is_empty() {
            continue;
        }
        let att_phase = attention_map
            .get(&key)
            .map(|r| r.phase.as_str())
            .unwrap_or("none");
        if is_transient_or_incomplete_turn(sess, att_phase) {
            continue;
        }
        let full_reply = load_full_assistant_reply(sess);
        let reply = full_reply.trim();
        if reply.is_empty() {
            continue;
        }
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

    // Step B0: Reap crashed or stuck background worker jobs before notifying completions.
    let _ = tl.reap_stale_jobs_at(DEFAULT_THREAD_ID, now_ms, "daemon-reap");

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
    let mut candidates = Vec::new();
    if let Ok(watches) =
        tl.evaluate_session_watches_at(DEFAULT_THREAD_ID, snapshot, attention_map, now_ms, "daemon")
    {
        candidates.extend(watches);
    }
    if let Ok(due) =
        tl.evaluate_due_matters_at(DEFAULT_THREAD_ID, now_ms, explicit_quiet_hours, "daemon")
    {
        candidates.extend(due);
    }

    // Step C2: Atomically claim and execute due `scheduled_job` matters in detached workers.
    // Never dump their prompt text into chat; Step B delivers the real outcome once finished.
    if let Ok(scheduled) = tl.claim_due_scheduled_jobs_at(DEFAULT_THREAD_ID, now_ms, "daemon") {
        for (_matter, job) in scheduled {
            if let Err(err) = spawn_job_fn(&job.job_id) {
                let _ = tl.finish_job_at(
                    &job.job_id,
                    "failed",
                    &format!("Failed to launch scheduled worker: {err}"),
                    "daemon",
                    now_ms,
                );
            }
        }
    }

    // Step D: Optional Tier-1 polish for coalesced sleep digests only.
    for mut cand in candidates {
        if cand.source_kind == "sleep_digest" && allow_sleep_digest_polish {
            let prompt = format!(
                "Rewrite this short personal reminder summary into one warm, concise message (<= 140 chars, same language, preserve every item):\n{}",
                cand.body
            );
            if let Ok(polished) =
                corral_core::llm_gateway::call_coco_chat_with_budget(&prompt, 512, 8)
            {
                let clean = polished.trim();
                if !clean.is_empty() {
                    cand.body = clean.to_string();
                    cand.tier = 1;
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

    // Step E: Autonomous Tier-1 silent heartbeat triage (`HEARTBEAT_OK` default) with
    // Tier-0 cost-benefit gate, optional Tier-2 read-only verification, and replan-before-send.
    if allow_autonomous_triage && events.is_empty() {
        if let Some(ev) = run_autonomous_heartbeat_triage(
            workspace_dir,
            &mut tl,
            snapshot,
            attention_map,
            now_ms,
            cfg,
            &mut triage_fn,
        ) {
            events.push(ev);
        }
    }

    // Step F: Idle-window sleep-time consolidation (off interactive path, zero LLM when no new events).
    if run_sleep_consolidation && events.is_empty() {
        let sleep_cfg = SleepConsolidationConfig::from_env();
        let _ = crate::coco_sleep_consolidation::run_sleep_consolidation_in_dir(
            workspace_dir,
            snapshot,
            now_ms,
            true,
            false,
            &sleep_cfg,
        );
    }

    events
}

#[derive(Debug, Deserialize)]
struct RawTriageResponse {
    action: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    topic_key: Option<String>,
    #[serde(default)]
    urgency: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    session_key: Option<String>,
    #[serde(default)]
    question: Option<String>,
}

enum TriageDecision {
    Silent {
        reason: String,
    },
    Verify {
        reason: String,
        topic_key: String,
        session_key: Option<String>,
        question: String,
    },
    Speak {
        topic_key: String,
        message: String,
        session_key: Option<String>,
    },
}

fn run_autonomous_heartbeat_triage<F>(
    workspace_dir: &Path,
    tl: &mut CocoTimelineStore,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
    cfg: &AutonomousPolicyConfig,
    triage_fn: &mut F,
) -> Option<LocalNotificationEvent>
where
    F: FnMut(&str) -> Option<String>,
{
    let gate = tl
        .evaluate_autonomous_gate_at(DEFAULT_THREAD_ID, snapshot, attention_map, now_ms, cfg)
        .ok()?;
    if !gate.should_invoke_tier1 {
        return None;
    }

    // Record evaluation BEFORE calling the LLM so transient timeouts cannot cause retry storms.
    let _ = tl.record_proactive_eval(DEFAULT_THREAD_ID, now_ms, &gate.signal_fp);

    let prompt = build_autonomous_triage_prompt(workspace_dir, tl, &gate, now_ms);
    let raw = triage_fn(&prompt)?;
    let fallback_topic = gate
        .signals
        .first()
        .map(|s| s.key.as_str())
        .unwrap_or(gate.signal_fp.as_str());

    match parse_triage_decision(&raw, fallback_topic) {
        TriageDecision::Silent { reason } => {
            let suppressed = ProactiveCandidate {
                source_kind: "autonomous_heartbeat".to_string(),
                source_id: gate.signal_fp.clone(),
                dedupe_key: format!("auto:silent:{}:{}", gate.signal_fp, now_ms / 60_000),
                title: "Coco".to_string(),
                body: truncate_utf8(&reason, MAX_NOTIFICATION_BODY_BYTES),
                session_key: None,
                matter_ids: Vec::new(),
                tier: 1,
                decision: "suppressed_silent".to_string(),
            };
            let _ =
                tl.record_outreach_and_event(DEFAULT_THREAD_ID, &suppressed, now_ms, "daemon-auto");
            None
        }
        TriageDecision::Speak {
            topic_key,
            message,
            session_key,
        } => commit_autonomous_speak(
            tl,
            snapshot,
            attention_map,
            now_ms,
            cfg,
            1,
            topic_key,
            message,
            session_key,
        ),
        TriageDecision::Verify {
            reason,
            topic_key,
            session_key,
            question,
        } => {
            let evidence = gather_tier2_evidence(
                workspace_dir,
                tl,
                snapshot,
                attention_map,
                session_key.as_deref(),
                &topic_key,
                &question,
                now_ms,
            );
            let tier2_prompt =
                build_tier2_verification_prompt(&question, &reason, &evidence, now_ms);
            let raw2 = triage_fn(&tier2_prompt)?;
            match parse_triage_decision(&raw2, &topic_key) {
                TriageDecision::Speak {
                    topic_key: t2_topic,
                    message,
                    session_key: t2_session,
                } => commit_autonomous_speak(
                    tl,
                    snapshot,
                    attention_map,
                    now_ms,
                    cfg,
                    2,
                    t2_topic,
                    message,
                    t2_session.or(session_key),
                ),
                TriageDecision::Silent { reason: s_reason } => {
                    let suppressed = ProactiveCandidate {
                        source_kind: "autonomous_heartbeat".to_string(),
                        source_id: topic_key.clone(),
                        dedupe_key: format!("auto:t2silent:{}:{}", topic_key, now_ms / 60_000),
                        title: "Coco".to_string(),
                        body: truncate_utf8(&s_reason, MAX_NOTIFICATION_BODY_BYTES),
                        session_key,
                        matter_ids: Vec::new(),
                        tier: 2,
                        decision: "suppressed_tier2_silent".to_string(),
                    };
                    let _ = tl.record_outreach_and_event(
                        DEFAULT_THREAD_ID,
                        &suppressed,
                        now_ms,
                        "daemon-auto-t2",
                    );
                    None
                }
                TriageDecision::Verify { .. } => {
                    // Max escalation depth is 1; nested verify requests settle silently.
                    let suppressed = ProactiveCandidate {
                        source_kind: "autonomous_heartbeat".to_string(),
                        source_id: topic_key.clone(),
                        dedupe_key: format!("auto:t2silent:{}:{}", topic_key, now_ms / 60_000),
                        title: "Coco".to_string(),
                        body: "tier2_no_decision".to_string(),
                        session_key,
                        matter_ids: Vec::new(),
                        tier: 2,
                        decision: "suppressed_tier2_silent".to_string(),
                    };
                    let _ = tl.record_outreach_and_event(
                        DEFAULT_THREAD_ID,
                        &suppressed,
                        now_ms,
                        "daemon-auto-t2",
                    );
                    None
                }
            }
        }
    }
}

/// Returns true when a snapshot session turn is transient/aborted or still running,
/// so `daemon-ingest` never pollutes `coco_events` with ECONNRESET errors or partial text.
fn is_transient_or_incomplete_turn(
    sess: &corral_core::snapshot::SnapshotSession,
    attention_phase: &str,
) -> bool {
    if sess.terminal_error_kind.is_some() {
        return true;
    }
    let completion = sess.completion_id.trim();
    if completion.starts_with("⚠️") {
        return true;
    }
    let tag = sess.status_tag.trim();
    if tag.contains("中断") || tag.eq_ignore_ascii_case("aborted") {
        return true;
    }
    sess.live && attention_phase.eq_ignore_ascii_case("working")
}

/// Loads the full text of the latest assistant message via `chat_projection`,
/// falling back to `sess.last_agent_msg` only when transcript loading fails.
fn load_full_assistant_reply(sess: &corral_core::snapshot::SnapshotSession) -> String {
    if !sess.path.trim().is_empty() {
        if let Some(conv) = corral_core::chat_projection::load_session_conversation(
            &sess.source,
            &sess.id,
            &sess.path,
            50,
        ) {
            if let Some(msg) = conv
                .messages
                .into_iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.text.trim().is_empty())
            {
                return msg.text;
            }
        }
    }
    sess.last_agent_msg.clone()
}

/// Shared replan-before-send verification and atomic commit helper for both Tier-1 and Tier-2 outreach.
#[allow(clippy::too_many_arguments)]
fn commit_autonomous_speak(
    tl: &mut CocoTimelineStore,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    now_ms: i64,
    cfg: &AutonomousPolicyConfig,
    tier: i64,
    topic_key: String,
    message: String,
    session_key: Option<String>,
) -> Option<LocalNotificationEvent> {
    let actor = if tier >= 2 {
        "daemon-auto-t2"
    } else {
        "daemon-auto"
    };
    // Deterministic guard: never break silence to narrate a healthy in-progress session.
    if let Some(ref sk) = session_key {
        let is_still_working = snapshot.sessions.values().flatten().any(|s| {
            s.key().eq_ignore_ascii_case(sk)
                && s.live
                && s.terminal_error_kind.is_none()
                && attention_map
                    .get(&s.key())
                    .is_some_and(|r| r.phase.eq_ignore_ascii_case("working"))
        });
        if is_still_working {
            let suppressed = ProactiveCandidate {
                source_kind: "autonomous_heartbeat".to_string(),
                source_id: topic_key.clone(),
                dedupe_key: format!("auto:working:{}:{}", topic_key, now_ms / 60_000),
                title: "Coco".to_string(),
                body: truncate_utf8(&message, MAX_NOTIFICATION_BODY_BYTES),
                session_key,
                matter_ids: Vec::new(),
                tier,
                decision: "suppressed_still_working".to_string(),
            };
            let _ = tl.record_outreach_and_event(DEFAULT_THREAD_ID, &suppressed, now_ms, actor);
            return None;
        }
    }
    if let Ok(Some(latest_user_ms)) = tl.latest_user_message_at_ms(DEFAULT_THREAD_ID) {
        if latest_user_ms > 0
            && (latest_user_ms >= now_ms || now_ms - latest_user_ms < cfg.active_chat_grace_ms)
        {
            let suppressed = ProactiveCandidate {
                source_kind: "autonomous_heartbeat".to_string(),
                source_id: topic_key.clone(),
                dedupe_key: format!("auto:active:{}:{}", topic_key, now_ms / 60_000),
                title: "Coco".to_string(),
                body: truncate_utf8(&message, MAX_NOTIFICATION_BODY_BYTES),
                session_key,
                matter_ids: Vec::new(),
                tier,
                decision: "suppressed_user_active".to_string(),
            };
            let _ = tl.record_outreach_and_event(DEFAULT_THREAD_ID, &suppressed, now_ms, actor);
            return None;
        }
    }

    let mute_probe = format!(
        "{topic_key} {message} {}",
        session_key.as_deref().unwrap_or("")
    );
    if tl
        .is_muted(DEFAULT_THREAD_ID, &mute_probe, now_ms)
        .unwrap_or(false)
    {
        let suppressed = ProactiveCandidate {
            source_kind: "autonomous_heartbeat".to_string(),
            source_id: topic_key.clone(),
            dedupe_key: format!("auto:mute:{}:{}", topic_key, now_ms / 60_000),
            title: "Coco".to_string(),
            body: truncate_utf8(&message, MAX_NOTIFICATION_BODY_BYTES),
            session_key,
            matter_ids: Vec::new(),
            tier,
            decision: "suppressed_mute".to_string(),
        };
        let _ = tl.record_outreach_and_event(DEFAULT_THREAD_ID, &suppressed, now_ms, actor);
        return None;
    }

    if tl
        .has_recent_outreach_topic(
            DEFAULT_THREAD_ID,
            &topic_key,
            now_ms - AUTONOMOUS_TOPIC_DEDUPE_MS,
        )
        .unwrap_or(false)
    {
        let suppressed = ProactiveCandidate {
            source_kind: "autonomous_heartbeat".to_string(),
            source_id: topic_key.clone(),
            dedupe_key: format!("auto:dedupe:{}:{}", topic_key, now_ms / 60_000),
            title: "Coco".to_string(),
            body: truncate_utf8(&message, MAX_NOTIFICATION_BODY_BYTES),
            session_key,
            matter_ids: Vec::new(),
            tier,
            decision: "suppressed_dedupe".to_string(),
        };
        let _ = tl.record_outreach_and_event(DEFAULT_THREAD_ID, &suppressed, now_ms, actor);
        return None;
    }

    let sent_24h = tl
        .count_autonomous_sent_since(DEFAULT_THREAD_ID, now_ms - 86_400_000)
        .unwrap_or(0);
    if cfg.daily_cap == 0 || sent_24h >= cfg.daily_cap {
        return None;
    }

    let bucket = now_ms.div_euclid(AUTONOMOUS_DEDUPE_BUCKET_MS);
    let body = truncate_utf8(message.trim(), MAX_NOTIFICATION_BODY_BYTES);
    let cand = ProactiveCandidate {
        source_kind: "autonomous_heartbeat".to_string(),
        source_id: topic_key.clone(),
        dedupe_key: format!("auto:{topic_key}:{bucket}"),
        title: "Coco".to_string(),
        body: body.clone(),
        session_key: session_key.clone(),
        matter_ids: Vec::new(),
        tier,
        decision: "sent".to_string(),
    };
    let ev = tl
        .record_outreach_and_event(DEFAULT_THREAD_ID, &cand, now_ms, actor)
        .ok()
        .flatten()?;
    let _ = tl.record_autonomous_sent(DEFAULT_THREAD_ID, now_ms, ev.seq);
    Some(LocalNotificationEvent {
        key: "coco:main".to_string(),
        title: cand.title,
        runtime: "coco".to_string(),
        cwd: session_key.unwrap_or_default(),
        body,
        kind: KIND_COCO_PROACTIVE.to_string(),
        completion_id: cand.dedupe_key,
        ts: now_ms as f64 / 1000.0,
    })
}

/// Gathers bounded, strictly read-only local evidence for Tier-2 verification.
#[allow(clippy::too_many_arguments)]
fn gather_tier2_evidence(
    workspace_dir: &Path,
    tl: &CocoTimelineStore,
    snapshot: &SidebarSnapshot,
    attention_map: &HashMap<String, AttentionRow>,
    session_key: Option<&str>,
    topic_key: &str,
    question: &str,
    now_ms: i64,
) -> String {
    let mut out = String::new();
    let mut query_terms: Vec<String> = Vec::new();
    if !topic_key.trim().is_empty() {
        query_terms.push(topic_key.trim().replace([':', '-', '_'], " "));
    }

    if let Some(sk) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
        let target = snapshot.sessions.values().flatten().find(|s| {
            !corral_core::paths::is_coco_workspace_cwd(&s.cwd) && s.key().eq_ignore_ascii_case(sk)
        });
        if let Some(sess) = target {
            let title = sess
                .native_title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(&sess.fallback_title);
            query_terms.push(title.to_string());
            query_terms.push(sess.cwd_display.clone());

            let att_phase = attention_map
                .get(&sess.key())
                .map(|r| r.phase.as_str())
                .unwrap_or("none");
            out.push_str(&format!(
                "[Target Session Evidence]\n- key={} | title={} | cwd={} | status={} | live={} | attention={} | viewed={} | error_kind={} | retryable={}\n",
                sess.key(),
                title,
                sess.cwd_display,
                sess.status_tag,
                sess.live,
                att_phase,
                sess.viewed_at.is_some(),
                sess.terminal_error_kind.as_deref().unwrap_or("none"),
                sess.terminal_error_retryable
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
            ));

            if let Some(conv) = corral_core::chat_projection::load_session_conversation(
                &sess.source,
                &sess.id,
                &sess.path,
                800,
            ) {
                let start = conv.messages.len().saturating_sub(6);
                out.push_str("Transcript Tail:\n");
                for msg in &conv.messages[start..] {
                    let snippet = truncate_utf8(&msg.text.replace('\n', " "), 360);
                    out.push_str(&format!("  - {}: {}\n", msg.role, snippet));
                    let notable_tools: Vec<_> = msg
                        .tools
                        .iter()
                        .filter(|t| t.status == "error" || !t.output.trim().is_empty())
                        .take(4)
                        .collect();
                    for tool in notable_tools {
                        let tout = truncate_utf8(&tool.output.replace('\n', " "), 220);
                        out.push_str(&format!(
                            "    * tool {} [{}]: {} | out={}\n",
                            tool.name,
                            tool.status,
                            truncate_utf8(&tool.summary.replace('\n', " "), 120),
                            tout
                        ));
                    }
                }
            } else {
                out.push_str(&format!(
                    "Transcript Tail unavailable; last_agent={}\n",
                    truncate_utf8(&sess.last_agent_msg.replace('\n', " "), 360)
                ));
            }

            // Sibling sessions in the same cwd help detect self-recovery or peer takeover.
            let target_key = sess.key();
            let target_mtime = sess.effective_mtime();
            let mut siblings: Vec<_> = snapshot
                .sessions
                .values()
                .flatten()
                .filter(|other| {
                    !corral_core::paths::is_coco_workspace_cwd(&other.cwd)
                        && other.superseded_by.is_none()
                        && !other.key().eq_ignore_ascii_case(&target_key)
                        && other.cwd == sess.cwd
                        && other.effective_mtime() >= target_mtime - 300.0
                })
                .collect();
            siblings.sort_by(|a, b| b.effective_mtime().total_cmp(&a.effective_mtime()));
            if !siblings.is_empty() {
                out.push_str("\n[Sibling Sessions In Same Project]\n");
                for sib in siblings.into_iter().take(4) {
                    let stitle = sib
                        .native_title
                        .as_deref()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or(&sib.fallback_title);
                    out.push_str(&format!(
                        "- key={} | title={} | status={} | live={} | last={}\n",
                        sib.key(),
                        stitle,
                        sib.status_tag,
                        sib.live,
                        truncate_utf8(&sib.last_agent_msg.replace('\n', " "), 180)
                    ));
                }
            }
        } else {
            out.push_str(&format!(
                "[Target Session Evidence]\n- session_key={sk} not found in live snapshot\n"
            ));
        }
    }

    let search_q = if !query_terms.is_empty() {
        truncate_utf8(&query_terms.join(" "), 80)
    } else {
        truncate_utf8(question, 80)
    };
    if !search_q.trim().is_empty() {
        if let Ok(Some(mem)) = CocoMemoryStore::open_read_only_in_dir(workspace_dir) {
            if let Ok(hits) = mem.search(&search_q, None, 5) {
                if !hits.is_empty() {
                    out.push_str("\n[Relevant Memory]\n");
                    for rec in hits {
                        out.push_str(&format!(
                            "- `{}` ({}): {}\n",
                            rec.id,
                            rec.kind.as_str(),
                            truncate_utf8(&rec.content.replace('\n', " "), 160)
                        ));
                    }
                }
            }
        }
        if let Ok(evs) = tl.search_events(DEFAULT_THREAD_ID, &search_q, 5) {
            if !evs.is_empty() {
                out.push_str("\n[Relevant Past Coco Messages]\n");
                for ev in evs {
                    out.push_str(&format!(
                        "- {}: {}\n",
                        ev.role,
                        truncate_utf8(&ev.text.replace('\n', " "), 160)
                    ));
                }
            }
        }
    }

    if let Ok(matters) = tl.list_matters(DEFAULT_THREAD_ID, None, 15) {
        let open: Vec<_> = matters
            .into_iter()
            .filter(|m| matches!(m.status.as_str(), "open" | "snoozed"))
            .take(5)
            .collect();
        if !open.is_empty() {
            out.push_str("\n[Open Matters]\n");
            for m in open {
                out.push_str(&format!(
                    "- [{}] {}: {}\n",
                    m.kind,
                    m.title,
                    truncate_utf8(&m.body.replace('\n', " "), 120)
                ));
            }
        }
    }

    let _ = now_ms;
    out
}

fn build_tier2_verification_prompt(
    question: &str,
    reason: &str,
    evidence: &str,
    now_ms: i64,
) -> String {
    let time_label = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| now_ms.to_string());
    format!(
        "You are Coco completing a read-only Tier-2 evidence verification before deciding whether to message the user.\n\
         Current Local Time: {time_label}\n\
         Tier-1 Question: {question}\n\
         Why Escalated: {reason}\n\
         \n\
         {evidence}\n\
         \n\
         Rules:\n\
         - If the issue already recovered, a sibling session handled it, or the evidence shows it is routine/low-value, stay silent (`HEARTBEAT_OK` or `{{\"action\":\"silent\",\"reason\":\"...\"}}`).\n\
         - NEVER report on tasks that are still actively running, waiting on a build/CI/gate/poll, or progressing normally without a blocker or final outcome. Always return `HEARTBEAT_OK` for healthy in-progress work.\n\
         - Otherwise speak concisely (1-2 sentences, <= 160 chars, grounded ONLY in verified evidence above, matching user's language, default Chinese).\n\
         - Do NOT request another verification step.\n\
         Output ONLY `HEARTBEAT_OK` or valid JSON:\n\
         {{\"action\":\"silent\",\"reason\":\"...\"}}\n\
         OR\n\
         {{\"action\":\"speak\",\"reason\":\"...\",\"topic_key\":\"short-stable-key\",\"urgency\":\"medium\"|\"high\",\"message\":\"...\",\"session_key\":\"optional\"}}"
    )
}

fn build_autonomous_triage_prompt(
    workspace_dir: &Path,
    tl: &CocoTimelineStore,
    gate: &AutonomousGateStatus,
    now_ms: i64,
) -> String {
    let time_label = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| now_ms.to_string());

    let mut prompt = String::from(
        "You are Coco, a restrained personal AI assistant deciding whether to proactively send ONE short message to the user right now inside their single continuous chat window.\n\
         Default decision is SILENCE: return `HEARTBEAT_OK` or `{\"action\":\"silent\",\"reason\":\"...\"}`.\n\
         Speak ONLY when an unseen signal below is genuinely high-value and actionable right now (a coding task failed/aborted or is stalled waiting for user input, an explicitly watched/awaited task finished, or an upcoming commitment needs a gentle heads-up) AND the value clearly outweighs interrupting the user.\n\
         Strict rules:\n\
         - Never narrate routine or trivial status updates.\n\
         - For routine `status=completed` sessions that have NO error/blocker AND are NOT explicitly awaited in `[Open Matters]` or `[Recent Chat]`, default to `HEARTBEAT_OK` (you can mention them naturally next time the user talks to you instead of interrupting).\n\
         - If `[Recent Chat]` shows the user already deferred or put off that topic (e.g. '晚点看' / '稍后再看' / '先不管'), strictly return `HEARTBEAT_OK` unless a critical failure occurs.\n\
         - NEVER report on tasks that are still actively running, waiting on a build/CI/gate/poll, or progressing normally without a blocker or final outcome. Always return `HEARTBEAT_OK` for healthy in-progress work.\n\
         - Never repeat anything already covered in Recent Chat.\n\
         - Never touch any Muted Topics.\n\
         - Never invent facts outside the provided context.\n\
         - Match the user's language (default Chinese if Recent Chat is Chinese or empty). Keep `message` natural, warm, concise (1-2 sentences, <= 160 chars), plain chat text with no robotic headers.\n\
         Output ONLY `HEARTBEAT_OK` or valid JSON:\n\
         {\"action\":\"silent\",\"reason\":\"short reason\"}\n\
         OR (if snippet is ambiguous and reading local transcript / sibling sessions would help decide)\n\
         {\"action\":\"verify\",\"reason\":\"why ambiguous\",\"topic_key\":\"short-stable-key\",\"session_key\":\"rt:id\",\"question\":\"specific fact to verify\"}\n\
         OR\n\
         {\"action\":\"speak\",\"reason\":\"why now\",\"topic_key\":\"short-stable-key\",\"urgency\":\"medium\"|\"high\",\"message\":\"...\",\"session_key\":\"optional\"}\n\n",
    );
    prompt.push_str(&format!("Current Local Time: {time_label}\n"));

    if let Ok(Some(thread)) = tl.get_thread(DEFAULT_THREAD_ID) {
        if let Some(ref summary) = thread.rolling_summary {
            if !summary.trim().is_empty() {
                prompt.push_str(&format!(
                    "\n[Thread Summary]\n{}\n",
                    truncate_utf8(summary.trim(), 900)
                ));
            }
        }
    }

    if let Ok(Some(mem)) = CocoMemoryStore::open_read_only_in_dir(workspace_dir) {
        let mut pinned_ids = std::collections::HashSet::new();
        if let Ok(pinned) = mem.list(&MemoryListFilter {
            pinned_only: true,
            limit: Some(15),
            ..Default::default()
        }) {
            if !pinned.is_empty() {
                prompt.push_str("\n[Pinned Memory]\n");
                for rec in pinned {
                    pinned_ids.insert(rec.id.clone());
                    prompt.push_str(&format!(
                        "- {} ({}): {}\n",
                        rec.id,
                        rec.kind.as_str(),
                        truncate_utf8(&rec.content.replace('\n', " "), 160)
                    ));
                }
            }
        }
        // Surface relevant unpinned memories (e.g. sleep-consolidated preferences/decisions)
        // matching the current unseen signals so Tier-1 respects them without tool calls.
        let sig_query: String = gate
            .signals
            .iter()
            .take(4)
            .map(|s| format!("{} {}", s.title, s.detail))
            .collect::<Vec<_>>()
            .join(" ");
        if !sig_query.trim().is_empty() {
            if let Ok(hits) = mem.search(&truncate_utf8(&sig_query, 160), None, 6) {
                let relevant: Vec<_> = hits
                    .into_iter()
                    .filter(|r| !pinned_ids.contains(&r.id))
                    .take(4)
                    .collect();
                if !relevant.is_empty() {
                    prompt.push_str("\n[Relevant Memory]\n");
                    for rec in relevant {
                        prompt.push_str(&format!(
                            "- {} ({}): {}\n",
                            rec.id,
                            rec.kind.as_str(),
                            truncate_utf8(&rec.content.replace('\n', " "), 160)
                        ));
                    }
                }
            }
        }
    }

    if let Ok(recent) = tl.list_recent_events(DEFAULT_THREAD_ID, 6) {
        if !recent.is_empty() {
            prompt.push_str("\n[Recent Chat]\n");
            for ev in recent {
                prompt.push_str(&format!(
                    "- {}: {}\n",
                    ev.role,
                    truncate_utf8(&ev.text.replace('\n', " "), 200)
                ));
            }
        }
    }

    if let Ok(matters) = tl.list_matters(DEFAULT_THREAD_ID, None, 15) {
        let open: Vec<_> = matters
            .into_iter()
            .filter(|m| matches!(m.status.as_str(), "open" | "snoozed"))
            .collect();
        if !open.is_empty() {
            prompt.push_str("\n[Open Matters]\n");
            for m in open {
                prompt.push_str(&format!(
                    "- [{}] {}: {}\n",
                    m.kind,
                    m.title,
                    truncate_utf8(&m.body.replace('\n', " "), 120)
                ));
            }
        }
    }

    if let Ok(mutes) = tl.list_mutes(DEFAULT_THREAD_ID) {
        let active: Vec<_> = mutes
            .into_iter()
            .filter(|m| m.expires_at_ms.is_none_or(|exp| exp > now_ms))
            .collect();
        if !active.is_empty() {
            prompt.push_str("\n[Muted Topics — DO NOT MENTION]\n");
            for m in active {
                prompt.push_str(&format!("- {}\n", m.topic_pattern));
            }
        }
    }

    prompt.push_str("\n[Fresh Unseen Signals]\n");
    for sig in &gate.signals {
        prompt.push_str(&format!(
            "- [{}] key={} | title={} | status={} | {}\n",
            sig.kind,
            sig.key,
            sig.title,
            sig.status,
            truncate_utf8(&sig.detail, 200)
        ));
    }

    prompt
}

fn parse_triage_decision(raw: &str, fallback_topic: &str) -> TriageDecision {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.to_ascii_uppercase().starts_with("HEARTBEAT_OK") {
        return TriageDecision::Silent {
            reason: "heartbeat_ok".to_string(),
        };
    }

    let cleaned = strip_code_fences(trimmed);
    let json_slice = match (cleaned.find('{'), cleaned.rfind('}')) {
        (Some(start), Some(end)) if end >= start => &cleaned[start..=end],
        _ => {
            return TriageDecision::Silent {
                reason: "unparseable_response".to_string(),
            };
        }
    };

    let Ok(parsed) = serde_json::from_str::<RawTriageResponse>(json_slice) else {
        return TriageDecision::Silent {
            reason: "invalid_json".to_string(),
        };
    };

    if parsed.action.trim().eq_ignore_ascii_case("verify") {
        let session_key = parsed
            .session_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().starts_with("coco:"));
        let raw_topic = parsed
            .topic_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(session_key.as_deref())
            .unwrap_or(fallback_topic);
        let question = parsed
            .question
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Verify whether this session needs user attention or already recovered.")
            .to_string();
        return TriageDecision::Verify {
            reason: parsed
                .reason
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| "ambiguous_signal".to_string()),
            topic_key: normalize_topic_key(raw_topic),
            session_key,
            question,
        };
    }

    if !parsed.action.trim().eq_ignore_ascii_case("speak") {
        return TriageDecision::Silent {
            reason: parsed
                .reason
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| "silent".to_string()),
        };
    }

    if parsed
        .urgency
        .as_deref()
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("low"))
    {
        return TriageDecision::Silent {
            reason: "low_urgency".to_string(),
        };
    }

    let msg = parsed
        .message
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if msg.is_empty() || msg.to_ascii_uppercase().contains("HEARTBEAT_OK") {
        return TriageDecision::Silent {
            reason: "empty_message".to_string(),
        };
    }

    let session_key = parsed
        .session_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().starts_with("coco:"));

    let raw_topic = parsed
        .topic_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(session_key.as_deref())
        .unwrap_or(fallback_topic);
    let topic_key = normalize_topic_key(raw_topic);

    TriageDecision::Speak {
        topic_key,
        message: msg,
        session_key,
    }
}

fn strip_code_fences(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let body = rest
            .split_once('\n')
            .map(|(_, after)| after)
            .unwrap_or(rest);
        return body.trim().strip_suffix("```").unwrap_or(body).trim();
    }
    trimmed
}

fn normalize_topic_key(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "autonomous".to_string()
    } else {
        trimmed.to_string()
    }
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

    fn test_policy() -> AutonomousPolicyConfig {
        AutonomousPolicyConfig {
            quiet_hours: None,
            cooldown_ms: 90 * 60 * 1_000,
            daily_cap: 3,
            eval_interval_ms: 15 * 60 * 1_000,
            active_chat_grace_ms: 3 * 60 * 1_000,
            unanswered_backoff_ms: 6 * 3_600 * 1_000,
            signal_lookback_ms: 60 * 60 * 1_000,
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
                action_cwd: None,
                action_runtime: None,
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
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "coco",
            },
            1600,
        )
        .unwrap();

        let coco_cwd = corral_core::paths::coco_workspace_dir()
            .display()
            .to_string();
        tl.touch_foreground_loop_at(DEFAULT_THREAD_ID, "pi:coco-1", "pi", &coco_cwd, 1000)
            .unwrap();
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

    #[test]
    fn autonomous_heartbeat_respects_silent_default_and_speaks_once_per_signal() {
        let dir = temp_dir("auto-silent-speak");
        let now_ms = 50_000_000;
        let mut sess = mk_session(
            "ci-fail-1",
            "/Users/dev/Codes/Corral",
            "⚠️已中断",
            "Build failed on integration suite",
            "cmp-fail-1",
        );
        sess.mtime = (now_ms - 60_000) as f64 / 1000.0;
        sess.event_time = Some(sess.mtime);
        sess.file_mtime = sess.mtime;

        let mut sessions = BTreeMap::new();
        sessions.insert("pi".to_string(), vec![sess.clone()]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions,
        };
        let cfg = test_policy();

        // 1) HEARTBEAT_OK suppresses without creating a chat bubble.
        let mut calls = 0;
        let out1 = run_coco_proactive_tick_with_triage(
            &dir,
            &snap,
            &HashMap::new(),
            now_ms,
            true,
            &cfg,
            |_| {
                calls += 1;
                Some("HEARTBEAT_OK".to_string())
            },
        );
        assert_eq!(calls, 1);
        assert!(out1.is_empty());

        // 2) Same signal fingerprint after eval interval still skips LLM (0 calls).
        let out2 = run_coco_proactive_tick_with_triage(
            &dir,
            &snap,
            &HashMap::new(),
            now_ms + 20 * 60_000,
            true,
            &cfg,
            |_| {
                calls += 1;
                Some("HEARTBEAT_OK".to_string())
            },
        );
        assert_eq!(calls, 1, "unchanged signal_fp must skip Tier-1 LLM");
        assert!(out2.is_empty());

        // 3) New signal fingerprint -> LLM decides to speak -> bubble + notification emitted.
        let later_ms = now_ms + 25 * 60_000;
        let mut sess2 = sess;
        sess2.completion_id = "cmp-fail-2".to_string();
        sess2.mtime = (later_ms - 30_000) as f64 / 1000.0;
        sess2.event_time = Some(sess2.mtime);
        let mut sessions2 = BTreeMap::new();
        sessions2.insert("pi".to_string(), vec![sess2]);
        let snap2 = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions: sessions2,
        };

        let out3 = run_coco_proactive_tick_with_triage(
            &dir,
            &snap2,
            &HashMap::new(),
            later_ms,
            true,
            &cfg,
            |prompt| {
                calls += 1;
                assert!(prompt.contains("ci-fail-1"));
                Some(
                    r#"```json
{"action":"speak","reason":"CI interrupted and unseen","topic_key":"pi:ci-fail-1","urgency":"high","message":"Corral 的构建任务中断了，要我帮你看下日志吗？","session_key":"pi:ci-fail-1"}
```"#
                        .to_string(),
                )
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(out3.len(), 1);
        assert!(out3[0].body.contains("构建任务中断"));

        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let bubbles = tl
            .list_timeline_bubble_events(DEFAULT_THREAD_ID, 10)
            .unwrap();
        assert_eq!(bubbles.len(), 1);
        assert_eq!(bubbles[0].kind, "proactive_message");
        assert!(bubbles[0].text.contains("构建任务中断"));

        // 4) Subsequent tick within cooldown triggers 0 LLM calls.
        let out4 = run_coco_proactive_tick_with_triage(
            &dir,
            &snap2,
            &HashMap::new(),
            later_ms + 30 * 60_000,
            true,
            &cfg,
            |_| {
                calls += 1;
                Some("HEARTBEAT_OK".to_string())
            },
        );
        assert_eq!(calls, 2);
        assert!(out4.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomous_replan_before_send_withdraws_if_user_starts_chatting_or_mutes() {
        let dir = temp_dir("auto-replan");
        let now_ms = 80_000_000;
        let mut sess = mk_session(
            "deploy-1",
            "/Users/dev/Codes/Deploy",
            "✅已完成",
            "Production deploy complete",
            "cmp-dep-1",
        );
        sess.mtime = (now_ms - 60_000) as f64 / 1000.0;
        sess.event_time = Some(sess.mtime);
        let mut sessions = BTreeMap::new();
        sessions.insert("pi".to_string(), vec![sess]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions,
        };
        let cfg = test_policy();

        // Simulate user sending a message to Coco while the Tier-1 LLM call is in flight.
        let dir_for_closure = dir.clone();
        let out = run_coco_proactive_tick_with_triage(
            &dir,
            &snap,
            &HashMap::new(),
            now_ms,
            true,
            &cfg,
            |_| {
                let mut tl = CocoTimelineStore::open_in_dir(&dir_for_closure).unwrap();
                tl.append_event_at(
                    NewCocoEvent {
                        thread_id: DEFAULT_THREAD_ID,
                        command_id: None,
                        kind: "user_message",
                        visibility: "user",
                        role: "user",
                        text: "刚打开准备问你 deploy 怎么样了",
                        payload_json: None,
                        source_loop_id: None,
                        source_job_id: None,
                        source_turn_id: None,
                        actor: "user",
                    },
                    now_ms + 500,
                )
                .unwrap();
                Some(
                    r#"{"action":"speak","reason":"done","topic_key":"pi:deploy-1","urgency":"medium","message":"部署完成了。","session_key":"pi:deploy-1"}"#
                        .to_string(),
                )
            },
        );
        assert!(
            out.is_empty(),
            "must withdraw when user becomes active mid-triage"
        );

        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let ledger = tl.list_outreach(DEFAULT_THREAD_ID, 10).unwrap();
        assert!(ledger
            .iter()
            .any(|r| r.decision == "suppressed_user_active"));
        assert!(tl
            .list_timeline_bubble_events(DEFAULT_THREAD_ID, 10)
            .unwrap()
            .is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomous_skips_already_viewed_sessions_with_zero_llm_calls() {
        let dir = temp_dir("auto-viewed");
        let now_ms = 90_000_000;
        let mut sess = mk_session(
            "seen-1",
            "/Users/dev/Codes/App",
            "✅已完成",
            "Done",
            "cmp-seen",
        );
        sess.mtime = (now_ms - 60_000) as f64 / 1000.0;
        sess.event_time = Some(sess.mtime);
        sess.viewed_at = Some(sess.mtime + 5.0);

        let mut sessions = BTreeMap::new();
        sessions.insert("pi".to_string(), vec![sess]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions,
        };
        let cfg = test_policy();

        let mut calls = 0;
        let out = run_coco_proactive_tick_with_triage(
            &dir,
            &snap,
            &HashMap::new(),
            now_ms,
            true,
            &cfg,
            |_| {
                calls += 1;
                Some("HEARTBEAT_OK".to_string())
            },
        );
        assert_eq!(calls, 0, "already-viewed session must not invoke LLM");
        assert!(out.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomous_tier2_verify_reads_transcript_and_speaks_grounded() {
        let dir = temp_dir("auto-t2-speak");
        let now_ms = 1_750_000_000_000;
        let transcript_path = dir.join("claude-verify.jsonl");
        let line1 = r#"{"type":"user","timestamp":"2025-06-15T10:00:00Z","cwd":"/Users/dev/Codes/Billing","message":{"role":"user","content":"Run billing migration"}}"#;
        let line2 = r#"{"type":"assistant","timestamp":"2025-06-15T10:00:05Z","cwd":"/Users/dev/Codes/Billing","message":{"role":"assistant","content":"Migration failed: FATAL: missing column invoice_tax_rate on invoices table."}}"#;
        fs::write(&transcript_path, format!("{line1}\n{line2}\n")).unwrap();

        let mut sess = mk_session(
            "mig-1",
            "/Users/dev/Codes/Billing",
            "⚠️已中断",
            "Migration failed",
            "cmp-mig-1",
        );
        sess.source = "claude".to_string();
        sess.path = transcript_path.display().to_string();
        sess.mtime = (now_ms - 60_000) as f64 / 1000.0;
        sess.event_time = Some(sess.mtime);

        let mut sessions = BTreeMap::new();
        sessions.insert("claude".to_string(), vec![sess]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["claude".to_string()],
            sessions,
        };
        let cfg = test_policy();

        let mut calls = 0;
        let out = run_coco_proactive_tick_with_triage(
            &dir,
            &snap,
            &HashMap::new(),
            now_ms,
            true,
            &cfg,
            |prompt| {
                calls += 1;
                if calls == 1 {
                    Some(
                        r#"{"action":"verify","reason":"truncated error","topic_key":"billing-mig","session_key":"claude:mig-1","question":"What caused the migration failure?"}"#
                            .to_string(),
                    )
                } else {
                    assert!(
                        prompt.contains("invoice_tax_rate"),
                        "Tier-2 prompt must include grounded transcript detail, got: {prompt}"
                    );
                    Some(
                        r#"{"action":"speak","reason":"verified missing column","topic_key":"billing-mig","urgency":"high","message":"Billing 迁移失败，缺少 invoices.invoice_tax_rate 字段，要我帮你查迁移脚本吗？","session_key":"claude:mig-1"}"#
                            .to_string(),
                    )
                }
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(out.len(), 1);
        assert!(out[0].body.contains("invoice_tax_rate"));

        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let ledger = tl.list_outreach(DEFAULT_THREAD_ID, 5).unwrap();
        assert_eq!(ledger[0].tier, 2);
        assert_eq!(ledger[0].decision, "sent");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomous_tier2_verify_suppresses_when_peer_session_recovered() {
        let dir = temp_dir("auto-t2-silent");
        let now_ms = 1_750_000_000_000;
        let mut failed = mk_session(
            "api-fail",
            "/Users/dev/Codes/Api",
            "⚠️已中断",
            "Timeout",
            "cmp-api-fail",
        );
        failed.mtime = (now_ms - 120_000) as f64 / 1000.0;
        failed.event_time = Some(failed.mtime);

        let mut recovered = mk_session(
            "api-retry-ok",
            "/Users/dev/Codes/Api",
            "✅已完成",
            "Retry succeeded: all API tests green",
            "cmp-api-ok",
        );
        recovered.native_title = Some("Retry API tests".to_string());
        recovered.mtime = (now_ms - 30_000) as f64 / 1000.0;
        recovered.event_time = Some(recovered.mtime);

        let mut sessions = BTreeMap::new();
        sessions.insert("pi".to_string(), vec![failed, recovered]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["pi".to_string()],
            sessions,
        };
        let cfg = test_policy();

        let mut calls = 0;
        let out = run_coco_proactive_tick_with_triage(
            &dir,
            &snap,
            &HashMap::new(),
            now_ms,
            true,
            &cfg,
            |prompt| {
                calls += 1;
                if calls == 1 {
                    Some(
                        r#"{"action":"verify","reason":"check if retried","topic_key":"api-tests","session_key":"pi:api-fail","question":"Did another session fix this?"}"#
                            .to_string(),
                    )
                } else {
                    assert!(
                        prompt.contains("api-retry-ok") && prompt.contains("Retry succeeded"),
                        "Tier-2 prompt must include sibling recovery session"
                    );
                    Some(r#"{"action":"silent","reason":"sibling session succeeded"}"#.to_string())
                }
            },
        );
        assert_eq!(calls, 2);
        assert!(out.is_empty());

        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let ledger = tl.list_outreach(DEFAULT_THREAD_ID, 5).unwrap();
        assert_eq!(ledger[0].tier, 2);
        assert_eq!(ledger[0].decision, "suppressed_tier2_silent");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scheduled_job_dispatches_worker_and_still_working_session_is_suppressed() {
        let dir = temp_dir("sched-and-working");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let t0: i64 = 1_750_000_000_000;
        tl.add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "scheduled_job",
                title: "Resume Pi tasks",
                body: "Check quotas and send 继续",
                due_at_ms: Some(t0 - 1_000),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: Some("pi"),
                dedupe_key: None,
                actor: "coco",
            },
            t0 - 60_000,
        )
        .unwrap();

        let mut sessions = BTreeMap::new();
        let mut working_sess = mk_session(
            "rel-1",
            "/tmp/corral",
            "🟢运行中",
            "waiting on cli.gate",
            "working-turn-1",
        );
        working_sess.source = "opencode".to_string();
        working_sess.live = true;
        working_sess.mtime = (t0 / 1000) as f64;
        working_sess.event_time = Some((t0 / 1000) as f64);
        working_sess.file_mtime = (t0 / 1000) as f64;
        sessions.insert("opencode".to_string(), vec![working_sess]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["opencode".to_string()],
            sessions,
        };
        let mut att = HashMap::new();
        att.insert(
            "opencode:rel-1".to_string(),
            AttentionRow {
                phase: "working".to_string(),
                ..Default::default()
            },
        );
        let cfg = AutonomousPolicyConfig {
            quiet_hours: None,
            ..Default::default()
        };
        let mut spawned = Vec::new();
        let out = run_coco_proactive_tick_with_handlers(
            &dir,
            &snap,
            &att,
            t0,
            true,
            &cfg,
            |_prompt| {
                Some(r#"{"action":"speak","topic_key":"rel-gate","urgency":"medium","message":"仍在等待","session_key":"opencode:rel-1"}"#.to_string())
            },
            |job_id| {
                spawned.push(job_id.to_string());
                Ok(())
            },
        );
        assert_eq!(spawned.len(), 1);
        assert!(
            out.is_empty(),
            "must not emit raw scheduled prompt or still-working noise"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transient_aborted_turn_is_skipped_by_ingest() {
        let mut sess = mk_session(
            "coco-1",
            "/tmp/coco",
            "⚠️已中断",
            "Connection error ECONNRESET",
            "⚠️已中断:abc",
        );
        sess.terminal_error_kind = Some("network_error".to_string());
        assert!(is_transient_or_incomplete_turn(&sess, "none"));
        sess.terminal_error_kind = None;
        assert!(is_transient_or_incomplete_turn(&sess, "none"));
        sess.completion_id = "✅已完成:ok".to_string();
        sess.status_tag = "✅已完成".to_string();
        sess.live = true;
        assert!(is_transient_or_incomplete_turn(&sess, "working"));
        assert!(!is_transient_or_incomplete_turn(&sess, "idle"));
    }
}
