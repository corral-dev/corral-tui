//! Physical front-office engine for Coco (`coco:main`).
//!
//! Decouples fast interactive replies (target 1–3s) from slow back-office work:
//! - Front-office calls a configured OpenAI-compatible gateway directly with a
//!   strictly bounded set of sub-second local tools (memory, matters/reminders,
//!   mutes, cached session/quota snapshots, non-blocking background job spawn).
//! - No `bash`, no live `ps`/`tmux` scans, no multi-minute coding loops can run
//!   inside a foreground turn. Heavy/long-running tasks execute asynchronously
//!   in detached `coco_jobs` workers (`corral coco run-job <id>`) and report
//!   outcomes back into `coco-timeline.sqlite3`.
//! - Shared across `corral-remote`, `corral-daemon`, `corral-cli`, and `corral-tui`
//!   so TUI works offline/in-process with zero `corral serve` dependency.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::coco_memory::{CocoMemoryStore, MemoryListFilter, MemoryUpsert};
use crate::coco_timeline::{
    now_unix_ms, CocoEvent, CocoTimelineStore, NewCocoEvent, NewCocoMatter, DEFAULT_THREAD_ID,
};
use crate::llm_gateway::{call_gateway_chat_tools, GatewayChatResult, LlmGatewayConfig};
use crate::paths::{
    cache_dir, coco_workspace_dir, config_dir, corral_env, sidebar_snapshot_path, titles_path,
};
use crate::snapshot::{load_titles, SidebarSnapshot};

pub const COCO_MAIN_SESSION_KEY: &str = "coco:main";
pub const COCO_RUNTIME_ID: &str = "coco";
const MAX_TOOL_ROUNDS: usize = 4;
const FRONTOFFICE_TIMEOUT_SECS: u64 = 12;
const FRONTOFFICE_MAX_TOKENS: u32 = 1024;
const CONTEXT_EVENT_LIMIT: usize = 24;
const HONEST_UNEXECUTED_FALLBACK: &str = "我刚才未能成功派发后台执行任务，目前还没有对任何会话或外部状态做出操作。请再说一次具体要执行的内容，或直接指定需要执行的命令。";

/// Host-authoritative Coco feature toggle and optional model override, persisted at
/// `~/.config/corral/coco.json`. Default is OFF (`enabled: false`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

pub fn coco_settings_path() -> PathBuf {
    config_dir().join("coco.json")
}

pub fn load_coco_settings() -> CocoSettings {
    load_coco_settings_from(&coco_settings_path())
}

pub fn load_coco_settings_from(path: &Path) -> CocoSettings {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<CocoSettings>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_coco_settings(settings: &CocoSettings) -> Result<()> {
    save_coco_settings_to(&coco_settings_path(), settings)
}

pub fn save_coco_settings_to(path: &Path, settings: &CocoSettings) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_string_pretty(settings)?;
    fs::write(&tmp, format!("{body}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Returns true when Coco is explicitly enabled via `CORRAL_COCO_ENABLED` or `~/.config/corral/coco.json`.
/// Defaults to `false` (OFF).
pub fn coco_enabled() -> bool {
    if let Some(flag) = corral_env("COCO_ENABLED") {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "1" | "true" | "on" | "yes") {
            return true;
        }
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    load_coco_settings().enabled
}

/// Persists the host-authoritative Coco toggle, records an internal lifecycle event,
/// expires stale overdue matters before waking the daemon on re-enable (`false -> true`),
/// and wakes the daemon.
pub fn set_coco_enabled(enabled: bool) -> Result<CocoSettings> {
    let mut settings = load_coco_settings();
    let changed = settings.enabled != enabled;
    settings.enabled = enabled;
    save_coco_settings(&settings)?;
    if changed {
        if let Ok(mut tl) = CocoTimelineStore::open_default() {
            let now_ms = now_unix_ms();
            if enabled {
                let _ = tl.expire_stale_matters_at(DEFAULT_THREAD_ID, now_ms, "coco-settings");
            }
            let text = if enabled {
                "Coco 开关已重新开启。"
            } else {
                "Coco 开关已关闭（关闭期间暂停主动提醒与后台定时触发）。"
            };
            let _ = tl.append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "lifecycle",
                    visibility: "internal",
                    role: "system",
                    text,
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "coco-settings",
                },
                now_ms,
            );
        }
    }
    crate::attention::notify_daemon_wake();
    Ok(settings)
}

/// Returns true when `key` identifies the canonical virtual Coco session (`coco:main`).
#[inline]
pub fn is_coco_main_key(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case(COCO_MAIN_SESSION_KEY)
}

/// Returns true when Coco's fast front-office LLM loop is available (gateway configured).
/// Set `CORRAL_COCO_FRONTOFFICE=0` to force fallback to legacy runtime-hosted loops.
pub fn frontoffice_available() -> bool {
    if let Some(flag) = corral_env("COCO_FRONTOFFICE") {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    LlmGatewayConfig::load().is_some()
}

/// Returns true when Coco is BOTH enabled in Settings AND front-office mode is available.
#[inline]
pub fn coco_frontoffice_active() -> bool {
    coco_enabled() && frontoffice_available()
}

/// Detects replies that promise or claim execution/scheduling of an external action
/// when zero tools actually executed in the turn.
pub fn claims_unexecuted_action(reply: &str) -> bool {
    let lower = reply.to_ascii_lowercase();
    let zh_markers = [
        "我现在就",
        "马上帮你",
        "我来补发",
        "正在帮你",
        "发完把结果告诉你",
        "发完告诉你",
        "已安排",
        "已经安排",
        "已在后台",
        "已经在后台",
        "到点我会",
        "先确认",
        "这就去发",
        "马上发给",
    ];
    if zh_markers.iter().any(|m| reply.contains(m)) {
        return true;
    }
    let en_markers = [
        "i'll send",
        "i will send",
        "i've started",
        "i have started",
        "i'm dispatching",
        "i am dispatching",
        "i am checking",
        "i'm checking",
        "let me send",
        "will run",
        "i've scheduled",
        "i have scheduled",
    ];
    en_markers.iter().any(|m| lower.contains(m))
}

/// Summary snapshot for the pinned first-row Coco entry across Mac, iPhone, and TUI.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CocoSummarySnapshot {
    pub latest_seq: i64,
    pub read_seq: i64,
    pub generation: i64,
    pub unread: bool,
    pub working: bool,
    pub active_jobs_count: usize,
    pub last_text: String,
    pub last_role: String,
    pub last_event_kind: String,
    pub mtime_secs: f64,
}

/// A projected user-visible message item for `coco:main`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CocoMessageItem {
    pub seq: i64,
    pub event_id: String,
    pub role: String,
    pub kind: String,
    pub text: String,
    pub ts_secs: f64,
    pub created_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_job_id: Option<String>,
}

