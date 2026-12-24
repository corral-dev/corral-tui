//! Idle-window sleep-time consolidation for Coco (inspired by Letta sleep-time compute).
//!
//! Runs strictly off the interactive chat path during idle windows:
//! - Distills explicitly stated durable preferences, facts, and decisions into `CocoMemoryStore`
//!   (never silently pinning non-profile records; preserves secret rejection & audit logging)
//! - Reconciles implicit user follow-through ("already handled", "don't bring this up again")
//!   against open `coco_matters` and `coco_mutes`
//! - Refreshes `coco_threads.rolling_summary` for rollover briefs and proactive heartbeat context
//! - Records `last_consolidated_at_ms` even on LLM/parse failure for backoff without dropping events

use std::path::Path;

use corral_core::coco_memory::{CocoMemoryStore, MemoryKind, MemoryListFilter, MemoryUpsert};
use corral_core::coco_timeline::{
    CocoTimelineStore, NewCocoMatter, SleepConsolidationConfig, DEFAULT_THREAD_ID,
};
use corral_core::snapshot::SidebarSnapshot;
use serde::{Deserialize, Serialize};

use crate::titlegen;

const MAX_MEMORY_UPSERTS: usize = 4;
const MAX_MATTER_COMPLETIONS: usize = 5;
const MAX_MUTE_ADDITIONS: usize = 3;
const MAX_MATTER_ADDITIONS: usize = 2;
const MAX_ROLLING_SUMMARY_BYTES: usize = 500;
const MAX_MUTE_DURATION_HOURS: i64 = 24 * 90;
const MAX_MATTER_DUE_HOURS: i64 = 720;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepConsolidationReport {
    pub ran: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub consolidated_from_seq: i64,
    pub consolidated_to_seq: i64,
    pub events_inspected: usize,
    pub memories_upserted: usize,
    pub matters_completed: usize,
    pub matters_added: usize,
    pub mutes_added: usize,
    pub rolling_summary_updated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawConsolidationResponse {
    action: String,
    #[serde(default)]
    rolling_summary: Option<String>,
    #[serde(default)]
    upsert_memories: Vec<RawMemoryUpsert>,
    #[serde(default)]
    complete_matters: Vec<RawMatterCompletion>,
    #[serde(default)]
    add_mutes: Vec<RawMuteAdd>,
    #[serde(default)]
    add_matters: Vec<RawMatterAdd>,
}

#[derive(Debug, Deserialize)]
struct RawMemoryUpsert {
    #[serde(default)]
    id: Option<String>,
    kind: String,
    #[serde(default)]
    pinned: Option<bool>,
    content: String,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawMatterCompletion {
    matter_id: String,
    status: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawMuteAdd {
    topic: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    duration_hours: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RawMatterAdd {
    kind: String,
    title: String,
    #[serde(default)]
    body: Option<String>,
    due_in_hours: i64,
}

/// Runs idle-window sleep consolidation against `workspace_dir` using Corral's configured
/// LLM gateway when enabled and eligible.
pub fn run_sleep_consolidation_in_dir(
    workspace_dir: &Path,
    snapshot: &SidebarSnapshot,
    now_ms: i64,
    allow_llm: bool,
    force: bool,
    cfg: &SleepConsolidationConfig,
) -> SleepConsolidationReport {
    if !corral_core::coco_frontoffice::coco_enabled() {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: Some("coco_disabled".to_string()),
            ..Default::default()
        };
    }
    let disable_sleep = std::env::var("CORRAL_COCO_DISABLE_SLEEP_CONSOLIDATION")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let disable_llm = std::env::var("CORRAL_COCO_DISABLE_TIER1_LLM")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !allow_llm || disable_sleep || disable_llm {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: Some("llm_disabled".to_string()),
            ..Default::default()
        };
    }
    let Some(gateway_cfg) = titlegen::GatewayConfig::load() else {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: Some("gateway_unconfigured".to_string()),
            ..Default::default()
        };
    };

    run_sleep_consolidation_with_llm(workspace_dir, snapshot, now_ms, force, cfg, |prompt| {
        titlegen::call_gateway_chat(&gateway_cfg, prompt, 15)
    })
}

/// Runs idle-window sleep consolidation with an injectable LLM callable (used by unit tests).
pub fn run_sleep_consolidation_with_llm<F>(
    workspace_dir: &Path,
    snapshot: &SidebarSnapshot,
    now_ms: i64,
    force: bool,
    cfg: &SleepConsolidationConfig,
    mut llm_fn: F,
) -> SleepConsolidationReport
where
    F: FnMut(&str) -> Option<String>,
{
    let Ok(mut tl) = CocoTimelineStore::open_in_dir(workspace_dir) else {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: Some("timeline_unavailable".to_string()),
            ..Default::default()
        };
    };
    let Ok(gate) =
        tl.evaluate_sleep_consolidation_gate_at(DEFAULT_THREAD_ID, snapshot, now_ms, cfg)
    else {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: Some("gate_error".to_string()),
            ..Default::default()
        };
    };

    if !force && !gate.should_consolidate {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: gate.blocked_reason,
            consolidated_from_seq: gate.last_consolidated_event_seq,
            consolidated_to_seq: gate.last_consolidated_event_seq,
            ..Default::default()
        };
    }
    if gate.unconsolidated_count == 0 {
        return SleepConsolidationReport {
            ran: false,
            blocked_reason: Some("no_new_events".to_string()),
            consolidated_from_seq: gate.last_consolidated_event_seq,
            consolidated_to_seq: gate.last_consolidated_event_seq,
            ..Default::default()
        };
    }

    let events = match tl.list_events_after_seq(
        DEFAULT_THREAD_ID,
        gate.last_consolidated_event_seq,
        cfg.max_events_per_batch,
    ) {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => {
            return SleepConsolidationReport {
                ran: false,
                blocked_reason: Some("no_new_events".to_string()),
                consolidated_from_seq: gate.last_consolidated_event_seq,
                consolidated_to_seq: gate.last_consolidated_event_seq,
                ..Default::default()
            };
        }
        Err(e) => {
            return SleepConsolidationReport {
                ran: false,
                blocked_reason: Some(format!("read_events_error: {e}")),
                ..Default::default()
            };
        }
    };

    let max_batch_seq = events
        .last()
        .map(|e| e.seq)
        .unwrap_or(gate.last_consolidated_event_seq);
    let mut report = SleepConsolidationReport {
        ran: true,
        blocked_reason: None,
        consolidated_from_seq: gate.last_consolidated_event_seq,
        consolidated_to_seq: gate.last_consolidated_event_seq,
        events_inspected: events.len(),
        ..Default::default()
    };

    let prompt = build_consolidation_prompt(workspace_dir, &tl, &events, now_ms);
    let Some(raw) = llm_fn(&prompt) else {
        // Back off for `min_interval_ms` without advancing event cursor.
        let _ = tl.record_sleep_consolidation(DEFAULT_THREAD_ID, None, None, now_ms, "coco-sleep");
        report.skipped_errors.push("llm_empty_response".to_string());
        return report;
    };

    let parsed = match parse_consolidation_response(&raw) {
        Ok(p) => p,
        Err(msg) => {
            let _ =
                tl.record_sleep_consolidation(DEFAULT_THREAD_ID, None, None, now_ms, "coco-sleep");
            report.skipped_errors.push(msg);
            return report;
        }
    };

    let mut clean_summary: Option<String> = None;
    if parsed.action.trim().eq_ignore_ascii_case("consolidate") {
        // 1) Distill durable memories (bounded, never silently pinning non-profile notes).
        if !parsed.upsert_memories.is_empty() {
            match CocoMemoryStore::open_in_dir(workspace_dir) {
                Ok(mut mem) => {
                    for item in parsed.upsert_memories.into_iter().take(MAX_MEMORY_UPSERTS) {
                        let content = item.content.trim();
                        if content.is_empty() {
                            continue;
                        }
                        let kind = match MemoryKind::parse(&item.kind) {
                            Ok(k) => k,
                            Err(e) => {
                                report
                                    .skipped_errors
                                    .push(format!("memory_invalid_kind: {e}"));
                                continue;
                            }
                        };
                        let existing_pinned = item
                            .id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .and_then(|id| mem.get(id, false).ok().flatten())
                            .is_some_and(|r| r.pinned);
                        let allow_pin = kind == MemoryKind::Profile || existing_pinned;
                        let pinned = if allow_pin {
                            item.pinned.or(Some(existing_pinned))
                        } else {
                            Some(false)
                        };
                        let req = MemoryUpsert {
                            id: item.id,
                            kind,
                            pinned,
                            content: content.to_string(),
                            tags: item.tags,
                            source: "sleep-consolidation".to_string(),
                            actor: "coco-sleep".to_string(),
                            expires_at: None,
                            expected_revision: None,
                        };
                        match mem.upsert_at(req, now_ms) {
                            Ok(_) => report.memories_upserted += 1,
                            Err(e) => report
                                .skipped_errors
                                .push(format!("memory_upsert_skipped: {e}")),
                        }
                    }
                }
                Err(e) => report
                    .skipped_errors
                    .push(format!("memory_store_error: {e}")),
            }
        }

        // 2) Close open/snoozed matters explicitly resolved in conversation.
        for item in parsed
            .complete_matters
            .into_iter()
            .take(MAX_MATTER_COMPLETIONS)
        {
            let status = match item.status.trim().to_ascii_lowercase().as_str() {
                "done" => "done",
                "dismissed" => "dismissed",
                _ => {
                    report.skipped_errors.push(format!(
                        "matter_invalid_status:{}:{}",
                        item.matter_id, item.status
                    ));
                    continue;
                }
            };
            let Some(matter) = tl.get_matter(item.matter_id.trim()).ok().flatten() else {
                continue;
            };
            if !matches!(matter.status.as_str(), "open" | "snoozed") {
                continue;
            }
            // Never let offline consolidation silently cancel or close executable scheduled jobs.
            if matter.kind == "scheduled_job" {
                report
                    .skipped_errors
                    .push(format!("scheduled_job_protected:{}", matter.matter_id));
                continue;
            }
            // Protect future reminders/commitments from silent dismissal unless the user
            // explicitly asked to cancel/stop/delete them in this event batch.
            if status == "dismissed"
                && matter.due_at_ms.is_some_and(|due| due > now_ms)
                && !user_explicitly_canceled_reminder(&events)
            {
                report.skipped_errors.push(format!(
                    "future_matter_dismiss_protected:{}",
                    matter.matter_id
                ));
                continue;
            }
            if tl
                .complete_matter_at(
                    item.matter_id.trim(),
                    status,
                    item.reason.as_deref(),
                    "coco-sleep",
                    now_ms,
                )
                .ok()
                .flatten()
                .is_some()
            {
                report.matters_completed += 1;
            }
        }

        // 3) Persist implicit mute rules ("don't bring this up again").
        for item in parsed.add_mutes.into_iter().take(MAX_MUTE_ADDITIONS) {
            let topic = item.topic.trim();
            if topic.is_empty() {
                continue;
            }
            if tl
                .is_muted(DEFAULT_THREAD_ID, topic, now_ms)
                .unwrap_or(false)
            {
                continue;
            }
            let expires_at = item
                .duration_hours
                .filter(|&h| h > 0)
                .map(|h| now_ms + h.clamp(1, MAX_MUTE_DURATION_HOURS) * 3_600_000);
            if tl
                .add_mute_at(
                    DEFAULT_THREAD_ID,
                    topic,
                    item.reason.as_deref(),
                    expires_at,
                    "coco-sleep",
                    now_ms,
                )
                .is_ok()
            {
                report.mutes_added += 1;
            }
        }

        // 4) Add explicitly agreed follow-up reminders/commitments with dedupe.
        let existing_open_titles: Vec<String> = tl
            .list_matters(DEFAULT_THREAD_ID, None, 50)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| matches!(m.status.as_str(), "open" | "snoozed"))
            .map(|m| m.title.trim().to_ascii_lowercase())
            .collect();
        let existing_dedupe_keys: Vec<String> = tl
            .list_matters(DEFAULT_THREAD_ID, None, 50)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| matches!(m.status.as_str(), "open" | "snoozed"))
            .filter_map(|m| m.dedupe_key)
            .collect();
        for item in parsed.add_matters.into_iter().take(MAX_MATTER_ADDITIONS) {
            let kind = item.kind.trim().to_ascii_lowercase();
            if !matches!(kind.as_str(), "reminder" | "commitment") {
                continue;
            }
            let title = item.title.trim();
            if title.is_empty() || !(1..=MAX_MATTER_DUE_HOURS).contains(&item.due_in_hours) {
                continue;
            }
            let title_norm = title.to_ascii_lowercase();
            let dedupe_key = format!("sleep:{}", normalize_key(&title_norm));
            if existing_open_titles.iter().any(|t| t == &title_norm)
                || existing_dedupe_keys.iter().any(|k| k == &dedupe_key)
            {
                continue;
            }
            let due_at_ms = now_ms + item.due_in_hours * 3_600_000;
            if tl
                .add_matter_at(
                    NewCocoMatter {
                        thread_id: DEFAULT_THREAD_ID,
                        kind: &kind,
                        title,
                        body: item.body.as_deref().unwrap_or(""),
                        due_at_ms: Some(due_at_ms),
                        window_minutes: None,
                        watch_session_key: None,
                        watch_cwd_contains: None,
                        action_cwd: None,
                        action_runtime: None,
                        dedupe_key: Some(&dedupe_key),
                        actor: "coco-sleep",
                    },
                    now_ms,
                )
                .is_ok()
            {
                report.matters_added += 1;
            }
        }

        clean_summary = parsed
            .rolling_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8(s, MAX_ROLLING_SUMMARY_BYTES));
    }

    if tl
        .record_sleep_consolidation(
            DEFAULT_THREAD_ID,
            Some(max_batch_seq),
            clean_summary.as_deref(),
            now_ms,
            "coco-sleep",
        )
        .is_ok()
    {
        report.consolidated_to_seq = max_batch_seq;
        report.rolling_summary_updated = clean_summary.is_some();
    } else {
        report
            .skipped_errors
            .push("record_cursor_failed".to_string());
    }

    report
}

