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

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::{Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::coco_memory::{CocoMemoryStore, MemoryListFilter, MemoryUpsert};
use crate::coco_timeline::{
    now_unix_ms, CocoEvent, CocoJob, CocoTimelineStore, NewCocoEvent, NewCocoMatter, NewCocoTrace,
    DEFAULT_THREAD_ID,
};
use crate::llm_gateway::{
    call_coco_chat_tools_stream, coco_llm_available, resolve_coco_route, GatewayChatResult,
};
use crate::paths::{
    cache_dir, coco_workspace_dir, config_dir, corral_env, sidebar_snapshot_path, titles_path,
};
use crate::snapshot::{load_titles, SidebarSnapshot};

pub const COCO_MAIN_SESSION_KEY: &str = "coco:main";
pub const COCO_RUNTIME_ID: &str = "coco";
pub(super) const MAX_TOOL_ROUNDS: usize = 8;
pub(super) const FRONTOFFICE_TIMEOUT_SECS: u64 = 60;
pub(super) const FRONTOFFICE_MAX_TOKENS: u32 = 8192;
pub(super) const MAX_TOOL_OUTPUT_CHARS: usize = 6_000;
pub(super) const CONTEXT_EVENT_LIMIT: usize = 24;
pub(super) const MAX_HISTORY_CHARS: usize = 12_000;
pub(super) const MAX_HISTORY_MSG_CHARS: usize = 1_800;
pub(super) const MAX_INLINE_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_INLINE_TEXT_FILE_BYTES: usize = 16 * 1024;
pub(super) const STAGED_ATTACHMENT_TTL_MS: i64 = 10 * 60 * 1_000;
pub(super) const HONEST_UNEXECUTED_FALLBACK: &str = "我刚才未能成功派发后台执行任务，目前还没有对任何会话或外部状态做出操作。请再说一次具体要执行的内容，或直接指定需要执行的命令。";
pub(super) const HONEST_EMPTY_OR_MALFORMED_FALLBACK: &str = "抱歉，刚才这一轮模型响应被截断或输出了异常工具标记，未能生成有效回复，也没有改动你的任务。请再发一次。";

pub(super) const LEAKED_TOOL_MARKUP_MARKERS: &[&str] = &[
    "<|dsml|",
    "</|dsml|",
    "dsml|invoke",
    "dsml|parameter",
    "dsml|calls",
    "<tool_call>",
    "</tool_call>",
    "<function_calls>",
    "<invoke name=",
];

/// Normalizes fullwidth pipe variants and whitespace around DSML delimiters so both
/// `<｜DSML｜ invoke>` and `< | DSML | parameter>` are reliably detected.
fn normalize_markup_probe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let mapped = match ch {
            '｜' => '|',
            c => c.to_ascii_lowercase(),
        };
        if mapped.is_whitespace() {
            if matches!(out.chars().last(), Some('<' | '/' | '|')) {
                continue;
            }
            out.push(' ');
        } else if mapped == '|' && out.ends_with(' ') {
            out.pop();
            out.push('|');
        } else {
            out.push(mapped);
        }
    }
    out
}

/// Returns true when a model reply leaks raw internal tool-call markup (e.g. DeepSeek DSML)
/// instead of plain user-facing text.
pub fn contains_leaked_tool_markup(text: &str) -> bool {
    let probe = normalize_markup_probe(text);
    LEAKED_TOOL_MARKUP_MARKERS
        .iter()
        .any(|marker| probe.contains(marker))
}

/// Strips accidental echoed timestamp prefixes (e.g. `[16:33] `, `[12-27 16:33] `) and
/// trailing `(turn_meta: ...)` markers from assistant replies.
pub fn sanitize_assistant_reply(raw: &str) -> String {
    let mut s = raw.trim();
    while let Some(rest) = strip_leading_echoed_timestamp(s) {
        s = rest.trim_start();
    }
    let mut lines: Vec<&str> = s.lines().collect();
    while let Some(last) = lines.last() {
        let trimmed = last.trim();
        if trimmed.is_empty() || (trimmed.starts_with("(turn_meta:") && trimmed.ends_with(')')) {
            lines.pop();
        } else {
            break;
        }
    }
    lines.join("\n").trim().to_string()
}

fn strip_leading_echoed_timestamp(s: &str) -> Option<&str> {
    let (open_len, close_char) = if s.starts_with('[') {
        (1, ']')
    } else if s.starts_with('【') {
        ('【'.len_utf8(), '】')
    } else {
        return None;
    };
    let rest = &s[open_len..];
    let close_pos = rest.find(close_char)?;
    if close_pos == 0 || close_pos > 40 {
        return None;
    }
    let inner = rest[..close_pos].trim();
    if is_echoed_timestamp_tag(inner) {
        Some(&rest[close_pos + close_char.len_utf8()..])
    } else {
        None
    }
}

fn is_echoed_timestamp_tag(inner: &str) -> bool {
    let head = inner.split('·').next().unwrap_or(inner).trim();
    // Matches `HH:MM`, `HH:MM:SS`, `MM-DD HH:MM`, or `YYYY-MM-DD HH:MM[:SS]`.
    if !head.contains(':') {
        return false;
    }
    let parts: Vec<&str> = head.split_whitespace().collect();
    let time_part = match parts.as_slice() {
        [t] => *t,
        [d, t] => {
            let valid_date = d
                .split('-')
                .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()))
                && matches!(d.split('-').count(), 2 | 3);
            if !valid_date {
                return false;
            }
            *t
        }
        _ => return false,
    };
    let t_segs: Vec<&str> = time_part.split(':').collect();
    matches!(t_segs.len(), 2 | 3)
        && t_segs
            .iter()
            .all(|seg| (1..=2).contains(&seg.len()) && seg.chars().all(|c| c.is_ascii_digit()))
}