/// Result returned from a single front-office turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FrontOfficeTurnOutcome {
    pub reply: String,
    pub user_event_seq: i64,
    pub assistant_event_seq: i64,
    pub spawned_job_ids: Vec<String>,
    pub tool_calls_executed: Vec<String>,
    pub latency_ms: u64,
    pub model: String,
    pub canceled: bool,
}

struct ActiveTurn {
    cancel: Arc<AtomicBool>,
    started_at_ms: i64,
}

/// Tracks in-flight foreground turns so clients can display `working` status and
/// interrupt a slow LLM response without killing background worker jobs.
#[derive(Default)]
pub struct CocoTurnRegistry {
    turns: Mutex<HashMap<String, ActiveTurn>>,
}

impl CocoTurnRegistry {
    pub fn global() -> &'static Self {
        static REG: OnceLock<CocoTurnRegistry> = OnceLock::new();
        REG.get_or_init(CocoTurnRegistry::default)
    }

    pub fn begin(&self, thread_id: &str) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.turns.lock() {
            if let Some(prev) = guard.insert(
                thread_id.to_string(),
                ActiveTurn {
                    cancel: Arc::clone(&cancel),
                    started_at_ms: now_unix_ms(),
                },
            ) {
                prev.cancel.store(true, Ordering::SeqCst);
            }
        }
        cancel
    }

    pub fn finish(&self, thread_id: &str, token: &Arc<AtomicBool>) {
        if let Ok(mut guard) = self.turns.lock() {
            if guard
                .get(thread_id)
                .is_some_and(|cur| Arc::ptr_eq(&cur.cancel, token))
            {
                guard.remove(thread_id);
            }
        }
    }

    pub fn cancel(&self, thread_id: &str) -> bool {
        if let Ok(guard) = self.turns.lock() {
            if let Some(active) = guard.get(thread_id) {
                active.cancel.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    pub fn is_working(&self, thread_id: &str) -> bool {
        self.turns
            .lock()
            .ok()
            .is_some_and(|guard| guard.contains_key(thread_id))
    }

    pub fn active_started_at_ms(&self, thread_id: &str) -> Option<i64> {
        self.turns
            .lock()
            .ok()
            .and_then(|g| g.get(thread_id).map(|t| t.started_at_ms))
    }
}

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
    let (last_text, last_role, last_event_kind, mtime_ms) = match last_ev {
        Some(ev) => (
            collapse_single_line(&ev.text),
            ev.role,
            ev.kind,
            ev.created_at_ms,
        ),
        None => (String::new(), String::new(), String::new(), updated_ms),
    };
    CocoSummarySnapshot {
        latest_seq,
        read_seq,
        generation,
        unread: latest_seq > read_seq && last_role == "assistant",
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

/// Spawns a detached `corral coco run-job <job_id>` worker process.
/// Resolves the `corral` CLI binary even when invoked from `corral-tui-rs`.
pub fn spawn_detached_coco_worker(job_id: &str) -> Result<()> {
    let exe = resolve_corral_cli_binary()?;
    let mut cmd = Command::new(exe);
    cmd.args(["coco", "run-job", job_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let _child = cmd
        .spawn()
        .context("failed to spawn detached coco worker")?;
    Ok(())
}

fn resolve_corral_cli_binary() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let name = exe
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "corral"
            || name == "corral-rs"
            || name == "corral.exe"
            || name == "corral-rs.exe"
        {
            return Ok(exe);
        }
        if let Some(parent) = exe.parent() {
            for candidate in ["corral-rs", "corral", "corral-rs.exe", "corral.exe"] {
                let p = parent.join(candidate);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for candidate in ["corral", "corral-rs", "corral.exe"] {
                let p = dir.join(candidate);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Ok(PathBuf::from("corral"))
}

/// Runs a front-office turn against the default configured LLM gateway.
/// Assumes caller may already have recorded `user_message` if `existing_user_seq` is `Some`.
pub fn run_frontoffice_turn(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    cancel: Arc<AtomicBool>,
) -> Result<FrontOfficeTurnOutcome> {
    let cfg = LlmGatewayConfig::load()
        .ok_or_else(|| anyhow::anyhow!("LLM gateway not configured for Coco front-office"))?;
    let mut model = cfg.resolve_coco_model(FRONTOFFICE_TIMEOUT_SECS);
    let mut active_model = model.clone();
    let outcome = run_frontoffice_turn_with_llm(
        coco_dir,
        thread_id,
        user_text,
        command_id,
        existing_user_seq,
        actor,
        &model,
        cancel,
        |messages, tools| match call_gateway_chat_tools(
            &cfg,
            &active_model,
            messages,
            tools,
            FRONTOFFICE_MAX_TOKENS,
            FRONTOFFICE_TIMEOUT_SECS,
        ) {
            Err(err)
                if err.contains("HTTP 403")
                    && !cfg.model.trim().is_empty()
                    && !active_model.eq_ignore_ascii_case(cfg.model.trim()) =>
            {
                active_model = cfg.model.trim().to_string();
                call_gateway_chat_tools(
                    &cfg,
                    &active_model,
                    messages,
                    tools,
                    FRONTOFFICE_MAX_TOKENS,
                    FRONTOFFICE_TIMEOUT_SECS,
                )
            }
            other => other,
        },
        spawn_detached_coco_worker,
    )?;
    model = active_model;
    let mut out = outcome;
    out.model = model;
    Ok(out)
}

/// Core front-office loop with injectable LLM caller and worker spawner for deterministic tests.
#[allow(clippy::too_many_arguments)]
pub fn run_frontoffice_turn_with_llm<F, S>(
    coco_dir: &Path,
    thread_id: &str,
    user_text: &str,
    command_id: Option<&str>,
    existing_user_seq: Option<i64>,
    actor: &str,
    model_name: &str,
    cancel: Arc<AtomicBool>,
    mut llm_call: F,
    mut spawn_job: S,
) -> Result<FrontOfficeTurnOutcome>
where
    F: FnMut(&[Value], &[Value]) -> Result<GatewayChatResult, String>,
    S: FnMut(&str) -> Result<()>,
{
    let t0 = Instant::now();
    let user_seq = match existing_user_seq {
        Some(seq) => seq,
        None => record_user_message(coco_dir, thread_id, user_text, command_id, actor)?.seq,
    };

    if cancel.load(Ordering::SeqCst) {
        return Ok(FrontOfficeTurnOutcome {
            reply: String::new(),
            user_event_seq: user_seq,
            assistant_event_seq: 0,
            spawned_job_ids: Vec::new(),
            tool_calls_executed: Vec::new(),
            latency_ms: t0.elapsed().as_millis() as u64,
            model: model_name.to_string(),
            canceled: true,
        });
    }

    let mut messages = build_frontoffice_messages(coco_dir, thread_id, user_seq, user_text)?;
    let tools = frontoffice_tools_schema();
    let mut spawned_job_ids = Vec::new();
    let mut spawned_job_keys: HashMap<(String, String), String> = HashMap::new();
    let mut tool_calls_executed = Vec::new();
    let mut final_reply = String::new();
    let mut correction_attempted = false;

    loop {
        for round in 0..=MAX_TOOL_ROUNDS {
            if cancel.load(Ordering::SeqCst) {
                return Ok(FrontOfficeTurnOutcome {
                    reply: String::new(),
                    user_event_seq: user_seq,
                    assistant_event_seq: 0,
                    spawned_job_ids,
                    tool_calls_executed,
                    latency_ms: t0.elapsed().as_millis() as u64,
                    model: model_name.to_string(),
                    canceled: true,
                });
            }
            let active_tools: &[Value] = if round < MAX_TOOL_ROUNDS { &tools } else { &[] };
            let res = llm_call(&messages, active_tools)
                .map_err(|e| anyhow::anyhow!("Coco front-office LLM call failed: {e}"))?;

            if res.tool_calls.is_empty() || round >= MAX_TOOL_ROUNDS {
                final_reply = res.content.unwrap_or_default().trim().to_string();
                break;
            }

            // Preserve assistant tool_calls turn in message history for follow-up round.
            let tc_json: Vec<Value> = res
                .tool_calls
                .iter()
                .map(|tc| {
                    json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments,
                        }
                    })
                })
                .collect();
            let mut assistant_msg = json!({
                "role": "assistant",
                "tool_calls": tc_json,
            });
            if let Some(ref c) = res.content {
                if !c.trim().is_empty() {
                    assistant_msg["content"] = Value::String(c.clone());
                }
            }
            messages.push(assistant_msg);

            for tc in &res.tool_calls {
                tool_calls_executed.push(tc.name.clone());
                let args: Value = serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                let tool_output = execute_frontoffice_tool(
                    coco_dir,
                    thread_id,
                    &tc.name,
                    &args,
                    actor,
                    &mut spawn_job,
                    &mut spawned_job_ids,
                    &mut spawned_job_keys,
                );
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "content": tool_output,
                }));
            }
        }

        // Deterministic anti-hallucination verification pass: if the model promised
        // or claimed an action without executing a single tool, trigger one corrective round.
        if tool_calls_executed.is_empty()
            && spawned_job_ids.is_empty()
            && claims_unexecuted_action(&final_reply)
        {
            if !correction_attempted {
                correction_attempted = true;
                messages.push(json!({
                    "role": "assistant",
                    "content": final_reply,
                }));
                messages.push(json!({
                    "role": "user",
                    "content": "VERIFICATION FAILED: Your draft claimed you are executing, scheduling, or sending an action, yet you called ZERO tools. You MUST either call spawn_background_job / schedule_background_job / add_matter right now, OR reply honestly explaining what could not be done without promising unexecuted work.",
                }));
                continue;
            }
            final_reply = HONEST_UNEXECUTED_FALLBACK.to_string();
        }
        break;
    }

    if final_reply.is_empty() {
        final_reply = if !spawned_job_ids.is_empty() {
            "已在后台启动任务，完成后我会在这里告诉你。".to_string()
        } else {
            "收到。".to_string()
        };
    }

    if cancel.load(Ordering::SeqCst) {
        return Ok(FrontOfficeTurnOutcome {
            reply: String::new(),
            user_event_seq: user_seq,
            assistant_event_seq: 0,
            spawned_job_ids,
            tool_calls_executed,
            latency_ms: t0.elapsed().as_millis() as u64,
            model: model_name.to_string(),
            canceled: true,
        });
    }

    let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
    let assistant_ev = tl.append_event(NewCocoEvent {
        thread_id,
        command_id: None,
        kind: "assistant_message",
        visibility: "user",
        role: "assistant",
        text: &final_reply,
        payload_json: Some(
            &json!({
                "frontoffice": true,
                "model": model_name,
                "tools": tool_calls_executed,
                "spawned_jobs": spawned_job_ids,
            })
            .to_string(),
        ),
        source_loop_id: None,
        source_job_id: None,
        source_turn_id: None,
        actor: "coco-frontoffice",
    })?;
    // Advance read cursor when the user just received an interactive response.
    let _ = tl.mark_thread_read(thread_id, assistant_ev.seq);
    crate::attention::notify_daemon_wake();

    Ok(FrontOfficeTurnOutcome {
        reply: final_reply,
        user_event_seq: user_seq,
        assistant_event_seq: assistant_ev.seq,
        spawned_job_ids,
        tool_calls_executed,
        latency_ms: t0.elapsed().as_millis() as u64,
        model: model_name.to_string(),
        canceled: false,
    })
}

fn build_frontoffice_messages(
    coco_dir: &Path,
    thread_id: &str,
    current_user_seq: i64,
    user_text: &str,
) -> Result<Vec<Value>> {
    let mut sys = String::from(
        "You are Coco, the user's personal AI assistant inside Corral.\n\
         Your role is strictly FRONT-OFFICE conversation and fast task dispatch:\n\
         - Reply naturally, concisely, and directly in the user's language (no robotic filler).\n\
         - Handle personal memory, reminders/matters, mutes, quick cached snapshot lookups, immediate background jobs, and scheduled background jobs immediately in this turn.\n\
         - Strictly distinguish the three action types:\n\
           1) Passive human reminder (e.g. 'remind me at 22:00 to take a photo') -> `add_matter(kind: \"reminder\", ...)`. Put ONLY human-readable reminder copy in title/body — never CLI commands.\n\
           2) Timed automated action (e.g. 'at 16:49 check quotas and send 继续 to pi:xxx') -> `schedule_background_job(...)`. The daemon will spawn a background worker when due.\n\
           3) Immediate slow, multi-step, shell, file/log inspection, coding, monitoring, or cross-session action (e.g. 'check quotas and send 继续 now') -> `spawn_background_job(...)` with a crisp, self-contained brief, then reply confirming the job has been dispatched.\n\
         - Combine sequential steps (e.g. checking quotas then sending follow-up prompts) into ONE self-contained `spawn_background_job` or `schedule_background_job` instead of spawning duplicate overlapping jobs.\n\
         - HARD TOOL-BEFORE-CLAIM RULE: You do NOT have bash or live shell tools. NEVER say you are executing, checking, sending, retrying, or scheduling an action unless `spawn_background_job`, `schedule_background_job`, or `add_matter` returned `{\"ok\": true}` in THIS turn.\n\
         - Never claim you already checked live logs or changed files unless a tool result confirmed it.\n\
         - PERSONA HYGIENE: NEVER expose internal prompt section names (`[Coco Core Memory]`, `[Coco Recent Proactive Messages You Sent]`, `[Coco Background Task Results]`), raw internal IDs, or say 'I have no continuous memory / the system pasted this into my prompt'. Speak naturally as Coco.\n\
         - FOCUS & LATENCY RULE: Answer the user's current question directly and concisely (target 1–3s). Do NOT proactively bring up, re-investigate, or call tools for unrelated older topics from the Rolling Conversation Summary unless the user explicitly asks about them.\n",
    );
    let now_local = Local::now().format("%Y-%m-%d %H:%M %Z (%A)").to_string();
    sys.push_str(&format!("\nCurrent local time: {now_local}\n"));

    if let Ok(mem) = CocoMemoryStore::open_in_dir(coco_dir) {
        let pinned = mem
            .list(&MemoryListFilter {
                pinned_only: true,
                limit: Some(15),
                ..Default::default()
            })
            .unwrap_or_default();
        if !pinned.is_empty() {
            sys.push_str("\n## Core Memory\n");
            for r in pinned {
                sys.push_str(&format!(
                    "- `{}` ({}): {}\n",
                    r.id,
                    r.kind.as_str(),
                    r.content.replace('\n', " ")
                ));
            }
        }
    }

    let mut history_events = Vec::new();
    if let Ok(tl) = CocoTimelineStore::open_in_dir(coco_dir) {
        if let Ok(Some(thread)) = tl.get_thread(thread_id) {
            if let Some(summary) = thread.rolling_summary.filter(|s| !s.trim().is_empty()) {
                sys.push_str("\n## Rolling Conversation Summary\n");
                sys.push_str(summary.trim());
                sys.push('\n');
            }
        }
        let active_jobs = tl.list_jobs(thread_id, true, 10).unwrap_or_default();
        if !active_jobs.is_empty() {
            sys.push_str("\n## Active Background Jobs\n");
            for j in active_jobs {
                sys.push_str(&format!(
                    "- `{}` [{}] {}\n",
                    j.job_id,
                    j.status,
                    j.title.replace('\n', " ")
                ));
            }
        }
        let open_matters = tl
            .list_matters(thread_id, Some("open"), 10)
            .unwrap_or_default();
        if !open_matters.is_empty() {
            sys.push_str("\n## Open Reminders & Watches\n");
            for m in open_matters {
                sys.push_str(&format!(
                    "- `{}` ({}) {}\n",
                    m.matter_id,
                    m.kind,
                    m.title.replace('\n', " ")
                ));
            }
        }
        let mutes = tl.list_mutes(thread_id).unwrap_or_default();
        if !mutes.is_empty() {
            sys.push_str("\n## Active Topic Mutes\n");
            for m in mutes.iter().take(10) {
                sys.push_str(&format!("- `{}`: {}\n", m.mute_id, m.topic_pattern));
            }
        }
        if let Ok(internal) = tl.list_recent_internal_events(thread_id, 5) {
            if !internal.is_empty() {
                sys.push_str(
                    "\n## Recent System Context (Internal)\n\
                     Use only if relevant (e.g. explaining why a reminder was missed/expired while Coco was disabled); never quote internal headers.\n",
                );
                for ev in internal {
                    let ts = Local
                        .timestamp_millis_opt(ev.created_at_ms)
                        .single()
                        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| ev.created_at_ms.to_string());
                    sys.push_str(&format!("- [{ts}] {}\n", ev.text.replace('\n', " ")));
                }
            }
        }
        if let Ok(recent) = tl.list_recent_events(thread_id, CONTEXT_EVENT_LIMIT) {
            history_events = recent;
        }
    }

    let mut messages = vec![json!({ "role": "system", "content": sys })];
    let mut saw_current_user = false;
    for ev in history_events {
        if ev.seq == current_user_seq {
            saw_current_user = true;
        }
        if ev.seq > current_user_seq || (ev.role != "user" && ev.role != "assistant") {
            continue;
        }
        let role = if ev.role == "user" {
            "user"
        } else {
            "assistant"
        };
        let text = match ev.kind.as_str() {
            "job_completed" => format!("[Background job completed] {}", ev.text),
            "job_failed" => format!("[Background job failed] {}", ev.text),
            _ => ev.text,
        };
        messages.push(json!({ "role": role, "content": text }));
    }
    if !saw_current_user {
        messages.push(json!({ "role": "user", "content": user_text }));
    }
    Ok(messages)
}