fn build_consolidation_prompt(
    workspace_dir: &Path,
    tl: &CocoTimelineStore,
    events: &[corral_core::coco_timeline::CocoEvent],
    now_ms: i64,
) -> String {
    let mut prompt = String::from(
        "You are Coco's offline sleep-time consolidation engine running while the user is idle.\n\
         Review the newly completed Coco conversation events below and consolidate ONLY high-signal, explicitly stated durable updates.\n\
         Strict safety rules:\n\
         - Return `{\"action\":\"noop\"}` when nothing durable or actionable changed.\n\
         - Never extract passwords, API keys, tokens, secrets, or transient chatter.\n\
         - Never invent reminders, deadlines, or commitments the user did not explicitly state or agree to.\n\
         - Only set `pinned: true` for core identity (`kind: \"profile\"`).\n\
         - Only close open matters when the user clearly indicated they were handled or dismissed.\n\
         - NEVER close or dismiss `scheduled_job` matters.\n\
         - NEVER dismiss a future reminder or commitment unless the user explicitly asked to cancel, stop, or delete it.\n\
         - Only add mutes when the user clearly asked not to bring up a topic.\n\
         - Match the user's language in `content` and `rolling_summary` (keep `rolling_summary` <= 400 chars).\n\
         Output ONLY valid JSON:\n\
         {\"action\":\"noop\"}\n\
         OR\n\
         {\"action\":\"consolidate\",\"rolling_summary\":\"optional\",\"upsert_memories\":[{\"id\":\"optional.stable.key\",\"kind\":\"profile|preference|fact|decision|person|note\",\"pinned\":false,\"content\":\"...\",\"tags\":[]}],\"complete_matters\":[{\"matter_id\":\"mtr_...\",\"status\":\"done|dismissed\",\"reason\":\"...\"}],\"add_mutes\":[{\"topic\":\"...\",\"reason\":\"...\",\"duration_hours\":null}],\"add_matters\":[{\"kind\":\"reminder|commitment\",\"title\":\"...\",\"body\":\"\",\"due_in_hours\":24}]}\n\n",
    );

    if let Ok(Some(thread)) = tl.get_thread(DEFAULT_THREAD_ID) {
        if let Some(ref summary) = thread.rolling_summary {
            if !summary.trim().is_empty() {
                prompt.push_str(&format!(
                    "[Current Thread Summary]\n{}\n\n",
                    truncate_utf8(summary.trim(), MAX_ROLLING_SUMMARY_BYTES)
                ));
            }
        }
    }

    if let Ok(Some(mem)) = CocoMemoryStore::open_read_only_in_dir(workspace_dir) {
        if let Ok(existing) = mem.list(&MemoryListFilter {
            limit: Some(30),
            ..Default::default()
        }) {
            if !existing.is_empty() {
                prompt.push_str("[Existing Memories]\n");
                for rec in existing {
                    prompt.push_str(&format!(
                        "- `{}` ({}{}): {}\n",
                        rec.id,
                        rec.kind.as_str(),
                        if rec.pinned { " pinned" } else { "" },
                        truncate_utf8(&rec.content.replace('\n', " "), 160)
                    ));
                }
                prompt.push('\n');
            }
        }
    }

    if let Ok(matters) = tl.list_matters(DEFAULT_THREAD_ID, None, 25) {
        let open: Vec<_> = matters
            .into_iter()
            .filter(|m| matches!(m.status.as_str(), "open" | "snoozed"))
            .collect();
        if !open.is_empty() {
            prompt.push_str("[Open/Snoozed Matters]\n");
            for m in open {
                prompt.push_str(&format!(
                    "- `{}` [{} / {}] {}: {}\n",
                    m.matter_id,
                    m.kind,
                    m.status,
                    m.title,
                    truncate_utf8(&m.body.replace('\n', " "), 120)
                ));
            }
            prompt.push('\n');
        }
    }

    if let Ok(mutes) = tl.list_mutes(DEFAULT_THREAD_ID) {
        let active: Vec<_> = mutes
            .into_iter()
            .filter(|m| m.expires_at_ms.is_none_or(|exp| exp > now_ms))
            .collect();
        if !active.is_empty() {
            prompt.push_str("[Active Mutes]\n");
            for m in active {
                prompt.push_str(&format!("- {}\n", m.topic_pattern));
            }
            prompt.push('\n');
        }
    }

    prompt.push_str("[New Conversation Events To Consolidate]\n");
    for ev in events {
        prompt.push_str(&format!(
            "- [seq={} kind={} role={}] {}\n",
            ev.seq,
            ev.kind,
            ev.role,
            truncate_utf8(&ev.text.replace('\n', " "), 320)
        ));
    }
    prompt
}

