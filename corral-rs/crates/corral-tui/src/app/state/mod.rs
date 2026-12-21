//! Pure TEA `AppState` and deterministic `update(&mut self, Action) -> Vec<Effect>` reducer.

mod input;
mod modals;
mod panes;
pub mod sidebar;

pub use input::{extract_token_at_col, hit};
pub use modals::filtered_projects;

use crate::app::action::{Action, Effect, SessionConvStamp};
use crate::app::modal::{ActionChoice, Modal, NewSessionModalState, SearchHit, SearchMatchLine};
use crate::core::fuzzy::FuzzyQuery;
use crate::core::i18n::{UiLang, UiLangPref};
use crate::core::theme::{Palette, ThemeMode};
use crate::core::vt::VtScreen;
use crate::infra::data::{
    load_recent_combos, now_epoch, recent_day_bounds, AttentionDot, ConversationMessage,
    PaneViewMode, QuickFilterMode, SessionItem, SplitGroup, ToolCallItem, WorkspaceData,
};
use crate::infra::quotas::{
    demo_quotas_snapshot, is_quotas_available, load_cached_quotas, QuotaFetchResult,
    SubswapSnapshot, SUBSWAP_INSTALL_CMD,
};
use crate::infra::smartlist::{
    is_smartlist_available, load_cached_snapshot, save_cached_snapshot, SmartListSnapshot,
};
use crate::infra::tmux::PaneState;
use crate::infra::updater::UpdateOffer;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use unicode_width::UnicodeWidthChar;

pub const MAX_PANES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseFocus {
    Sidebar,
    FilterInput,
    Pane(usize),
}

#[derive(Clone, Debug)]
pub enum SidebarRow {
    GroupCard {
        group_id: String,
        project_label: String,
        member_count: usize,
        collapsed: bool,
        pinned: bool,
        member_keys: Vec<String>,
        stripe: bool,
    },
    SessionCard {
        session_key: String,
        in_group: Option<String>,
        is_last_member: bool,
        stripe: bool,
        title_match_indices: Vec<usize>,
    },
    Separator {
        label: String,
    },
    OlderStack {
        count: usize,
        expanded: bool,
    },
    SmartSectionHeader {
        section_id: String,
        title: String,
        count: usize,
        collapsed: bool,
        is_staging: bool,
        status_dot: AttentionDot,
    },
    SmartShowMore {
        section_id: String,
        hidden_count: usize,
        expanded: bool,
        status_dot: AttentionDot,
    },
    Divider,
    Spacer,
}

impl SidebarRow {
    pub fn height(&self) -> u16 {
        match self {
            Self::Separator { .. }
            | Self::SmartSectionHeader { .. }
            | Self::SmartShowMore { .. }
            | Self::Divider
            | Self::Spacer => 1,
            Self::GroupCard { .. } | Self::SessionCard { .. } | Self::OlderStack { .. } => 3,
        }
    }