fn frontoffice_tools_schema() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "remember_memory",
                "description": "Save or update a durable personal fact, preference, decision, or note.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Stable dotted key, e.g. user.name or pref.reply_style" },
                        "kind": { "type": "string", "enum": ["profile", "preference", "fact", "decision", "person", "note"] },
                        "content": { "type": "string" },
                        "pinned": { "type": "boolean" }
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
                "description": "Read cached AI provider quota snapshot instantly (<5ms).",
                "parameters": { "type": "object", "properties": {} }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "add_matter",
                "description": "Create a passive human reminder, commitment, session watch, or scheduled background job.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["reminder", "commitment", "session_watch", "scheduled_job"] },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "in_minutes": { "type": "integer", "description": "Relative delay in minutes from now" },
                        "due_at_iso": { "type": "string", "description": "Optional ISO-8601 timestamp" },
                        "watch_session_key": { "type": "string" },
                        "watch_cwd_match": { "type": "string" },
                        "cwd": { "type": "string", "description": "Optional working directory for scheduled_job" },
                        "runtime": { "type": "string", "description": "Optional runtime preference for scheduled_job: pi, claude, codex, opencode" }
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
                "description": "List, snooze, complete, or dismiss reminders/watches.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "snooze", "done", "dismiss"] },
                        "matter_id": { "type": "string" },
                        "in_minutes": { "type": "integer" }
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
                        "reason": { "type": "string" }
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

