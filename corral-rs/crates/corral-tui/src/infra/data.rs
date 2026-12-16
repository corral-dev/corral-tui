//! Local data, SQLite layout persistence, and embedded in-process `seshkit-core` integration.
//!
//! When built with default feature `embedded-seshkit`, conversation histories are loaded
//! directly in-process via `seshkit-core` (zero subprocess fork, zero JSON roundtrip).

use crate::infra::tmux::{self, LiveHostEntry};
use chrono::{DateTime, Datelike, Local, TimeZone};
use rusqlite::{params, Connection, OpenFlags};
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

#[derive(Clone, Debug, PartialEq, Eq)]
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
    pub sidebar_width: u16,
    pub sidebar_visible: bool,
    pub smart_list_enabled: bool,
    pub default_pane_mode: PaneViewMode,
    pub show_agent_activity: bool,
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
            sidebar_width: 0,
            sidebar_visible: false,
            smart_list_enabled: false,
            default_pane_mode: PaneViewMode::Chat,
            show_agent_activity: true,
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

fn file_meta_sig(path: &Path) -> u64 {
    let Ok(m) = std::fs::metadata(path) else {
        return 0;
    };
    let nanos = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mix = nanos ^ m.len().wrapping_mul(0x9e37_79b9_7f4a_7c15);
    if mix == 0 {
        1
    } else {
        mix
    }
}

fn antigravity_companion_db(path: &Path) -> Option<PathBuf> {
    let item = path.parent()?.parent()?.parent()?;
    let brain = item.parent()?;
    if brain.file_name()? != "brain" {
        return None;
    }
    let mut name = item.file_name()?.to_os_string();
    name.push(".db");
    Some(brain.parent()?.join("conversations").join(name))
}