/// Converts raw front-office/gateway error strings into concise, user-friendly Chinese copy
/// so raw JSON payloads, LiteLLM stack traces, and internal IDs never appear in chat bubbles.
pub fn format_friendly_frontoffice_error(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("http 402")
        || lower.contains("more credits")
        || lower.contains("openrouter_credits")
    {
        "抱歉，刚才模型服务额度不足，暂时没法回复。请检查模型配额或切换可用线路后再试。".to_string()
    } else if lower.contains("http 429") || lower.contains("rate limit") || lower.contains("quota")
    {
        "抱歉，刚才模型服务触发了限流，暂时没能回复。稍等片刻再发一次试试。".to_string()
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("exit 28")
        || lower.contains("econnreset")
        || lower.contains("connection")
    {
        "抱歉，刚才连接模型服务超时或网络中断，没能收到回复。请再发一次试试。".to_string()
    } else if lower.contains("not configured") {
        "抱歉，当前还没有配置可用的模型后端，暂时无法回复。".to_string()
    } else {
        "抱歉，刚才响应出了点问题，没能正常回复。请再发一次试试。".to_string()
    }
}

/// Stateful filter around SSE text deltas that prevents raw internal tool-call markup
/// (`<｜DSML｜`, `<tool_call>`, etc.) and echoed `[HH:MM]` prefixes from flashing into the
/// live chat stream.
pub(super) struct StreamMarkupGuard {
    pending: String,
    muted: bool,
    at_start: bool,
    emitted_any: bool,
}

impl StreamMarkupGuard {
    fn new() -> Self {
        Self {
            pending: String::new(),
            muted: false,
            at_start: true,
            emitted_any: false,
        }
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.muted = false;
        self.at_start = true;
        self.emitted_any = false;
    }

    fn push<F: FnMut(&str), C: FnMut()>(&mut self, delta: &str, emit: &mut F, on_leak: &mut C) {
        if self.muted || delta.is_empty() {
            return;
        }
        self.pending.push_str(delta);
        if contains_leaked_tool_markup(&self.pending) {
            self.muted = true;
            self.pending.clear();
            if self.emitted_any {
                self.emitted_any = false;
                on_leak();
            }
            return;
        }
        if self.at_start {
            let trimmed_start = self.pending.trim_start();
            if trimmed_start.is_empty() {
                return;
            }
            if trimmed_start.starts_with('[') || trimmed_start.starts_with('【') {
                if let Some(rest) = strip_leading_echoed_timestamp(trimmed_start) {
                    self.pending = rest.trim_start().to_string();
                    self.at_start = false;
                    if self.pending.is_empty() {
                        return;
                    }
                } else if trimmed_start.len() < 36
                    && !trimmed_start.contains('\n')
                    && !trimmed_start.contains(']')
                    && !trimmed_start.contains('】')
                {
                    return;
                } else {
                    self.at_start = false;
                }
            } else {
                self.at_start = false;
            }
        }
        // Hold back only a trailing potential `<...` tag prefix (up to 32 bytes) so split
        // markup tokens across SSE chunks are caught before reaching the UI.
        if let Some(lt_pos) = self.pending.rfind('<') {
            let tail = &self.pending[lt_pos..];
            if tail.len() < 32 && !tail.contains('\n') && !tail.contains('>') {
                if lt_pos > 0 {
                    emit(&self.pending[..lt_pos]);
                    self.emitted_any = true;
                    self.pending = tail.to_string();
                }
                return;
            }
        }
        emit(&self.pending);
        self.emitted_any = true;
        self.pending.clear();
    }

    fn flush<F: FnMut(&str)>(&mut self, emit: &mut F) {
        if !self.muted && !self.pending.is_empty() && !contains_leaked_tool_markup(&self.pending) {
            let to_emit = if self.at_start {
                sanitize_assistant_reply(&self.pending)
            } else {
                self.pending.clone()
            };
            if !to_emit.is_empty() {
                emit(&to_emit);
                self.emitted_any = true;
            }
        }
        self.pending.clear();
    }
}

mod checkpoint;
mod messages;
mod projection;
mod registry;
mod settings;
mod snapshots;
#[cfg(test)]
mod tests;
mod tools;
mod turn;

pub use checkpoint::{
    collect_workspace_checkpoint_summary, format_failure_with_checkpoint, is_failover_eligible,
};
pub use projection::{coco_summary_snapshot, project_coco_conversation, record_user_message};
pub use registry::{
    cancel_coco_job, spawn_detached_coco_worker, terminate_worker_process_group, CocoTurnRegistry,
};
pub use settings::{
    coco_enabled, coco_frontoffice_active, coco_settings_path, frontoffice_available,
    is_coco_main_key, load_coco_settings, load_coco_settings_from, save_coco_settings,
    save_coco_settings_to, set_coco_enabled, CocoSettings,
};
pub use turn::{
    run_frontoffice_turn, run_frontoffice_turn_streaming,
    run_frontoffice_turn_streaming_with_clear, run_frontoffice_turn_with_attachments_and_llm,
    run_frontoffice_turn_with_llm,
};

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

/// A staged image or file uploaded to `coco:main` awaiting the paired `input.text` turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedCocoAttachment {
    pub path: String,
    pub is_image: bool,
    pub staged_at_ms: i64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub correction_triggered: bool,
}

/// Convenience helper returning the default Coco workspace directory.
pub fn default_coco_dir() -> PathBuf {
    coco_workspace_dir()
}