#[allow(clippy::too_many_arguments)]
fn execute_frontoffice_tool<S>(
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
            let pinned = args
                .get("pinned")
                .and_then(Value::as_bool)
                .unwrap_or(matches!(kind, crate::coco_memory::MemoryKind::Profile));
            let mut store = CocoMemoryStore::open_in_dir(coco_dir)?;
            let rec = store.upsert(MemoryUpsert {
                id: (!id.is_empty()).then(|| id.to_string()),
                kind,
                pinned: Some(pinned),
                content: content.to_string(),
                tags: Vec::new(),
                source: actor.to_string(),
                actor: "coco-frontoffice".to_string(),
                expected_revision: None,
                expires_at: None,
            })?;
            Ok(json!({ "ok": true, "id": rec.id, "pinned": rec.pinned }))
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
        "add_matter" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("reminder");
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let body = args.get("body").and_then(Value::as_str).unwrap_or("");
            let due_at_ms = if let Some(mins) = args.get("in_minutes").and_then(Value::as_i64) {
                Some(now_unix_ms() + mins.max(1) * 60_000)
            } else if let Some(iso) = args.get("due_at_iso").and_then(Value::as_str) {
                chrono::DateTime::parse_from_rfc3339(iso.trim())
                    .ok()
                    .map(|dt| dt.timestamp_millis())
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
            let due_at_ms = if let Some(mins) = args.get("in_minutes").and_then(Value::as_i64) {
                Some(now_unix_ms() + mins.max(1) * 60_000)
            } else if let Some(iso) = args.get("due_at_iso").and_then(Value::as_str) {
                chrono::DateTime::parse_from_rfc3339(iso.trim())
                    .ok()
                    .map(|dt| dt.timestamp_millis())
            } else {
                None
            };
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
                    let list = tl.list_matters(thread_id, Some("open"), 20)?;
                    Ok(json!({ "count": list.len(), "matters": list }))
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
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let mute = tl.add_mute(thread_id, topic, reason, None, actor)?;
            Ok(json!({ "ok": true, "mute_id": mute.mute_id, "topic": mute.topic_pattern }))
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
            let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
            let updated = tl.finish_job(job_id, "canceled", "Canceled via Coco.", actor)?;
            Ok(json!({ "ok": updated.is_some(), "job_id": job_id }))
        }
        other => Ok(json!({ "ok": false, "error": format!("unknown tool: {other}") })),
    })();

    match result {
        Ok(v) => v.to_string(),
        Err(e) => json!({ "ok": false, "error": e.to_string() }).to_string(),
    }
}