/// Fast backing-file freshness fingerprint for an open pane's conversation transcript.
///
/// Includes SQLite `-wal`/`-shm` sidecars (Cursor) and Antigravity's companion
/// `conversations/<cid>.db` (+ `-wal`). Returns `0` for shared-DB runtimes (`opencode`)
/// so writes from unrelated sessions never falsely invalidate an open OpenCode pane
/// (OpenCode refreshes via per-session metadata stamps from `WorkspaceReloaded`).
pub fn conversation_file_fingerprint(session: &SessionItem) -> u64 {
    if session.runtime == "opencode" || session.path.is_empty() {
        return 0;
    }
    let path = Path::new(&session.path);
    let main_sig = file_meta_sig(path);
    let wal_sig = file_meta_sig(Path::new(&format!("{}-wal", session.path)));
    let shm_sig = file_meta_sig(Path::new(&format!("{}-shm", session.path)));
    let (comp_sig, comp_wal_sig) = if let Some(db) = antigravity_companion_db(path) {
        let db_raw = db.to_string_lossy();
        (
            file_meta_sig(&db),
            file_meta_sig(Path::new(&format!("{db_raw}-wal"))),
        )
    } else {
        (0, 0)
    };
    if main_sig == 0 && wal_sig == 0 && comp_sig == 0 && comp_wal_sig == 0 {
        return 0;
    }
    let combined = main_sig
        ^ wal_sig.rotate_left(13)
        ^ shm_sig.rotate_left(27)
        ^ comp_sig.rotate_left(39)
        ^ comp_wal_sig.rotate_left(51);
    if combined == 0 {
        1
    } else {
        combined
    }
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
    let (snap_opt, titles, (attention, views), active_runs, hosted, layout_loaded) =
        std::thread::scope(|s| {
            let h_hosted = s.spawn(tmux::list_hosted_sessions);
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
                h_hosted.join().unwrap_or_default(),
                h_layout.join().unwrap_or_default(),
            )
        });

    let now = now_epoch();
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
                let title = if is_provisional {
                    let ft = raw.fallback_title.trim();
                    if !ft.is_empty() {
                        ft.to_string()
                    } else {
                        format!("{runtime} · 新会话")
                    }
                } else {
                    titles
                        .get(&key)
                        .or_else(|| titles.get(&short_key))
                        .cloned()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            let nt = raw.native_title.trim();
                            if !nt.is_empty() {
                                Some(nt.to_string())
                            } else {
                                None
                            }
                        })
                        .or_else(|| {
                            let ft = raw.fallback_title.trim();
                            if !ft.is_empty() {
                                Some(ft.to_string())
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| {
                            let fu = raw.first_user_msg.trim();
                            if !fu.is_empty() {
                                fu.lines().next().unwrap_or("Untitled").to_string()
                            } else {
                                format!("{runtime} session")
                            }
                        })
                };

                let hosted_match = hosted_index.find(
                    &hosted,
                    &runtime,
                    &key,
                    &short_key,
                    &raw.id,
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
                let hosted_tmux_name = hosted_match.map(|h| {
                    matched_tmux_names.insert(h.tmux_name.clone());
                    h.tmux_name.clone()
                });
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
                    terminal_error_retryable: None,
                    superseded_by: None,
                    live: raw.live || hosted_tmux_name.is_some(),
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

                let item = SessionItem {
                    key: key.clone(),
                    runtime,
                    id: raw.id,
                    path: raw.path,
                    project_label: short_project_name(&raw.cwd, &raw.cwd_display),
                    cwd: raw.cwd,
                    title,
                    mtime: effective_mtime,
                    live: raw.live || hosted_tmux_name.is_some(),
                    hosted_tmux_name,
                    loop_count: raw.loop_count.filter(|&c| c > 0),
                    first_user_msg: raw.first_user_msg,
                    last_user_msg: raw.last_user_msg,
                    last_agent_msg: raw.last_agent_msg,
                    status_tag: raw.status_tag,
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

    /// Fast single-row indexed lookup of `layout_meta.revision` without scanning all
    /// split groups and members (40x faster than `read_snapshot().revision`).
    pub fn read_revision(&self) -> i64 {
        let Ok(conn) =
            Connection::open_with_flags(self.store.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            return 0;
        };
        conn.query_row(
            "SELECT value FROM layout_meta WHERE key = 'revision'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
    }

    /// Loads revision, pins, split groups, sidebar width, and sidebar visibility in a single
    /// read-only SQLite connection.
    pub fn load_into(&self, data: &mut WorkspaceData) {
        data.smart_list_enabled = true;
        data.default_pane_mode = PaneViewMode::Chat;
        data.show_agent_activity = true;
        let Ok(conn) =
            Connection::open_with_flags(self.store.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            data.layout_revision = 0;
            data.pinned_sessions.clear();
            data.groups.clear();
            return;
        };

        data.layout_revision = 0;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT key, value FROM layout_meta WHERE key IN ('revision', 'sidebar_width', 'sidebar_visible', 'smart_list_enabled', 'default_pane_mode', 'show_agent_activity', 'ui_lang', 'last_focus_key', 'last_project')",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (k, val) in rows.flatten() {
                    match k.as_str() {
                        "revision" => {
                            if let Ok(rev) = val.parse::<i64>() {
                                data.layout_revision = rev;
                            }
                        }
                        "sidebar_width" => {
                            if let Ok(w) = val.parse::<u16>() {
                                data.sidebar_width = w.clamp(28, 72);
                            }
                        }
                        "sidebar_visible" => {
                            data.sidebar_visible = val != "0";
                        }
                        "smart_list_enabled" => {
                            data.smart_list_enabled = val == "1";
                        }
                        "default_pane_mode" => {
                            data.default_pane_mode = PaneViewMode::from_storage_str(&val);
                        }
                        "show_agent_activity" => {
                            data.show_agent_activity = val != "0";
                        }
                        "ui_lang" => {
                            data.ui_lang_pref = crate::core::i18n::UiLangPref::from_storage_str(&val);
                        }
                        "last_focus_key" => {
                            data.last_focus_key = val;
                        }
                        "last_project" => {
                            data.last_project = val;
                        }
                        _ => {}
                    }
                }
            }
        }

        data.pinned_sessions.clear();
        if let Ok(mut stmt) = conn.prepare("SELECT session_key, pinned_at FROM pinned_session") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            {
                for (k, ts) in rows.flatten() {
                    data.pinned_sessions.insert(k, ts);
                }
            }
        }

        let mut members_by_group: HashMap<String, Vec<String>> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT group_id, session_key FROM split_group_member ORDER BY group_id, position ASC",
        ) {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (gid, sk) in rows.flatten() {
                    members_by_group.entry(gid).or_default().push(sk);
                }
            }
        }

        data.groups.clear();
        if let Ok(mut stmt) = conn.prepare("SELECT group_id, collapsed, pinned_at FROM split_group")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, Option<f64>>(2)?,
                ))
            }) {
                for (gid, collapsed, pinned_at) in rows.flatten() {
                    let members = members_by_group.remove(&gid).unwrap_or_default();
                    if members.len() >= 2 {
                        data.groups.push(SplitGroup {
                            group_id: gid,
                            collapsed,
                            pinned_at,
                            members,
                        });
                    }
                }
            }
        };
    }

    fn set_meta_key(&self, key: &str, value: &str) {
        if let Some(parent) = self.store.path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(conn) = Connection::open(self.store.path()) {
            let _ = conn.busy_timeout(std::time::Duration::from_millis(1500));
            let _ = conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 CREATE TABLE IF NOT EXISTS layout_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            );
            let _ = conn.execute(
                "INSERT INTO layout_meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            );
        }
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
fn clip_chat_chars(s: &str, limit: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(limit).collect();
    out.push('…');
    out
}

#[cfg(feature = "embedded-seshkit")]
fn compact_json_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

#[cfg(feature = "embedded-seshkit")]
fn summarize_activity_tool_input(
    name: &str,
    input: Option<&serde_json::Value>,
) -> (String, String) {
    const NOISE_PREFIXES: &[&str] = &["export ", "set -", "cd ", "#", "source ", "unset ", "PATH="];
    let Some(val) = input else {
        return (name.to_string(), String::new());
    };
    let detail = clip_chat_chars(&compact_json_value(val), 4_000);
    if let Some(s) = val.as_str() {
        let first = s
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let preview = clip_chat_chars(first, 120);
        let summary = if preview.is_empty() {
            name.to_string()
        } else {
            format!("{name}: {preview}")
        };
        return (summary, detail);
    }
    if let Some(obj) = val.as_object() {
        for key in [
            "file_path",
            "path",
            "Path",
            "target_file",
            "TargetFile",
            "filename",
            "file",
            "AbsolutePath",
            "SearchPath",
        ] {
            if let Some(p) = obj.get(key).and_then(serde_json::Value::as_str) {
                let p = p.trim();
                if !p.is_empty() {
                    let short = Path::new(p.trim_end_matches('/'))
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(p);
                    return (format!("{name}: {short}"), detail);
                }
            }
        }
        for key in ["command", "CommandLine", "cmd", "script"] {
            if let Some(cmd) = obj.get(key).and_then(serde_json::Value::as_str) {
                let line = cmd
                    .lines()
                    .map(str::trim)
                    .find(|l| {
                        !l.is_empty()
                            && !NOISE_PREFIXES.iter().any(|p| l.starts_with(p))
                            && *l != "&&"
                            && *l != "||"
                    })
                    .or_else(|| cmd.lines().map(str::trim).find(|l| !l.is_empty()))
                    .unwrap_or("");
                let preview = clip_chat_chars(line, 120);
                if !preview.is_empty() {
                    return (format!("{name}: {preview}"), detail);
                }
            }
        }
        for key in [
            "pattern",
            "query",
            "Query",
            "url",
            "Url",
            "description",
            "prompt",
        ] {
            if let Some(s) = obj.get(key).and_then(serde_json::Value::as_str) {
                let first = s
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                let preview = clip_chat_chars(first, 120);
                if !preview.is_empty() {
                    return (format!("{name}: {preview}"), detail);
                }
            }
        }
    }
    (name.to_string(), detail)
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
fn is_chat_injected_user(text: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "# AGENTS.md instructions",
        "<environment_context>",
        "<user_info>",
        "<turn_aborted>",
        "<subagent_notification>",
        "<user_action>",
        "<task-notification>",
        "<local-command",
        "<command-name>",
        "<command-message>",
        "<system-reminder>",
    ];
    let stripped = text.trim_start();
    PREFIXES.iter().any(|p| stripped.starts_with(p))
}

#[cfg(feature = "embedded-seshkit")]
fn project_activity_to_chat_messages(
    runtime: &str,
    events: &[serde_json::Value],
) -> Vec<ConversationMessage> {
    use serde_json::Value;
    let mut messages: Vec<ConversationMessage> = Vec::new();
    let mut groups: HashMap<String, usize> = HashMap::new();
    let mut call_index: HashMap<String, (usize, usize)> = HashMap::new();

    let group_key_for = |ev: &Value| -> String {
        if matches!(runtime, "pi" | "antigravity") {
            if let Some(mid) = ev
                .get("message_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return mid.to_string();
            }
        }
        if let Some(rec) = ev
            .get("evidence")
            .and_then(|e| e.get("record"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return rec.to_string();
        }
        ev.get("message_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };

    let get_or_create_host = |messages: &mut Vec<ConversationMessage>,
                              groups: &mut HashMap<String, usize>,
                              key: &str,
                              role: &str,
                              ts: Option<f64>|
     -> usize {
        if !key.is_empty() {
            if let Some(&idx) = groups.get(key) {
                if messages[idx].role == role {
                    return idx;
                }
            }
        }
        let idx = messages.len();
        messages.push(ConversationMessage {
            role: role.to_string(),
            text: String::new(),
            timestamp: format_epoch_hhmm(ts),
            ts_epoch: ts,
            tools: Vec::new(),
        });
        if !key.is_empty() {
            groups.insert(key.to_string(), idx);
        }
        idx
    };

    for (idx, ev) in events.iter().enumerate() {
        let etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if etype == "thinking" {
            continue;
        }
        if runtime == "opencode" && etype == "assistant_message" {
            if let Some(err_msg) = ev
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
            {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                if text == err_msg {
                    continue;
                }
            }
        }
        let ts = ev.get("ts").and_then(Value::as_f64);
        let gkey = group_key_for(ev);

        match etype {
            "user_message" => {
                if ev.get("origin").and_then(Value::as_str) == Some("injected") {
                    continue;
                }
                let raw = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let clipped = clip_chat_chars(raw, 40_000);
                if clipped.is_empty() || is_chat_injected_user(&clipped) {
                    continue;
                }
                let msg_idx = messages.len();
                messages.push(ConversationMessage {
                    role: "user".to_string(),
                    text: clipped,
                    timestamp: format_epoch_hhmm(ts),
                    ts_epoch: ts,
                    tools: Vec::new(),
                });
                if !gkey.is_empty() {
                    groups.insert(gkey, msg_idx);
                }
            }
            "assistant_message" => {
                let raw = ev.get("text").and_then(Value::as_str).unwrap_or("").trim();
                if raw.is_empty() {
                    continue;
                }
                let clipped = clip_chat_chars(raw, 40_000);
                if let Some(last) = messages.last() {
                    if last.role == "assistant"
                        && last.text == clipped
                        && (runtime == "codex" || ev.get("error").is_some_and(|e| !e.is_null()))
                    {
                        continue;
                    }
                }
                let host_idx =
                    get_or_create_host(&mut messages, &mut groups, &gkey, "assistant", ts);
                let host = &mut messages[host_idx];
                if host.text.is_empty() {
                    host.text = clipped;
                } else {
                    host.text = clip_chat_chars(&format!("{}\n\n{raw}", host.text), 40_000);
                }
                if host.ts_epoch.is_none() {
                    host.ts_epoch = ts;
                    host.timestamp = format_epoch_hhmm(ts);
                }
            }
            "tool_call" => {
                let name = ev
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool")
                    .to_string();
                let call_id = ev
                    .get("call_id")
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call-{idx}"));
                let mut kind = seshkit_core::transcript::classify_tool(&name).to_string();
                if kind != "question"
                    && ev
                        .get("interaction")
                        .and_then(|i| i.get("purpose"))
                        .and_then(Value::as_str)
                        == Some("question")
                {
                    kind = "question".to_string();
                }
                let raw_input = ev.get("raw_input").or_else(|| ev.get("input"));
                let (summary, detail) = summarize_activity_tool_input(&name, raw_input);
                let tool = ToolCallItem {
                    id: call_id.clone(),
                    name,
                    kind,
                    summary,
                    detail,
                    status: "running".to_string(),
                    output: String::new(),
                };
                let host_idx = if runtime == "codex"
                    && messages.last().is_some_and(|m| m.role == "assistant")
                {
                    messages.len() - 1
                } else {
                    get_or_create_host(&mut messages, &mut groups, &gkey, "assistant", ts)
                };
                let tool_idx = messages[host_idx].tools.len();
                messages[host_idx].tools.push(tool);
                call_index.insert(call_id, (host_idx, tool_idx));
            }
            "tool_result" => {
                let cid = ev
                    .get("call_id")
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(&(host_idx, tool_idx)) = call_index.get(cid) else {
                    continue;
                };
                let raw_out = ev
                    .get("raw_output")
                    .or_else(|| ev.get("output"))
                    .map(compact_json_value)
                    .or_else(|| ev.get("text").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                let clipped_out = clip_chat_chars(&raw_out, 3_000);
                let native_err = ev
                    .get("result")
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str)
                    == Some("error");
                let lower = clipped_out.trim_start().to_lowercase();
                let looks_err = lower.starts_with("error:")
                    || lower.starts_with("traceback ")
                    || lower.starts_with("fatal:")
                    || lower.contains("exit code: 1");
                if let Some(tool) = messages
                    .get_mut(host_idx)
                    .and_then(|m| m.tools.get_mut(tool_idx))
                {
                    tool.output = clipped_out;
                    tool.status = if native_err || looks_err {
                        "error".to_string()
                    } else {
                        "ok".to_string()
                    };
                }
            }
            "lifecycle" if matches!(runtime, "pi" | "antigravity") => {
                let err_msg = ev
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if err_msg.is_empty() {
                    continue;
                }
                let has_existing = !gkey.is_empty()
                    && groups.get(&gkey).is_some_and(|&i| {
                        !messages[i].text.is_empty() || !messages[i].tools.is_empty()
                    });
                if has_existing {
                    continue;
                }
                let host_idx =
                    get_or_create_host(&mut messages, &mut groups, &gkey, "assistant", ts);
                messages[host_idx].text = clip_chat_chars(err_msg, 40_000);
            }
            _ => {}
        }
    }

    messages
        .into_iter()
        .filter(|m| !m.text.trim().is_empty() || !m.tools.is_empty())
        .collect()
}

#[cfg(feature = "embedded-seshkit")]
fn load_conversation_in_process(session: &SessionItem) -> Option<Vec<ConversationMessage>> {
    // Primary path: full `seshkit.activity/v1` projection so Chat mode renders
    // collapsed tool-call capsules with full Input/Output detail matching Mac/iPhone.
    if !session.path.is_empty() {
        if let Ok(snap) = seshkit_core::activity::read_activity(
            &session.runtime,
            &session.id,
            Path::new(&session.path),
        ) {
            if let Ok(val) = serde_json::to_value(&snap) {
                if let Some(events) = val.get("events").and_then(serde_json::Value::as_array) {
                    let projected = project_activity_to_chat_messages(&session.runtime, events);
                    if !projected.is_empty() {
                        return Some(projected);
                    }
                }
            }
        }
        if let Ok(msgs) = seshkit_core::commands::read_history(
            &session.runtime,
            &session.id,
            &session.path,
            false,
        ) {
            let out: Vec<ConversationMessage> = msgs
                .into_iter()
                .filter(|m| !m.text.trim().is_empty())
                .map(|m| ConversationMessage {
                    role: m.role.to_string(),
                    text: m.text,
                    timestamp: format_epoch_hhmm(m.timestamp),
                    ts_epoch: m.timestamp,
                    tools: Vec::new(),
                })
                .collect();
            if !out.is_empty() {
                return Some(out);
            }
        }
    }

    let home = corral_core::paths::home_dir();
    let opts = seshkit_core::parsers::ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home,
    };
    let sref = format!("{}:{}", session.runtime, session.id);
    let info = seshkit_core::commands::resolve_ref(&sref, &opts).ok()?;
    if let Ok(snap) =
        seshkit_core::activity::read_activity(&info.source, &info.id, Path::new(&info.path))
    {
        if let Ok(val) = serde_json::to_value(&snap) {
            if let Some(events) = val.get("events").and_then(serde_json::Value::as_array) {
                let projected = project_activity_to_chat_messages(&info.source, events);
                if !projected.is_empty() {
                    return Some(projected);
                }
            }
        }
    }
    let events = seshkit_core::transcript::load_events(&info).ok()?;
    let mut out = Vec::new();
    for ev in events {
        let role = match ev.event_type {
            "user_message" => "user",
            "assistant_message" => "assistant",
            _ => continue,
        };
        let Some(text) = ev.text else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        out.push(ConversationMessage {
            role: role.to_string(),
            text,
            timestamp: format_epoch_hhmm(ev.ts),
            ts_epoch: ev.ts,
            tools: Vec::new(),
        });
    }
    Some(out)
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
        out.push(ConversationMessage::text_only(role, text, timestamp));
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

    fn find(
        &self,
        hosted: &'a HashMap<String, LiveHostEntry>,
        runtime: &str,
        full_key: &str,
        short_key: &str,
        id: &str,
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
        let rt_entries = self.by_runtime.get(runtime)?;
        if let Some(e) = hosted.get(full_key) {
            return Some(e);
        }
        if let Some(e) = hosted.get(short_key) {
            return Some(e);
        }
        rt_entries
            .iter()
            .copied()
            .find(|entry| id.starts_with(&entry.ident) || entry.ident.starts_with(id))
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
    idx.find(hosted, runtime, &full, &short, id, keepalive_name)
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
    let mut att_map = HashMap::new();
    let mut view_map = HashMap::new();
    let db_path = dir.join("session-attention.sqlite3");
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return (att_map, view_map);
    };
    if let Ok(mut stmt) = conn.prepare(
        "SELECT runtime_id, session_id, phase, activity_token, question_token,
                seen_token, observed_at, updated_at
         FROM session_attention",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                AttentionRow {
                    phase: r.get::<_, String>(2)?,
                    activity_token: r.get::<_, Option<String>>(3)?,
                    question_token: r.get::<_, Option<String>>(4)?,
                    seen_token: r.get::<_, Option<String>>(5)?,
                    observed_at: r.get::<_, f64>(6).unwrap_or(0.0),
                    updated_at: r.get::<_, f64>(7).unwrap_or(0.0),
                },
            ))
        }) {
            att_map.reserve(1024);
            for (rt, sid, row) in rows.flatten() {
                let mut k = String::with_capacity(rt.len() + 1 + sid.len());
                k.push_str(&rt);
                k.push(':');
                k.push_str(&sid);
                att_map.insert(k, row);
            }
        }
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT runtime_id, session_id, viewed_at FROM session_views")
    {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
            ))
        }) {
            for (rt, sid, ts) in iter.flatten() {
                let mut k = String::with_capacity(rt.len() + 1 + sid.len());
                k.push_str(&rt);
                k.push(':');
                k.push_str(&sid);
                view_map.insert(k, ts);
            }
        }
    }
    (att_map, view_map)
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
            },
            ConversationMessage {
                role: "assistant".into(),
                text: "Found a race in `src/auth/refresh-lock.ts`: two tabs call `rotate(session)` simultaneously and invalidate each other's refresh token.\n\n```ts\nexport async function rotateWithLock(id: string) {\n  return refreshLock.run(id, () => rotateWithRetry(id));\n}\n```".into(),
                timestamp: Some("09:43".into()),
                ts_epoch: Some(now - 1140.0),
                tools: Vec::new(),
            },
            ConversationMessage {
                role: "user".into(),
                text: "Add per-session lock with retry backoff".into(),
                timestamp: Some("09:50".into()),
                ts_epoch: Some(now - 720.0),
                tools: Vec::new(),
            },
            ConversationMessage {
                role: "user".into(),
                text: "Check edge case when cookie expires mid-flight".into(),
                timestamp: Some("09:56".into()),
                ts_epoch: Some(now - 360.0),
                tools: Vec::new(),
            },
            ConversationMessage {
                role: "user".into(),
                text: "Run the full auth suite".into(),
                timestamp: Some("10:01".into()),
                ts_epoch: Some(now - 120.0),
                tools: Vec::new(),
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
            },
            ConversationMessage {
                role: "assistant".into(),
                text: "PASS `tests/auth/refresh.test.ts` — 24 passed, 24 total (38 ms).".into(),
                timestamp: Some("10:02".into()),
                ts_epoch: Some(now - 60.0),
                tools: Vec::new(),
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
                    },
                    ConversationMessage {
                        role: "user".into(),
                        text: s.last_user_msg.clone(),
                        timestamp: Some("09:30".into()),
                        ts_epoch: Some(now - 900.0),
                        tools: Vec::new(),
                    },
                    ConversationMessage {
                        role: "assistant".into(),
                        text: s.last_agent_msg.clone(),
                        timestamp: Some("09:34".into()),
                        ts_epoch: Some(now - 660.0),
                        tools: Vec::new(),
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
}