fn parse_consolidation_response(raw: &str) -> Result<RawConsolidationResponse, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty_json_response".to_string());
    }
    let cleaned = if let Some(rest) = trimmed.strip_prefix("```") {
        let body = rest
            .split_once('\n')
            .map(|(_, after)| after)
            .unwrap_or(rest);
        body.trim().strip_suffix("```").unwrap_or(body).trim()
    } else {
        trimmed
    };
    let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) else {
        return Err("no_json_object".to_string());
    };
    if end < start {
        return Err("invalid_json_bounds".to_string());
    }
    serde_json::from_str::<RawConsolidationResponse>(&cleaned[start..=end])
        .map_err(|e| format!("invalid_json: {e}"))
}

fn user_explicitly_canceled_reminder(events: &[corral_core::coco_timeline::CocoEvent]) -> bool {
    let zh = [
        "取消",
        "删掉",
        "删除",
        "不用提醒",
        "别提醒",
        "停掉",
        "停止提醒",
        "作废",
    ];
    let en = [
        "cancel",
        "delete",
        "remove reminder",
        "stop reminding",
        "don't remind",
        "do not remind",
        "dismiss",
    ];
    events.iter().filter(|ev| ev.role == "user").any(|ev| {
        let lower = ev.text.to_ascii_lowercase();
        zh.iter().any(|m| ev.text.contains(m)) || en.iter().any(|m| lower.contains(m))
    })
}