fn read_cached_sessions_snapshot(args: &Value) -> Value {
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

fn read_cached_quota_snapshot() -> Value {
    let path = cache_dir().join("subswap-tui-snapshot.json");
    match fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        Some(v) => v,
        None => json!({ "available": false, "note": "No cached quota snapshot yet." }),
    }
}

fn collapse_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Convenience helper returning the default Coco workspace directory.
pub fn default_coco_dir() -> PathBuf {
    coco_workspace_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_gateway::ToolCall;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "corral-coco-frontoffice-test-{name}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fast_direct_reply_commits_user_and_assistant_atomically() {
        let dir = temp_dir("direct");
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "你好",
            Some("cmd-1"),
            None,
            "test",
            "mock-fast",
            cancel,
            |_msgs, _tools| {
                Ok(GatewayChatResult {
                    content: Some("你好 Max，有什么我可以帮你的？".into()),
                    tool_calls: Vec::new(),
                    model: Some("mock-fast".into()),
                })
            },
            |_job_id| Ok(()),
        )
        .unwrap();

        assert!(!outcome.canceled);
        assert_eq!(outcome.reply, "你好 Max，有什么我可以帮你的？");
        assert!(outcome.spawned_job_ids.is_empty());
        let (items, latest_seq, _) =
            project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].role, "user");
        assert_eq!(items[1].role, "assistant");
        assert_eq!(latest_seq, outcome.assistant_event_seq);
        let snap = coco_summary_snapshot(&dir, false);
        assert!(!snap.unread);
        assert_eq!(snap.last_role, "assistant");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_task_spawns_background_job_and_replies_immediately() {
        let dir = temp_dir("spawn");
        let cancel = Arc::new(AtomicBool::new(false));
        let round = AtomicUsize::new(0);
        let spawned = Mutex::new(Vec::new());

        let outcome = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "帮我检查那两个额度用完的 pi 会话，恢复后发继续",
            Some("cmd-2"),
            None,
            "test",
            "mock-fast",
            cancel,
            |msgs, tools| {
                let r = round.fetch_add(1, Ordering::SeqCst);
                if r == 0 {
                    assert!(!tools.is_empty());
                    Ok(GatewayChatResult {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tc_1".into(),
                            name: "spawn_background_job".into(),
                            arguments: json!({
                                "title": "监控 Pi 额度并续跑",
                                "prompt": "Check exhausted pi sessions and send continue when recovered."
                            })
                            .to_string(),
                        }],
                        model: Some("mock-fast".into()),
                    })
                } else {
                    assert!(msgs.iter().any(|m| m.get("role").and_then(Value::as_str) == Some("tool")));
                    Ok(GatewayChatResult {
                        content: Some("好，我已经放到后台盯着那两个 Pi 会话了，额度恢复后发完继续再告诉你。".into()),
                        tool_calls: Vec::new(),
                        model: Some("mock-fast".into()),
                    })
                }
            },
            |job_id| {
                spawned.lock().unwrap().push(job_id.to_string());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(outcome.spawned_job_ids.len(), 1);
        assert_eq!(spawned.lock().unwrap().len(), 1);
        assert!(outcome.reply.contains("后台"));

        let snap = coco_summary_snapshot(&dir, false);
        assert_eq!(snap.active_jobs_count, 1);

        // When worker finishes, outcome appears cleanly in canonical timeline.
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let job_id = outcome.spawned_job_ids[0].clone();
        tl.finish_job(&job_id, "completed", "已发送继续指令", "coco-worker")
            .unwrap();
        let (items, _, _) = project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].kind, "job_completed");
        assert!(items[2].text.contains("已发送继续指令"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_matter_and_mute_tools_execute_locally() {
        let dir = temp_dir("tools");
        let mut spawned = Vec::new();
        let mut spawned_keys = HashMap::new();
        let mut noop = |_id: &str| Ok(());
        let r1 = execute_frontoffice_tool(
            &dir,
            DEFAULT_THREAD_ID,
            "remember_memory",
            &json!({"id":"user.name","kind":"profile","content":"Max"}),
            "test",
            &mut noop,
            &mut spawned,
            &mut spawned_keys,
        );
        assert!(r1.contains("\"ok\":true"));

        let r2 = execute_frontoffice_tool(
            &dir,
            DEFAULT_THREAD_ID,
            "add_matter",
            &json!({"kind":"reminder","title":"拍路由器照片","in_minutes":60}),
            "test",
            &mut noop,
            &mut spawned,
            &mut spawned_keys,
        );
        assert!(r2.contains("\"ok\":true"));

        let r3 = execute_frontoffice_tool(
            &dir,
            DEFAULT_THREAD_ID,
            "add_mute",
            &json!({"topic":"noisy build"}),
            "test",
            &mut noop,
            &mut spawned,
            &mut spawned_keys,
        );
        assert!(r3.contains("\"ok\":true"));

        // Duplicate spawn_background_job in the same turn must deduplicate.
        let job_args = json!({"title":"Check quotas","prompt":"Run corral quotas --json"});
        let j1 = execute_frontoffice_tool(
            &dir,
            DEFAULT_THREAD_ID,
            "spawn_background_job",
            &job_args,
            "test",
            &mut noop,
            &mut spawned,
            &mut spawned_keys,
        );
        let j2 = execute_frontoffice_tool(
            &dir,
            DEFAULT_THREAD_ID,
            "spawn_background_job",
            &job_args,
            "test",
            &mut noop,
            &mut spawned,
            &mut spawned_keys,
        );
        assert!(j1.contains("\"ok\":true"));
        assert!(j2.contains("\"deduplicated\":true"));
        assert_eq!(spawned.len(), 1);

        let mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
        assert_eq!(mem.search("Max", None, 5).unwrap().len(), 1);
        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        assert_eq!(
            tl.list_matters(DEFAULT_THREAD_ID, Some("open"), 5)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(tl.list_mutes(DEFAULT_THREAD_ID).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canceled_turn_skips_assistant_commit() {
        let dir = temp_dir("cancel");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_in = Arc::clone(&cancel);
        let outcome = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "Cancel me",
            Some("cmd-c"),
            None,
            "test",
            "mock-fast",
            cancel,
            move |_msgs, _tools| {
                cancel_in.store(true, Ordering::SeqCst);
                Ok(GatewayChatResult {
                    content: Some("Should not commit".into()),
                    tool_calls: Vec::new(),
                    model: Some("mock-fast".into()),
                })
            },
            |_job_id| Ok(()),
        )
        .unwrap();

        assert!(outcome.canceled);
        assert_eq!(outcome.assistant_event_seq, 0);
        let (items, _, _) = project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].role, "user");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn coco_settings_default_off_and_roundtrip() {
        let dir = temp_dir("settings");
        let path = dir.join("coco.json");
        assert!(!load_coco_settings_from(&path).enabled);
        let cfg = CocoSettings {
            enabled: true,
            model: Some("chat-fast".to_string()),
        };
        save_coco_settings_to(&path, &cfg).unwrap();
        let loaded = load_coco_settings_from(&path);
        assert!(loaded.enabled);
        assert_eq!(loaded.model.as_deref(), Some("chat-fast"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn anti_hallucination_triggers_correction_and_honest_fallback() {
        let dir = temp_dir("anti-hallucination");
        let cancel = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = Arc::clone(&calls);

        // 1) Model lies twice -> replaced with honest fallback.
        let outcome = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "帮我给 pi:abc 发一句继续",
            Some("cmd-lie"),
            None,
            "test",
            "mock-fast",
            cancel,
            move |msgs, _tools| {
                let n = calls_in.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    assert!(msgs.last().unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .contains("VERIFICATION FAILED"));
                }
                Ok(GatewayChatResult {
                    content: Some("我现在就补发，发完把结果告诉你。".into()),
                    tool_calls: Vec::new(),
                    model: Some("mock-fast".into()),
                })
            },
            |_job_id| Ok(()),
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(outcome.reply, HONEST_UNEXECUTED_FALLBACK);
        assert!(outcome.spawned_job_ids.is_empty());

        // 2) Model lies on draft 1, then calls spawn_background_job on corrective retry.
        let cancel2 = Arc::new(AtomicBool::new(false));
        let calls2 = Arc::new(AtomicUsize::new(0));
        let calls2_in = Arc::clone(&calls2);
        let spawned = Arc::new(Mutex::new(Vec::<String>::new()));
        let spawned_in = Arc::clone(&spawned);
        let outcome2 = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "帮我补发",
            Some("cmd-retry"),
            None,
            "test",
            "mock-fast",
            cancel2,
            move |_msgs, _tools| {
                let n = calls2_in.fetch_add(1, Ordering::SeqCst);
                match n {
                    0 => Ok(GatewayChatResult {
                        content: Some("我现在就发。".into()),
                        tool_calls: Vec::new(),
                        model: Some("mock-fast".into()),
                    }),
                    1 => Ok(GatewayChatResult {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call_fix".into(),
                            name: "spawn_background_job".into(),
                            arguments:
                                json!({"title":"Send continue","prompt":"Send 继续 to pi:abc"})
                                    .to_string(),
                        }],
                        model: Some("mock-fast".into()),
                    }),
                    _ => Ok(GatewayChatResult {
                        content: Some("已在后台启动补发任务。".into()),
                        tool_calls: Vec::new(),
                        model: Some("mock-fast".into()),
                    }),
                }
            },
            move |job_id| {
                spawned_in.lock().unwrap().push(job_id.to_string());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome2.spawned_job_ids.len(), 1);
        assert_eq!(spawned.lock().unwrap().len(), 1);
        assert_eq!(outcome2.reply, "已在后台启动补发任务。");
        assert!(claims_unexecuted_action("我现在就补发"));
        assert!(claims_unexecuted_action("I'll send that right away"));
        assert!(!claims_unexecuted_action("你好，有什么可以帮你的？"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedule_background_job_tool_creates_scheduled_job_matter() {
        let dir = temp_dir("schedule-tool");
        let cancel = Arc::new(AtomicBool::new(false));
        let step = Arc::new(AtomicUsize::new(0));
        let step_in = Arc::clone(&step);
        let outcome = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "10分钟后帮我检查额度并发送继续",
            Some("cmd-sched"),
            None,
            "test",
            "mock-fast",
            cancel,
            move |_msgs, _tools| {
                let n = step_in.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(GatewayChatResult {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call_sched".into(),
                            name: "schedule_background_job".into(),
                            arguments: json!({
                                "title": "Quota recovery continue",
                                "prompt": "Check corral quotas --json and submit 继续",
                                "in_minutes": 10
                            })
                            .to_string(),
                        }],
                        model: Some("mock-fast".into()),
                    })
                } else {
                    Ok(GatewayChatResult {
                        content: Some("已安排 10 分钟后的后台执行任务。".into()),
                        tool_calls: Vec::new(),
                        model: Some("mock-fast".into()),
                    })
                }
            },
            |_job_id| Ok(()),
        )
        .unwrap();
        assert_eq!(outcome.tool_calls_executed, vec!["schedule_background_job"]);
        let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        let matters = tl
            .list_matters(DEFAULT_THREAD_ID, Some("open"), 10)
            .unwrap();
        assert_eq!(matters.len(), 1);
        assert_eq!(matters[0].kind, "scheduled_job");
        assert!(matters[0].body.contains("corral quotas"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn internal_lifecycle_events_stay_hidden_from_ui_and_unread_but_reach_system_prompt() {
        let dir = temp_dir("internal-ctx");
        let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
        tl.append_event_at(
            NewCocoEvent {
                thread_id: DEFAULT_THREAD_ID,
                command_id: None,
                kind: "lifecycle",
                visibility: "internal",
                role: "system",
                text: "Coco 开关已关闭（关闭期间暂停主动提醒与后台定时触发）。",
                payload_json: None,
                source_loop_id: None,
                source_job_id: None,
                source_turn_id: None,
                actor: "coco-settings",
            },
            1_798_019_100_000,
        )
        .unwrap();

        let (items, latest_seq, _) =
            project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
        assert!(items.is_empty());
        assert_eq!(latest_seq, 0);
        assert!(!coco_summary_snapshot(&dir, false).unread);

        let msgs = build_frontoffice_messages(&dir, DEFAULT_THREAD_ID, 1, "为什么晚了？").unwrap();
        let sys_prompt = msgs[0]["content"].as_str().unwrap();
        assert!(sys_prompt.contains("Recent System Context (Internal)"));
        assert!(sys_prompt.contains("Coco 开关已关闭"));
        assert!(sys_prompt.contains("FOCUS & LATENCY RULE"));
        let _ = fs::remove_dir_all(&dir);
    }
}