    pub fn is_selectable(&self) -> bool {
        !matches!(self, Self::Separator { .. } | Self::Divider | Self::Spacer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub pane_idx: usize,
    pub start: (u16, u16),
    pub end: (u16, u16),
}

pub fn normalize_selection(a: (u16, u16), b: (u16, u16)) -> (u16, u16, u16, u16) {
    if (a.1, a.0) <= (b.1, b.0) {
        (a.1, a.0, b.1, b.0)
    } else {
        (b.1, b.0, a.1, a.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ChatFocus {
    #[default]
    Composer,
    Transcript,
}

#[derive(Clone, Debug)]
pub enum DraftImage {
    Saving(u64),
    Ready(String),
}

#[derive(Clone, Debug, Default)]
pub struct ChatDraft {
    pub images: Vec<DraftImage>,
    pub text: String,
    pub cursor_byte: usize,
    pub history_idx: Option<usize>,
    pub saved_draft: String,
}

impl ChatDraft {
    pub fn display(&self) -> (std::borrow::Cow<'_, str>, usize) {
        if self.images.is_empty() {
            return (self.text.as_str().into(), self.cursor_byte);
        }
        let mut display = image_labels(self.images.len());
        let cursor = display.len() + self.cursor_byte;
        display.push_str(&self.text);
        (display.into(), cursor)
    }

    fn message(&self) -> String {
        let mut parts = Vec::with_capacity(self.images.len() + 1);
        for image in &self.images {
            let DraftImage::Ready(path) = image else {
                return String::new();
            };
            parts.push(path.as_str());
        }
        if !self.text.trim().is_empty() {
            parts.push(self.text.trim());
        }
        parts.join(" ")
    }

    fn clamp_cursor(&mut self) {
        self.cursor_byte = self.cursor_byte.min(self.text.len());
        while self.cursor_byte > 0 && !self.text.is_char_boundary(self.cursor_byte) {
            self.cursor_byte -= 1;
        }
    }

    pub fn insert_char(&mut self, ch: char) {
        self.clamp_cursor();
        self.text.insert(self.cursor_byte, ch);
        self.cursor_byte += ch.len_utf8();
        self.history_idx = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.clamp_cursor();
        self.text.insert_str(self.cursor_byte, s);
        self.cursor_byte += s.len();
        self.history_idx = None;
    }

    pub fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor_byte == 0 {
            self.images.pop();
            return;
        }
        let prev = self.text[..self.cursor_byte]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.text.drain(prev..self.cursor_byte);
        self.cursor_byte = prev;
        self.history_idx = None;
    }

    pub fn delete(&mut self) {
        self.clamp_cursor();
        if self.cursor_byte >= self.text.len() {
            return;
        }
        let next = self.text[self.cursor_byte..]
            .chars()
            .next()
            .map(|c| self.cursor_byte + c.len_utf8())
            .unwrap_or(self.text.len());
        self.text.drain(self.cursor_byte..next);
        self.history_idx = None;
    }

    pub fn move_left(&mut self) {
        self.clamp_cursor();
        if self.cursor_byte == 0 {
            return;
        }
        self.cursor_byte = self.text[..self.cursor_byte]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    pub fn move_right(&mut self) {
        self.clamp_cursor();
        if self.cursor_byte >= self.text.len() {
            return;
        }
        if let Some(ch) = self.text[self.cursor_byte..].chars().next() {
            self.cursor_byte += ch.len_utf8();
        }
    }

    pub fn move_line_start(&mut self) {
        self.clamp_cursor();
        self.cursor_byte = self.text[..self.cursor_byte]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
    }

    pub fn move_line_end(&mut self) {
        self.clamp_cursor();
        self.cursor_byte = self.text[self.cursor_byte..]
            .find('\n')
            .map(|rel| self.cursor_byte + rel)
            .unwrap_or(self.text.len());
    }

    pub fn kill_to_line_start(&mut self) {
        self.clamp_cursor();
        let start = self.text[..self.cursor_byte]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        if start < self.cursor_byte {
            self.text.drain(start..self.cursor_byte);
            self.cursor_byte = start;
            self.history_idx = None;
        } else if self.cursor_byte > 0 {
            self.text.clear();
            self.cursor_byte = 0;
            self.history_idx = None;
        }
    }

    pub fn kill_to_line_end(&mut self) {
        self.clamp_cursor();
        let end = self.text[self.cursor_byte..]
            .find('\n')
            .map(|rel| self.cursor_byte + rel)
            .unwrap_or(self.text.len());
        if end > self.cursor_byte {
            self.text.drain(self.cursor_byte..end);
            self.history_idx = None;
        }
    }

    pub fn delete_word_back(&mut self) {
        self.clamp_cursor();
        if self.cursor_byte == 0 {
            return;
        }
        let prefix = &self.text[..self.cursor_byte];
        let mut cut = 0usize;
        let mut seen_non_ws = false;
        for (i, ch) in prefix.char_indices().rev() {
            if ch.is_whitespace() {
                if seen_non_ws {
                    cut = i + ch.len_utf8();
                    break;
                }
            } else {
                seen_non_ws = true;
            }
        }
        self.text.drain(cut..self.cursor_byte);
        self.cursor_byte = cut;
        self.history_idx = None;
    }

    pub fn set_text_end(&mut self, text: String) {
        let (images, body) = split_pasted_images(&text);
        self.images = images
            .into_iter()
            .map(|p| DraftImage::Ready(p.into()))
            .collect();
        self.cursor_byte = body.len();
        self.text = body.to_owned();
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.text.clear();
        self.cursor_byte = 0;
        self.history_idx = None;
        self.saved_draft.clear();
    }
}

#[derive(Clone, Debug)]
pub struct ChatToolGroup {
    pub tools: Vec<ToolCallItem>,
    pub line_start: usize,
    pub line_end: usize,
}

pub const HOST_SIZE_HEAL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
pub const HOST_SIZE_HEAL_MAX: u8 = 3;
pub const HOST_SIZE_HEAL_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(10);

/// Bounded background host-size reconciliation state for one live pane.
#[derive(Clone, Debug, Default)]
pub struct PaneSizeHeal {
    layout: Option<(u16, u16)>,
    target: Option<(u16, u16)>,
    attempts: u8,
    last_at: Option<std::time::Instant>,
}

impl PaneSizeHeal {
    pub fn on_snapshot(
        &mut self,
        expected: (u16, u16),
        actual: (u16, u16),
        now: std::time::Instant,
    ) -> bool {
        if self.layout != Some(expected) {
            self.layout = Some(expected);
            self.target = None;
            self.attempts = 0;
            self.last_at = None;
        }
        if actual == expected {
            self.target = None;
            self.attempts = 0;
            self.last_at = None;
            return false;
        }
        if self.target != Some(actual) {
            self.target = Some(actual);
            self.attempts = 0;
            self.last_at = None;
        }
        if self.attempts >= HOST_SIZE_HEAL_MAX {
            let cooled = self
                .last_at
                .is_some_and(|t| now.saturating_duration_since(t) >= HOST_SIZE_HEAL_COOLDOWN);
            if !cooled {
                return false;
            }
            self.attempts = 0;
        }
        if self
            .last_at
            .is_some_and(|t| now.saturating_duration_since(t) < HOST_SIZE_HEAL_INTERVAL)
        {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.last_at = Some(now);
        true
    }
}

#[derive(Clone, Debug)]
pub struct OpenPane {
    pub session_key: String,
    pub tmux_name: Option<String>,
    pub view_mode: PaneViewMode,
    pub chat_focus: ChatFocus,
    pub chat_selected_tool_group: Option<usize>,
    pub chat_tool_groups: Vec<ChatToolGroup>,
    pub chat_sending: bool,
    pub chat_optimistic_msgs: Vec<ConversationMessage>,
    pub chat_streaming_text: String,
    pub chat_stream_anchor_prompt: Option<String>,
    pub chat_stream_base_assistant_count: usize,
    pub chat_working_status: Option<String>,
    pub question_panel: crate::app::question::QuestionPanelState,
    pub vt: VtScreen,
    pub synced_size: Option<(u16, u16)>,
    pub size_heal: PaneSizeHeal,
    pub rendered_plain_lines: Vec<String>,
    pub pane_state: PaneState,
    pub history_offset: usize,
    pub last_snapshot_gen: u64,
    pub detail_offset: usize,
    pub detail_stick_bottom: bool,
    pub preview_prompt_anchors: Vec<usize>,
    pub preview_total_lines: usize,
    pub preview_cache_width: usize,
    pub preview_cache_msg_count: usize,
    pub preview_cache_gen: u64,
    pub preview_cache_dark: bool,
    pub chat_cache_show_activity: bool,
    pub chat_cache_selected_tool: Option<usize>,
    pub chat_cache_optimistic_count: usize,
    pub chat_cache_streaming_hash: u64,
    pub preview_cached_lines: Vec<ratatui::text::Line<'static>>,
    pub hud_expanded: bool,
    pub hud_scroll: usize,
    pub hud_locating: Option<(usize, std::time::Instant)>,
    pub hud_locate_error: Option<(usize, String, std::time::Instant)>,
    pub prompt_cancel: Option<Arc<AtomicBool>>,
    pub live_content_ready: bool,
    pub pending_launch: bool,
    pub pending_runtime: Option<String>,
    pub startup_failure: Option<(Option<i32>, Vec<String>)>,
    pub restarting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarSectionAnchor {
    pub label: String,
    pub count: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub first_row_idx: usize,
    pub status_dot: AttentionDot,
    pub collapsed: bool,
}

/// Brief row-level transition for session-list reorder/add/remove.
pub const SIDEBAR_ANIM_DURATION: std::time::Duration = std::time::Duration::from_millis(180);
/// Redraw cadence while a sidebar transition is actually playing.
pub const SIDEBAR_ANIM_TICK: std::time::Duration = std::time::Duration::from_millis(16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarRowMotionKind {
    Stable,
    Moved,
    Entering,
}

#[derive(Clone, Debug)]
pub struct SidebarRowMotion {
    /// Visual top line relative to the list viewport when the transition started.
    pub from_visual: f64,
    pub to_visual: f64,
    pub kind: SidebarRowMotionKind,
}

#[derive(Clone, Debug)]
pub struct SidebarExitMotion {
    pub key: String,
    pub row: SidebarRow,
    /// Visual top line relative to the list viewport when the transition started.
    pub from_visual: f64,
    pub height: u16,
}

#[derive(Clone, Debug)]
pub struct SidebarAnimation {
    pub started_at: std::time::Instant,
    pub duration: std::time::Duration,
    /// Scroll offset after the rebuild; used to keep transitions content-anchored if the user scrolls.
    pub base_scroll: usize,
    pub rows: HashMap<String, SidebarRowMotion>,
    pub exits: Vec<SidebarExitMotion>,
}

impl SidebarAnimation {
    pub fn raw_progress_at(&self, now: std::time::Instant) -> f64 {
        if self.duration.is_zero() {
            return 1.0;
        }
        (now.saturating_duration_since(self.started_at).as_secs_f64() / self.duration.as_secs_f64())
            .clamp(0.0, 1.0)
    }

    pub fn eased_progress_at(&self, now: std::time::Instant) -> f64 {
        sidebar_ease_out_cubic(self.raw_progress_at(now))
    }
}

pub fn sidebar_ease_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    1.0 - inv * inv * inv
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FooterAction {
    NewSession,
    Search,
    Pin,
    Actions,
    Settings,
    Quotas,
    Quit,
    ModalKey(KeyEvent),
}

/// Shared geometry for a rendered Chat scrollbar. `lane` is the one-column
/// track at the right edge of the centered chat text column; `hot_lane` also
/// includes the second outward column when at least two free columns exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatScrollbarHit {
    pub pane_idx: usize,
    pub lane: Rect,
    pub hot_lane: Rect,
    pub thumb_top: u16,
    pub thumb_len: u16,
    pub max_scroll: usize,
    pub view_h: usize,
}

/// Active mouse drag on a Chat scrollbar thumb, anchored at the grab offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatScrollbarDrag {
    pub pane_idx: usize,
    pub grab_offset: u16,
    pub lane_y: u16,
    pub track_h: u16,
    pub view_h: usize,
    pub max_scroll: usize,
    pub thumb_len: u16,
}

/// Matches `ratatui-widgets` 0.3.2 `Scrollbar::part_lengths` for a vertical
/// scrollbar with arrows disabled and `viewport_content_length` set.
pub fn chat_scrollbar_thumb_bounds(
    track_len: usize,
    view_h: usize,
    max_scroll: usize,
    offset: usize,
) -> (usize, usize) {
    if track_len == 0 {
        return (0, 0);
    }
    let content_length = max_scroll.saturating_add(1);
    let max_position = content_length.saturating_sub(1);
    let position = offset.min(max_position);
    let viewport_length = if view_h != 0 { view_h } else { track_len };
    let max_viewport_position = max_position.saturating_add(viewport_length);
    if max_viewport_position == 0 {
        return (0, track_len);
    }
    let rounding_divide =
        |numerator: usize, denominator: usize| (numerator + denominator / 2) / denominator;
    let thumb_len = rounding_divide(
        viewport_length.saturating_mul(track_len),
        max_viewport_position,
    )
    .clamp(1, track_len);
    let thumb_start = rounding_divide(position.saturating_mul(track_len), max_viewport_position)
        .clamp(0, track_len.saturating_sub(thumb_len));
    (thumb_start, thumb_len)
}

/// Inverse of the rendered thumb geometry: finds the offset whose rendered
/// thumb top is closest to `thumb_top`, preserving both endpoints exactly.
pub fn chat_scrollbar_offset_for_thumb_top(
    thumb_top: usize,
    track_len: usize,
    view_h: usize,
    max_scroll: usize,
) -> usize {
    if max_scroll == 0 {
        return 0;
    }
    let (_, thumb_len) = chat_scrollbar_thumb_bounds(track_len, view_h, max_scroll, 0);
    let max_top = track_len.saturating_sub(thumb_len);
    if max_top == 0 {
        return 0;
    }
    let target = thumb_top.min(max_top);
    if target == 0 {
        return 0;
    }
    if target >= max_top {
        return max_scroll;
    }
    let mut lo = 0usize;
    let mut hi = max_scroll;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (start, _) = chat_scrollbar_thumb_bounds(track_len, view_h, max_scroll, mid);
        if start < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let after = lo;
    let before = after.saturating_sub(1);
    let (start_after, _) = chat_scrollbar_thumb_bounds(track_len, view_h, max_scroll, after);
    let (start_before, _) = chat_scrollbar_thumb_bounds(track_len, view_h, max_scroll, before);
    if start_after.saturating_sub(target) < target.saturating_sub(start_before) {
        after
    } else {
        before
    }
}

#[derive(Clone, Debug, Default)]
pub struct HitRegions {
    pub sidebar_rect: Rect,
    pub new_session_rect: Rect,
    pub resizer_rect: Rect,
    pub filter_input_rect: Rect,
    pub agent_chip_rect: Rect,
    pub agent_clear_rect: Rect,
    pub project_chip_rect: Rect,
    pub project_clear_rect: Rect,
    pub focus_chip_rect: Rect,
    pub smart_banner_rect: Rect,
    pub sidebar_toggle_rect: Rect,
    pub topbar_runtime_rects: Vec<(Rect, String)>,
    pub list_rect: Rect,
    pub list_row_rects: Vec<(Rect, usize)>,
    pub sticky_anchor_rects: Vec<(Rect, usize, usize)>,
    pub pane_rects: Vec<Rect>,
    pub pane_close_rects: Vec<(Rect, usize)>,
    pub pane_mode_toggle_rects: Vec<(Rect, usize, PaneViewMode)>,
    pub preview_resume_rects: Vec<(Rect, usize)>,
    pub chat_composer_rects: Vec<(Rect, usize)>,
    pub chat_stop_rects: Vec<(Rect, usize)>,
    pub chat_latest_rects: Vec<(Rect, usize)>,
    pub chat_tool_capsule_rects: Vec<(Rect, usize, usize)>,
    pub chat_question_card_rects: Vec<(Rect, usize)>,
    pub chat_question_header_rects: Vec<(Rect, usize)>,
    pub chat_question_step_rects: Vec<(Rect, usize, usize)>,
    pub chat_question_option_rects: Vec<(Rect, usize, String)>,
    pub chat_question_custom_rects: Vec<(Rect, usize)>,
    pub chat_question_submit_rects: Vec<(Rect, usize)>,
    pub chat_scrollbar_hits: Vec<ChatScrollbarHit>,
    pub chat_completion_popup: Option<(Rect, usize)>,
    pub ns_columns: [Rect; 2],
    pub chat_completion_rects: Vec<(Rect, usize, usize)>,
    pub pane_model_rects: Vec<(Rect, usize)>,
    pub chat_composer_cursor: Option<(u16, u16)>,
    pub tool_modal_back_rect: Rect,
    pub hud_rects: Vec<(Rect, usize)>,
    pub hud_prompt_rects: Vec<(Rect, usize, usize)>,
    pub hud_latest_rects: Vec<(Rect, usize)>,
    pub modal_rect: Rect,
    pub modal_cursor: Option<(u16, u16)>,
    pub modal_item_rects: Vec<(Rect, usize)>,
    pub model_effort_rects: Vec<(Rect, usize)>,
    pub ns_qs_rects: Vec<(Rect, usize)>,
    pub ns_proj_rects: Vec<(Rect, usize)>,
    pub ns_rt_rects: Vec<(Rect, usize)>,
    pub ns_open_folder_rect: Rect,
    pub ns_dir_tree_rects: Vec<(Rect, usize)>,
    pub update_toast_rect: Rect,
    pub update_toast_close_rect: Rect,
    pub update_panel_primary_rect: Rect,
    pub update_panel_secondary_rect: Rect,
    pub footer_item_rects: Vec<(Rect, FooterAction)>,
    pub footer_brand_rect: Rect,
}

pub struct AppState {
    pub data: WorkspaceData,
    pub palette: Palette,
    pub base_focus: BaseFocus,
    pub modals: Vec<Modal>,
    pub sidebar_visible: bool,
    pub sidebar_width: u16,
    pub hovering_resizer: bool,
    pub hovering_chat_scrollbar: Option<usize>,
    pub dragging_resizer: bool,
    pub drag_start_x: u16,
    pub drag_start_width: u16,
    pub drag_moved: bool,
    pub last_resizer_click: Option<std::time::Instant>,
    pub read_only: bool,
    pub is_demo: bool,
    pub window_focused: bool,
    pub dirty: bool,
    pub installed_runtimes: HashMap<String, bool>,
    pub tombstones: HashSet<String>,

    // Filters
    pub filter_query: String,
    pub runtime_filters: HashSet<String>,
    pub project_filters: HashSet<String>,
    pub quick_filter: QuickFilterMode,
    pub older_expanded: bool,
    pub visible_session_count: usize,
    pub extra_search_sessions: HashMap<String, SessionItem>,
    pub extra_search_order: Vec<String>,

    // Smart Session List (`smartlist` official plugin)
    pub smart_available: bool,
    pub smart_enabled: bool,
    pub smart_loading: bool,
    pub smart_refreshing: bool,
    pub smart_snapshot: Option<SmartListSnapshot>,
    pub smart_cache_enabled: bool,
    pub smart_fallback_sessions: HashMap<String, SessionItem>,
    pub smart_section_collapsed: HashMap<String, bool>,
    pub smart_expanded_full_groups: HashSet<String>,
    /// First-seen `(section_id, initial_last_active_at)` order so live mtime ticks never jump groups.
    pub smart_group_order: Vec<(String, f64)>,
    /// First-seen `(session_key, initial_mtime)` order so live mtime ticks never jump members within a group.
    pub smart_member_order: Vec<(String, f64)>,
    /// Recently created canonical/provisional session keys guaranteed visible & auto-expanded in Smart mode.
    pub recent_created_keys: HashSet<String>,
    /// First-seen `(session_key, initial_mtime)` order for normal chronological mode (restores legacy Python stability).
    pub stable_session_order: Vec<(String, f64)>,

    // Subswap Account Quotas (`subswap` official plugin)
    pub quotas_available: bool,
    pub quotas_snapshot: Option<SubswapSnapshot>,
    pub quotas_loading: bool,
    pub quotas_refreshing: bool,
    pub quotas_error: Option<(String, String)>,
    pub quotas_max_scroll: usize,

    // Sidebar
    pub rows: Vec<SidebarRow>,
    /// Prefix sum of row heights (length `rows.len() + 1`) for O(log N) scroll & selection lookup.
    pub row_line_offsets: Vec<usize>,
    /// Section boundaries (`Pinned`, `Today`, `Yesterday`, Mon-Sun weekdays, `Older`) for bidirectional sticky docks.
    pub section_anchors: Vec<SidebarSectionAnchor>,
    /// Cached distinct projects `(disambiguated_label, canonical_cwd)` in recency order.
    pub cached_projects: Vec<(String, String)>,
    pub selected_row: usize,
    pub list_scroll_lines: usize,
    pub scroll_to_selected: bool,
    pub sidebar_animation: Option<SidebarAnimation>,
    /// Transitions start only after the first real sidebar frame has been presented.
    pub sidebar_animations_primed: bool,
    /// One-shot suppression for first load / mode switches.
    pub suppress_sidebar_animation_next: bool,
    pub multi_selected: Vec<String>,

    // Right split panes & cell-accurate selection
    pub panes: Vec<OpenPane>,
    pub active_pane_idx: usize,
    pub selection: Option<TextSelection>,
    pub mouse_down_in_pane: Option<(usize, u16, u16)>,
    pub dragging_chat_scrollbar: Option<ChatScrollbarDrag>,
    #[allow(dead_code)]
    pub last_pane_activate: Option<std::time::Instant>,
    pub default_pane_mode: PaneViewMode,
    pub show_agent_activity: bool,
    pub session_view_modes: HashMap<String, PaneViewMode>,
    pub chat_drafts: HashMap<String, ChatDraft>,
    pub chat_fast_poll_until: Option<std::time::Instant>,
    pub session_models: HashMap<String, crate::app::chat_features::SessionModelInfo>,
    pub pending_session_models: HashSet<String>,
    pub model_reads: HashMap<String, std::time::Instant>,
    pub composer_completion: Option<crate::app::chat_features::ComposerCompletionState>,
    pub composer_completion_dismissed: Option<String>,
    pub hud_overrides: HashMap<String, bool>,
    pub pending_release_views: Vec<String>,
    pub pending_kill_shells: Vec<String>,
    pub pending_mark_read: Vec<(String, String)>,
    pub pending_sync_split_group: bool,
    pub pending_remove_from_group: Vec<String>,
    pub pending_focus_meta: Option<(String, String)>,
    pub cold_scan_triggered: bool,
    pub startup_layout_restored: bool,
    pub direct_launch_pending: bool,
    pub lang_pref: UiLangPref,
    pub lang: UiLang,
    pub update_offer: Option<UpdateOffer>,
    pub update_dismissed: bool,
    pub update_panel: Option<super::updates::UpdatePanel>,
    pub update_panel_visible: bool,

    // Cached conversations & derived render caches
    pub conversations: HashMap<String, Vec<ConversationMessage>>,
    /// Per-session metadata stamp captured when `conversations[key]` was last loaded.
    pub conv_stamps: HashMap<String, SessionConvStamp>,
    /// Per-session backing-file fingerprint captured when `conversations[key]` was last loaded.
    pub conv_file_fps: HashMap<String, u64>,
    /// Monotonic reload counter per session so static previews invalidate even if `msgs.len()` is unchanged.
    pub conv_generations: HashMap<String, u64>,
    pub pending_convs: HashSet<String>,
    /// Cached non-injected user prompt message indices per `(session_key -> (msg_count, indices))`.
    pub hud_prompt_cache: HashMap<String, (usize, Vec<usize>)>,
    /// Tracks last `(session_key, offset, height, total_lines)` materialized into `rendered_plain_lines`.
    pub preview_plain_stamp: HashMap<usize, (String, usize, usize, usize)>,

    // Telemetry & layout hits
    pub last_frame_us: u128,
    pub startup_ms: f64,
    pub status_toast: Option<String>,
    pub hits: HitRegions,
    pub demo_ansi: Option<String>,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        data: WorkspaceData,
        palette: Palette,
        conversations: HashMap<String, Vec<ConversationMessage>>,
        demo_ansi: Option<String>,
        startup_ms: f64,
        installed_runtimes: HashMap<String, bool>,
        read_only: bool,
        is_demo: bool,
    ) -> Self {
        let sidebar_width = data.sidebar_width.clamp(28, 72);
        let sidebar_visible = data.sidebar_visible;
        let lang_pref = data.ui_lang_pref;
        let lang = UiLang::resolve_startup(lang_pref);
        let default_pane_mode = data.default_pane_mode;
        let show_agent_activity = data.show_agent_activity;
        let smart_available = !is_demo && is_smartlist_available();
        let smart_enabled = smart_available && data.smart_list_enabled;
        let quotas_available = !is_demo && is_quotas_available();
        let mut conv_stamps = HashMap::with_capacity(conversations.len());
        for k in conversations.keys() {
            if let Some(s) = data.sessions.get(k) {
                conv_stamps.insert(k.clone(), SessionConvStamp::from_session(s));
            }
        }
        let mut app = Self {
            data,
            palette,
            base_focus: BaseFocus::Sidebar,
            modals: Vec::new(),
            sidebar_visible,
            sidebar_width,
            hovering_resizer: false,
            hovering_chat_scrollbar: None,
            dragging_resizer: false,
            drag_start_x: 0,
            drag_start_width: sidebar_width,
            drag_moved: false,
            last_resizer_click: None,
            read_only,
            is_demo,
            window_focused: true,
            dirty: true,
            installed_runtimes,
            tombstones: HashSet::new(),
            filter_query: String::new(),
            runtime_filters: HashSet::new(),
            project_filters: HashSet::new(),
            quick_filter: QuickFilterMode::Off,
            older_expanded: false,
            visible_session_count: 0,
            extra_search_sessions: HashMap::new(),
            extra_search_order: Vec::new(),
            smart_available,
            smart_enabled,
            smart_loading: false,
            smart_refreshing: false,
            smart_snapshot: None,
            smart_cache_enabled: false,
            smart_fallback_sessions: HashMap::new(),
            smart_section_collapsed: HashMap::new(),
            smart_expanded_full_groups: HashSet::new(),
            smart_group_order: Vec::new(),
            smart_member_order: Vec::new(),
            recent_created_keys: HashSet::new(),
            stable_session_order: Vec::new(),
            quotas_available,
            quotas_snapshot: None,
            quotas_loading: false,
            quotas_refreshing: false,
            quotas_error: None,
            quotas_max_scroll: 0,
            rows: Vec::new(),
            row_line_offsets: vec![0],
            section_anchors: Vec::new(),
            cached_projects: Vec::new(),
            selected_row: 0,
            list_scroll_lines: 0,
            scroll_to_selected: true,
            sidebar_animation: None,
            sidebar_animations_primed: false,
            suppress_sidebar_animation_next: false,
            multi_selected: Vec::new(),
            panes: Vec::new(),
            active_pane_idx: 0,
            selection: None,
            mouse_down_in_pane: None,
            dragging_chat_scrollbar: None,
            last_pane_activate: None,
            default_pane_mode,
            show_agent_activity,
            session_view_modes: HashMap::new(),
            chat_drafts: HashMap::new(),
            chat_fast_poll_until: None,
            session_models: HashMap::new(),
            pending_session_models: HashSet::new(),
            model_reads: HashMap::new(),
            composer_completion: None,
            composer_completion_dismissed: None,
            hud_overrides: HashMap::new(),
            pending_release_views: Vec::new(),
            pending_kill_shells: Vec::new(),
            pending_mark_read: Vec::new(),
            pending_sync_split_group: false,
            pending_remove_from_group: Vec::new(),
            pending_focus_meta: None,
            cold_scan_triggered: false,
            startup_layout_restored: false,
            direct_launch_pending: false,
            lang_pref,
            lang,
            update_offer: None,
            update_dismissed: false,
            update_panel: None,
            update_panel_visible: false,
            conversations,
            conv_stamps,
            conv_file_fps: HashMap::new(),
            conv_generations: HashMap::new(),
            pending_convs: HashSet::new(),
            hud_prompt_cache: HashMap::new(),
            preview_plain_stamp: HashMap::new(),
            last_frame_us: 0,
            startup_ms,
            status_toast: None,
            hits: HitRegions::default(),
            demo_ansi,
        };
        if app.is_demo {
            let keys_rts: Vec<(String, String)> = app
                .data
                .sessions
                .iter()
                .map(|(k, s)| (k.clone(), s.runtime.clone()))
                .collect();
            for (k, rt) in keys_rts {
                app.session_models
                    .insert(k, crate::app::chat_features::demo_model_for_runtime(&rt));
            }
        }
        app.sync_stable_session_order();
        app.refresh_cached_projects();
        app.rebuild_rows(None);
        if !app.try_restore_startup_layout() {
            if let Some(first_key) = app.selected_session_key() {
                app.open_single_pane(&first_key, false);
            }
        } else {
            app.startup_layout_restored = true;
        }
        app
    }

    pub fn top_modal(&self) -> Option<&Modal> {
        self.modals.last()
    }

    pub fn push_modal(&mut self, modal: Modal) {
        self.modals.push(modal);
        self.dirty = true;
    }

    pub fn pop_modal(&mut self) {
        self.modals.pop();
        self.dirty = true;
    }

    /// Collects initial effects needed right after startup (missing conversations + cold scan + live snapshots).
    pub fn initial_effects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if !self.is_demo && !self.cold_scan_triggered {
            self.cold_scan_triggered = true;
            effects.push(Effect::ColdScanWorkspace);
        }
        if !self.is_demo && self.smart_available && self.smart_enabled {
            self.smart_loading = true;
            effects.push(Effect::ActivateSmartList);
        }
        self.collect_missing_pane_effects(&mut effects);
        effects
    }

    /// Enables SWR disk caching for Smart List snapshots and hydrates immediately on startup.
    pub fn enable_smart_disk_cache(&mut self) {
        if self.is_demo {
            return;
        }
        self.smart_cache_enabled = true;
        if self.smart_enabled && self.smart_snapshot.is_none() {
            if let Some(cached) = load_cached_snapshot() {
                self.smart_snapshot = Some(cached);
                self.rebuild_rows_without_animation(None);
                self.dirty = true;
            }
        }
    }

    pub fn is_smart_mode_active(&self) -> bool {
        self.smart_available && self.smart_enabled && self.filter_query.trim().is_empty()
    }

    pub fn toggle_smart_mode(&mut self, effects: &mut Vec<Effect>) {
        if !self.smart_available {
            return;
        }
        self.smart_enabled = !self.smart_enabled;
        if self.smart_enabled {
            self.quick_filter = QuickFilterMode::Off;
            if self.smart_snapshot.is_none() {
                self.smart_loading = true;
            }
            effects.push(Effect::ActivateSmartList);
        } else {
            self.smart_loading = false;
            self.smart_refreshing = false;
            self.smart_group_order.clear();
            self.smart_member_order.clear();
            effects.push(Effect::DeactivateSmartList);
        }
        if !self.read_only && !self.is_demo {
            effects.push(Effect::SetSmartListEnabled(self.smart_enabled));
        }
        self.list_scroll_lines = 0;
        self.scroll_to_selected = true;
        self.rebuild_rows_without_animation(None);
        self.dirty = true;
    }

    pub fn trigger_smart_refresh(&mut self, force: bool, effects: &mut Vec<Effect>) {
        if !self.smart_available || !self.smart_enabled {
            return;
        }
        if force {
            self.smart_group_order.clear();
            self.smart_member_order.clear();
        }
        self.smart_refreshing = true;
        effects.push(Effect::RefreshSmartList { force });
        self.dirty = true;
    }

    /// Migrates a provisional session key to its canonical key in place across all stable order tables.
    pub fn migrate_stable_order_key(&mut self, old_key: &str, new_key: &str) {
        corral_core::smartlist::migrate_order_key(&mut self.stable_session_order, old_key, new_key);
        corral_core::smartlist::migrate_order_key(&mut self.smart_member_order, old_key, new_key);
    }

    pub fn clear_recent_created_in_section(&mut self, section_id: &str) {
        if self.recent_created_keys.is_empty() {
            return;
        }
        if let Some(ref snap) = self.smart_snapshot {
            let group_id = section_id.strip_prefix("smart.group.");
            let members: Option<&[crate::infra::smartlist::SmartListMember]> =
                if let Some(gid) = group_id {
                    snap.groups
                        .iter()
                        .find(|g| g.id == gid)
                        .map(|g| g.sessions.as_slice())
                } else if section_id == "smart.fallback" {
                    Some(snap.fallback_recent.as_slice())
                } else if section_id == "smart.pinned_active" {
                    Some(snap.pinned_active.as_slice())
                } else {
                    None
                };
            if let Some(list) = members {
                for m in list {
                    self.recent_created_keys.remove(&m.key);
                }
            }
        }
    }

    /// Preserves first-seen positions across background reloads in normal chronological mode,
    /// inserting genuinely new sessions at their initial recency slot (matching legacy Python SessionStore._order).
    pub fn sync_stable_session_order(&mut self) {
        if self.stable_session_order.is_empty() {
            for key in &self.data.order {
                if let Some(s) = self.data.sessions.get(key) {
                    if s.runtime != "shell" && !self.tombstones.contains(key) {
                        self.stable_session_order.push((key.clone(), s.mtime));
                    }
                }
            }
            return;
        }
        // Keep existing keys that still exist (never reshuffle on mtime ticks).
        self.stable_session_order.retain(|(k, _)| {
            !self.tombstones.contains(k)
                && self
                    .data
                    .sessions
                    .get(k)
                    .is_some_and(|s| s.runtime != "shell")
        });
        let known: HashSet<String> = self
            .stable_session_order
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        let mut newcomers: Vec<(String, f64)> = Vec::new();
        for key in &self.data.order {
            if known.contains(key) || self.tombstones.contains(key) {
                continue;
            }
            if let Some(s) = self.data.sessions.get(key) {
                if s.runtime != "shell" {
                    newcomers.push((key.clone(), s.mtime));
                }
            }
        }
        newcomers.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (key, mtime) in newcomers {
            let pos = self
                .stable_session_order
                .iter()
                .position(|(_, t)| *t < mtime)
                .unwrap_or(self.stable_session_order.len());
            self.stable_session_order.insert(pos, (key, mtime));
        }
        self.data.order = self
            .stable_session_order
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
    }

    /// Pure TEA state transition: consumes an `Action` and returns side-effect `Effect`s.
    pub fn update(&mut self, action: Action) -> Vec<Effect> {
        let mut effects = Vec::new();
        match action {
            Action::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.dirty = true;
                self.handle_key(key, &mut effects);
                self.collect_missing_pane_effects(&mut effects);
            }
            Action::Mouse(mouse) => {
                let changed = self.handle_mouse(mouse, &mut effects);
                if changed {
                    self.dirty = true;
                    self.collect_missing_pane_effects(&mut effects);
                }
            }
            Action::ChatImageSaved { key, id, result } => {
                if let Some(draft) = self.chat_drafts.get_mut(&key) {
                    if let Some(index) = draft
                        .images
                        .iter()
                        .position(|img| matches!(img, DraftImage::Saving(n) if *n == id))
                    {
                        match result {
                            Ok(path) => draft.images[index] = DraftImage::Ready(path),
                            Err(error) => {
                                draft.images.remove(index);
                                self.status_toast = Some(format!("Image paste failed: {error}"));
                            }
                        }
                        self.dirty = true;
                    }
                }
            }
            Action::Paste(text) => {
                self.dirty = true;
                match parse_pasted_image_sentinel(&text) {
                    PastedImageSentinel::Valid(image_bytes) => {
                        if let BaseFocus::Pane(idx) = self.base_focus {
                            if !self.modals.is_empty() {
                                return effects;
                            }
                            if self.panes.get(idx).is_some_and(OpenPane::is_chat_view) {
                                if self.is_pane_external_readonly(idx) {
                                    self.status_toast =
                                        Some(self.lang.chat_external_readonly_hint().into());
                                    return effects;
                                }
                                let key = self.panes[idx].session_key.clone();
                                if let Some(session) = self.lookup_session(&key) {
                                    use std::sync::atomic::{AtomicU64, Ordering};
                                    static NEXT_PASTE: AtomicU64 = AtomicU64::new(1);
                                    let id = NEXT_PASTE.fetch_add(1, Ordering::Relaxed);
                                    let cwd = session.cwd.clone();
                                    let draft = self.chat_drafts.entry(key.clone()).or_default();
                                    draft.history_idx = None;
                                    draft.images.push(DraftImage::Saving(id));
                                    self.composer_completion = None;
                                    effects.push(Effect::SaveChatImage {
                                        id,
                                        cwd,
                                        key,
                                        image_bytes,
                                    });
                                    self.panes[idx].chat_focus = ChatFocus::Composer;
                                }
                            } else if let Some(name) =
                                self.panes.get(idx).and_then(|p| p.tmux_name.clone())
                            {
                                if name != "__demo_live__" {
                                    effects.push(Effect::ForwardPastedImage {
                                        tmux_name: name,
                                        image_bytes,
                                    });
                                }
                            }
                        }
                    }
                    PastedImageSentinel::Invalid => {
                        self.status_toast = Some("Unsupported or oversized pasted image".into());
                    }
                    PastedImageSentinel::NotImage => {
                        if let Some(Modal::Search { query, .. }) = self.modals.last_mut() {
                            query.push_str(&text);
                            self.refresh_search_modal(&mut effects);
                        } else if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                            if ns.custom_dir_mode {
                                ns.custom_dir_input.push_str(text.trim());
                                ns.custom_dir_error = None;
                            } else {
                                ns.project_filter.push_str(text.trim());
                                ns.project_cursor = 0;
                            }
                        } else if let BaseFocus::Pane(idx) = self.base_focus {
                            let is_chat = self.panes.get(idx).is_some_and(OpenPane::is_chat_view);
                            if is_chat
                                && self.panes.get(idx).is_some_and(|p| {
                                    p.question_panel.is_active()
                                        && !p.question_panel.collapsed
                                        && p.question_panel.editing_custom
                                })
                            {
                                if let Some(p) = self.panes.get_mut(idx) {
                                    p.question_panel.insert_custom_str(&text);
                                }
                                return effects;
                            }
                            if is_chat && !self.is_pane_external_readonly(idx) {
                                if let Some(p) = self.panes.get_mut(idx) {
                                    let sk = p.session_key.clone();
                                    p.chat_focus = ChatFocus::Composer;
                                    let draft = self.chat_drafts.entry(sk).or_default();
                                    let (images, body) = split_pasted_images(&text);
                                    draft.history_idx = None;
                                    draft.images.extend(
                                        images.into_iter().map(|p| DraftImage::Ready(p.into())),
                                    );
                                    self.composer_completion = None;
                                    draft.insert_str(body);
                                }
                            } else if let Some(name) = self
                                .panes
                                .get(idx)
                                .filter(|p| p.is_terminal_view())
                                .and_then(|p| p.tmux_name.clone())
                            {
                                if name != "__demo_live__" {
                                    effects.push(Effect::ForwardPaste {
                                        tmux_name: name,
                                        text,
                                    });
                                }
                            }
                        } else if self.base_focus == BaseFocus::FilterInput {
                            self.filter_query.push_str(&text);
                            self.refresh_cached_projects();
                            self.rebuild_rows(None);
                            self.queue_sidebar_catalog_search(&mut effects);
                        }
                    }
                }
            }
            Action::Resize => {
                // Layout geometry changes invalidate hover/drag anchors; clear them so
                // a resized scrollbar never renders expanded from stale coordinates.
                self.hovering_chat_scrollbar = None;
                self.dragging_chat_scrollbar = None;
                // Defer tmux resize + capture until 90ms debounce completes in main loop
                self.dirty = true;
            }
            Action::FocusChanged(focused) => {
                self.window_focused = focused;
                if focused && !self.is_demo {
                    self.invalidate_pane_sizes();
                    self.dirty = true;
                    effects.push(Effect::CheckWorkspaceChanged);
                    self.flush_visible_read_acks();
                    self.collect_missing_pane_effects(&mut effects);
                    self.refresh_open_chat_models(&mut effects);
                }
            }
            Action::ConversationLoaded {
                key,
                messages,
                stamp,
                file_fp,
            } => {
                self.pending_convs.remove(&key);
                self.conv_stamps.insert(key.clone(), stamp);
                if file_fp != 0 {
                    self.conv_file_fps.insert(key.clone(), file_fp);
                }
                let should_replace = !messages.is_empty() || !self.conversations.contains_key(&key);
                if should_replace {
                    let prev_asst_count = self.conversations.get(&key).map_or(0, |ms| {
                        ms.iter()
                            .filter(|m| m.role != "user" && !m.text.trim().is_empty())
                            .count()
                    });
                    let previous_users = self
                        .conversations
                        .get(&key)
                        .map_or(0, |ms| ms.iter().filter(|m| m.role == "user").count());
                    let asst_count = messages
                        .iter()
                        .filter(|m| m.role != "user" && !m.text.trim().is_empty())
                        .count();
                    let last_asst = crate::app::chat_stream::current_reply(&messages);
                    let last_is_asst = messages
                        .last()
                        .is_some_and(|m| m.role != "user" && !m.text.trim().is_empty());
                    let mut turn_reconciled = false;
                    for p in &mut self.panes {
                        if p.session_key == key {
                            if !p.chat_optimistic_msgs.is_empty() {
                                // Consume each new echo exactly once, even for repeated prompts.
                                for user in messages
                                    .iter()
                                    .filter(|m| m.role == "user")
                                    .skip(previous_users)
                                {
                                    if let Some(i) = p
                                        .chat_optimistic_msgs
                                        .iter()
                                        .position(|opt| opt.text.trim() == user.text.trim())
                                    {
                                        p.chat_optimistic_msgs.remove(i);
                                    }
                                }
                            }
                            let text_matched = p.chat_optimistic_msgs.is_empty()
                                && !p.chat_streaming_text.is_empty()
                                && last_asst.is_some_and(|la| {
                                    crate::app::chat_stream::is_already_persisted(
                                        &p.chat_streaming_text,
                                        la,
                                    )
                                });
                            let count_advanced =
                                asst_count > p.chat_stream_base_assistant_count && last_is_asst;
                            let newly_persisted_reply =
                                asst_count > prev_asst_count && last_is_asst;
                            let has_active_stream_state = !p.chat_streaming_text.is_empty()
                                || p.chat_stream_anchor_prompt.is_some()
                                || p.chat_working_status.is_some()
                                || p.chat_sending;
                            if (has_active_stream_state && (count_advanced || text_matched))
                                || newly_persisted_reply
                            {
                                p.chat_streaming_text.clear();
                                p.chat_stream_anchor_prompt = None;
                                p.chat_sending = false;
                                p.chat_working_status = None;
                                p.chat_stream_base_assistant_count = asst_count;
                                turn_reconciled = true;
                            }
                        }
                    }
                    if turn_reconciled && last_is_asst {
                        if let Some(s) = self.data.sessions.get_mut(&key) {
                            if s.dot == AttentionDot::Working {
                                s.dot = AttentionDot::None;
                            }
                        }
                    }
                    self.hud_prompt_cache.remove(&key);
                    self.conversations.insert(key.clone(), messages);
                    *self.conv_generations.entry(key.clone()).or_insert(0) += 1;
                    self.preview_plain_stamp.retain(|_, st| st.0 != key);
                    if !self.is_demo
                        && self
                            .panes
                            .iter()
                            .any(|p| p.session_key == key && p.is_chat_view())
                    {
                        self.queue_session_model_refresh(&key, false, &mut effects);
                    }
                }
                // Bound cached preview conversations (<= 32 entries and <= 8 MiB) while
                // protecting currently open panes and the freshly loaded session.
                const MAX_CONV_ENTRIES: usize = 32;
                const MAX_CONV_BYTES: usize = 8 * 1024 * 1024;
                let total_bytes = |map: &HashMap<String, Vec<ConversationMessage>>| -> usize {
                    map.values()
                        .map(|v| v.iter().map(|m| m.text.len() + 64).sum::<usize>())
                        .sum()
                };
                if self.conversations.len() > MAX_CONV_ENTRIES
                    || total_bytes(&self.conversations) > MAX_CONV_BYTES
                {
                    let protected: HashSet<&str> = self
                        .panes
                        .iter()
                        .map(|p| p.session_key.as_str())
                        .chain(std::iter::once(key.as_str()))
                        .collect();
                    let mut evictable: Vec<(String, usize)> = self
                        .conversations
                        .iter()
                        .filter(|(k, _)| !protected.contains(k.as_str()))
                        .map(|(k, v)| (k.clone(), v.iter().map(|m| m.text.len() + 64).sum()))
                        .collect();
                    // Evict largest unprotected entries first to reclaim memory fast.
                    evictable.sort_by_key(|a| std::cmp::Reverse(a.1));
                    let mut cur_bytes = total_bytes(&self.conversations);
                    for (ek, sz) in evictable {
                        if self.conversations.len() <= MAX_CONV_ENTRIES
                            && cur_bytes <= MAX_CONV_BYTES
                        {
                            break;
                        }
                        if self.conversations.remove(&ek).is_some() {
                            self.conv_stamps.remove(&ek);
                            self.conv_file_fps.remove(&ek);
                            self.conv_generations.remove(&ek);
                            self.hud_prompt_cache.remove(&ek);
                            cur_bytes = cur_bytes.saturating_sub(sz);
                        }
                    }
                }
                self.dirty = true;
                self.collect_missing_pane_effects(&mut effects);
            }
            Action::SessionPromptsLoaded { key, prompts } => {
                for p in &mut self.panes {
                    if p.session_key == key {
                        p.question_panel.sync_prompts(prompts.clone());
                        if p.question_panel.blocks_input() {
                            p.chat_working_status = None;
                            p.chat_sending = false;
                        }
                    }
                }
                self.dirty = true;
            }
            Action::ChatQuestionAnswered {
                key,
                request_id,
                status,
                detail,
            } => {
                let sent_msg = self.lang.chat_question_sent().to_string();
                let stale_msg = self.lang.chat_question_stale().to_string();
                let mut toast_msg = None;
                let mut should_reload = false;
                for p in &mut self.panes {
                    if p.session_key == key {
                        let matches_req = p.question_panel.request_id().is_none()
                            || p.question_panel.request_id() == Some(request_id.as_str());
                        if !matches_req {
                            p.question_panel.submitting = false;
                            continue;
                        }
                        if let Some(msg) = p.question_panel.apply_answer_result(
                            &status,
                            detail.as_deref(),
                            &sent_msg,
                            &stale_msg,
                        ) {
                            toast_msg = Some(msg);
                        }
                        if status == "delivered" || status == "stale" {
                            should_reload = true;
                        }
                    }
                }
                if let Some(msg) = toast_msg {
                    self.status_toast = Some(msg);
                }
                if should_reload && !self.is_demo {
                    effects.push(Effect::CheckConversationFreshness);
                }
                self.dirty = true;
            }
            Action::LiveSnapshot {
                tmux_name,
                raw_ansi,
                state,
                history_offset,
                gen,
            } => {
                let mut matched_panes: Vec<usize> = Vec::new();
                let snapshot_now = std::time::Instant::now();
                for (i, p) in self.panes.iter_mut().enumerate() {
                    if p.tmux_name.as_deref() == Some(tmux_name.as_str()) {
                        if p.history_offset != history_offset {
                            continue;
                        }
                        if gen > 0 && gen < p.last_snapshot_gen {
                            continue;
                        }
                        if gen > p.last_snapshot_gen {
                            p.last_snapshot_gen = gen;
                        }
                        if let Some(r) = self.hits.pane_rects.get(i) {
                            p.vt.resize(r.width as usize, r.height as usize);
                            p.synced_size = Some((r.width, r.height));
                            if tmux_name != "__demo_live__"
                                && state.pane_width > 0
                                && state.pane_height > 0
                                && p.size_heal.on_snapshot(
                                    (r.width, r.height),
                                    (state.pane_width, state.pane_height),
                                    snapshot_now,
                                )
                            {
                                effects.push(Effect::HealLivePaneSize {
                                    tmux_name: tmux_name.clone(),
                                    width: r.width,
                                    height: r.height,
                                    history_offset,
                                    actual_width: state.pane_width,
                                    actual_height: state.pane_height,
                                });
                            }
                        }
                        p.vt.load_full_capture(&raw_ansi);
                        p.vt.set_cursor(state.cursor_x as usize, state.cursor_y as usize);
                        p.vt.set_cursor_visible(state.cursor_visible);
                        p.pane_state = state.clone();
                        p.live_content_ready = true;
                        p.pending_launch = false;
                        self.dirty = true;
                        matched_panes.push(i);
                    }
                }
                if !matched_panes.is_empty() {
                    for pi in matched_panes {
                        if self.panes[pi].is_chat_view() {
                            let sk = self.panes[pi].session_key.clone();
                            let runtime = self
                                .data
                                .sessions
                                .get(&sk)
                                .map(|s| s.runtime.clone())
                                .unwrap_or_default();
                            let screen_lines = self.panes[pi].vt.plain_lines();
                            let screen_text = screen_lines.join("\n");
                            let picker_up = !runtime.is_empty()
                                && corral_core::questions::picker_visible(&runtime, &screen_text);
                            if picker_up {
                                self.panes[pi].chat_working_status = None;
                                self.panes[pi].chat_sending = false;
                                if !self.is_demo && !self.panes[pi].question_panel.is_active() {
                                    if let Some(s) = self.data.sessions.get(&sk).cloned() {
                                        effects.push(Effect::LoadSessionPrompts(s));
                                    }
                                }
                            }
                            let is_working = self
                                .data
                                .sessions
                                .get(&sk)
                                .is_some_and(|s| s.live && s.dot == AttentionDot::Working);

                            let active_stream = !picker_up
                                && (self.panes[pi].chat_sending
                                    || self.panes[pi].chat_stream_anchor_prompt.is_some()
                                    || is_working
                                    || !self.panes[pi].chat_streaming_text.is_empty()
                                    || self.panes[pi].chat_working_status.is_some());
                            if active_stream {
                                let res = crate::app::chat_stream::extract_live_working_status(
                                    &screen_lines,
                                );
                                let pane = &mut self.panes[pi];
                                crate::app::chat_stream::reconcile_working_status(
                                    &mut pane.chat_working_status,
                                    res.working_status,
                                    is_working,
                                    res.turn_completed,
                                );
                                // Never scrape raw terminal lines into `pane.chat_streaming_text`:
                                // Chat mode body content comes strictly from SeshKit structured projection.
                                if res.turn_completed {
                                    pane.chat_sending = false;
                                    if let Some(s) = self.data.sessions.get_mut(&sk) {
                                        if s.dot == AttentionDot::Working {
                                            s.dot = AttentionDot::None;
                                        }
                                    }
                                    if !self.is_demo {
                                        effects.push(Effect::CheckConversationFreshness);
                                    }
                                }
                            }
                        }
                    }
                    self.flush_visible_read_acks();
                    self.collect_missing_pane_effects(&mut effects);
                }
            }
            Action::LiveCaptureFailed { .. } => {}
            Action::LivePromptJumped {
                tmux_name,
                prompt_idx,
                history_offset,
                raw_ansi,
                state,
            } => {
                for (i, p) in self.panes.iter_mut().enumerate() {
                    if p.tmux_name.as_deref() == Some(tmux_name.as_str()) {
                        p.history_offset = history_offset;
                        p.hud_locating = None;
                        p.hud_locate_error = None;
                        p.prompt_cancel = None;
                        let _ = prompt_idx;
                        if let Some(r) = self.hits.pane_rects.get(i) {
                            p.vt.resize(r.width as usize, r.height as usize);
                        }
                        p.vt.load_full_capture(&raw_ansi);
                        p.vt.set_cursor(state.cursor_x as usize, state.cursor_y as usize);
                        p.vt.set_cursor_visible(state.cursor_visible);
                        p.pane_state = state.clone();
                        p.live_content_ready = true;
                        self.dirty = true;
                    }
                }
            }
            Action::PromptLocateFailed {
                tmux_name,
                prompt_idx,
                reason,
            } => {
                for p in &mut self.panes {
                    if p.tmux_name.as_deref() == Some(tmux_name.as_str()) {
                        p.hud_locating = None;
                        p.prompt_cancel = None;
                        if !reason.is_empty() {
                            p.hud_locate_error =
                                Some((prompt_idx, reason.clone(), std::time::Instant::now()));
                        }
                        self.dirty = true;
                    }
                }
            }
            Action::WorkspaceReloaded(mut new_data) => {
                let mut keep = self.selected_session_key();
                // 1. Provisional -> canonical migration: if a pane holds a tmux_name that now
                //    belongs to a newly scanned canonical session key, migrate pane + split group.
                let mut tmux_to_canonical: HashMap<String, String> = HashMap::new();
                for (k, s) in &new_data.sessions {
                    if let Some(ref tn) = s.hosted_tmux_name {
                        tmux_to_canonical.insert(tn.clone(), k.clone());
                    }
                }
                let pane_count = self.panes.len();
                let mut dead_shells: Vec<usize> = Vec::new();
                let mut migrated_keys: Vec<(String, String)> = Vec::new();
                for (pi, pane) in self.panes.iter_mut().enumerate() {
                    if pane.pending_launch {
                        continue;
                    }
                    if let Some(ref tn) = pane.tmux_name.clone() {
                        if tn == "__demo_live__" {
                            continue;
                        }
                        if let Some(canonical) = tmux_to_canonical.get(tn) {
                            if canonical != &pane.session_key {
                                let old_key = pane.session_key.clone();
                                migrated_keys.push((old_key.clone(), canonical.clone()));
                                pane.session_key = canonical.clone();
                                new_data.sessions.remove(&old_key);
                                new_data.order.retain(|k| k != &old_key);
                                if pane_count >= 2 && !canonical.starts_with("shell:") {
                                    self.pending_sync_split_group = true;
                                }
                            }
                        } else if !pane.restarting {
                            if pane.session_key.starts_with("shell:") {
                                // Free shell exited: remove its pane instead of showing a dead preview
                                dead_shells.push(pi);
                            } else {
                                // 2. Hosted process exited: fall back seamlessly to static conversation preview
                                pane.tmux_name = None;
                                pane.synced_size = None;
                                pane.live_content_ready = false;
                                pane.history_offset = 0;
                                pane.chat_sending = false;
                                pane.chat_streaming_text.clear();
                                pane.chat_stream_anchor_prompt = None;
                                pane.chat_working_status = None;
                                pane.question_panel.clear();
                            }
                        }
                    }
                }
                let migrated_any = !migrated_keys.is_empty();
                for (old_k, new_k) in migrated_keys {
                    self.migrate_stable_order_key(&old_k, &new_k);
                    if keep.as_deref() == Some(old_k.as_str()) {
                        keep = Some(new_k.clone());
                    }
                    if self.recent_created_keys.remove(&old_k) {
                        self.recent_created_keys.insert(new_k.clone());
                        self.scroll_to_selected = true;
                    }
                    if let Some(ref mut snap) = self.smart_snapshot {
                        corral_core::smartlist::migrate_snapshot_key(snap, &old_k, &new_k);
                    }
                }
                if migrated_any
                    && self.is_smart_mode_active()
                    && !self.read_only
                    && !self.is_demo
                    && !self.smart_refreshing
                {
                    effects.push(Effect::RefreshSmartList { force: false });
                }
                for pi in dead_shells.into_iter().rev() {
                    self.close_pane(pi);
                }
                let prev_working_keys: HashSet<String> = self
                    .data
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.live && s.dot == AttentionDot::Working)
                    .map(|(k, _)| k.clone())
                    .collect();
                let prev_waiting_keys: HashSet<String> = self
                    .data
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.live && s.dot == AttentionDot::Waiting)
                    .map(|(k, _)| k.clone())
                    .collect();
                self.data = new_data;
                let mut need_freshness_check = false;
                let mut prompt_reload_sessions = Vec::new();
                for pane in &mut self.panes {
                    let s_opt = self.data.sessions.get(&pane.session_key);
                    let still_hosted = pane.tmux_name.is_some()
                        && s_opt.is_some_and(|s| s.live && s.hosted_tmux_name.is_some());
                    if !still_hosted && !pane.pending_launch && !pane.restarting {
                        pane.chat_sending = false;
                        pane.chat_streaming_text.clear();
                        pane.chat_stream_anchor_prompt = None;
                        pane.chat_working_status = None;
                    } else if prev_working_keys.contains(&pane.session_key)
                        && s_opt.is_some_and(|s| s.dot != AttentionDot::Working)
                    {
                        pane.chat_sending = false;
                        pane.chat_working_status = None;
                        if !pane.chat_streaming_text.is_empty()
                            || pane.chat_stream_anchor_prompt.is_some()
                        {
                            need_freshness_check = true;
                        }
                    }
                    if pane.is_chat_view() && !prev_waiting_keys.contains(&pane.session_key) {
                        if let Some(s) = s_opt.filter(|s| s.live && s.dot == AttentionDot::Waiting)
                        {
                            prompt_reload_sessions.push(s.clone());
                        }
                    }
                }
                if need_freshness_check && !self.is_demo {
                    effects.push(Effect::CheckConversationFreshness);
                }
                if !self.is_demo {
                    for s in prompt_reload_sessions {
                        effects.push(Effect::LoadSessionPrompts(s));
                    }
                }
                self.sync_stable_session_order();
                self.refresh_cached_projects();
                self.rebuild_rows(keep.as_deref());
                if !self.is_demo
                    && !self.startup_layout_restored
                    && !self.direct_launch_pending
                    && self.try_restore_startup_layout()
                {
                    self.startup_layout_restored = true;
                }
                if self.panes.is_empty() {
                    if let Some(first_key) = self.selected_session_key() {
                        self.open_single_pane(&first_key, false);
                    }
                }
                self.dirty = true;
                self.flush_visible_read_acks();
                self.collect_missing_pane_effects(&mut effects);
            }
            Action::LayoutReloaded(updated) => {
                let keep = self.selected_session_key();
                self.data.pinned_sessions = updated.pinned_sessions;
                self.data.groups = updated.groups;
                self.data.layout_revision = updated.layout_revision;
                self.rebuild_rows(keep.as_deref());
                self.dirty = true;
            }
            Action::HostedCreated {
                key,
                pending_key,
                tmux_name,
                runtime,
                cwd,
                as_split,
            } => {
                self.direct_launch_pending = false;
                let is_existing = self.data.sessions.contains_key(&key);
                if let Some(existing) = self.data.sessions.get_mut(&key) {
                    let was_live = existing.live;
                    existing.live = true;
                    existing.hosted_tmux_name = Some(tmux_name.clone());
                    // Launching/resuming a stale session's TUI must NEVER fabricate a green dot
                    // or overwrite its historical mtime/status_tag (owner ruling 2026-12-14).
                    if !was_live {
                        existing.dot = AttentionDot::None;
                    }
                    existing.needs_attention = true;
                } else {
                    let project_label = cwd
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or("project")
                        .to_string();
                    let is_shell = runtime == "shell";
                    let item = crate::infra::data::SessionItem {
                        key: key.clone(),
                        runtime: runtime.clone(),
                        id: key
                            .split_once(':')
                            .map(|(_, id)| id)
                            .unwrap_or("")
                            .to_string(),
                        path: String::new(),
                        cwd: cwd.clone(),
                        project_label,
                        title: if is_shell {
                            "Terminal".to_string()
                        } else {
                            format!("New {runtime} session")
                        },
                        mtime: now_epoch(),
                        live: true,
                        hosted_tmux_name: Some(tmux_name.clone()),
                        loop_count: None,
                        first_user_msg: String::new(),
                        last_user_msg: String::new(),
                        last_agent_msg: String::new(),
                        status_tag: String::new(),
                        dot: AttentionDot::None,
                        needs_attention: !is_shell,
                        delegated_run: None,
                    };
                    self.data.sessions.insert(key.clone(), item);
                    if !is_shell {
                        self.data.order.insert(0, key.clone());
                        if !self.stable_session_order.iter().any(|(k, _)| k == &key) {
                            self.stable_session_order
                                .insert(0, (key.clone(), now_epoch()));
                        }
                    }
                }
                if runtime != "shell" {
                    if !is_existing {
                        self.recent_created_keys.insert(key.clone());
                        self.scroll_to_selected = true;
                        if self.is_smart_mode_active()
                            && !self.read_only
                            && !self.is_demo
                            && !self.smart_refreshing
                        {
                            effects.push(Effect::RefreshSmartList { force: false });
                        }
                    }
                    self.refresh_cached_projects();
                    self.rebuild_rows(Some(&key));
                }
                let pending_pos = pending_key
                    .as_deref()
                    .and_then(|pk| self.panes.iter().position(|p| p.session_key == pk))
                    .or_else(|| {
                        self.panes.iter().position(|p| {
                            p.pending_launch
                                && p.pending_runtime.as_deref() == Some(runtime.as_str())
                        })
                    });
                if let Some(pos) = pending_pos {
                    self.panes[pos].session_key = key.clone();
                    self.panes[pos].tmux_name = Some(tmux_name.clone());
                    self.panes[pos].synced_size = None;
                    self.panes[pos].last_snapshot_gen = 0;
                    self.panes[pos].live_content_ready = false;
                    self.panes[pos].pending_launch = false;
                    self.panes[pos].pending_runtime = None;
                    self.panes[pos].startup_failure = None;
                    self.panes[pos].restarting = false;
                    self.active_pane_idx = pos;
                    self.base_focus = BaseFocus::Pane(pos);
                    if self
                        .panes
                        .iter()
                        .filter(|p| !p.session_key.starts_with("shell:"))
                        .count()
                        >= 2
                    {
                        self.pending_sync_split_group = true;
                    }
                } else if is_existing {
                    if let Some(pos) = self.panes.iter().position(|p| p.session_key == key) {
                        self.panes[pos].tmux_name = Some(tmux_name.clone());
                        self.panes[pos].synced_size = None;
                        self.panes[pos].last_snapshot_gen = 0;
                        self.panes[pos].live_content_ready = false;
                        self.panes[pos].pending_launch = false;
                        self.panes[pos].startup_failure = None;
                        self.panes[pos].restarting = false;
                        self.active_pane_idx = pos;
                        self.base_focus = BaseFocus::Pane(pos);
                    } else {
                        self.open_single_pane(&key, true);
                    }
                } else if as_split && self.panes.len() < MAX_PANES {
                    self.add_split_pane(&key);
                    self.base_focus = BaseFocus::Pane(self.active_pane_idx);
                } else {
                    self.open_single_pane(&key, true);
                }
                effects.push(Effect::InjectAllPaneThemes {
                    is_dark: self.palette.is_dark,
                    tmux_names: vec![tmux_name],
                });
                self.status_toast = Some(if is_existing {
                    format!("Resumed {runtime}")
                } else {
                    format!("Hosted {runtime}")
                });
                self.dirty = true;
                self.collect_missing_pane_effects(&mut effects);
            }
            Action::HostedFailed {
                pending_key,
                runtime,
                error,
            } => {
                self.direct_launch_pending = false;
                if let Some(pane) = self.panes.iter_mut().find(|p| p.session_key == pending_key) {
                    pane.pending_launch = false;
                    pane.tmux_name = None;
                    pane.startup_failure = Some((Some(1), vec![error.clone()]));
                }
                self.status_toast = Some(format!("Failed to launch {runtime}: {error}"));
                self.dirty = true;
            }
            Action::StartupProcessExited {
                key,
                runtime,
                exit_code,
                output_tail,
            } => {
                for p in &mut self.panes {
                    if p.session_key == key {
                        p.tmux_name = None;
                        p.synced_size = None;
                        p.live_content_ready = false;
                        p.pending_launch = false;
                        p.pending_runtime = Some(runtime.clone());
                        p.startup_failure = Some((exit_code, output_tail.clone()));
                    }
                }
                self.dirty = true;
            }
            Action::FulltextResults {
                query,
                hits,
                extra_sessions,
                total_matched,
                index_progress,
                append,
            } => {
                for s in extra_sessions {
                    if !self.data.sessions.contains_key(&s.key) && !self.tombstones.contains(&s.key)
                    {
                        self.extra_search_sessions.insert(s.key.clone(), s);
                    }
                }
                let valid_keys = &self.data.sessions;
                let tombstones = &self.tombstones;
                if let Some(Modal::Search {
                    query: cur_q,
                    hits: slot,
                    cursor,
                    searching_disk,
                    total_matched: tm_slot,
                    index_progress: prog_slot,
                }) = self.modals.last_mut()
                {
                    if cur_q.trim() == query.trim() {
                        if append {
                            let mut seen: HashSet<String> =
                                slot.iter().map(|h| h.key.clone()).collect();
                            for disk_hit in hits {
                                if tombstones.contains(&disk_hit.key)
                                    || (!valid_keys.contains_key(&disk_hit.key)
                                        && !self.extra_search_sessions.contains_key(&disk_hit.key))
                                {
                                    continue;
                                }
                                if seen.insert(disk_hit.key.clone()) {
                                    slot.push(disk_hit);
                                }
                            }
                            *tm_slot = total_matched.max(slot.len());
                            *prog_slot = index_progress;
                            *searching_disk = false;
                        } else {
                            let mut merged: HashMap<String, SearchHit> = HashMap::new();
                            for existing in slot.drain(..) {
                                if (valid_keys.contains_key(&existing.key)
                                    || self.extra_search_sessions.contains_key(&existing.key))
                                    && !tombstones.contains(&existing.key)
                                {
                                    merged.insert(existing.key.clone(), existing);
                                }
                            }
                            for disk_hit in hits {
                                if tombstones.contains(&disk_hit.key)
                                    || (!valid_keys.contains_key(&disk_hit.key)
                                        && !self.extra_search_sessions.contains_key(&disk_hit.key))
                                {
                                    continue;
                                }
                                if let Some(prev) = merged.get_mut(&disk_hit.key) {
                                    prev.score = prev.score.max(disk_hit.score);
                                    if !disk_hit.snippet.is_empty() {
                                        prev.snippet = disk_hit.snippet;
                                    }
                                    if !disk_hit.lines.is_empty() {
                                        prev.lines = disk_hit.lines;
                                    }
                                    prev.total_hits = disk_hit.total_hits;
                                } else {
                                    merged.insert(disk_hit.key.clone(), disk_hit);
                                }
                            }
                            let order_pos: HashMap<&str, usize> = self
                                .data
                                .order
                                .iter()
                                .enumerate()
                                .map(|(i, k)| (k.as_str(), i))
                                .collect();
                            let mut out: Vec<SearchHit> = merged.into_values().collect();
                            out.sort_by_key(|h| {
                                (
                                    std::cmp::Reverse(h.score),
                                    order_pos.get(h.key.as_str()).copied().unwrap_or(usize::MAX),
                                )
                            });
                            let total = total_matched.max(out.len());
                            *slot = out;
                            *tm_slot = total;
                            *prog_slot = index_progress;
                            if *cursor >= slot.len() {
                                *cursor = 0;
                            }
                            *searching_disk = false;
                        }
                    }
                }
                self.dirty = true;
            }
            Action::SidebarCatalogResults {
                query,
                extra_sessions,
            } if self.filter_query.trim() == query.trim() => {
                self.extra_search_sessions.clear();
                self.extra_search_order.clear();
                for s in extra_sessions {
                    if !self.data.sessions.contains_key(&s.key) && !self.tombstones.contains(&s.key)
                    {
                        self.extra_search_order.push(s.key.clone());
                        self.extra_search_sessions.insert(s.key.clone(), s);
                    }
                }
                self.rebuild_rows(None);
                self.dirty = true;
            }
            Action::DeleteFailed { sessions, error } => {
                for s in sessions {
                    self.tombstones.remove(&s.key);
                    let k = s.key.clone();
                    self.data.sessions.insert(k.clone(), s);
                    if !self.data.order.contains(&k) {
                        self.data.order.insert(0, k);
                    }
                }
                self.refresh_cached_projects();
                self.rebuild_rows(None);
                self.status_toast = Some(format!("Delete failed: {error}"));
                self.dirty = true;
            }
            Action::RestartFailed { key, error } => {
                for p in &mut self.panes {
                    if p.session_key == key {
                        p.restarting = false;
                    }
                }
                self.status_toast = Some(format!("Restart failed: {error}"));
                self.dirty = true;
            }
            Action::PluginsLoaded { rows, status } => {
                if !self.is_demo {
                    let next_avail = rows.iter().any(|r| r.name == "smartlist" && r.enabled);
                    if next_avail != self.smart_available {
                        self.smart_available = next_avail;
                        if !next_avail {
                            self.smart_loading = false;
                            self.smart_refreshing = false;
                            effects.push(Effect::DeactivateSmartList);
                            self.rebuild_rows_without_animation(None);
                        } else if self.smart_enabled {
                            self.smart_loading = self.smart_snapshot.is_none();
                            effects.push(Effect::ActivateSmartList);
                            self.rebuild_rows_without_animation(None);
                        }
                    }
                    let next_quotas = rows.iter().any(|r| {
                        r.kind == crate::app::modal::PluginRowKind::Installed
                            && r.enabled
                            && (r.name == "subswap" || r.commands.iter().any(|c| c == "quotas"))
                    });
                    if next_quotas != self.quotas_available {
                        self.quotas_available = next_quotas;
                        if !next_quotas {
                            self.quotas_loading = false;
                            self.quotas_refreshing = false;
                        }
                    }
                }
                if let Some(Modal::Plugins {
                    rows: slot,
                    cursor,
                    pending_remove,
                    status: st,
                }) = self.modals.last_mut()
                {
                    *slot = rows;
                    if *cursor >= slot.len() {
                        *cursor = slot.len().saturating_sub(1);
                    }
                    *pending_remove = None;
                    *st = status;
                }
                self.dirty = true;
            }
            Action::QuotasLoaded(res) => {
                self.quotas_loading = false;
                self.quotas_refreshing = false;
                match res {
                    QuotaFetchResult::Ready(snapshot) => {
                        self.quotas_snapshot = Some(snapshot);
                        self.quotas_error = None;
                    }
                    QuotaFetchResult::Unavailable { reason, message } => {
                        if self.quotas_snapshot.is_none() {
                            self.quotas_error = Some((reason, message));
                        }
                    }
                }
                self.dirty = true;
            }
            Action::SmartListSnapshot {
                snapshot,
                refreshing,
            } => {
                let was_none = self.smart_snapshot.is_none();
                let needs_catchup = was_none
                    && !self.read_only
                    && !self.is_demo
                    && self.smart_enabled
                    && snapshot.groups.is_empty()
                    && (!snapshot.fallback_recent.is_empty() || !snapshot.staging_new.is_empty());
                self.smart_loading = false;
                self.smart_refreshing = refreshing || needs_catchup;
                if self.smart_cache_enabled && !self.is_demo {
                    save_cached_snapshot(&snapshot);
                }
                let prev_grouped_keys: HashSet<String> = self
                    .smart_snapshot
                    .as_ref()
                    .map(|snap| {
                        snap.groups
                            .iter()
                            .flat_map(|g| g.sessions.iter().map(|m| m.key.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                let promoted_recent_key: Option<String> = self
                    .recent_created_keys
                    .iter()
                    .find(|k| {
                        !prev_grouped_keys.contains(*k)
                            && snapshot
                                .groups
                                .iter()
                                .any(|g| g.sessions.iter().any(|m| &m.key == *k))
                    })
                    .cloned();
                self.smart_snapshot = Some(snapshot);
                if needs_catchup {
                    effects.push(Effect::RefreshSmartList { force: false });
                }
                if self.is_smart_mode_active() {
                    let active_key = self
                        .panes
                        .get(self.active_pane_idx)
                        .map(|p| p.session_key.as_str());
                    let cur_sel = self.selected_session_key();
                    let keep_promoted = promoted_recent_key
                        .as_deref()
                        .filter(|pk| active_key == Some(*pk) || cur_sel.as_deref() == Some(*pk));
                    if keep_promoted.is_some() {
                        self.scroll_to_selected = true;
                    }
                    if was_none {
                        self.rebuild_rows_without_animation(keep_promoted);
                    } else {
                        self.rebuild_rows(keep_promoted);
                    }
                }
                self.dirty = true;
            }
            Action::SmartListError(_msg) => {
                // Silent self-healing: clear transient loading/refreshing indicators and keep
                // the last valid snapshot visible without rendering a failure banner.
                self.smart_loading = false;
                self.smart_refreshing = false;
                self.dirty = true;
            }
            Action::SmartListAvailability(avail) if avail != self.smart_available => {
                self.smart_available = avail;
                if !avail {
                    self.smart_loading = false;
                    self.smart_refreshing = false;
                    effects.push(Effect::DeactivateSmartList);
                } else if self.smart_enabled {
                    self.smart_loading = self.smart_snapshot.is_none();
                    effects.push(Effect::ActivateSmartList);
                }
                self.rebuild_rows_without_animation(None);
                self.dirty = true;
            }
            Action::UpgradePhase { job, phase } => self.update_phase(&job, phase),
            Action::UpgradeFinished { job, result } => self.update_finished(&job, result),
            Action::UpdateChecked(offer) => {
                if let Some(ref next) = offer {
                    let prev_ver = self.update_offer.as_ref().map(|o| o.latest.as_str());
                    if prev_ver != Some(next.latest.as_str()) {
                        self.update_dismissed = false;
                    }
                }
                self.update_offer = offer;
                self.dirty = true;
            }
            Action::ThemeChanged(mode) => {
                let next_is_dark = matches!(mode, ThemeMode::Dark);
                if self.palette.is_dark != next_is_dark {
                    self.palette = Palette::for_mode(mode);
                    let tmux_names: Vec<String> = self
                        .panes
                        .iter()
                        .filter_map(|p| p.tmux_name.clone())
                        .filter(|t| t != "__demo_live__")
                        .collect();
                    if !tmux_names.is_empty() {
                        effects.push(Effect::InjectAllPaneThemes {
                            is_dark: next_is_dark,
                            tmux_names,
                        });
                    }
                    self.dirty = true;
                }
            }
            Action::RefreshSessionModels => {
                if !self.modals.is_empty() {
                    return effects;
                }
                let keys: Vec<_> = self
                    .panes
                    .iter()
                    .filter(|p| p.is_chat_view() && p.tmux_name.is_some() && !p.pending_launch)
                    .map(|p| p.session_key.clone())
                    .collect();
                for key in keys {
                    if !self.session_models.get(&key).is_some_and(|m| m.switching) {
                        self.queue_session_model_refresh(&key, false, &mut effects);
                    }
                }
            }
            Action::Tick => {
                let now = std::time::Instant::now();

                let mut changed = false;
                if self.advance_sidebar_animation_at(now) {
                    changed = true;
                }
                for p in &mut self.panes {
                    if let Some((loc_idx, started_at)) = p.hud_locating {
                        if now.duration_since(started_at).as_secs_f64() >= 25.0 {
                            if let Some(flag) = p.prompt_cancel.take() {
                                flag.store(true, Ordering::Relaxed);
                            }
                            p.hud_locating = None;
                            p.hud_locate_error =
                                Some((loc_idx, self.lang.prompt_locate_failed().to_string(), now));
                        }
                        changed = true;
                    }
                    if let Some((_, _, shown_at)) = p.hud_locate_error {
                        if now.duration_since(shown_at).as_secs_f64() >= 2.0 {
                            p.hud_locate_error = None;
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.dirty = true;
                }
            }
            Action::ChatMessageSent {
                key,
                tmux_name,
                text: _,
            } => {
                let mut newly_hosted = false;
                if let Some(s) = self.data.sessions.get_mut(&key) {
                    if s.hosted_tmux_name.as_deref() != Some(tmux_name.as_str()) {
                        newly_hosted = true;
                    }
                    s.hosted_tmux_name = Some(tmux_name.clone());
                    s.live = true;
                    s.mtime = now_epoch();
                    if !self.is_demo {
                        s.dot = AttentionDot::Working;
                        s.needs_attention = true;
                    }
                }
                for p in &mut self.panes {
                    if p.session_key == key {
                        if newly_hosted || p.tmux_name.as_deref() != Some(tmux_name.as_str()) {
                            p.synced_size = None;
                        }
                        p.tmux_name = Some(tmux_name.clone());
                        p.chat_sending = false;
                        p.detail_stick_bottom = true;
                    }
                }
                if newly_hosted {
                    effects.push(Effect::InjectAllPaneThemes {
                        is_dark: self.palette.is_dark,
                        tmux_names: vec![tmux_name],
                    });
                }
                self.chat_fast_poll_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
                effects.push(Effect::CheckConversationFreshness);
                self.dirty = true;
            }
            Action::ChatSendFailed { key, text, error } => {
                for p in &mut self.panes {
                    if p.session_key == key {
                        p.chat_sending = false;
                        p.chat_streaming_text.clear();
                        p.chat_stream_anchor_prompt = None;
                        p.chat_working_status = None;
                        if let Some(pos) = p
                            .chat_optimistic_msgs
                            .iter()
                            .rposition(|m| m.text.trim() == text.trim())
                        {
                            p.chat_optimistic_msgs.remove(pos);
                        }
                    }
                }
                let draft = self.chat_drafts.entry(key).or_default();
                if draft.images.is_empty() && draft.text.trim().is_empty() {
                    draft.set_text_end(text);
                }
                self.status_toast = Some(format!("Send failed: {error}"));
                self.dirty = true;
            }
            Action::SessionModelLoaded {
                started,
                key,
                model,
                effort,
                catalog,
            } => {
                if self
                    .model_reads
                    .get(&key)
                    .is_some_and(|latest| *latest > started)
                {
                    return effects;
                }
                self.pending_session_models.remove(&key);
                if self.session_models.get(&key).is_some_and(|m| m.switching) {
                    return effects;
                }
                let info = crate::app::chat_features::SessionModelInfo {
                    model,
                    effort,
                    catalog,
                    switching: false,
                };
                if self.modals.is_empty() && self.session_models.get(&key) == Some(&info) {
                    return effects;
                }
                let fresh_models = info.model_options();
                let fresh_model = info.model.clone();
                let fresh_effort = info.effort.clone();
                self.session_models.insert(key.clone(), info);
                if let Some(Modal::ModelPicker {
                    session_key,
                    models,
                    model_cursor,
                    effort_cursor,
                    current_model,
                    current_effort,
                    ..
                }) = self.modals.last_mut()
                {
                    if session_key == &key {
                        let prev_selected_id = models.get(*model_cursor).map(|m| m.id.clone());
                        let prev_selected_eff = models
                            .get(*model_cursor)
                            .and_then(|m| m.efforts.get(*effort_cursor).cloned());
                        if !fresh_models.is_empty() {
                            *models = fresh_models;
                        }
                        *current_model = fresh_model.clone();
                        *current_effort = fresh_effort.clone();
                        let anchor_model = prev_selected_id.or(fresh_model);
                        *model_cursor = anchor_model
                            .as_deref()
                            .and_then(|am| {
                                models.iter().position(|m| {
                                    crate::app::chat_features::SessionModelInfo::matches_option(
                                        m, am,
                                    )
                                })
                            })
                            .unwrap_or_else(|| (*model_cursor).min(models.len().saturating_sub(1)));
                        let anchor_eff = prev_selected_eff.or(fresh_effort);
                        let eff_len = models.get(*model_cursor).map_or(0, |m| m.efforts.len());
                        *effort_cursor = anchor_eff
                            .as_deref()
                            .and_then(|ae| {
                                models.get(*model_cursor).and_then(|m| {
                                    m.efforts.iter().position(|e| e.eq_ignore_ascii_case(ae))
                                })
                            })
                            .unwrap_or_else(|| {
                                if eff_len > 0 {
                                    (*effort_cursor).min(eff_len - 1)
                                } else {
                                    0
                                }
                            });
                    }
                }
                self.dirty = true;
            }
            Action::SessionModelSwitched {
                key,
                model,
                effort,
                catalog,
                error,
            } => {
                self.model_reads
                    .insert(key.clone(), std::time::Instant::now());
                self.pending_session_models.remove(&key);
                if let Some(err) = error {
                    if let Some(info) = self.session_models.get_mut(&key) {
                        info.switching = false;
                    }
                    self.status_toast = Some(format!("Model switch failed: {err}"));
                } else {
                    let info = crate::app::chat_features::SessionModelInfo {
                        model,
                        effort,
                        catalog,
                        switching: false,
                    };
                    if let Some(lbl) = info.format_badge(false) {
                        self.status_toast = Some(format!("Model: {lbl}"));
                    }
                    self.session_models.insert(key.clone(), info);
                    for p in &mut self.panes {
                        if p.session_key == key {
                            p.synced_size = None;
                        }
                    }
                }
                self.dirty = true;
            }
            Action::ComposerCompletionsLoaded {
                key,
                kind,
                query,
                items,
            } => {
                if let Some(comp) = self.composer_completion.as_mut() {
                    if comp.session_key == key && comp.kind == kind && comp.query == query {
                        comp.items = items;
                        if comp.cursor >= comp.items.len() {
                            comp.cursor = 0;
                        }
                        self.dirty = true;
                    }
                }
            }
            Action::Toast(msg) => {
                self.status_toast = Some(msg);
                self.dirty = true;
            }
            _ => {}
        }
        effects
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PastedImageSentinel {
    NotImage,
    Valid(Vec<u8>),
    Invalid,
}

const IMG_SENTINEL_BEGIN: &str = "\u{241e}CORRAL_IMG_BEGIN\u{241e}";
const IMG_SENTINEL_END: &str = "\u{241e}CORRAL_IMG_END\u{241e}";
const LEGACY_IMG_SENTINEL_BEGIN: &str = "\u{241e}PICKUP_IMG_BEGIN\u{241e}";
const LEGACY_IMG_SENTINEL_END: &str = "\u{241e}PICKUP_IMG_END\u{241e}";
const MAX_IMAGE_PASTE_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_B64_CHARS: usize = (MAX_IMAGE_PASTE_BYTES * 4) / 3 + 8;

pub fn parse_pasted_image_sentinel(text: &str) -> PastedImageSentinel {
    let payload = if let Some(rest) = text
        .strip_prefix(IMG_SENTINEL_BEGIN)
        .and_then(|s| s.strip_suffix(IMG_SENTINEL_END))
    {
        rest
    } else if let Some(rest) = text
        .strip_prefix(LEGACY_IMG_SENTINEL_BEGIN)
        .and_then(|s| s.strip_suffix(LEGACY_IMG_SENTINEL_END))
    {
        rest
    } else {
        return PastedImageSentinel::NotImage;
    };
    if payload.len() > MAX_IMAGE_B64_CHARS {
        return PastedImageSentinel::Invalid;
    }
    let Some(bytes) = decode_base64_strict(payload) else {
        return PastedImageSentinel::Invalid;
    };
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_PASTE_BYTES {
        return PastedImageSentinel::Invalid;
    }
    if supported_image_ext(&bytes).is_some() {
        PastedImageSentinel::Valid(bytes)
    } else {
        PastedImageSentinel::Invalid
    }
}

pub fn image_labels(count: usize) -> String {
    (1..=count).map(|i| format!("[image #{i}] ")).collect()
}

// Only compact Corral-generated attachment prefixes; keep the wire text intact.
pub fn split_pasted_images(mut text: &str) -> (Vec<&str>, &str) {
    let mut paths = Vec::new();
    while text.starts_with('/') || text.starts_with("~/") {
        let Some((dir, tail)) = text.split_once("/.corral-pastes/paste-") else {
            break;
        };
        if dir.contains(['\n', '\r']) {
            break;
        }
        let Some((id, suffix)) = tail.split_once('.') else {
            break;
        };
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            break;
        }
        let Some(ext) = ["png", "jpg", "jpeg", "gif", "webp", "heic", "bmp", "tiff"]
            .into_iter()
            .find(|ext| suffix.starts_with(ext))
        else {
            break;
        };
        let (path, rest) = text.split_at(text.len() - suffix.len() + ext.len());
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            break;
        }
        paths.push(path);
        text = rest.trim_start_matches(' ');
    }
    (paths, text)
}

pub fn supported_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\xff\xd8\xff") {
        Some("jpg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        Some("heic")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else if bytes.starts_with(b"II*\x00") || bytes.starts_with(b"MM\x00*") {
        Some("tiff")
    } else {
        None
    }
}

fn decode_base64_strict(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for &chunk in clean.as_chunks::<4>().0 {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            vals[i] = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' if i >= 2 => {
                    pad += 1;
                    0
                }
                _ => return None,
            };
        }
        if pad == 1 && chunk[3] != b'=' {
            return None;
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if chunk[2] != b'=' {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if chunk[3] != b'=' {
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Some(out)
}

/// Deterministic 8-char Crockford Base32 Corral ID (`<runtime>:<8-char>`),
/// matching Python `corral_id.derive_corral_id` and Swift clients offline.
pub fn derive_corral_id(runtime: &str, session_id: &str) -> String {
    const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let rt = runtime.trim().to_ascii_lowercase();
    let sid = session_id.trim();
    if rt.is_empty() || sid.is_empty() || rt == "shell" {
        return String::new();
    }
    let digest = Sha256::digest(format!("{rt}:{sid}").as_bytes());
    let value: u64 = ((digest[0] as u64) << 32)
        | ((digest[1] as u64) << 24)
        | ((digest[2] as u64) << 16)
        | ((digest[3] as u64) << 8)
        | (digest[4] as u64);
    let mut suffix = String::with_capacity(8);
    for shift in [35, 30, 25, 20, 15, 10, 5, 0] {
        suffix.push(CROCKFORD[((value >> shift) & 0x1F) as usize] as char);
    }
    format!("{rt}:{suffix}")
}