fn normalize_key(raw: &str) -> String {
    let out: String = raw
        .chars()
        .take(48)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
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
    use corral_core::coco_timeline::NewCocoEvent;
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "corral-coco-sleep-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn empty_snapshot() -> SidebarSnapshot {
        SidebarSnapshot {
            version: 1,
            order: Vec::new(),
            sessions: BTreeMap::new(),
        }
    }

    fn test_cfg() -> SleepConsolidationConfig {
        SleepConsolidationConfig {
            idle_grace_ms: 10 * 60 * 1_000,
            min_interval_ms: 30 * 60 * 1_000,
            max_events_per_batch: 30,
        }
    }

    #[test]
    fn sleep_consolidation_distills_memory_closes_matter_adds_mute_and_advances_cursor() {
        let dir = temp_dir("consolidate");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let t0: i64 = 1_750_000_000_000;
        let matter = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "reminder",
                    title: "续费域名",
                    body: "caozc.com",
                    due_at_ms: Some(t0 + 3_600_000),
                    window_minutes: None,
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                t0 - 10_000,
            )
            .unwrap();
        let ev1 = tl
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "域名已经续费完了，另外以后别再提周报的事，我喜欢回复精简一点。",
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "user",
                },
                t0,
            )
            .unwrap();

        let snap = empty_snapshot();
        let cfg = test_cfg();
        let now_ms = t0 + 15 * 60 * 1_000;
        let mut calls = 0;
        let report = run_sleep_consolidation_with_llm(&dir, &snap, now_ms, false, &cfg, |prompt| {
            calls += 1;
            assert!(prompt.contains(&matter.matter_id));
            assert!(prompt.contains("域名已经续费完了"));
            Some(format!(
                r#"```json
{{
  "action": "consolidate",
  "rolling_summary": "用户偏好精简回复；域名续费已完成；不要再提周报。",
  "upsert_memories": [
    {{
      "id": "pref.reply_style",
      "kind": "preference",
      "pinned": true,
      "content": "偏好精简直接的回复风格",
      "tags": ["style"]
    }},
    {{
      "id": "bad.secret",
      "kind": "note",
      "content": "token sk-1234567890abcdefghijklmnop",
      "tags": []
    }}
  ],
  "complete_matters": [
    {{
      "matter_id": "{}",
      "status": "done",
      "reason": "user renewed domain"
    }}
  ],
  "add_mutes": [
    {{
      "topic": "周报",
      "reason": "user asked not to mention weekly reports"
    }}
  ],
  "add_matters": []
}}
```"#,
                matter.matter_id
            ))
        });

        assert_eq!(calls, 1);
        assert!(report.ran);
        assert_eq!(report.memories_upserted, 1);
        assert_eq!(report.matters_completed, 1);
        assert_eq!(report.mutes_added, 1);
        assert!(report.rolling_summary_updated);
        assert_eq!(report.consolidated_to_seq, ev1.seq);
        assert!(
            report
                .skipped_errors
                .iter()
                .any(|e| e.contains("memory_upsert_skipped")),
            "secret-like memory must be rejected cleanly"
        );

        let mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
        let pref = mem.get("pref.reply_style", false).unwrap().unwrap();
        assert!(
            !pref.pinned,
            "non-profile memories must never be silently pinned during sleep consolidation"
        );
        assert!(mem.get("bad.secret", false).unwrap().is_none());

        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        assert_eq!(
            tl.get_matter(&matter.matter_id).unwrap().unwrap().status,
            "done"
        );
        assert!(tl
            .is_muted(DEFAULT_THREAD_ID, "每周周报提醒", now_ms)
            .unwrap());
        assert_eq!(
            tl.get_thread(DEFAULT_THREAD_ID)
                .unwrap()
                .unwrap()
                .rolling_summary
                .as_deref(),
            Some("用户偏好精简回复；域名续费已完成；不要再提周报。")
        );

        // Second pass triggers zero LLM calls because cursor already advanced.
        let report2 =
            run_sleep_consolidation_with_llm(&dir, &snap, now_ms + 3_600_000, false, &cfg, |_| {
                calls += 1;
                Some(r#"{"action":"noop"}"#.to_string())
            });
        assert_eq!(calls, 1);
        assert!(!report2.ran);
        assert_eq!(report2.blocked_reason.as_deref(), Some("no_new_events"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_consolidation_noop_advances_cursor_while_llm_failure_backs_off_without_dropping_events(
    ) {
        let dir = temp_dir("backoff");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let t0: i64 = 1_750_000_000_000;
        let ev = tl
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "今天天气不错",
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "user",
                },
                t0,
            )
            .unwrap();

        let snap = empty_snapshot();
        let cfg = test_cfg();
        let t1 = t0 + 15 * 60 * 1_000;

        // 1) Transient LLM failure -> sets backoff timestamp without advancing cursor.
        let r_fail = run_sleep_consolidation_with_llm(&dir, &snap, t1, false, &cfg, |_| None);
        assert!(r_fail.ran);
        assert_eq!(r_fail.consolidated_to_seq, 0);
        assert!(!r_fail.skipped_errors.is_empty());

        let r_wait =
            run_sleep_consolidation_with_llm(&dir, &snap, t1 + 5 * 60 * 1_000, false, &cfg, |_| {
                panic!("must respect min_interval backoff after failure")
            });
        assert!(!r_wait.ran);
        assert_eq!(r_wait.blocked_reason.as_deref(), Some("min_interval"));

        // 2) After backoff window, noop response advances cursor cleanly.
        let r_noop = run_sleep_consolidation_with_llm(
            &dir,
            &snap,
            t1 + 35 * 60 * 1_000,
            false,
            &cfg,
            |_| Some(r#"{"action":"noop"}"#.to_string()),
        );
        assert!(r_noop.ran);
        assert_eq!(r_noop.consolidated_to_seq, ev.seq);
        assert_eq!(r_noop.memories_upserted, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_consolidation_protects_scheduled_jobs_and_future_reminders() {
        let dir = temp_dir("protect-matters");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let t0: i64 = 1_750_000_000_000;
        let sched = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "scheduled_job",
                    title: "Auto continue",
                    body: "send continue",
                    due_at_ms: Some(t0 + 600_000),
                    window_minutes: None,
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                t0 - 10_000,
            )
            .unwrap();
        let rem = tl
            .add_matter_at(
                NewCocoMatter {
                    thread_id: DEFAULT_THREAD_ID,
                    kind: "reminder",
                    title: "Confirm result at 17:05",
                    body: "watcher log",
                    due_at_ms: Some(t0 + 1_200_000),
                    window_minutes: None,
                    watch_session_key: None,
                    watch_cwd_contains: None,
                    action_cwd: None,
                    action_runtime: None,
                    dedupe_key: None,
                    actor: "coco",
                },
                t0 - 10_000,
            )
            .unwrap();
        let _ev = tl
            .append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "user_message",
                    visibility: "user",
                    role: "user",
                    text: "既然确定时间了，就改成定时触发吧。",
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "user",
                },
                t0,
            )
            .unwrap();
        let snap = SidebarSnapshot {
            version: 1,
            order: Vec::new(),
            sessions: std::collections::BTreeMap::new(),
        };
        let cfg = SleepConsolidationConfig::default();
        let resp = serde_json::json!({
            "action": "consolidate",
            "complete_matters": [
                {"matter_id": sched.matter_id, "status": "dismissed", "reason": "stale"},
                {"matter_id": rem.matter_id, "status": "dismissed", "reason": "watcher stopped"}
            ]
        })
        .to_string();
        let report = run_sleep_consolidation_with_llm(&dir, &snap, t0 + 1_000, true, &cfg, |_| {
            Some(resp.clone())
        });
        assert_eq!(report.matters_completed, 0);
        assert_eq!(
            tl.get_matter(&sched.matter_id).unwrap().unwrap().status,
            "open"
        );
        assert_eq!(
            tl.get_matter(&rem.matter_id).unwrap().unwrap().status,
            "open"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
