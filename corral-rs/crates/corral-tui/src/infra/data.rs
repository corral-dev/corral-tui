//! Local data, SQLite layout persistence, and embedded in-process `seshkit-core` integration.
//!
//! When built with default feature `embedded-seshkit`, conversation histories are loaded
//! directly in-process via `seshkit-core` (zero subprocess fork, zero JSON roundtrip).

use crate::infra::tmux::{self, LiveHostEntry};
use chrono::{DateTime, Datelike, Local, TimeZone};
#[cfg(test)]
use rusqlite::params;
#[cfg(test)]
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(test)]
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

static READ_ONLY: AtomicBool = AtomicBool::new(false);

pub fn set_read_only(ro: bool) {
    READ_ONLY.store(ro, Ordering::SeqCst);
}

pub use corral_core::scanner::ACTIVE_RUNTIMES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttentionDot {
    Waiting,
    Working,
    Unread,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmartHeaderSurface {
    /// Inline section header inside the scrollable sidebar list.
    Inline { collapsed: bool },
    /// Stacked sticky header pinned to the top or bottom dock edge.
    StackedDock,
}

impl AttentionDot {
    /// Precedence rank for Smart List group rollup: Unread (red) > Waiting (yellow) > Working (green) > None.
    #[inline]
    pub const fn rollup_rank(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Working => 1,
            Self::Waiting => 2,
            Self::Unread => 3,
        }
    }

    /// Combine two dots keeping the higher-priority one (red > yellow > green > none).
    #[inline]
    pub const fn merge_rollup(self, other: Self) -> Self {
        if other.rollup_rank() > self.rollup_rank() {
            other
        } else {
            self
        }
    }

    /// Single source of truth for Smart List header status-dot visibility across
    /// inline headers and top/bottom stacked sticky-docked headers.
    #[inline]
    pub const fn header_dot(self, surface: SmartHeaderSurface) -> Self {
        match surface {
            SmartHeaderSurface::Inline { collapsed: false } => Self::None,
            SmartHeaderSurface::Inline { collapsed: true } | SmartHeaderSurface::StackedDock => {
                self
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickFilterMode {
    Off,
    Focus,
    Active,
}

impl QuickFilterMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Focus,
            Self::Focus => Self::Active,
            Self::Active => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off | Self::Focus => "Focus",
            Self::Active => "Active",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SessionItem {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub path: String,
    pub cwd: String,
    pub project_label: String,
    pub title: String,
    pub mtime: f64,
    pub live: bool,
    pub hosted_tmux_name: Option<String>,
    pub loop_count: Option<u64>,
    pub first_user_msg: String,
    pub last_user_msg: String,
    pub last_agent_msg: String,
    pub status_tag: String,
    pub completion_id: String,
    pub terminal_error_retryable: Option<bool>,
    pub event_time: Option<f64>,
    pub question_token: Option<String>,
    pub dot: AttentionDot,
    pub needs_attention: bool,
    pub delegated_run: Option<crate::infra::control::DelegatedRunInfo>,
}

#[derive(Clone, Debug)]
pub struct SplitGroup {
    pub group_id: String,
    pub collapsed: bool,
    pub pinned_at: Option<f64>,
    pub members: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaneViewMode {
    #[default]
    Chat,
    Terminal,
}

impl PaneViewMode {
    pub fn as_storage_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Terminal => "terminal",
        }
    }

    pub fn from_storage_str(val: &str) -> Self {
        if val.trim().eq_ignore_ascii_case("terminal") {
            Self::Terminal
        } else {
            Self::Chat
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ToolCallItem {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub summary: String,
    pub detail: String,
    pub status: String,
    pub output: String,
}

#[derive(Clone, Debug, Default)]
pub struct ConversationMessage {
    pub role: String,
    pub text: String,
    pub timestamp: Option<String>,
    pub ts_epoch: Option<f64>,
    pub tools: Vec<ToolCallItem>,
    pub turn_id: Option<usize>,
    pub phase: Option<String>,
    pub turn_duration_s: Option<f64>,
}

impl ConversationMessage {
    pub fn text_only(
        role: impl Into<String>,
        text: impl Into<String>,
        timestamp: Option<String>,
    ) -> Self {
        Self {
            role: role.into(),
            text: text.into(),
            timestamp,
            ts_epoch: None,
            tools: Vec::new(),
            turn_id: None,
            phase: None,
            turn_duration_s: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentCombo {
    pub runtime_id: String,
    pub cwd: String,
    pub project_label: String,
}

#[derive(Clone, Debug)]
pub struct WorkspaceData {
    pub sessions: HashMap<String, SessionItem>,
    pub order: Vec<String>,
    pub groups: Vec<SplitGroup>,
    pub pinned_sessions: HashMap<String, f64>,
    pub excluded_coco_keys: HashSet<String>,
    pub sidebar_width: u16,
    pub sidebar_visible: bool,
    pub smart_list_enabled: bool,
    pub default_pane_mode: PaneViewMode,
    pub show_agent_activity: bool,
    pub auto_collapse_completed_turns: bool,
    pub ui_lang_pref: crate::core::i18n::UiLangPref,
    pub layout_revision: i64,
    pub last_focus_key: String,
    pub last_project: String,
    pub loaded_from: String,
}

impl Default for WorkspaceData {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            order: Vec::new(),
            groups: Vec::new(),
            pinned_sessions: HashMap::new(),
            excluded_coco_keys: HashSet::new(),
            sidebar_width: 0,
            sidebar_visible: false,
            smart_list_enabled: false,
            default_pane_mode: PaneViewMode::Chat,
            show_agent_activity: false,
            auto_collapse_completed_turns: true,
            ui_lang_pref: crate::core::i18n::UiLangPref::Auto,
            layout_revision: 0,
            last_focus_key: String::new(),
            last_project: String::new(),
            loaded_from: String::new(),
        }
    }
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct SidebarSnapshotFile {
    #[serde(default, deserialize_with = "null_as_default")]
    order: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    sessions: HashMap<String, Vec<RawSession>>,
}

#[derive(Deserialize)]
struct RawSession {
    #[serde(default, deserialize_with = "null_as_default")]
    source: String,
    #[serde(default, deserialize_with = "null_as_default")]
    id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    short_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    keepalive_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    path: String,
    #[serde(default, deserialize_with = "null_as_default")]
    cwd: String,
    #[serde(default, deserialize_with = "null_as_default")]
    cwd_display: String,
    #[serde(default, deserialize_with = "null_as_default")]
    mtime: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    time_source: String,
    #[serde(default, deserialize_with = "null_as_default")]
    event_time: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    native_title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    fallback_title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    status_tag: String,
    #[serde(default, deserialize_with = "null_as_default")]
    completion_id: String,
    #[serde(default)]
    terminal_error_retryable: Option<bool>,
    #[serde(default, deserialize_with = "null_as_default")]
    live: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    first_user_msg: String,
    #[serde(default, deserialize_with = "null_as_default")]
    last_user_msg: String,
    #[serde(default, deserialize_with = "null_as_default")]
    last_agent_msg: String,
    #[serde(default)]
    last_msg_role: Option<String>,
    #[serde(default)]
    loop_count: Option<u64>,
}

pub use corral_core::paths::cache_dir;

/// Fast metadata fingerprint for `sidebar-snapshot.json`, `titles.json`, and
/// `session-attention.sqlite3` (+ WAL) so kqueue callbacks catch real-time dot updates
/// while skipping full 1,200+ session reloads when nothing changed.
pub fn snapshot_fingerprint() -> (u64, u64, u64) {
    let dir = cache_dir();
    let meta_sig = |name: &str| -> u64 {
        let Ok(m) = std::fs::metadata(dir.join(name)) else {
            return 0;
        };
        let secs = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        secs ^ m.len().wrapping_mul(0x9e37_79b9_7f4a_7c15)
    };
    let att_sig = meta_sig("session-attention.sqlite3")
        ^ meta_sig("session-attention.sqlite3-wal")
        ^ crate::infra::control::runs_db_fingerprint();
    (
        meta_sig("sidebar-snapshot.json"),
        meta_sig("titles.json"),
        att_sig,
    )
}

/// Fast backing-file freshness fingerprint for an open pane's conversation transcript.
///
/// Includes SQLite `-wal`/`-shm` sidecars (Cursor) and Antigravity's companion
/// `conversations/<cid>.db` (+ `-wal`). Returns `0` for shared-DB runtimes (`opencode`)
/// so writes from unrelated sessions never falsely invalidate an open OpenCode pane.
pub fn conversation_file_fingerprint(session: &SessionItem) -> u64 {
    corral_core::chat_projection::conversation_file_fingerprint(&session.runtime, &session.path)
}

/// Per-session freshness fingerprint for an open pane's conversation transcript.
///
/// Tracks scoped OpenCode SQLite metadata (`session_v2`, `session_message`, `session_part`)
/// without falsely invalidating on writes from unrelated OpenCode sessions.
pub fn conversation_session_fingerprint(session: &SessionItem) -> u64 {
    corral_core::chat_projection::conversation_session_fingerprint(
        &session.runtime,
        &session.id,
        &session.path,
    )
}

pub fn quick_start_path() -> PathBuf {
    if let Ok(p) = std::env::var("CORRAL_QUICK_START_PATH") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    corral_core::paths::config_dir().join("recent-session-combos.json")
}

pub fn now_epoch() -> f64 {
    corral_core::attention::now_unix_f64()
}

fn short_project_name(cwd: &str, cwd_display: &str) -> String {
    let raw = if !cwd.is_empty() { cwd } else { cwd_display };
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    trimmed
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

pub fn load_real_workspace(tombstones: &HashSet<String>) -> WorkspaceData {
    let dir = cache_dir();
    let mut data = WorkspaceData {
        sidebar_width: 39,
        sidebar_visible: true,
        smart_list_enabled: true,
        loaded_from: dir.display().to_string(),
        ..Default::default()
    };

    // Execute all independent local I/O (tmux subprocess, SQLite stores, JSON caches) in parallel.
    let (snap_opt, titles, (attention, views), active_runs, hosted_res, layout_loaded) =
        std::thread::scope(|s| {
            let h_hosted = s.spawn(corral_core::scanner::try_list_hosted_tmux_sessions);
            let h_att = s.spawn(|| load_attention_and_views(&dir));
            let h_titles = s.spawn(|| load_titles_cached(&dir));
            let h_runs = s.spawn(crate::infra::control::load_active_runs);
            let h_layout = s.spawn(|| {
                let mut ws = WorkspaceData {
                    sidebar_width: 39,
                    sidebar_visible: true,
                    smart_list_enabled: true,
                    ..Default::default()
                };
                SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3")).load_into(&mut ws);
                ws
            });

            let snap_path = dir.join("sidebar-snapshot.json");
            let snap_opt = std::fs::read(&snap_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SidebarSnapshotFile>(&bytes).ok());

            (
                snap_opt,
                h_titles.join().unwrap_or_default(),
                h_att.join().unwrap_or_default(),
                h_runs.join().unwrap_or_default(),
                h_hosted
                    .join()
                    .unwrap_or_else(|_| Err("hosted tmux query panicked".to_string())),
                h_layout.join().unwrap_or_default(),
            )
        });

    let now = now_epoch();
    let hosted_query_ok = hosted_res.is_ok();
    let hosted_sessions = hosted_res.unwrap_or_default();
    let claims = corral_core::scanner::build_hosted_identity_index(&hosted_sessions);
    let mut hosted: HashMap<String, LiveHostEntry> = HashMap::with_capacity(hosted_sessions.len());
    for h in hosted_sessions {
        let key = format!("{}:{}", h.runtime, h.ident);
        hosted.insert(
            key,
            LiveHostEntry {
                tmux_name: h.tmux_name,
                runtime: h.runtime,
                ident: h.ident,
                cwd: h.cwd,
                activity_ts: h.activity_ts,
            },
        );
    }
    let hosted_index = HostedIndex::build(&hosted);
    let mut matched_tmux_names: HashSet<String> = HashSet::with_capacity(hosted.len());

    if let Some(snap) = snap_opt {
        let est_sessions: usize = snap.sessions.values().map(Vec::len).sum();
        data.sessions.reserve(est_sessions);
        data.order = snap.order;
        for (rt_key, list) in snap.sessions {
            if !ACTIVE_RUNTIMES.contains(&rt_key.as_str()) {
                continue;
            }
            for raw in list {
                let runtime = if raw.source.is_empty() {
                    rt_key.clone()
                } else {
                    raw.source.clone()
                };
                if !ACTIVE_RUNTIMES.contains(&runtime.as_str()) {
                    continue;
                }
                if corral_core::paths::is_coco_workspace_cwd(&raw.cwd) {
                    data.excluded_coco_keys
                        .insert(format!("{runtime}:{}", raw.id));
                    if !raw.short_id.is_empty() {
                        data.excluded_coco_keys
                            .insert(format!("{runtime}:{}", raw.short_id));
                    }
                    continue;
                }
                let mut key = String::with_capacity(runtime.len() + 1 + raw.id.len());
                key.push_str(&runtime);
                key.push(':');
                key.push_str(&raw.id);
                if tombstones.contains(&key) {
                    continue;
                }
                let short_id_slice: &str = if !raw.short_id.is_empty() {
                    &raw.short_id
                } else {
                    match raw.id.char_indices().nth(8) {
                        Some((byte_idx, _)) => &raw.id[..byte_idx],
                        None => &raw.id,
                    }
                };
                let mut short_key = String::with_capacity(runtime.len() + 1 + short_id_slice.len());
                short_key.push_str(&runtime);
                short_key.push(':');
                short_key.push_str(short_id_slice);

                let is_provisional = raw.path.is_empty() && raw.first_user_msg.trim().is_empty();
                let title = resolve_tui_row_title(
                    &runtime,
                    &key,
                    &short_key,
                    is_provisional,
                    &titles,
                    &raw.native_title,
                    &raw.fallback_title,
                    &raw.first_user_msg,
                    &raw.last_user_msg,
                );

                let hosted_match = hosted_index.find(
                    &hosted,
                    &claims,
                    &runtime,
                    &key,
                    &short_key,
                    &raw.id,
                    short_id_slice,
                    &raw.path,
                    &raw.keepalive_name,
                );
                let mtime = if raw.mtime > 0.0 {
                    raw.mtime
                } else {
                    raw.event_time
                };
                let effective_mtime = if mtime > 0.0 {
                    mtime
                } else {
                    hosted_match.map(|h| h.activity_ts).unwrap_or(0.0)
                };

                let viewed_at = views.get(&key).copied().filter(|&v| v > 0.0);
                let raw_run = if active_runs.is_empty() {
                    None
                } else {
                    active_runs
                        .get(&key)
                        .or_else(|| active_runs.get(&short_key))
                        .cloned()
                };
                let (hosted_tmux_name, live) = resolve_hosted_binding(
                    hosted_match,
                    hosted_query_ok,
                    &raw.keepalive_name,
                    raw.live,
                );
                if let Some(ref tname) = hosted_tmux_name {
                    matched_tmux_names.insert(tname.clone());
                }
                let snap_for_att = corral_core::snapshot::SnapshotSession {
                    source: runtime.clone(),
                    id: raw.id.clone(),
                    short_id: short_id_slice.to_string(),
                    keepalive_name: hosted_tmux_name.clone(),
                    path: raw.path.clone(),
                    cwd: raw.cwd.clone(),
                    cwd_display: raw.cwd_display.clone(),
                    mtime: effective_mtime,
                    display_time: String::new(),
                    time_source: raw.time_source.clone(),
                    event_time: (raw.event_time > 0.0).then_some(raw.event_time),
                    file_mtime: effective_mtime,
                    size_bytes: 0,
                    size_kb: 0.0,
                    native_title: (!raw.native_title.is_empty()).then(|| raw.native_title.clone()),
                    fallback_title: raw.fallback_title.clone(),
                    status_tag: raw.status_tag.clone(),
                    completion_id: raw.completion_id.clone(),
                    terminal_error_kind: None,
                    terminal_error_retryable: raw.terminal_error_retryable,
                    superseded_by: None,
                    live,
                    pid: None,
                    pid_started_at: None,
                    first_user_msg: raw.first_user_msg.clone(),
                    last_user_msg: raw.last_user_msg.clone(),
                    last_agent_msg: raw.last_agent_msg.clone(),
                    last_msg_role: raw.last_msg_role.clone(),
                    loop_count: raw.loop_count,
                    viewed_at,
                };
                let att = corral_core::attention::lookup_attention_row(&attention, &snap_for_att);
                let (dot, needs_attention) =
                    resolve_tui_attention(&snap_for_att, att, raw_run.as_ref(), now);
                let delegated_run = raw_run.filter(|r| r.is_actively_executing());

                let question_token = att
                    .filter(|r| r.phase == "waiting")
                    .and_then(|r| r.question_token.as_ref())
                    .map(|t| t.trim())
                    .filter(|t| !t.is_empty())
                    .map(ToString::to_string);
                let item = SessionItem {
                    key: key.clone(),
                    runtime,
                    id: raw.id,
                    path: raw.path,
                    project_label: short_project_name(&raw.cwd, &raw.cwd_display),
                    cwd: raw.cwd,
                    title,
                    mtime: effective_mtime,
                    live,
                    hosted_tmux_name,
                    loop_count: raw.loop_count.filter(|&c| c > 0),
                    first_user_msg: raw.first_user_msg,
                    last_user_msg: raw.last_user_msg,
                    last_agent_msg: raw.last_agent_msg,
                    status_tag: raw.status_tag,
                    completion_id: raw.completion_id,
                    terminal_error_retryable: raw.terminal_error_retryable,
                    event_time: (raw.event_time > 0.0).then_some(raw.event_time),
                    question_token,
                    dot,
                    needs_attention,
                    delegated_run,
                };
                data.sessions.insert(key, item);
            }
        }
    }

    // Deterministic ordering for unmatched hosted sessions (never iterate HashMap randomly)
    let mut unmatched_hosted: Vec<(&String, &LiveHostEntry)> = hosted
        .iter()
        .filter(|(hkey, entry)| {
            if corral_core::paths::is_coco_workspace_cwd(&entry.cwd) {
                return false;
            }
            ACTIVE_RUNTIMES.contains(&entry.runtime.as_str())
                && !tombstones.contains(*hkey)
                && !matched_tmux_names.contains(&entry.tmux_name)
        })
        .collect();
    unmatched_hosted.sort_by(|(ka, ea), (kb, eb)| {
        eb.activity_ts
            .total_cmp(&ea.activity_ts)
            .then_with(|| ka.cmp(kb))
    });
    for (hkey, entry) in unmatched_hosted.into_iter().rev() {
        // Filter ephemeral temp CWDs (matching corral-core::scanner::is_ephemeral_test_cwd)
        let is_ephemeral = entry.cwd.starts_with("/tmp/")
            || entry.cwd.starts_with("/private/tmp/")
            || entry.cwd.starts_with("/var/folders/")
            || entry.cwd.starts_with("/private/var/folders/");
        if is_ephemeral {
            continue;
        }
        let mtime = if entry.activity_ts > 0.0 {
            entry.activity_ts
        } else {
            now
        };
        let att = attention.get(hkey);
        let viewed_at = views.get(hkey).copied().filter(|&v| v > 0.0);
        let raw_run = active_runs.get(hkey).cloned();
        let snap_for_att = corral_core::snapshot::SnapshotSession {
            source: entry.runtime.clone(),
            id: entry.ident.clone(),
            short_id: entry.ident.chars().take(8).collect(),
            keepalive_name: Some(entry.tmux_name.clone()),
            path: String::new(),
            cwd: entry.cwd.clone(),
            cwd_display: entry.cwd.clone(),
            mtime,
            display_time: String::new(),
            time_source: "provisional".into(),
            event_time: Some(mtime),
            file_mtime: mtime,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: true,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            loop_count: None,
            viewed_at,
        };
        let (dot, needs_attention) =
            resolve_tui_attention(&snap_for_att, att, raw_run.as_ref(), now);
        let delegated_run = raw_run.filter(|r| r.is_actively_executing());
        let title = titles
            .get(hkey)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Hosted {} ({})", entry.runtime, entry.ident));
        let item = SessionItem {
            key: hkey.clone(),
            runtime: entry.runtime.clone(),
            id: entry.ident.clone(),
            path: String::new(),
            project_label: short_project_name(&entry.cwd, ""),
            cwd: entry.cwd.clone(),
            title,
            mtime,
            live: true,
            hosted_tmux_name: Some(entry.tmux_name.clone()),
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: att
                .filter(|r| r.phase == "waiting")
                .and_then(|r| r.question_token.as_ref())
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .map(ToString::to_string),
            dot,
            needs_attention,
            delegated_run,
        };
        data.order.insert(0, hkey.clone());
        data.sessions.insert(hkey.clone(), item);
    }

    // Retain live embedded free-shell (`shell:*`) sessions in `data.sessions` so
    // `WorkspaceReloaded` preserves their `tmux_name`, without adding them to `data.order`
    // (free shells intentionally stay out of the sidebar list).
    for (hkey, entry) in &hosted {
        if entry.runtime == "shell" && !tombstones.contains(hkey) {
            let mtime = if entry.activity_ts > 0.0 {
                entry.activity_ts
            } else {
                now
            };
            data.sessions.insert(
                hkey.clone(),
                SessionItem {
                    key: hkey.clone(),
                    runtime: "shell".to_string(),
                    id: entry.ident.clone(),
                    path: String::new(),
                    project_label: short_project_name(&entry.cwd, ""),
                    cwd: entry.cwd.clone(),
                    title: "Terminal".to_string(),
                    mtime,
                    live: true,
                    hosted_tmux_name: Some(entry.tmux_name.clone()),
                    loop_count: None,
                    first_user_msg: String::new(),
                    last_user_msg: String::new(),
                    last_agent_msg: String::new(),
                    status_tag: "running".to_string(),
                    completion_id: String::new(),
                    terminal_error_retryable: None,
                    event_time: None,
                    question_token: None,
                    dot: AttentionDot::None,
                    needs_attention: false,
                    delegated_run: None,
                },
            );
        }
    }

    let mut seen = HashSet::with_capacity(data.sessions.len());
    let mut normalized_order = Vec::with_capacity(data.sessions.len());
    for k in data.order {
        if data.sessions.get(&k).is_some_and(|s| s.runtime != "shell") && seen.insert(k.clone()) {
            normalized_order.push(k);
        }
    }
    if seen.len() < data.sessions.len() {
        let mut leftovers: Vec<&SessionItem> = data
            .sessions
            .values()
            .filter(|s| s.runtime != "shell" && !seen.contains(&s.key))
            .collect();
        leftovers.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.key.cmp(&b.key)));
        for s in leftovers {
            normalized_order.push(s.key.clone());
        }
    }
    data.order = normalized_order;

    data.layout_revision = layout_loaded.layout_revision;
    data.pinned_sessions = layout_loaded.pinned_sessions;
    data.groups = layout_loaded.groups;
    data.sidebar_width = layout_loaded.sidebar_width;
    data.sidebar_visible = layout_loaded.sidebar_visible;
    data.smart_list_enabled = layout_loaded.smart_list_enabled;
    data.default_pane_mode = layout_loaded.default_pane_mode;
    data.show_agent_activity = layout_loaded.show_agent_activity;
    data.auto_collapse_completed_turns = layout_loaded.auto_collapse_completed_turns;
    data.ui_lang_pref = layout_loaded.ui_lang_pref;
    data.last_focus_key = layout_loaded.last_focus_key;
    data.last_project = layout_loaded.last_project;
    data
}

/// Runs a full in-process `scan_sidebar_snapshot`, persists `sidebar-snapshot.json`
/// when writable, and returns a freshly joined `WorkspaceData`.
pub fn rescan_snapshot_and_load(tombstones: &HashSet<String>) -> WorkspaceData {
    let cfg = corral_core::scanner::ScanConfig::default();
    let (snap, hosted) = corral_core::scanner::scan_sidebar_snapshot_with_hosted(&cfg);
    if !READ_ONLY.load(Ordering::SeqCst) {
        // Only write snapshot/attention when no external corral-daemon holds the writer lock.
        let lock_path = cache_dir().join("corral-daemon-rs.lock");
        if let Ok(lock_file) = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            if lock_file.try_lock().is_ok() {
                let att_db = corral_core::paths::attention_db_path();
                let aliases = corral_core::scanner::resolve_hosted_aliases_with(&snap, &hosted);
                for (old_key, new_key) in &aliases {
                    if let (Some((old_rt, old_id)), Some((new_rt, new_id))) =
                        (old_key.split_once(':'), new_key.split_once(':'))
                    {
                        if old_rt == new_rt {
                            let _ = corral_core::attention::migrate_session(
                                &att_db, old_rt, old_id, new_id,
                            );
                        }
                    }
                }
                let active_runs = corral_core::control::load_active_runs();
                let _ = corral_core::attention::sync_from_snapshot(
                    &att_db,
                    &snap,
                    &active_runs,
                    now_epoch(),
                );
                let snap_path = cache_dir().join("sidebar-snapshot.json");
                let _ = snap.write_atomic(&snap_path);
            }
        }
    }
    load_real_workspace(tombstones)
}

/// Fast fingerprint for the 1s liveness/attention probe (covers `sidebar-snapshot.json`,
/// `titles.json`, `session-attention.sqlite3`, `runs.sqlite3`, and optionally hosted tmux
/// sessions + live backing file mtimes).
pub fn hosted_sessions_sig() -> u64 {
    let hosted = tmux::list_hosted_sessions();
    let mut keys: Vec<(&str, &str)> = hosted
        .iter()
        .map(|(k, e)| (k.as_str(), e.tmux_name.as_str()))
        .collect();
    keys.sort_unstable();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (k, tn) in keys {
        for &b in k.as_bytes().iter().chain(b":").chain(tn.as_bytes()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

pub struct SidebarLayoutDb {
    store: corral_core::layout::LayoutStore,
}

impl SidebarLayoutDb {
    pub fn new(path: PathBuf) -> Self {
        Self {
            store: corral_core::layout::LayoutStore::new(path),
        }
    }

    pub fn default_db() -> Self {
        Self {
            store: corral_core::layout::LayoutStore::default_store(),
        }
    }

    #[cfg(test)]
    fn open_rw(&self) -> Option<Connection> {
        let _ = self.store.read_snapshot();
        let conn = Connection::open(self.store.path()).ok()?;
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS layout_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS split_group (
                 group_id TEXT PRIMARY KEY,
                 project_cwd TEXT NOT NULL DEFAULT '',
                 name TEXT NOT NULL DEFAULT '',
                 focus_key TEXT,
                 collapsed INTEGER NOT NULL DEFAULT 0,
                 updated_at REAL NOT NULL DEFAULT 0,
                 pinned_at REAL
             );
             CREATE TABLE IF NOT EXISTS split_group_member (
                 group_id TEXT NOT NULL,
                 position INTEGER NOT NULL,
                 session_key TEXT NOT NULL,
                 PRIMARY KEY(group_id, position)
             );
             CREATE TABLE IF NOT EXISTS pinned_session (
                 session_key TEXT PRIMARY KEY,
                 pinned_at REAL NOT NULL
             );
             INSERT OR IGNORE INTO layout_meta(key, value) VALUES('revision', '0');",
        );
        Some(conn)
    }

    /// Fast single-row indexed lookup of `layout_meta.revision` via `corral_core::layout::LayoutStore`.
    pub fn read_revision(&self) -> i64 {
        self.store.read_revision()
    }

    /// Loads revision, pins, split groups, sidebar width, and sidebar visibility via `LayoutStore`.
    pub fn load_into(&self, data: &mut WorkspaceData) {
        data.smart_list_enabled = true;
        data.default_pane_mode = PaneViewMode::Chat;
        data.show_agent_activity = false;
        data.auto_collapse_completed_turns = true;
        if !self.store.path().exists() {
            data.layout_revision = 0;
            data.pinned_sessions.clear();
            data.groups.clear();
            return;
        }

        let snap = self.store.read_snapshot();
        let meta = self.store.read_meta_keys(&[
            "revision",
            "sidebar_width",
            "sidebar_visible",
            "smart_list_enabled",
            "default_pane_mode",
            "show_agent_activity",
            "auto_collapse_completed_turns",
            "ui_lang",
            "last_focus_key",
            "last_project",
        ]);
        data.layout_revision = meta
            .get("revision")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(snap.revision);
        if let Some(w) = meta
            .get("sidebar_width")
            .and_then(|v| v.parse::<u16>().ok())
        {
            data.sidebar_width = w.clamp(28, 72);
        }
        if let Some(v) = meta.get("sidebar_visible") {
            data.sidebar_visible = v != "0";
        }
        if let Some(v) = meta.get("smart_list_enabled") {
            data.smart_list_enabled = v == "1";
        }
        if let Some(v) = meta.get("default_pane_mode") {
            data.default_pane_mode = PaneViewMode::from_storage_str(v);
        }
        if let Some(v) = meta.get("show_agent_activity") {
            data.show_agent_activity = v != "0";
        }
        if let Some(v) = meta.get("auto_collapse_completed_turns") {
            data.auto_collapse_completed_turns = v != "0";
        }
        if let Some(v) = meta.get("ui_lang") {
            data.ui_lang_pref = crate::core::i18n::UiLangPref::from_storage_str(v);
        }
        if let Some(v) = meta.get("last_focus_key") {
            data.last_focus_key = v.clone();
        }
        if let Some(v) = meta.get("last_project") {
            data.last_project = v.clone();
        }

        data.pinned_sessions = snap.pinned_sessions;
        data.groups = snap
            .groups
            .into_iter()
            .map(|g| SplitGroup {
                group_id: g.group_id,
                collapsed: g.collapsed,
                pinned_at: g.pinned_at,
                members: g.members,
            })
            .collect();
    }

    fn set_meta_key(&self, key: &str, value: &str) {
        let _ = self.store.set_meta_key(key, value);
    }

    pub fn toggle_pin_session(&self, session_key: &str) -> Option<(bool, i64)> {
        let snap = self.store.toggle_pin_session(session_key).ok()?;
        let pinned = snap.pinned_sessions.contains_key(session_key);
        Some((pinned, snap.revision))
    }

    pub fn toggle_pin_group(&self, group_id: &str) -> Option<(bool, i64)> {
        let before = self.store.read_snapshot();
        if let Some(group) = before.groups.iter().find(|g| g.group_id == group_id) {
            let pinned_members: Vec<String> = group
                .members
                .iter()
                .filter(|m| before.pinned_sessions.contains_key(*m))
                .cloned()
                .collect();
            if group.pinned_at.is_none() && !pinned_members.is_empty() {
                let mut rev = before.revision;
                for m in &pinned_members {
                    if let Ok(s) = self.store.toggle_pin_session(m) {
                        rev = s.revision;
                    }
                }
                return Some((false, rev));
            }
        }
        let snap = self.store.toggle_pin_group(group_id).ok()?;
        let pinned = snap
            .groups
            .iter()
            .find(|g| g.group_id == group_id)
            .and_then(|g| g.pinned_at)
            .is_some();
        Some((pinned, snap.revision))
    }

    pub fn set_group_collapsed(&self, group_id: &str, collapsed: bool) -> Option<i64> {
        self.store
            .set_group_collapsed(group_id, collapsed)
            .ok()
            .map(|s| s.revision)
    }

    pub fn set_sidebar_width(&self, width: u16) {
        self.set_meta_key("sidebar_width", &width.clamp(28, 72).to_string());
    }

    pub fn set_sidebar_visible(&self, visible: bool) {
        self.set_meta_key("sidebar_visible", if visible { "1" } else { "0" });
    }

    pub fn set_smart_list_enabled(&self, enabled: bool) {
        self.set_meta_key("smart_list_enabled", if enabled { "1" } else { "0" });
    }

    pub fn set_default_pane_mode(&self, mode: PaneViewMode) {
        self.set_meta_key("default_pane_mode", mode.as_storage_str());
    }

    pub fn set_show_agent_activity(&self, show: bool) {
        self.set_meta_key("show_agent_activity", if show { "1" } else { "0" });
    }

    pub fn set_auto_collapse_completed_turns(&self, collapse: bool) {
        self.set_meta_key(
            "auto_collapse_completed_turns",
            if collapse { "1" } else { "0" },
        );
    }

    pub fn set_ui_lang(&self, pref: crate::core::i18n::UiLangPref) {
        self.set_meta_key("ui_lang", pref.as_storage_str());
    }

    pub fn set_focus(&self, project_cwd: &str, focus_key: &str) {
        if READ_ONLY.load(Ordering::SeqCst)
            || focus_key.is_empty()
            || focus_key.starts_with("shell:")
        {
            return;
        }
        if !project_cwd.is_empty() {
            self.set_meta_key("last_project", project_cwd);
        }
        self.set_meta_key("last_focus_key", focus_key);
    }

    /// Persists a split group (>= 2 members) into `sidebar-layout.sqlite3` via `corral-core`.
    pub fn sync_split_group(
        &self,
        member_keys: &[String],
        project_cwd: &str,
        focus_key: Option<&str>,
    ) -> Option<i64> {
        if READ_ONLY.load(Ordering::SeqCst) || member_keys.len() < 2 {
            return None;
        }
        self.store
            .set_split_group(project_cwd, member_keys, focus_key)
            .ok()
            .map(|s| s.revision)
    }

    /// Removes a closed pane's session from its split group; dissolves the group if < 2 members remain.
    pub fn remove_session_from_group(&self, session_key: &str) -> Option<i64> {
        if READ_ONLY.load(Ordering::SeqCst) {
            return None;
        }
        let before = self.store.read_snapshot();
        let in_group = before
            .groups
            .iter()
            .any(|g| g.members.iter().any(|m| m == session_key));
        if !in_group {
            return None;
        }
        self.store
            .remove_session(session_key)
            .ok()
            .map(|s| s.revision)
    }
}

pub fn load_recent_combos(
    sessions: &HashMap<String, SessionItem>,
    order: &[String],
    is_installed: impl Fn(&str) -> bool,
) -> Vec<RecentCombo> {
    load_recent_combos_from(&quick_start_path(), sessions, order, is_installed)
}

pub fn load_recent_combos_from(
    path: &Path,
    sessions: &HashMap<String, SessionItem>,
    order: &[String],
    is_installed: impl Fn(&str) -> bool,
) -> Vec<RecentCombo> {
    let mut combos = Vec::new();
    let mut dismissed: HashSet<(String, String)> = HashSet::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(rows) = serde_json::from_str::<Vec<serde_json::Value>>(&text) {
            for row in rows {
                let rt = row.get("runtime_id").and_then(|v| v.as_str()).unwrap_or("");
                let cwd = row.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
                if !is_installed(rt) || !cwd.starts_with('/') {
                    continue;
                }
                if row.get("removed").and_then(|v| v.as_bool()) == Some(true) {
                    dismissed.insert((rt.to_string(), cwd.to_string()));
                    continue;
                }
                let label = row
                    .get("project_label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if label.trim().is_empty() {
                    continue;
                }
                let key = (rt.to_string(), cwd.to_string());
                if !dismissed.contains(&key) && seen.insert(key) {
                    combos.push(RecentCombo {
                        runtime_id: rt.to_string(),
                        cwd: cwd.to_string(),
                        project_label: label.to_string(),
                    });
                }
            }
        }
    }

    for sk in order {
        if combos.len() >= 20 {
            break;
        }
        let Some(s) = sessions.get(sk) else {
            continue;
        };
        if !is_installed(&s.runtime) || !s.cwd.starts_with('/') {
            continue;
        }
        let key = (s.runtime.clone(), s.cwd.clone());
        if !dismissed.contains(&key) && seen.insert(key) {
            combos.push(RecentCombo {
                runtime_id: s.runtime.clone(),
                cwd: s.cwd.clone(),
                project_label: s.project_label.clone(),
            });
        }
    }
    combos
}

pub fn record_recent_combo(runtime_id: &str, cwd: &str, label: &str) {
    let _ = update_recent_combo_at(&quick_start_path(), runtime_id, cwd, label, false);
}

pub fn update_recent_combo_at(
    path: &Path,
    runtime_id: &str,
    cwd: &str,
    label: &str,
    remove: bool,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut existing: Vec<serde_json::Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();

    existing.retain(|row| {
        !(row.get("runtime_id").and_then(|v| v.as_str()) == Some(runtime_id)
            && row.get("cwd").and_then(|v| v.as_str()) == Some(cwd))
    });
    if remove {
        existing.push(serde_json::json!({
            "runtime_id": runtime_id,
            "cwd": cwd,
            "removed": true
        }));
    } else {
        existing.insert(
            0,
            serde_json::json!({
                "runtime_id": runtime_id,
                "cwd": cwd,
                "project_label": label
            }),
        );
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(&existing)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn mark_session_read(runtime_id: &str, session_id: &str) {
    let _ = corral_core::attention::mark_session_read(
        &corral_core::paths::attention_db_path(),
        runtime_id,
        session_id,
        now_epoch(),
    );
}

pub fn export_session_jsonl(
    session: &SessionItem,
    messages: &[ConversationMessage],
) -> std::io::Result<PathBuf> {
    let dir = cache_dir().join("handoff");
    std::fs::create_dir_all(&dir)?;
    let safe_id: String = session
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let path = dir.join(format!("export-{}-{safe_id}.jsonl", session.runtime));
    let mut lines = Vec::with_capacity(messages.len() + 1);
    lines.push(
        serde_json::json!({
            "type": "session_meta",
            "runtime": session.runtime,
            "session_id": session.id,
            "cwd": session.cwd,
            "title": session.title,
        })
        .to_string(),
    );
    for m in messages {
        lines.push(
            serde_json::json!({
                "role": m.role,
                "text": m.text,
                "timestamp": m.timestamp,
            })
            .to_string(),
        );
    }
    std::fs::write(&path, lines.join("\n") + "\n")?;
    Ok(path)
}

/// Loads conversation messages directly in-process via `seshkit-core` (zero subprocess!),
/// falling back to CLI or cached summary messages if unavailable.
pub fn load_conversation(session: &SessionItem) -> Vec<ConversationMessage> {
    #[cfg(feature = "embedded-seshkit")]
    if let Some(msgs) = load_conversation_in_process(session) {
        if !msgs.is_empty() {
            return msgs;
        }
    }

    if let Some(bin) = find_seshkit_bin() {
        if let Ok(out) = Command::new(bin)
            .args(["show", &session.id, "--runtime", &session.runtime, "--json"])
            .output()
        {
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    if let Some(msgs) = extract_messages_from_json(&val) {
                        if !msgs.is_empty() {
                            return msgs;
                        }
                    }
                }
            }
        }
    }

    let mut fallback = Vec::new();
    if !session.first_user_msg.trim().is_empty() {
        fallback.push(ConversationMessage::text_only(
            "user",
            session.first_user_msg.clone(),
            None,
        ));
    }
    if !session.last_user_msg.trim().is_empty() && session.last_user_msg != session.first_user_msg {
        fallback.push(ConversationMessage::text_only(
            "user",
            session.last_user_msg.clone(),
            None,
        ));
    }
    if !session.last_agent_msg.trim().is_empty() {
        fallback.push(ConversationMessage::text_only(
            "assistant",
            session.last_agent_msg.clone(),
            None,
        ));
    }
    fallback
}

#[cfg(feature = "embedded-seshkit")]
fn format_epoch_hhmm(ts: Option<f64>) -> Option<String> {
    ts.and_then(|t| {
        Local
            .timestamp_opt(t as i64, 0)
            .single()
            .map(|dt| dt.format("%H:%M").to_string())
    })
}

#[cfg(feature = "embedded-seshkit")]
fn adapt_chat_messages(
    messages: Vec<corral_core::chat_projection::ProjectedMessage>,
) -> Vec<ConversationMessage> {
    messages
        .into_iter()
        .map(|m| ConversationMessage {
            role: m.role.to_owned(),
            text: m.text,
            timestamp: format_epoch_hhmm(m.ts),
            ts_epoch: m.ts,
            tools: m
                .tools
                .into_iter()
                .map(|t| ToolCallItem {
                    id: t.id,
                    name: t.name,
                    kind: t.kind,
                    summary: t.summary,
                    detail: t.detail,
                    status: t.status,
                    output: t.output,
                })
                .collect(),
            turn_id: m.turn_id,
            phase: m.phase.map(str::to_owned),
            turn_duration_s: m.turn_duration_s,
        })
        .collect()
}

#[cfg(feature = "embedded-seshkit")]
fn load_conversation_in_process(session: &SessionItem) -> Option<Vec<ConversationMessage>> {
    let loaded = corral_core::chat_projection::load_session_conversation(
        &session.runtime,
        &session.id,
        &session.path,
        3_000,
    )?;
    Some(adapt_chat_messages(loaded.messages))
}

/// Loads both conversation messages and typed pending interactive prompts in a single
/// `seshkit-core` read (zero duplicate disk parsing).
pub fn load_conversation_with_prompts(
    session: &SessionItem,
) -> (
    Vec<ConversationMessage>,
    Vec<corral_core::questions::PendingPrompt>,
) {
    let qs = corral_core::questions::QuestionSession {
        key: session.key.clone(),
        runtime: session.runtime.clone(),
        id: session.id.clone(),
        cwd: session.cwd.clone(),
        path: session.path.clone(),
        pane: session.hosted_tmux_name.clone(),
        live: session.live,
    };
    #[cfg(feature = "embedded-seshkit")]
    if let Some(loaded) = corral_core::chat_projection::load_session_conversation(
        &session.runtime,
        &session.id,
        &session.path,
        3_000,
    ) {
        let wire_msgs: Vec<serde_json::Value> = loaded
            .messages
            .iter()
            .map(|m| m.to_wire_value(true))
            .collect();
        let prompts = corral_core::questions::pending_prompts_typed(&qs, &wire_msgs);
        let msgs = adapt_chat_messages(loaded.messages);
        if !msgs.is_empty() || !prompts.is_empty() {
            return (msgs, prompts);
        }
    }
    let msgs = load_conversation(session);
    let prompts = if session.runtime.eq_ignore_ascii_case("opencode") {
        corral_core::questions::pending_prompts_typed(&qs, &[])
    } else {
        Vec::new()
    };
    (msgs, prompts)
}

/// Loads wire JSON messages with full tool bodies for `corral_core::questions`.
pub fn load_wire_messages_for_questions(session: &SessionItem) -> Vec<serde_json::Value> {
    #[cfg(feature = "embedded-seshkit")]
    if let Some(loaded) = corral_core::chat_projection::load_session_conversation(
        &session.runtime,
        &session.id,
        &session.path,
        3_000,
    ) {
        return loaded
            .messages
            .iter()
            .map(|m| m.to_wire_value(true))
            .collect();
    }
    Vec::new()
}

fn find_seshkit_bin() -> Option<PathBuf> {
    let home = corral_core::paths::home_dir();
    let bin_name = if cfg!(windows) {
        "seshkit.exe"
    } else {
        "seshkit"
    };
    let local = home.join(".local").join("bin").join(bin_name);
    if local.exists() {
        return Some(local);
    }
    Some(PathBuf::from(bin_name))
}

fn extract_messages_from_json(val: &serde_json::Value) -> Option<Vec<ConversationMessage>> {
    let arr = val
        .get("data")
        .and_then(|d| d.get("messages"))
        .or_else(|| val.get("messages"))
        .and_then(|m| m.as_array())?;
    let mut out = Vec::with_capacity(arr.len());
    for m in arr {
        let role = m
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("assistant")
            .to_string();
        let text = m
            .get("text")
            .or_else(|| m.get("content"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if text.trim().is_empty() {
            continue;
        }
        let timestamp = m
            .get("timestamp")
            .or_else(|| m.get("time"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let mut msg = ConversationMessage::text_only(role, text, timestamp);
        msg.turn_id = m
            .get("turn_id")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        msg.phase = m.get("phase").and_then(|v| v.as_str()).map(str::to_owned);
        msg.turn_duration_s = m.get("turn_duration_s").and_then(|v| v.as_f64());
        out.push(msg);
    }
    Some(out)
}

fn desktop_viewer_id(pid: u32) -> String {
    format!("desktop:corral-tui-rs:{pid}")
}

/// Registers or renews this desktop TUI's viewport in Corral's shared
/// `~/.cache/corral/host-viewers.sqlite3` and returns the arbitrated winning size.
pub fn claim_host_view_and_desired(
    session_name: &str,
    width: u16,
    height: u16,
    bump_used_at: bool,
) -> Option<(u16, u16)> {
    if READ_ONLY.load(Ordering::SeqCst)
        || session_name.is_empty()
        || session_name == "__demo_live__"
    {
        return Some((width, height));
    }
    let pid = std::process::id();
    let vid = desktop_viewer_id(pid);
    corral_core::host_viewers::record_viewer(session_name, &vid, width, height, pid, bump_used_at)
}

/// Registers or renews this desktop TUI's viewport in Corral's shared
/// `~/.cache/corral/host-viewers.sqlite3` so remote/mobile daemons don't shrink
/// our active hosted tmux pane back to a mobile/remote size.
pub fn claim_host_view(session_name: &str, width: u16, height: u16, bump_used_at: bool) {
    let _ = claim_host_view_and_desired(session_name, width, height, bump_used_at);
}

/// Releases a single session's viewport claim immediately when switching away or closing a pane,
/// resizing the tmux window back to any remaining live viewer's size.
pub fn release_host_view(session_name: &str) {
    if READ_ONLY.load(Ordering::SeqCst)
        || session_name.is_empty()
        || session_name == "__demo_live__"
    {
        return;
    }
    let viewer_id = desktop_viewer_id(std::process::id());
    if let Some((w, h)) = corral_core::host_viewers::release_viewer(session_name, &viewer_id) {
        let _ = corral_tmux::resize_pane_window(session_name, w, h);
    }
}

#[cfg(test)]
pub fn claim_host_view_at(
    db_path: &Path,
    session_name: &str,
    pid: u32,
    width: u16,
    height: u16,
    bump_used_at: bool,
) -> Option<()> {
    let vid = desktop_viewer_id(pid);
    corral_core::host_viewers::record_viewer_at(
        db_path,
        session_name,
        &vid,
        width,
        height,
        pid,
        bump_used_at,
    )
    .map(|_| ())
}

/// Releases all viewport claims registered by this process on exit/panic,
/// handing pane sizes back to any remaining live remote/desktop viewers.
pub fn release_all_host_views_for_pid() {
    for (session_name, (w, h)) in corral_core::host_viewers::release_all_for_pid(std::process::id())
    {
        let _ = corral_tmux::resize_pane_window(&session_name, w, h);
    }
}

#[cfg(test)]
pub fn release_all_host_views_for_pid_at(db_path: &Path, pid: u32) -> Option<()> {
    let _ = corral_core::host_viewers::release_all_for_pid_at(db_path, pid);
    Some(())
}

struct HostedIndex<'a> {
    by_tmux: HashMap<&'a str, &'a LiveHostEntry>,
    by_runtime: HashMap<&'a str, Vec<&'a LiveHostEntry>>,
}

fn resolve_hosted_binding(
    hosted_match: Option<&LiveHostEntry>,
    hosted_query_ok: bool,
    raw_keepalive_name: &str,
    raw_live: bool,
) -> (Option<String>, bool) {
    let hosted_tmux_name = if let Some(h) = hosted_match {
        Some(h.tmux_name.clone())
    } else if !hosted_query_ok && !raw_keepalive_name.is_empty() {
        // Transient tmux failure: never strip a known hosted binding into false External read-only.
        Some(raw_keepalive_name.to_string())
    } else {
        None
    };
    let live = if hosted_tmux_name.is_some() {
        true
    } else if hosted_query_ok && !raw_keepalive_name.is_empty() {
        // Snapshot's live=true came from a hosted pane that is confirmed gone now.
        false
    } else {
        raw_live
    };
    (hosted_tmux_name, live)
}

impl<'a> HostedIndex<'a> {
    fn build(hosted: &'a HashMap<String, LiveHostEntry>) -> Self {
        let mut by_tmux = HashMap::with_capacity(hosted.len());
        let mut by_runtime: HashMap<&'a str, Vec<&'a LiveHostEntry>> = HashMap::new();
        for entry in hosted.values() {
            by_tmux.insert(entry.tmux_name.as_str(), entry);
            by_runtime
                .entry(entry.runtime.as_str())
                .or_default()
                .push(entry);
        }
        Self {
            by_tmux,
            by_runtime,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn find(
        &self,
        hosted: &'a HashMap<String, LiveHostEntry>,
        claims: &corral_core::scanner::HostedIdentityIndex,
        runtime: &str,
        full_key: &str,
        short_key: &str,
        id: &str,
        short_id: &str,
        path: &str,
        keepalive_name: &str,
    ) -> Option<&'a LiveHostEntry> {
        if hosted.is_empty() {
            return None;
        }
        if !keepalive_name.is_empty() {
            if let Some(&entry) = self.by_tmux.get(keepalive_name) {
                return Some(entry);
            }
        }
        if let Some(tmux_name) = claims.lookup(runtime, id, short_id, path) {
            if let Some(&entry) = self.by_tmux.get(tmux_name) {
                return Some(entry);
            }
        }
        let rt_entries = self.by_runtime.get(runtime)?;
        if let Some(e) = hosted.get(full_key) {
            return Some(e);
        }
        if let Some(e) = hosted.get(short_key) {
            if runtime != "opencode" || e.ident.starts_with("ses_") {
                return Some(e);
            }
        }
        rt_entries.iter().copied().find(|entry| {
            if runtime == "opencode" && !entry.ident.starts_with("ses_") {
                return false;
            }
            id.starts_with(&entry.ident) || entry.ident.starts_with(id)
        })
    }
}

#[cfg(test)]
fn find_hosted_match(
    hosted: &HashMap<String, LiveHostEntry>,
    runtime: &str,
    id: &str,
    short_id: &str,
    keepalive_name: &str,
) -> Option<LiveHostEntry> {
    let claims = corral_core::scanner::HostedIdentityIndex::default();
    let idx = HostedIndex::build(hosted);
    let full = format!("{runtime}:{id}");
    let short_slice = if !short_id.is_empty() {
        short_id
    } else {
        match id.char_indices().nth(8) {
            Some((b, _)) => &id[..b],
            None => id,
        }
    };
    let short = format!("{runtime}:{short_slice}");
    idx.find(
        hosted,
        &claims,
        runtime,
        &full,
        &short,
        id,
        short_slice,
        "",
        keepalive_name,
    )
    .cloned()
}

type TitlesCacheEntry = (PathBuf, u64, u64, Arc<HashMap<String, String>>);

fn load_titles_cached(dir: &Path) -> Arc<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<Option<TitlesCacheEntry>>> = OnceLock::new();
    let path = dir.join("titles.json");
    let meta_stamp = std::fs::metadata(&path).ok().map(|m| {
        let ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        (ns, m.len())
    });

    if let Some((ns, len)) = meta_stamp {
        let lock = CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = lock.lock() {
            if let Some((ref p, c_ns, c_len, ref arc)) = *guard {
                if *p == path && c_ns == ns && c_len == len {
                    return arc.clone();
                }
            }
        }
    }

    let map = corral_core::snapshot::load_titles(&path);
    let arc = Arc::new(map);
    if let Some((ns, len)) = meta_stamp {
        let lock = CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = lock.lock() {
            *guard = Some((path, ns, len, arc.clone()));
        }
    }
    arc
}

use corral_core::attention::AttentionRow;

fn load_attention_and_views(dir: &Path) -> (HashMap<String, AttentionRow>, HashMap<String, f64>) {
    let db_path = dir.join("session-attention.sqlite3");
    (
        corral_core::attention::load_attention_map(&db_path),
        corral_core::attention::load_views_map(&db_path),
    )
}

fn resolve_tui_attention(
    snap: &corral_core::snapshot::SnapshotSession,
    att: Option<&AttentionRow>,
    #[cfg(feature = "embedded-seshctl")] active_run: Option<
        &crate::infra::control::DelegatedRunInfo,
    >,
    #[cfg(not(feature = "embedded-seshctl"))] _active_run: Option<
        &crate::infra::control::DelegatedRunInfo,
    >,
    now: f64,
) -> (AttentionDot, bool) {
    #[cfg(feature = "embedded-seshctl")]
    let run_opt = active_run;
    #[cfg(not(feature = "embedded-seshctl"))]
    let run_opt: Option<&corral_core::control::DelegatedRunInfo> = None;

    let resolved = corral_core::attention::resolve_session_attention(snap, att, run_opt, now);
    // Green dot appears ONLY while an agent is actually executing a turn (`working`),
    // never from mere hosting or recent timestamps (owner ruling 2026-12-14).
    let dot = match resolved.attention {
        "waiting" => AttentionDot::Waiting,
        "working" => AttentionDot::Working,
        "unread" => AttentionDot::Unread,
        _ => AttentionDot::None,
    };
    (dot, resolved.needs_attention)
}

#[cfg(test)]
fn compute_attention(
    att: Option<&AttentionRow>,
    hosted: bool,
    live: bool,
    mtime: f64,
    viewed_at: f64,
    now: f64,
) -> (AttentionDot, bool) {
    let snap = corral_core::snapshot::SnapshotSession {
        source: "codex".into(),
        id: "test".into(),
        short_id: "test".into(),
        keepalive_name: hosted.then(|| "corral-codex-test".into()),
        path: "/tmp/test.jsonl".into(),
        cwd: "/tmp".into(),
        cwd_display: "/tmp".into(),
        mtime,
        display_time: String::new(),
        time_source: "event".into(),
        event_time: Some(mtime),
        file_mtime: mtime,
        size_bytes: 0,
        size_kb: 0.0,
        native_title: None,
        fallback_title: String::new(),
        status_tag: String::new(),
        completion_id: String::new(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        live: hosted || live,
        pid: None,
        pid_started_at: None,
        first_user_msg: String::new(),
        last_user_msg: String::new(),
        last_agent_msg: String::new(),
        last_msg_role: None,
        loop_count: None,
        viewed_at: (viewed_at > 0.0).then_some(viewed_at),
    };
    resolve_tui_attention(&snap, att, None, now)
}

pub fn format_relative_time(mtime: f64, now: f64) -> (String, usize, bool) {
    format_relative_time_lang(mtime, now, crate::core::i18n::UiLang::En)
}

pub fn format_relative_time_lang(
    mtime: f64,
    now: f64,
    lang: crate::core::i18n::UiLang,
) -> (String, usize, bool) {
    let diff = (now - mtime).max(0.0);
    let tier = if diff <= 1800.0 {
        0
    } else if diff <= 10800.0 {
        1
    } else if diff <= 86400.0 {
        2
    } else {
        3
    };
    if diff < 180.0 {
        let lbl = match lang {
            crate::core::i18n::UiLang::En => "just now".to_string(),
            crate::core::i18n::UiLang::Zh => "刚刚".to_string(),
            crate::core::i18n::UiLang::Ja => "たった今".to_string(),
        };
        return (lbl, tier, true);
    }
    if diff < 3600.0 {
        let mins = (diff / 60.0) as u64;
        let lbl = match lang {
            crate::core::i18n::UiLang::En => format!("{mins}m ago"),
            crate::core::i18n::UiLang::Zh => format!("{mins} 分钟前"),
            crate::core::i18n::UiLang::Ja => format!("{mins}分前"),
        };
        return (lbl, tier, false);
    }
    if diff < 86400.0 {
        let hrs = (diff / 3600.0) as u64;
        let lbl = match lang {
            crate::core::i18n::UiLang::En => format!("{hrs}h ago"),
            crate::core::i18n::UiLang::Zh => format!("{hrs} 小时前"),
            crate::core::i18n::UiLang::Ja => format!("{hrs}時間前"),
        };
        return (lbl, tier, false);
    }
    if let Some(dt) = Local.timestamp_opt(mtime as i64, 0).single() {
        return (dt.format("%m-%d %H:%M").to_string(), tier, false);
    }
    (
        match lang {
            crate::core::i18n::UiLang::En => "older".to_string(),
            crate::core::i18n::UiLang::Zh => "更早".to_string(),
            crate::core::i18n::UiLang::Ja => "それ以前".to_string(),
        },
        tier,
        false,
    )
}

pub fn format_loop_count(loops: u64) -> String {
    if loops >= 1000 {
        format!("↻ {:.1}k", (loops as f64) / 1000.0)
    } else {
        format!("↻ {loops}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DateBucket {
    Today,
    Yesterday,
    Weekday(String),
    Older,
}

/// Precomputed local-day epoch boundaries for O(1) sidebar date bucketing
/// (1 `localtime_r` call per `rebuild_rows` instead of 2*N calls).
pub fn day_bucket_bounds(now: f64) -> (f64, f64) {
    let b = recent_day_bounds(now);
    (b.today_start, b.yesterday_start)
}

#[derive(Clone, Copy, Debug)]
pub struct RecentDayBounds {
    pub today_start: f64,
    pub yesterday_start: f64,
    /// Days 2..=6 ago: `(day_start_epoch, weekday_from_mon_0)` in most-recent-first order.
    pub weekdays: [(f64, u32); 5],
}

pub fn recent_day_bounds(now: f64) -> RecentDayBounds {
    let now_dt: DateTime<Local> = Local
        .timestamp_opt(now as i64, 0)
        .single()
        .unwrap_or_else(Local::now);
    let day_start = |days_ago: i64| -> (f64, u32) {
        let d = now_dt.date_naive() - chrono::Duration::days(days_ago);
        let naive = d
            .and_hms_opt(0, 0, 0)
            .unwrap_or_else(|| now_dt.naive_local());
        let ts = Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.timestamp() as f64)
            .unwrap_or(now - (days_ago as f64) * 86400.0);
        (ts, d.weekday().num_days_from_monday())
    };
    let (today_start, _) = day_start(0);
    let (yesterday_start, _) = day_start(1);
    let weekdays = [
        day_start(2),
        day_start(3),
        day_start(4),
        day_start(5),
        day_start(6),
    ];
    RecentDayBounds {
        today_start,
        yesterday_start,
        weekdays,
    }
}

#[allow(dead_code)]
pub fn date_bucket_for(mtime: f64, live: bool, now: f64) -> DateBucket {
    if live || mtime >= now {
        return DateBucket::Today;
    }
    let now_dt: DateTime<Local> = Local
        .timestamp_opt(now as i64, 0)
        .single()
        .unwrap_or_else(Local::now);
    let item_dt: DateTime<Local> = match Local.timestamp_opt(mtime as i64, 0).single() {
        Some(dt) => dt,
        None => return DateBucket::Older,
    };
    let days = (now_dt.date_naive() - item_dt.date_naive()).num_days();
    match days {
        d if d <= 0 => DateBucket::Today,
        1 => DateBucket::Yesterday,
        2..=6 => DateBucket::Weekday(item_dt.weekday().to_string()),
        _ => DateBucket::Older,
    }
}

pub fn build_demo_workspace() -> (
    WorkspaceData,
    HashMap<String, Vec<ConversationMessage>>,
    String,
) {
    let now = now_epoch();
    let mut data = WorkspaceData {
        sidebar_width: 39,
        sidebar_visible: true,
        loaded_from: "demo-fixture".to_string(),
        ..Default::default()
    };

    let items = vec![
        SessionItem {
            key: "claude:demo-login".into(),
            runtime: "claude".into(),
            id: "demo-login".into(),
            path: String::new(),
            cwd: "/Users/dev/webapp".into(),
            project_label: "webapp".into(),
            title: "Fix the login race".into(),
            mtime: now - 30.0,
            live: true,
            hosted_tmux_name: Some("__demo_live__".into()),
            loop_count: Some(12),
            first_user_msg: "Investigate concurrent cookie logouts".into(),
            last_user_msg: "Run the full auth suite".into(),
            last_agent_msg: "All 24 auth tests pass after per-session lock fix.".into(),
            status_tag: "waiting".into(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::Waiting,
            needs_attention: true,
            delegated_run: None,
        },
        SessionItem {
            key: "antigravity:demo-rate".into(),
            runtime: "antigravity".into(),
            id: "demo-rate".into(),
            path: String::new(),
            cwd: "/Users/dev/api-server".into(),
            project_label: "api-server".into(),
            title: "Add API rate limiting".into(),
            mtime: now - 25.0 * 60.0,
            live: true,
            hosted_tmux_name: None,
            loop_count: Some(7),
            first_user_msg: "Add token-bucket limiter to /v1/chat".into(),
            last_user_msg: "Verify Redis fallback behavior".into(),
            last_agent_msg: "Implemented sliding window middleware with local fallback.".into(),
            status_tag: "running".into(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::Working,
            needs_attention: true,
            delegated_run: None,
        },
        SessionItem {
            key: "cursor:demo-csv".into(),
            runtime: "cursor".into(),
            id: "demo-csv".into(),
            path: String::new(),
            cwd: "/Users/dev/webapp".into(),
            project_label: "webapp".into(),
            title: "Export reports to CSV".into(),
            mtime: now - 55.0 * 60.0,
            live: false,
            hosted_tmux_name: None,
            loop_count: Some(4),
            first_user_msg: "Add streaming CSV export for billing table".into(),
            last_user_msg: "Escape quotes and BOM for Excel".into(),
            last_agent_msg: "Added RFC 4180 streaming exporter with UTF-8 BOM.".into(),
            status_tag: "done".into(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::Unread,
            needs_attention: true,
            delegated_run: None,
        },
        SessionItem {
            key: "codex:demo-review".into(),
            runtime: "codex".into(),
            id: "demo-review".into(),
            path: String::new(),
            cwd: "/Users/dev/webapp".into(),
            project_label: "webapp".into(),
            title: "Review login changes".into(),
            mtime: now - 7.0 * 3600.0,
            live: false,
            hosted_tmux_name: None,
            loop_count: Some(19),
            first_user_msg: "Audit refresh-lock.ts for deadlocks".into(),
            last_user_msg: "Check retry jitter bounds".into(),
            last_agent_msg: "No deadlock paths found; suggested capping jitter at 250ms.".into(),
            status_tag: "done".into(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::Unread,
            needs_attention: true,
            delegated_run: None,
        },
        SessionItem {
            key: "opencode:demo-rust".into(),
            runtime: "opencode".into(),
            id: "demo-rust".into(),
            path: String::new(),
            cwd: "/Users/dev/corral".into(),
            project_label: "corral".into(),
            title: "Prototype Ratatui thin shell".into(),
            mtime: now - 28.0 * 3600.0,
            live: false,
            hosted_tmux_name: None,
            loop_count: Some(34),
            first_user_msg: "Benchmark ANSI frame parsing in Rust".into(),
            last_user_msg: "Wire 60Hz capture channel".into(),
            last_agent_msg: "Frame render median 0.3ms with zero GIL contention.".into(),
            status_tag: "done".into(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        },
        SessionItem {
            key: "pi:demo-bench".into(),
            runtime: "pi".into(),
            id: "demo-bench".into(),
            path: String::new(),
            cwd: "/Users/dev/corral".into(),
            project_label: "corral".into(),
            title: "Profile scan worker memory".into(),
            mtime: now - 3.0 * 86400.0,
            live: false,
            hosted_tmux_name: None,
            loop_count: Some(9),
            first_user_msg: "Capture vmmap summary on idle daemon".into(),
            last_user_msg: "Confirm steady RSS under 80 MiB".into(),
            last_agent_msg: "Steady phys_footprint dropped from 312 MiB to 72 MiB.".into(),
            status_tag: "done".into(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        },
    ];

    for item in items {
        data.order.push(item.key.clone());
        data.sessions.insert(item.key.clone(), item);
    }

    data.pinned_sessions
        .insert("claude:demo-login".into(), now - 10.0);

    let mut convs = HashMap::new();
    convs.insert(
        "claude:demo-login".into(),
        vec![
            ConversationMessage {
                role: "user".into(),
                text: "Investigate concurrent cookie logouts when refresh fires twice".into(),
                timestamp: Some("09:42".into()),
                ts_epoch: Some(now - 1200.0),
                tools: Vec::new(),
                ..Default::default()
            },
            ConversationMessage {
                role: "assistant".into(),
                text: String::new(),
                timestamp: Some("09:42".into()),
                ts_epoch: Some(now - 1185.0),
                tools: vec![
                    ToolCallItem {
                        id: "demo-call-1".into(),
                        name: "Read".into(),
                        kind: "read".into(),
                        summary: "Read: src/auth/refresh-lock.ts".into(),
                        detail: "{\"file_path\": \"src/auth/refresh-lock.ts\", \"offset\": 1, \"limit\": 80}".into(),
                        status: "ok".into(),
                        output: "export async function rotate(session: Session) {\n  const next = await issueToken(session.id);\n  return persistCookie(next);\n}".into(),
                    },
                    ToolCallItem {
                        id: "demo-call-2".into(),
                        name: "Grep".into(),
                        kind: "search".into(),
                        summary: "Grep: rotate(session)".into(),
                        detail: "{\"pattern\": \"rotate\\\\(session\\\\)\", \"path\": \"src/auth\"}".into(),
                        status: "ok".into(),
                        output: "src/auth/refresh-lock.ts:14: return rotate(session)\nsrc/auth/middleware.ts:42: await rotate(req.session)".into(),
                    },
                ],
                ..Default::default()
            },
            ConversationMessage {
                role: "assistant".into(),
                text: "Found a race in `src/auth/refresh-lock.ts`: two tabs call `rotate(session)` simultaneously and invalidate each other's refresh token.\n\n```ts\nexport async function rotateWithLock(id: string) {\n  return refreshLock.run(id, () => rotateWithRetry(id));\n}\n```".into(),
                timestamp: Some("09:43".into()),
                ts_epoch: Some(now - 1140.0),
                tools: Vec::new(),
                ..Default::default()
            },
            ConversationMessage {
                role: "user".into(),
                text: "Add per-session lock with retry backoff".into(),
                timestamp: Some("09:50".into()),
                ts_epoch: Some(now - 720.0),
                tools: Vec::new(),
                ..Default::default()
            },
            ConversationMessage {
                role: "user".into(),
                text: "Check edge case when cookie expires mid-flight".into(),
                timestamp: Some("09:56".into()),
                ts_epoch: Some(now - 360.0),
                tools: Vec::new(),
                ..Default::default()
            },
            ConversationMessage {
                role: "user".into(),
                text: "Run the full auth suite".into(),
                timestamp: Some("10:01".into()),
                ts_epoch: Some(now - 120.0),
                tools: Vec::new(),
                ..Default::default()
            },
            ConversationMessage {
                role: "assistant".into(),
                text: String::new(),
                timestamp: Some("10:01".into()),
                ts_epoch: Some(now - 95.0),
                tools: vec![
                    ToolCallItem {
                        id: "demo-call-3".into(),
                        name: "Edit".into(),
                        kind: "edit".into(),
                        summary: "Edit: src/auth/refresh-lock.ts".into(),
                        detail: "-  return rotate(session)\n+  return refreshLock.run(session.id, () =>\n+    rotateWithRetry(session))".into(),
                        status: "ok".into(),
                        output: "Updated src/auth/refresh-lock.ts (+14 / -3 lines)".into(),
                    },
                    ToolCallItem {
                        id: "demo-call-4".into(),
                        name: "Bash".into(),
                        kind: "command".into(),
                        summary: "Bash: npm test -- auth".into(),
                        detail: "npm test -- auth".into(),
                        status: "ok".into(),
                        output: "PASS tests/auth/refresh.test.ts\n  ✓ concurrent refreshes keep session (12 ms)\n  ✓ mid-flight expiry retries cleanly (9 ms)\nTests: 24 passed, 24 total".into(),
                    },
                ],
                ..Default::default()
            },
            ConversationMessage {
                role: "assistant".into(),
                text: "PASS `tests/auth/refresh.test.ts` — 24 passed, 24 total (38 ms).".into(),
                timestamp: Some("10:02".into()),
                ts_epoch: Some(now - 60.0),
                tools: Vec::new(),
                ..Default::default()
            },
        ],
    );
    for key in [
        "antigravity:demo-rate",
        "cursor:demo-csv",
        "codex:demo-review",
        "opencode:demo-rust",
        "pi:demo-bench",
    ] {
        if let Some(s) = data.sessions.get(key) {
            convs.insert(
                key.to_string(),
                vec![
                    ConversationMessage {
                        role: "user".into(),
                        text: s.first_user_msg.clone(),
                        timestamp: Some("09:15".into()),
                        ts_epoch: Some(now - 1800.0),
                        tools: Vec::new(),
                        ..Default::default()
                    },
                    ConversationMessage {
                        role: "assistant".into(),
                        text: format!(
                            "Reviewed {} and drafted the implementation plan.",
                            s.project_label
                        ),
                        timestamp: Some("09:18".into()),
                        ts_epoch: Some(now - 1620.0),
                        tools: vec![ToolCallItem {
                            id: format!("{key}-read-1"),
                            name: "Read".into(),
                            kind: "read".into(),
                            summary: format!("Read: {}/README.md", s.project_label),
                            detail: format!("{{\"file_path\": \"{}/README.md\"}}", s.project_label),
                            status: "ok".into(),
                            output: "Loaded project overview (48 lines)".into(),
                        }],
                        ..Default::default()
                    },
                    ConversationMessage {
                        role: "user".into(),
                        text: s.last_user_msg.clone(),
                        timestamp: Some("09:30".into()),
                        ts_epoch: Some(now - 900.0),
                        tools: Vec::new(),
                        ..Default::default()
                    },
                    ConversationMessage {
                        role: "assistant".into(),
                        text: s.last_agent_msg.clone(),
                        timestamp: Some("09:34".into()),
                        ts_epoch: Some(now - 660.0),
                        tools: Vec::new(),
                        ..Default::default()
                    },
                ],
            );
        }
    }

    let demo_ansi = concat!(
        "\x1b[38;2;217;119;87m◆ \x1b[1mClaude Code\x1b[0m \x1b[2mclaude-sonnet-4-5 · webapp\x1b[0m\n",
        "\n",
        "\x1b[38;2;63;154;106m●\x1b[0m \x1b[1mUpdate\x1b[0m(src/auth/refresh-lock.ts)\n",
        "  \x1b[2m└ Updated per-session lock & cookie rotation\x1b[0m\n",
        "  \x1b[38;2;229;83;75m-  return rotate(session)\x1b[0m\n",
        "  \x1b[38;2;63;154;106m+  return refreshLock.run(session.id, () =>\x1b[0m\n",
        "  \x1b[38;2;63;154;106m+    rotateWithRetry(session))\x1b[0m\n",
        "\n",
        "\x1b[38;2;63;154;106m●\x1b[0m \x1b[1mBash\x1b[0m(npm test -- auth)\n",
        "  \x1b[2m└ PASS tests/auth/refresh.test.ts\x1b[0m\n",
        "    \x1b[38;2;63;154;106m✓ concurrent refreshes keep session\x1b[0m\n",
        "    \x1b[38;2;63;154;106m✓ cancelled waiters release cleanly\x1b[0m\n",
        "    \x1b[1mTests: 24 passed, 24 total (38 ms)\x1b[0m\n",
        "\n",
        "\x1b[2m──────────────────────────────────────────────────────────\x1b[0m\n",
        "\x1b[1m> \x1b[0mHand off to Codex review via corral\x1b[7m \x1b[0m\n",
        "\x1b[2m──────────────────────────────────────────────────────────\x1b[0m\n",
        "  \x1b[38;2;167;139;250m▸▸ bypass permissions\x1b[0m \x1b[2m· 64% context\x1b[0m\n"
    )
    .to_string();

    (data, convs, demo_ansi)
}

#[allow(clippy::too_many_arguments)]
fn resolve_tui_row_title(
    runtime: &str,
    key: &str,
    short_key: &str,
    is_provisional: bool,
    titles: &HashMap<String, String>,
    native_title: &str,
    fallback_title: &str,
    first_user_msg: &str,
    last_user_msg: &str,
) -> String {
    if is_provisional {
        let ft = fallback_title.trim();
        return if !ft.is_empty() {
            ft.to_string()
        } else {
            format!("{runtime} · 新会话")
        };
    }
    let user_lang =
        corral_core::snapshot::detect_user_prompt_language(first_user_msg, last_user_msg);
    let user_fb = corral_core::snapshot::substantive_user_fallback(first_user_msg, last_user_msg);
    let has_substantive_user = user_fb.as_deref().is_some_and(|s| s.chars().count() >= 4);
    let lang_ok = |candidate: &str| {
        !has_substantive_user
            || corral_core::snapshot::title_matches_prompt_language(candidate, user_lang)
    };
    titles
        .get(key)
        .or_else(|| titles.get(short_key))
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let nt = native_title.trim();
            if !nt.is_empty() && lang_ok(nt) {
                Some(nt.to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            let ft = fallback_title.trim();
            if !ft.is_empty() && lang_ok(ft) {
                Some(ft.to_string())
            } else {
                None
            }
        })
        .or(user_fb)
        .unwrap_or_else(|| {
            let fu = first_user_msg.trim();
            if !fu.is_empty() {
                fu.lines().next().unwrap_or("Untitled").to_string()
            } else {
                format!("{runtime} session")
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("corral-tui-rs-{name}-{nanos}"))
    }

    #[test]
    fn sqlite_layout_db_pin_unpin_and_revision_bump() {
        let path = temp_path("layout.sqlite3");
        let db = SidebarLayoutDb::new(path.clone());
        let (pinned, r1) = db.toggle_pin_session("claude:s1").unwrap();
        assert!(pinned);
        assert_eq!(r1, 1);
        assert_eq!(db.read_revision(), 1);

        let (pinned2, r2) = db.toggle_pin_session("claude:s1").unwrap();
        assert!(!pinned2);
        assert_eq!(r2, 2);

        db.set_sidebar_width(48);
        let mut ws = WorkspaceData::default();
        db.load_into(&mut ws);
        assert_eq!(ws.sidebar_width, 48);
        assert_eq!(ws.layout_revision, 2);
        assert!(!ws.pinned_sessions.contains_key("claude:s1"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unpin_group_clears_promoted_member_pins() {
        let path = temp_path("group-pin.sqlite3");
        let db = SidebarLayoutDb::new(path.clone());
        let conn = db.open_rw().unwrap();
        conn.execute(
            "INSERT INTO split_group(group_id, project_cwd, name, collapsed, updated_at, pinned_at)
             VALUES('g1', '/tmp/p', 'Group Apple', 0, 1.0, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO split_group_member(group_id, position, session_key) VALUES('g1', 0, 'pi:a')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO split_group_member(group_id, position, session_key) VALUES('g1', 1, 'pi:b')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pinned_session(session_key, pinned_at) VALUES('pi:a', 100.0)",
            [],
        )
        .unwrap();
        drop(conn);

        let (pinned, _) = db.toggle_pin_group("g1").unwrap();
        assert!(!pinned);

        let mut ws = WorkspaceData::default();
        db.load_into(&mut ws);
        assert!(!ws.pinned_sessions.contains_key("pi:a"));
        assert!(ws.groups[0].pinned_at.is_none());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn recent_combos_respect_durable_removals() {
        let path = temp_path("combos.json");
        let (ws, _, _) = build_demo_workspace();
        update_recent_combo_at(&path, "claude", "/Users/dev/webapp", "webapp", false).unwrap();
        let before = load_recent_combos_from(&path, &ws.sessions, &ws.order, |_| true);
        assert_eq!(before[0].runtime_id, "claude");
        assert_eq!(before[0].cwd, "/Users/dev/webapp");

        update_recent_combo_at(&path, "claude", "/Users/dev/webapp", "webapp", true).unwrap();
        let after = load_recent_combos_from(&path, &ws.sessions, &ws.order, |_| true);
        assert!(!after
            .iter()
            .any(|c| c.runtime_id == "claude" && c.cwd == "/Users/dev/webapp"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn find_hosted_match_binds_via_keepalive_name_even_when_id_differs() {
        let mut hosted = HashMap::new();
        hosted.insert(
            "antigravity:7570ccfb".to_string(),
            LiveHostEntry {
                tmux_name: "corral-antigravity-7570ccfb".to_string(),
                runtime: "antigravity".to_string(),
                ident: "7570ccfb".to_string(),
                cwd: "/Users/dev/Codes".to_string(),
                activity_ts: 1700000000.0,
            },
        );
        let matched = find_hosted_match(
            &hosted,
            "antigravity",
            "f82cfe5a-0403-47de-99e6-e31d7a31033d",
            "f82cfe5a",
            "corral-antigravity-7570ccfb",
        );
        assert_eq!(
            matched.as_ref().map(|m| m.tmux_name.as_str()),
            Some("corral-antigravity-7570ccfb")
        );
    }

    #[test]
    fn host_viewers_claim_and_release_roundtrip() {
        let path = temp_path("host-viewers.sqlite3");
        let pid = std::process::id();
        claim_host_view_at(&path, "corral-antigravity-7570ccfb", pid, 132, 48, true).unwrap();
        let conn = Connection::open(&path).unwrap();
        let (w, h, used): (i64, i64, f64) = conn
            .query_row(
                "SELECT width, height, used_at FROM host_viewers WHERE session_name = ?1",
                params!["corral-antigravity-7570ccfb"],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((w, h), (132, 48));
        assert!(used > 0.0);
        drop(conn);

        release_all_host_views_for_pid_at(&path, pid).unwrap();
        let conn = Connection::open(&path).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM host_viewers", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sqlite_layout_db_sync_and_remove_split_group() {
        let path = temp_path("split-group-sync.sqlite3");
        let db = SidebarLayoutDb::new(path.clone());
        let members = vec!["claude:a".to_string(), "codex:b".to_string()];
        let rev1 = db
            .sync_split_group(&members, "/Users/dev/webapp", Some("codex:b"))
            .unwrap();
        assert_eq!(rev1, 1);

        let mut ws = WorkspaceData::default();
        db.load_into(&mut ws);
        assert_eq!(ws.groups.len(), 1);
        assert_eq!(ws.groups[0].members, members);

        let rev2 = db.remove_session_from_group("codex:b").unwrap();
        assert_eq!(rev2, 2);
        let mut ws2 = WorkspaceData::default();
        db.load_into(&mut ws2);
        assert!(ws2.groups.is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn compute_attention_ignores_legacy_format_mismatch_null_seen_and_expired_unread() {
        let now = 1_796_474_000.0;
        let recent_mtime = now - 3600.0;
        let stale_mtime = now - 9.0 * 86400.0;

        // Legacy v1.0.18 colon activity_token vs 24-hex seen_token -> must NOT be Unread.
        let legacy_mismatch = AttentionRow {
            phase: "idle".into(),
            activity_token: Some("✅已完成:1796470400:12".into()),
            question_token: None,
            seen_token: Some("c4256180dc86a4faabd782fa".into()),
            observed_at: recent_mtime,
            updated_at: now,
        };
        let (dot, _) =
            compute_attention(Some(&legacy_mismatch), false, false, recent_mtime, 0.0, now);
        assert_eq!(dot, AttentionDot::None);

        // New post-baseline session (seen_token = None) within 7 days -> Unread;
        // older than 7 days -> None.
        let new_session = AttentionRow {
            activity_token: Some("a1b2c3d4e5f60718293a4b5c".into()),
            seen_token: None,
            ..legacy_mismatch.clone()
        };
        let (dot, needs) =
            compute_attention(Some(&new_session), false, false, recent_mtime, 0.0, now);
        assert_eq!(dot, AttentionDot::Unread);
        assert!(needs);
        let (dot, needs) =
            compute_attention(Some(&new_session), false, false, stale_mtime, 0.0, now);
        assert_eq!(dot, AttentionDot::None);
        assert!(!needs);

        // Genuine same-format unread within 7 days -> Unread.
        let genuine_unread = AttentionRow {
            activity_token: Some("111111111111111111111111".into()),
            seen_token: Some("222222222222222222222222".into()),
            ..legacy_mismatch.clone()
        };
        let (dot, needs) =
            compute_attention(Some(&genuine_unread), false, false, recent_mtime, 0.0, now);
        assert_eq!(dot, AttentionDot::Unread);
        assert!(needs);

        // Same-format unread older than 7 days -> must NOT show Unread dot.
        let (dot, needs) =
            compute_attention(Some(&genuine_unread), false, false, stale_mtime, 0.0, now);
        assert_eq!(dot, AttentionDot::None);
        assert!(!needs);

        // Freshly created idle hosted session (no active agent turn) must NOT show a green dot,
        // while staying visible in Focus (`needs_attention == true`) within the 30-min window.
        let (dot_recent, needs_recent) = compute_attention(None, true, true, now - 10.0, 0.0, now);
        assert_eq!(
            dot_recent,
            AttentionDot::None,
            "idle hosted session must never show a green dot without an active agent turn"
        );
        assert!(needs_recent);
    }

    #[test]
    fn attention_dot_merge_rollup_precedence_red_over_yellow_over_green() {
        assert_eq!(
            AttentionDot::None.merge_rollup(AttentionDot::None),
            AttentionDot::None
        );
        assert_eq!(
            AttentionDot::None.merge_rollup(AttentionDot::Working),
            AttentionDot::Working
        );
        assert_eq!(
            AttentionDot::Working.merge_rollup(AttentionDot::Waiting),
            AttentionDot::Waiting
        );
        assert_eq!(
            AttentionDot::Waiting.merge_rollup(AttentionDot::Working),
            AttentionDot::Waiting
        );
        assert_eq!(
            AttentionDot::Waiting.merge_rollup(AttentionDot::Unread),
            AttentionDot::Unread
        );
        assert_eq!(
            AttentionDot::Unread.merge_rollup(AttentionDot::Waiting),
            AttentionDot::Unread
        );
        assert_eq!(
            AttentionDot::Unread.merge_rollup(AttentionDot::Working),
            AttentionDot::Unread
        );
    }

    #[test]
    fn resolve_hosted_binding_clears_stale_live_and_survives_transient_tmux_error() {
        let entry = LiveHostEntry {
            tmux_name: "corral-pi-abcd1234".into(),
            runtime: "pi".into(),
            ident: "abcd1234".into(),
            cwd: "/tmp".into(),
            activity_ts: 100.0,
        };
        // Matched live pane stays hosted and live.
        assert_eq!(
            resolve_hosted_binding(Some(&entry), true, "corral-pi-abcd1234", true),
            (Some("corral-pi-abcd1234".into()), true)
        );
        // Confirmed gone hosted pane clears BOTH hosted_tmux_name AND stale snapshot live=true.
        assert_eq!(
            resolve_hosted_binding(None, true, "corral-pi-abcd1234", true),
            (None, false)
        );
        // Transient tmux error preserves known hosted binding instead of flipping to External RO.
        assert_eq!(
            resolve_hosted_binding(None, false, "corral-pi-abcd1234", true),
            (Some("corral-pi-abcd1234".into()), true)
        );
        // Unhosted genuinely external live session stays live with hosted_tmux_name=None.
        assert_eq!(resolve_hosted_binding(None, true, "", true), (None, true));
    }

    #[test]
    fn hosted_index_find_uses_claims_and_skips_random_opencode_prefix() {
        let mut hosted = HashMap::new();
        hosted.insert(
            "pi:abcd1234".into(),
            LiveHostEntry {
                tmux_name: "corral-pi-abcd1234".into(),
                runtime: "pi".into(),
                ident: "abcd1234".into(),
                cwd: "/tmp".into(),
                activity_ts: 100.0,
            },
        );
        hosted.insert(
            "opencode:deadbeef".into(),
            LiveHostEntry {
                tmux_name: "corral-opencode-deadbeef".into(),
                runtime: "opencode".into(),
                ident: "deadbeef".into(),
                cwd: "/tmp".into(),
                activity_ts: 100.0,
            },
        );
        let idx = HostedIndex::build(&hosted);
        let mut claims = corral_core::scanner::HostedIdentityIndex::default();
        claims.by_session_id.insert(
            ("pi".into(), "01a29999-1111-2222-3333-444444444444".into()),
            "corral-pi-abcd1234".into(),
        );
        // Claim lookup binds even when raw.keepalive_name is empty and IDs differ.
        assert_eq!(
            idx.find(
                &hosted,
                &claims,
                "pi",
                "pi:01a29999-1111-2222-3333-444444444444",
                "pi:01a29999",
                "01a29999-1111-2222-3333-444444444444",
                "01a29999",
                "",
                "",
            )
            .map(|e| e.tmux_name.as_str()),
            Some("corral-pi-abcd1234")
        );
        // Random 8-hex OpenCode ident must not accidentally prefix-match without a claim.
        assert!(idx
            .find(
                &hosted,
                &claims,
                "opencode",
                "opencode:deadbeef9999",
                "opencode:deadbeef",
                "deadbeef9999",
                "deadbeef",
                "",
                "",
            )
            .is_none());
    }

    #[test]
    fn resolve_tui_row_title_rejects_mismatched_english_placeholder_for_chinese_prompt() {
        let empty_titles = HashMap::new();
        let title = resolve_tui_row_title(
            "antigravity",
            "antigravity:8420d795-full",
            "antigravity:8420d795",
            false,
            &empty_titles,
            "Explain workflow metacognition presets",
            "Explain workflow metacognition presets",
            "关于编排工作流说是要预置一些元认知来着？",
            "关于编排工作流说是要预置一些元认知来着？",
        );
        assert_eq!(title, "关于编排工作流说是要预置一些元认知来着？");

        let mut titled = HashMap::new();
        titled.insert(
            "antigravity:8420d795-full".into(),
            "🧠 编排工作流预置元认知".into(),
        );
        let gen_title = resolve_tui_row_title(
            "antigravity",
            "antigravity:8420d795-full",
            "antigravity:8420d795",
            false,
            &titled,
            "Explain workflow metacognition presets",
            "Explain workflow metacognition presets",
            "关于编排工作流说是要预置一些元认知来着？",
            "关于编排工作流说是要预置一些元认知来着？",
        );
        assert_eq!(gen_title, "🧠 编排工作流预置元认知");
    }
}
