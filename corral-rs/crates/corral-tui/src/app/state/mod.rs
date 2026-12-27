//! Pure TEA `AppState` and deterministic `update(&mut self, Action) -> Vec<Effect>` reducer.

mod input;
mod modals;
mod panes;
pub mod sidebar;

pub use input::{extract_token_at_col, hit};
pub use modals::{filtered_model_indices, filtered_projects, sync_effort_cursor};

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
    Coco,
}

#[derive(Clone, Debug)]
pub struct CocoUiState {
    pub active: bool,
    pub summary: corral_core::coco_frontoffice::CocoSummarySnapshot,
    pub messages: Vec<ConversationMessage>,
    pub scroll_offset: usize,
    pub max_scroll: usize,
    pub stick_bottom: bool,
    pub draft: ChatDraft,
    pub chat_focus: ChatFocus,
    pub pending_user_text: Option<String>,
    pub error: Option<String>,
    pub last_notified_seq: i64,
    pub baseline_seeded: bool,
    pub loaded: bool,
}

impl Default for CocoUiState {
    fn default() -> Self {
        Self {
            active: false,
            summary: corral_core::coco_frontoffice::CocoSummarySnapshot::default(),
            messages: Vec::new(),
            scroll_offset: 0,
            max_scroll: 0,
            stick_bottom: true,
            draft: ChatDraft::default(),
            chat_focus: ChatFocus::Composer,
            pending_user_text: None,
            error: None,
            last_notified_seq: 0,
            baseline_seeded: false,
            loaded: false,
        }
    }
}

impl CocoUiState {
    pub fn demo() -> Self {
        let now = now_epoch();
        Self {
            active: false,
            summary: corral_core::coco_frontoffice::CocoSummarySnapshot {
                latest_seq: 2,
                read_seq: 1,
                generation: 1,
                unread: true,
                working: false,
                active_jobs_count: 1,
                last_text: "I started a background check on the two quota-limited Pi sessions.".into(),
                last_role: "assistant".into(),
                last_event_kind: "assistant_message".into(),
                mtime_secs: now - 120.0,
            },
            messages: vec![
                ConversationMessage::text_only(
                    "user",
                    "Check the two Pi sessions that hit quota and send continue once they recover.",
                    None,
                ),
                ConversationMessage::text_only(
                    "assistant",
                    "Got it — I've dispatched a background watcher so this chat stays responsive. I'll report back here once both sessions resume.",
                    None,
                ),
            ],
            scroll_offset: 0,
            max_scroll: 0,
            stick_bottom: true,
            draft: ChatDraft::default(),
            chat_focus: ChatFocus::Composer,
            pending_user_text: None,
            error: None,
            last_notified_seq: 2,
            baseline_seeded: true,
            loaded: true,
        }
    }
}

#[derive(Clone, Debug)]
pub enum SidebarRow {
    CocoPinned,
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
    Divider,
    Spacer,
}

impl SidebarRow {
    pub fn height(&self) -> u16 {
        match self {
            Self::Separator { .. }
            | Self::SmartSectionHeader { .. }
            | Self::Divider
            | Self::Spacer => 1,
            Self::CocoPinned
            | Self::GroupCard { .. }
            | Self::SessionCard { .. }
            | Self::OlderStack { .. } => 3,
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
    pub fn display_with_prefix_len(&self) -> (std::borrow::Cow<'_, str>, usize, usize) {
        if self.images.is_empty() {
            return (self.text.as_str().into(), self.cursor_byte, 0);
        }
        let mut display = image_labels(self.images.len());
        let prefix_len = display.len();
        let cursor = prefix_len + self.cursor_byte;
        display.push_str(&self.text);
        (display.into(), cursor, prefix_len)
    }

    pub fn display(&self) -> (std::borrow::Cow<'_, str>, usize) {
        let (display, cursor, _) = self.display_with_prefix_len();
        (display, cursor)
    }

    pub fn set_cursor_byte(&mut self, byte: usize) {
        self.cursor_byte = byte;
        self.clamp_cursor();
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
        let normalized = corral_core::chat_projection::normalize_chat_line_endings(s);
        self.clamp_cursor();
        self.text.insert_str(self.cursor_byte, normalized.as_ref());
        self.cursor_byte += normalized.len();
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
        let normalized = corral_core::chat_projection::normalize_chat_line_endings(&text);
        let (images, body) = split_pasted_images(normalized.as_ref());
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
    /// Column offset within the rendered chat line where an active Braille spinner
    /// is animated in place on each frame without invalidating the Markdown cache.
    pub spinner_col: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct ChatTurnFold {
    pub turn_key: usize,
    pub line_start: usize,
    pub expanded: bool,
    pub is_bottom: bool,
}

#[derive(Clone, Debug)]
pub struct ChatImageBlock {
    pub line_start: usize,
    pub line_end: usize,
    pub caption_line: usize,
    /// Column range `[start, end)` within `caption_line` (including leading indent)
    /// occupied by the inline system-viewer action chip, when rendered.
    pub system_open_col_range: Option<(usize, usize)>,
    pub target: crate::ui::pane::chat_image::ChatImageViewerTarget,
}

pub fn expanded_turns_signature(set: &HashSet<usize>) -> u64 {
    if set.is_empty() {
        return 0;
    }
    let mut keys: Vec<usize> = set.iter().copied().collect();
    keys.sort_unstable();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for k in keys {
        for b in k.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    if h == 0 {
        1
    } else {
        h
    }
}

/// Locally staged user bubble awaiting persistence in SeshKit history.
///
/// Stored per canonical `session_key` on `AppState` (surviving pane switches,
/// sidebar re-clicks, and split-group transitions) and anchored to send-time
/// persisted counts + active turn metadata so mid-turn steering messages stay
/// pinned at the bottom until consumed while idle sends still stay ahead of
/// early new-turn assistant replies.
#[derive(Clone, Debug)]
pub struct OptimisticChatMessage {
    pub id: u64,
    pub message: ConversationMessage,
    pub after_user_count: usize,
    pub after_msg_count: usize,
    pub anchor_turn_id: Option<usize>,
    pub sent_while_working: bool,
    pub baseline_known: bool,
}

pub fn optimistic_msgs_signature(opts: &[OptimisticChatMessage]) -> u64 {
    if opts.is_empty() {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for opt in opts {
        mix(&mut h, &opt.id.to_le_bytes());
        mix(&mut h, &opt.after_user_count.to_le_bytes());
        mix(&mut h, &opt.after_msg_count.to_le_bytes());
        mix(&mut h, &opt.anchor_turn_id.unwrap_or(0).to_le_bytes());
        mix(
            &mut h,
            &[
                u8::from(opt.anchor_turn_id.is_some()),
                u8::from(opt.sent_while_working),
                u8::from(opt.baseline_known),
            ],
        );
        mix(&mut h, opt.message.text.as_bytes());
        mix(&mut h, &[0xff]);
    }
    if h == 0 {
        1
    } else {
        h
    }
}

fn next_optimistic_msg_id() -> u64 {
    use std::sync::atomic::AtomicU64;
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn collapse_paste_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else {
            out.push(ch);
            prev_space = ch == ' ';
        }
    }
    out.trim().to_string()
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
    pub chat_turn_folds: Vec<ChatTurnFold>,
    pub chat_image_blocks: Vec<ChatImageBlock>,
    pub chat_expanded_turns: HashSet<usize>,
    pub chat_selected_turn_fold: Option<usize>,
    pub chat_cache_image_gen: u64,
    pub chat_sending: bool,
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
    pub chat_cache_auto_collapse: bool,
    pub chat_cache_expanded_sig: u64,
    pub chat_cache_selected_fold: Option<usize>,
    pub chat_cache_is_working: bool,
    pub chat_cache_is_tool_working: bool,
    pub chat_cache_optimistic_sig: u64,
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

impl AppState {
    pub fn optimistic_msgs_for(&self, key: &str) -> &[OptimisticChatMessage] {
        self.chat_optimistic_msgs
            .get(key)
            .map_or(&[], Vec::as_slice)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_optimistic_message(
        &mut self,
        key: &str,
        mut message: ConversationMessage,
        after_user_count: usize,
        after_msg_count: usize,
        anchor_turn_id: Option<usize>,
        sent_while_working: bool,
        baseline_known: bool,
    ) -> u64 {
        let normalized = corral_core::chat_projection::normalize_chat_line_endings(&message.text);
        if let std::borrow::Cow::Owned(clean) = normalized {
            message.text = clean;
        }
        let id = next_optimistic_msg_id();
        self.chat_optimistic_msgs
            .entry(key.to_string())
            .or_default()
            .push(OptimisticChatMessage {
                id,
                message,
                after_user_count,
                after_msg_count,
                anchor_turn_id,
                sent_while_working,
                baseline_known,
            });
        id
    }

    pub fn reconcile_optimistic_messages(&mut self, key: &str, messages: &[ConversationMessage]) {
        let Some(opts) = self.chat_optimistic_msgs.get_mut(key) else {
            return;
        };
        if opts.is_empty() {
            self.chat_optimistic_msgs.remove(key);
            return;
        }
        let persisted_users: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.text.as_str())
            .collect();
        let mut claimed = vec![false; persisted_users.len()];
        let mut keep = Vec::with_capacity(opts.len());

        // 1. Reconcile baseline-known bubbles strictly after their own send-time watermark.
        let mut anchored_pairs: Vec<(usize, usize, &str)> = Vec::new();
        for (idx, opt) in opts.iter().enumerate() {
            if opt.baseline_known {
                anchored_pairs.push((idx, opt.after_user_count, opt.message.text.as_str()));
            }
        }
        let mut consumed = vec![false; opts.len()];
        for (opt_idx, after_users, opt_text) in anchored_pairs {
            if let Some((u_idx, _)) =
                persisted_users
                    .iter()
                    .enumerate()
                    .skip(after_users)
                    .find(|&(u_idx, u_text)| {
                        !claimed[u_idx]
                            && corral_core::chat_projection::user_echo_matches_persisted(
                                opt_text, u_text,
                            )
                    })
            {
                claimed[u_idx] = true;
                consumed[opt_idx] = true;
            }
        }

        // 2. For bubbles sent before the first history snapshot arrived, match only
        //    against the latest unclaimed persisted user turn; otherwise anchor them
        //    to the freshly loaded baseline so future reloads reconcile deterministically.
        let tail_turn_id = messages.last().and_then(|m| m.turn_id);
        for (idx, mut opt) in opts.drain(..).enumerate() {
            if consumed[idx] {
                continue;
            }
            if !opt.baseline_known {
                let matched_tail = persisted_users
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|&(u_idx, _)| !claimed[u_idx])
                    .filter(|&(_, u_text)| {
                        corral_core::chat_projection::user_echo_matches_persisted(
                            &opt.message.text,
                            u_text,
                        )
                    })
                    .map(|(u_idx, _)| u_idx);
                if let Some(u_idx) = matched_tail {
                    claimed[u_idx] = true;
                    continue;
                }
                opt.after_user_count = persisted_users.len();
                opt.after_msg_count = messages.len();
                opt.anchor_turn_id = tail_turn_id;
                opt.baseline_known = true;
            }
            keep.push(opt);
        }
        if keep.is_empty() {
            self.chat_optimistic_msgs.remove(key);
        } else {
            *opts = keep;
        }
    }

    pub fn remove_failed_optimistic_message(&mut self, key: &str, opt_id: u64, text: &str) {
        let Some(opts) = self.chat_optimistic_msgs.get_mut(key) else {
            return;
        };
        let pos = if opt_id != 0 {
            opts.iter().rposition(|m| m.id == opt_id)
        } else {
            None
        }
        .or_else(|| {
            opts.iter().rposition(|m| {
                corral_core::chat_projection::user_echo_matches_persisted(&m.message.text, text)
            })
        });
        if let Some(pos) = pos {
            opts.remove(pos);
        }
        if opts.is_empty() {
            self.chat_optimistic_msgs.remove(key);
        }
    }

    pub fn migrate_session_chat_state(&mut self, old_key: &str, new_key: &str) {
        if old_key == new_key {
            return;
        }
        if let Some(mut old_opts) = self.chat_optimistic_msgs.remove(old_key) {
            let entry = self
                .chat_optimistic_msgs
                .entry(new_key.to_string())
                .or_default();
            old_opts.append(entry);
            *entry = old_opts;
        }
        if let Some(old_draft) = self.chat_drafts.remove(old_key) {
            let new_has_content = self
                .chat_drafts
                .get(new_key)
                .is_some_and(|d| !d.text.trim().is_empty() || !d.images.is_empty());
            if !new_has_content {
                self.chat_drafts.insert(new_key.to_string(), old_draft);
            }
        }
    }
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
/// track either at the right edge of the centered chat text column or reused
/// on the pane's right split divider in compact splits (`free_cols <= 1`).
/// `hot_lane` widens to two columns when space permits: outward in standalone
/// mode, or inward over the freed right margin when merged onto the divider.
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatComposerRowHit {
    /// `(col_end_exclusive, draft_byte)` for each positive-width char rendered on this visual row.
    pub cells: Vec<(u16, usize)>,
    /// Draft byte offset when clicking at or past the end of this visual row.
    pub end_byte: usize,
}

#[derive(Clone, Debug)]
pub struct ChatComposerHit {
    pub pane_idx: usize,
    pub field: Rect,
    pub inner: Rect,
    pub text_x: u16,
    pub rows: Vec<ChatComposerRowHit>,
}

impl ChatComposerHit {
    pub fn byte_offset_at(&self, x: u16, y: u16) -> Option<usize> {
        if self.rows.is_empty() {
            return None;
        }
        let row_idx = y
            .saturating_sub(self.inner.y)
            .min((self.rows.len() - 1) as u16) as usize;
        let row = &self.rows[row_idx];
        let rel_col = x.saturating_sub(self.text_x);
        for &(col_end, draft_byte) in &row.cells {
            if rel_col < col_end {
                return Some(draft_byte);
            }
        }
        Some(row.end_byte)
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
    pub chat_composer_hits: Vec<ChatComposerHit>,
    pub chat_stop_rects: Vec<(Rect, usize)>,
    pub chat_latest_rects: Vec<(Rect, usize)>,
    pub chat_tool_capsule_rects: Vec<(Rect, usize, usize)>,
    pub chat_turn_fold_rects: Vec<(Rect, usize, usize)>,
    pub chat_image_rects: Vec<(Rect, crate::ui::pane::chat_image::ChatImageViewerTarget)>,
    pub chat_image_open_rects: Vec<(Rect, std::path::PathBuf)>,
    pub image_viewer_close_rect: Rect,
    pub image_viewer_content_rect: Rect,
    pub image_viewer_open_rect: Rect,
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
    pub hud_scroll_limits: Vec<(usize, usize)>,
    pub hud_prompt_rects: Vec<(Rect, usize, usize)>,
    pub hud_latest_rects: Vec<(Rect, usize)>,
    pub modal_rect: Rect,
    pub modal_cursor: Option<(u16, u16)>,
    pub modal_item_rects: Vec<(Rect, usize)>,
    pub model_picker_columns: [Rect; 2],
    pub model_picker_model_rects: Vec<(Rect, usize)>,
    pub model_effort_rects: Vec<(Rect, usize)>,
    pub ns_qs_rects: Vec<(Rect, usize)>,
    pub ns_proj_rects: Vec<(Rect, usize)>,
    pub ns_rt_rects: Vec<(Rect, usize)>,
    pub ns_rt_edit_rects: Vec<(Rect, usize)>,
    pub ns_open_folder_rect: Rect,
    pub ns_add_runtime_rect: Rect,
    pub ns_cr_back_rect: Rect,
    pub ns_cr_base_rects: Vec<(Rect, usize)>,
    pub ns_cr_save_rect: Rect,
    pub ns_cr_delete_rects: Vec<Rect>,
    pub ns_dir_tree_rects: Vec<(Rect, usize)>,
    pub update_toast_rect: Rect,
    pub update_toast_close_rect: Rect,
    pub notification_toast_rects: Vec<(Rect, u64)>,
    pub notification_toast_close_rects: Vec<(Rect, u64)>,
    pub update_panel_rect: Rect,
    pub update_panel_primary_rect: Rect,
    pub update_panel_secondary_rect: Rect,
    pub footer_item_rects: Vec<(Rect, FooterAction)>,
    pub footer_brand_rect: Rect,
    pub coco_memory_btn_rect: Rect,
    pub coco_jobs_btn_rect: Rect,
    pub coco_composer_rect: Rect,
    pub coco_stop_rect: Rect,
    pub coco_composer_hits: Vec<ChatComposerHit>,
    pub coco_composer_cursor: Option<(u16, u16)>,
}

pub(crate) struct DeferredSearchResults {
    pub query: String,
    pub hits: Vec<SearchHit>,
    pub total_matched: usize,
    pub index_progress: Option<(usize, usize)>,
}

pub struct AppState {
    pub data: WorkspaceData,
    pub palette: Palette,
    pub base_focus: BaseFocus,
    pub modals: Vec<Modal>,
    pub sidebar_visible: bool,
    pub sidebar_width: u16,
    pub hovering_resizer: bool,
    pub hovering_sidebar: bool,
    pub sidebar_rebuild_deferred: bool,
    pub(crate) sidebar_deferred_keep_key: Option<String>,
    pub(crate) sidebar_deferred_scroll_to_selected: bool,
    pub hovering_search_results: bool,
    pub(crate) deferred_search_results: Option<DeferredSearchResults>,
    pub hovering_chat_scrollbar: Option<usize>,
    pub hovered_cell: Option<(u16, u16)>,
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
    pub auto_collapse_completed_turns: bool,
    pub session_view_modes: HashMap<String, PaneViewMode>,
    pub chat_drafts: HashMap<String, ChatDraft>,
    pub chat_optimistic_msgs: HashMap<String, Vec<OptimisticChatMessage>>,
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
    pub notifications: crate::app::notifications::NotificationCenter,
    pub coco_enabled: bool,
    pub coco: CocoUiState,
    pub chat_images: crate::ui::pane::chat_image::ChatImageCache,
    pub hits: HitRegions,
    pub demo_ansi: Option<String>,
}

fn snapshot_topic_keys(snapshot: &crate::infra::smartlist::SmartListSnapshot) -> HashSet<String> {
    if let Some(sections) = snapshot.sections.as_ref() {
        return sections
            .iter()
            .filter(|section| section.is_topic())
            .flat_map(|section| section.sessions.iter().map(|m| m.key.clone()))
            .collect();
    }
    snapshot
        .groups
        .iter()
        .flat_map(|g| g.sessions.iter().map(|m| m.key.clone()))
        .collect()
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
        let auto_collapse_completed_turns = data.auto_collapse_completed_turns;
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
            hovering_sidebar: false,
            sidebar_rebuild_deferred: false,
            sidebar_deferred_keep_key: None,
            sidebar_deferred_scroll_to_selected: false,
            hovering_search_results: false,
            deferred_search_results: None,
            hovering_chat_scrollbar: None,
            hovered_cell: None,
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
            auto_collapse_completed_turns,
            session_view_modes: HashMap::new(),
            chat_drafts: HashMap::new(),
            chat_optimistic_msgs: HashMap::new(),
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
            notifications: crate::app::notifications::NotificationCenter::new(),
            coco_enabled: if is_demo {
                true
            } else {
                corral_core::coco_frontoffice::coco_enabled()
            },
            coco: if is_demo {
                CocoUiState::demo()
            } else {
                CocoUiState::default()
            },
            chat_images: crate::ui::pane::chat_image::ChatImageCache::new_from_env(),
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
        if !app.is_demo && !app.data.sessions.is_empty() {
            app.notifications.seed_baseline(&app.data.sessions);
        }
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
        self.set_hovering_sidebar(false);
        self.hovering_search_results = false;
        self.deferred_search_results = None;
        self.modals.push(modal);
        self.dirty = true;
    }

    pub fn pop_modal(&mut self) {
        self.hovering_search_results = false;
        self.deferred_search_results = None;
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
        let keys: Vec<String> = self
            .smart_snapshot
            .as_ref()
            .map(|snap| {
                snap.section_members_for_id(section_id)
                    .into_iter()
                    .map(|m| m.key.clone())
                    .collect()
            })
            .unwrap_or_default();
        for key in keys {
            self.recent_created_keys.remove(&key);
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
            Action::ChatImageRendered { key, result } => {
                self.chat_images.complete(key, result);
                self.dirty = true;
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
                            let clean = collapse_paste_single_line(&text);
                            query.push_str(&clean);
                            self.refresh_search_modal(&mut effects);
                        } else if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                            let clean = collapse_paste_single_line(&text);
                            if ns.custom_dir_mode {
                                ns.custom_dir_input.push_str(&clean);
                                ns.custom_dir_error = None;
                            } else {
                                ns.project_filter.push_str(&clean);
                                ns.project_cursor = 0;
                            }
                        } else if self.base_focus == BaseFocus::Coco
                            && self.coco.chat_focus == ChatFocus::Composer
                        {
                            self.coco.draft.insert_str(&text);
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
                                    let normalized =
                                        corral_core::chat_projection::normalize_chat_line_endings(
                                            &text,
                                        );
                                    let draft = self.chat_drafts.entry(sk).or_default();
                                    let (images, body) = split_pasted_images(normalized.as_ref());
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
                            let clean = collapse_paste_single_line(&text);
                            self.filter_query.push_str(&clean);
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
                self.hovered_cell = None;
                self.set_hovering_sidebar(false);
                self.set_hovering_search_results(false);
                // Defer tmux resize + capture until 90ms debounce completes in main loop
                self.dirty = true;
            }
            Action::FocusChanged(focused) => {
                self.window_focused = focused;
                if !focused {
                    self.set_hovering_sidebar(false);
                    self.set_hovering_search_results(false);
                }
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
                    let asst_count = messages
                        .iter()
                        .filter(|m| m.role != "user" && !m.text.trim().is_empty())
                        .count();
                    let last_asst = crate::app::chat_stream::current_reply(&messages);
                    let last_is_asst = messages
                        .last()
                        .is_some_and(|m| m.role != "user" && !m.text.trim().is_empty());
                    self.reconcile_optimistic_messages(&key, &messages);
                    let has_unconfirmed_opt = !self.optimistic_msgs_for(&key).is_empty();
                    let mut turn_reconciled = false;
                    for p in &mut self.panes {
                        if p.session_key == key {
                            let text_matched = !has_unconfirmed_opt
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
                            if has_unconfirmed_opt {
                                // A queued steering message is still waiting to land in persisted
                                // history. Clear any already-persisted streaming draft from the
                                // finishing turn, but keep Working state & polling alive until the
                                // queued message is actually consumed.
                                if !p.chat_streaming_text.is_empty()
                                    && (newly_persisted_reply
                                        || last_asst.is_some_and(|la| {
                                            crate::app::chat_stream::is_already_persisted(
                                                &p.chat_streaming_text,
                                                la,
                                            )
                                        }))
                                {
                                    p.chat_streaming_text.clear();
                                }
                                if asst_count > p.chat_stream_base_assistant_count {
                                    p.chat_stream_base_assistant_count = asst_count;
                                }
                            } else if (has_active_stream_state && (count_advanced || text_matched))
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
            Action::LiveStreamEvent { key, payload } => {
                let op = payload.get("op").and_then(|v| v.as_str()).unwrap_or("");
                let complete = payload
                    .get("complete")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let persisted_reply = self
                    .conversations
                    .get(&key)
                    .and_then(|ms| crate::app::chat_stream::current_reply(ms));
                let mut touched = false;
                let mut need_reload = false;
                for p in &mut self.panes {
                    if p.session_key != key || !p.is_chat_view() {
                        continue;
                    }
                    match op {
                        "replace" => {
                            let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            if !text.is_empty()
                                && persisted_reply.is_some_and(|la| {
                                    crate::app::chat_stream::is_already_persisted(text, la)
                                })
                            {
                                if !p.chat_streaming_text.is_empty() {
                                    p.chat_streaming_text.clear();
                                    touched = true;
                                }
                                if complete {
                                    need_reload = true;
                                }
                                continue;
                            }
                            if p.chat_streaming_text != text {
                                p.chat_streaming_text.clear();
                                p.chat_streaming_text.push_str(text);
                                touched = true;
                            }
                            if complete {
                                need_reload = true;
                            }
                        }
                        "delta" => {
                            let delta = payload.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                            if !delta.is_empty() {
                                let candidate_already_persisted =
                                    persisted_reply.is_some_and(|la| {
                                        let mut merged = String::with_capacity(
                                            p.chat_streaming_text.len() + delta.len(),
                                        );
                                        merged.push_str(&p.chat_streaming_text);
                                        merged.push_str(delta);
                                        crate::app::chat_stream::is_already_persisted(&merged, la)
                                    });
                                if candidate_already_persisted {
                                    if !p.chat_streaming_text.is_empty() {
                                        p.chat_streaming_text.clear();
                                        touched = true;
                                    }
                                } else {
                                    p.chat_streaming_text.push_str(delta);
                                    touched = true;
                                }
                            }
                            if complete {
                                need_reload = true;
                            }
                        }
                        "clear" if !p.chat_streaming_text.is_empty() => {
                            p.chat_streaming_text.clear();
                            touched = true;
                        }
                        _ => {}
                    }
                }
                if touched {
                    self.dirty = true;
                }
                if need_reload && !self.pending_convs.contains(&key) {
                    if let Some(session) = self.data.sessions.get(&key).cloned() {
                        self.chat_fast_poll_until =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(10));
                        self.pending_convs.insert(key);
                        effects.push(Effect::LoadConversation(session));
                    }
                }
            }
            Action::LiveStreamTurnActivity { key } => {
                let has_open_chat = self
                    .panes
                    .iter()
                    .any(|p| p.session_key == key && p.is_chat_view());
                if has_open_chat {
                    self.chat_fast_poll_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(10));
                    if !self.pending_convs.contains(&key) {
                        if let Some(session) = self.data.sessions.get(&key).cloned() {
                            self.pending_convs.insert(key);
                            effects.push(Effect::LoadConversation(session));
                        }
                    }
                }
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
                            if let Some(new_tn) = new_data
                                .sessions
                                .get(&pane.session_key)
                                .and_then(|s| s.hosted_tmux_name.clone())
                            {
                                // Pane restarted under a new tmux session name: adopt it instead of clearing.
                                pane.tmux_name = Some(new_tn);
                                pane.synced_size = None;
                                pane.live_content_ready = false;
                            } else if pane.session_key.starts_with("shell:") {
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
                    } else if !pane.restarting {
                        if let Some(new_tn) = new_data
                            .sessions
                            .get(&pane.session_key)
                            .and_then(|s| s.hosted_tmux_name.clone())
                        {
                            // Re-hydrate open pane as soon as its hosted tmux binding appears/recovers.
                            pane.tmux_name = Some(new_tn);
                            pane.synced_size = None;
                            pane.live_content_ready = false;
                        }
                    }
                }
                let migrated_any = !migrated_keys.is_empty();
                for (old_k, new_k) in migrated_keys {
                    self.migrate_session_chat_state(&old_k, &new_k);
                    self.migrate_stable_order_key(&old_k, &new_k);
                    self.migrate_frozen_row_key(&old_k, &new_k);
                    self.notifications.migrate_key(&old_k, &new_k);
                    if keep.as_deref() == Some(old_k.as_str()) {
                        keep = Some(new_k.clone());
                    }
                    if self.recent_created_keys.remove(&old_k) {
                        self.recent_created_keys.insert(new_k.clone());
                        if self.should_freeze_sidebar() {
                            self.sidebar_deferred_scroll_to_selected = true;
                        } else {
                            self.scroll_to_selected = true;
                        }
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
                if !self.is_demo {
                    self.notifications.observe_workspace(
                        &self.data.sessions,
                        now_epoch(),
                        std::time::Instant::now(),
                    );
                }
                let mut need_freshness_check = false;
                let mut prompt_reload_sessions = Vec::new();
                for pane in &mut self.panes {
                    let has_opt = self
                        .chat_optimistic_msgs
                        .get(&pane.session_key)
                        .is_some_and(|v| !v.is_empty());
                    let s_opt = self.data.sessions.get(&pane.session_key);
                    let still_hosted = pane.tmux_name.is_some()
                        && s_opt.is_some_and(|s| s.live && s.hosted_tmux_name.is_some());
                    if !still_hosted && !pane.pending_launch && !pane.restarting {
                        pane.chat_sending = false;
                        pane.chat_streaming_text.clear();
                        pane.chat_stream_anchor_prompt = None;
                        pane.chat_working_status = None;
                        if has_opt {
                            need_freshness_check = true;
                        }
                    } else if prev_working_keys.contains(&pane.session_key)
                        && s_opt.is_some_and(|s| s.dot != AttentionDot::Working)
                    {
                        pane.chat_sending = false;
                        pane.chat_working_status = None;
                        if !pane.chat_streaming_text.is_empty()
                            || pane.chat_stream_anchor_prompt.is_some()
                            || has_opt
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
                self.rebuild_rows_background(keep.as_deref(), false);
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
                self.rebuild_rows_background(keep.as_deref(), false);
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
                        completion_id: String::new(),
                        terminal_error_retryable: None,
                        event_time: None,
                        question_token: None,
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
                            let had_existing_hits = !slot.is_empty();
                            let mut merged: HashMap<String, SearchHit> = HashMap::new();
                            for existing in slot.iter() {
                                if (valid_keys.contains_key(&existing.key)
                                    || self.extra_search_sessions.contains_key(&existing.key))
                                    && !tombstones.contains(&existing.key)
                                {
                                    merged.insert(existing.key.clone(), existing.clone());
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
                            if self.hovering_search_results && had_existing_hits {
                                self.deferred_search_results = Some(DeferredSearchResults {
                                    query: query.clone(),
                                    hits: out,
                                    total_matched: total,
                                    index_progress,
                                });
                                *searching_disk = false;
                            } else {
                                self.deferred_search_results = None;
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
                            self.rebuild_rows_background(None, true);
                        } else if self.smart_enabled {
                            self.smart_loading = self.smart_snapshot.is_none();
                            effects.push(Effect::ActivateSmartList);
                            self.rebuild_rows_background(None, true);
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
            Action::CocoSnapshotLoaded {
                coco_enabled,
                summary,
                messages,
                latest_proactive_seq,
                latest_proactive_text,
            } => {
                if self.coco_enabled != coco_enabled {
                    self.coco_enabled = coco_enabled;
                    if !coco_enabled && self.coco.active {
                        self.close_coco_surface();
                    }
                    self.rebuild_rows_background(None, false);
                }
                let prev_seq = self.coco.summary.latest_seq;
                let was_working = self.coco.summary.working;
                let was_loaded = self.coco.loaded;
                self.coco.summary = summary;
                self.coco.loaded = true;
                if !messages.is_empty() || !was_loaded {
                    self.coco.messages = messages;
                    if self.coco.stick_bottom {
                        self.coco.scroll_offset = usize::MAX;
                    }
                }
                if self.coco.pending_user_text.is_some()
                    && (self.coco.summary.latest_seq > prev_seq
                        || (was_working && !self.coco.summary.working))
                {
                    self.coco.pending_user_text = None;
                }
                if !self.coco.baseline_seeded {
                    self.coco.last_notified_seq = latest_proactive_seq.unwrap_or(0);
                    self.coco.baseline_seeded = true;
                } else if let Some(pseq) = latest_proactive_seq {
                    if pseq > self.coco.last_notified_seq {
                        self.coco.last_notified_seq = pseq;
                        if self.coco_enabled && !self.coco.active {
                            if let Some(ptext) = latest_proactive_text {
                                self.notifications
                                    .push_coco_proactive(ptext, self.lang.is_zh());
                            }
                        }
                    }
                }
                self.dirty = true;
            }
            Action::CocoTurnFinished { ok, error } => {
                self.coco.summary.working = false;
                if !ok {
                    self.coco.error = error;
                } else {
                    self.coco.error = None;
                    self.coco.pending_user_text = None;
                }
                effects.push(Effect::LoadCocoState);
                self.dirty = true;
            }
            Action::CocoMemoryLoaded { records, status } => {
                if let Some(Modal::CocoMemory {
                    records: ref mut cur_recs,
                    cursor,
                    status: ref mut cur_status,
                    ..
                }) = self.modals.last_mut()
                {
                    *cur_recs = records;
                    if *cursor >= cur_recs.len() {
                        *cursor = cur_recs.len().saturating_sub(1);
                    }
                    *cur_status = status;
                }
                self.dirty = true;
            }
            Action::CocoJobsLoaded { jobs, status } => {
                if let Some(Modal::CocoJobs {
                    jobs: ref mut cur_jobs,
                    cursor,
                    status: ref mut cur_status,
                }) = self.modals.last_mut()
                {
                    *cur_jobs = jobs;
                    if *cursor >= cur_jobs.len() {
                        *cursor = cur_jobs.len().saturating_sub(1);
                    }
                    *cur_status = status;
                }
                self.dirty = true;
            }
            Action::SmartListSnapshot {
                snapshot,
                refreshing,
            } => {
                let was_none = self.smart_snapshot.is_none();
                let has_topic =
                    snapshot
                        .sections
                        .as_ref()
                        .map_or(!snapshot.groups.is_empty(), |sections| {
                            sections
                                .iter()
                                .any(|section| section.is_topic() && !section.sessions.is_empty())
                        });
                let has_ungrouped = !snapshot.fallback_recent.is_empty()
                    || !snapshot.staging_new.is_empty()
                    || snapshot.sections.as_ref().is_some_and(|sections| {
                        sections
                            .iter()
                            .any(|section| section.is_other() && !section.sessions.is_empty())
                    });
                let needs_catchup = was_none
                    && !self.read_only
                    && !self.is_demo
                    && self.smart_enabled
                    && !has_topic
                    && has_ungrouped;
                self.smart_loading = false;
                self.smart_refreshing = refreshing || needs_catchup;
                if self.smart_cache_enabled && !self.is_demo {
                    save_cached_snapshot(&snapshot);
                }
                let prev_grouped_keys = self
                    .smart_snapshot
                    .as_ref()
                    .map(snapshot_topic_keys)
                    .unwrap_or_default();
                let new_grouped_keys = snapshot_topic_keys(&snapshot);
                let promoted_recent_key: Option<String> = self
                    .recent_created_keys
                    .iter()
                    .find(|k| !prev_grouped_keys.contains(*k) && new_grouped_keys.contains(*k))
                    .cloned();
                self.smart_snapshot = Some(snapshot);
                if needs_catchup {
                    effects.push(Effect::RefreshSmartList { force: false });
                }
                if self.is_smart_mode_active() {
                    let active_key = self
                        .panes
                        .get(self.active_pane_idx)
                        .map(|p| p.session_key.clone());
                    let cur_sel = self.selected_session_key();
                    let mut keep_promoted = promoted_recent_key
                        .as_deref()
                        .filter(|pk| {
                            active_key.as_deref() == Some(*pk) || cur_sel.as_deref() == Some(*pk)
                        })
                        .map(str::to_string);
                    if keep_promoted.is_none() {
                        keep_promoted = cur_sel.clone().filter(|k| {
                            new_grouped_keys.contains(k) && !prev_grouped_keys.contains(k)
                        });
                    }
                    if let Some(pk) = keep_promoted.as_deref() {
                        if self.should_freeze_sidebar() {
                            self.sidebar_deferred_scroll_to_selected = true;
                        } else {
                            self.scroll_to_selected = true;
                        }
                        if let Some(snap) = self.smart_snapshot.as_ref() {
                            if let Some(section_id) = snap.section_id_for_key(pk) {
                                self.smart_section_collapsed.insert(section_id, false);
                            }
                        }
                    }
                    self.rebuild_rows_background(keep_promoted.as_deref(), was_none);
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
                self.rebuild_rows_background(None, true);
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
                if self.notifications.advance(now) {
                    changed = true;
                }
                if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                    if let Some(ref mut form) = ns.custom_runtime_form {
                        if form.poll_catalog_if_empty() {
                            changed = true;
                        }
                    }
                }
                if !self.is_demo
                    && self
                        .notifications
                        .poll_settled_aborts(&self.data.sessions, now_epoch(), now)
                {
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
                let has_tmux = !tmux_name.is_empty();
                let mut newly_hosted = false;
                if let Some(s) = self.data.sessions.get_mut(&key) {
                    if has_tmux {
                        if s.hosted_tmux_name.as_deref() != Some(tmux_name.as_str()) {
                            newly_hosted = true;
                        }
                        s.hosted_tmux_name = Some(tmux_name.clone());
                    }
                    s.live = true;
                    s.mtime = now_epoch();
                    if !self.is_demo {
                        s.dot = AttentionDot::Working;
                        s.needs_attention = true;
                    }
                }
                for p in &mut self.panes {
                    if p.session_key == key {
                        if has_tmux {
                            if newly_hosted || p.tmux_name.as_deref() != Some(tmux_name.as_str()) {
                                p.synced_size = None;
                            }
                            p.tmux_name = Some(tmux_name.clone());
                        }
                        p.chat_sending = false;
                        p.detail_stick_bottom = true;
                    }
                }
                if newly_hosted && has_tmux {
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
            Action::ChatSendFailed {
                key,
                opt_id,
                text,
                error,
            } => {
                self.remove_failed_optimistic_message(&key, opt_id, &text);
                for p in &mut self.panes {
                    if p.session_key == key {
                        p.chat_sending = false;
                        p.chat_streaming_text.clear();
                        p.chat_stream_anchor_prompt = None;
                        p.chat_working_status = None;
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
                    model_filter,
                    model_cursor,
                    effort_cursor,
                    column,
                    current_model,
                    current_effort,
                    ..
                }) = self.modals.last_mut()
                {
                    if session_key == &key {
                        let prev_filtered = filtered_model_indices(models, model_filter);
                        let prev_model_idx = prev_filtered.get(*model_cursor).copied();
                        let prev_selected_id = prev_model_idx
                            .and_then(|mi| models.get(mi))
                            .map(|m| m.id.clone());
                        let prev_selected_eff = prev_model_idx
                            .and_then(|mi| models.get(mi))
                            .and_then(|m| m.efforts.get(*effort_cursor).cloned());
                        if !fresh_models.is_empty() {
                            *models = fresh_models;
                        }
                        *current_model = fresh_model.clone();
                        *current_effort = fresh_effort.clone();
                        let new_filtered = filtered_model_indices(models, model_filter);
                        let anchor_model = prev_selected_id.or(fresh_model);
                        *model_cursor = anchor_model
                            .as_deref()
                            .and_then(|am| {
                                new_filtered.iter().position(|&mi| {
                                    models.get(mi).is_some_and(|m| {
                                        crate::app::chat_features::SessionModelInfo::matches_option(
                                            m, am,
                                        )
                                    })
                                })
                            })
                            .unwrap_or_else(|| {
                                (*model_cursor).min(new_filtered.len().saturating_sub(1))
                            });
                        let new_model_idx = new_filtered.get(*model_cursor).copied();
                        *effort_cursor = sync_effort_cursor(
                            models,
                            new_model_idx,
                            prev_selected_eff.as_deref(),
                            current_effort.as_deref(),
                            *effort_cursor,
                        );
                        if new_model_idx
                            .and_then(|mi| models.get(mi))
                            .is_none_or(|m| m.efforts.is_empty())
                        {
                            *column = 0;
                        }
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
                        // Roll back optimistic selection when the worker resolved
                        // authoritative post-failure state.
                        if model.is_some() || effort.is_some() || catalog.is_some() {
                            info.model = model;
                            info.effort = effort;
                            if catalog.is_some() {
                                info.catalog = catalog;
                            }
                        }
                    }
                    self.status_toast = Some(format!("Model switch failed: {err}"));
                } else {
                    let info = crate::app::chat_features::SessionModelInfo {
                        model,
                        effort,
                        catalog,
                        switching: false,
                    };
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
                let comp_meta = self.composer_completion.as_ref().and_then(|comp| {
                    (comp.session_key == key && comp.kind == kind && comp.query == query)
                        .then_some((comp.token_start, comp.token_end))
                });
                if let Some((token_start, token_end)) = comp_meta {
                    let merged = if kind == crate::app::chat_features::CompletionKind::Skill {
                        let is_standalone = self.chat_drafts.get(&key).is_some_and(|d| {
                            panes::is_standalone_slash_token(
                                &d.text,
                                !d.images.is_empty(),
                                token_start,
                                token_end,
                            )
                        });
                        let allow_model_picker = is_standalone
                            && self.lookup_session(&key).is_some_and(|s| {
                                self.runtime_supports_model_picker(&key, &s.runtime)
                            });
                        let builtins = crate::app::chat_features::builtin_slash_command_items(
                            &query,
                            self.lang,
                            allow_model_picker,
                        );
                        crate::app::chat_features::merge_builtin_slash_completions(
                            &query, builtins, items,
                        )
                    } else {
                        items
                    };
                    if let Some(comp) = self.composer_completion.as_mut() {
                        if comp.session_key == key && comp.kind == kind && comp.query == query {
                            comp.items = merged;
                            if comp.cursor >= comp.items.len() {
                                comp.cursor = 0;
                            }
                            self.dirty = true;
                        }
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

    /// Navigates from a clicked notification banner to the target session, clearing
    /// conflicting filters and expanding any collapsed Smart section, Older bucket,
    /// or split group so the target row is visible, selected, opened, and focused.
    pub fn jump_to_notification_session(&mut self, session_key: &str, effects: &mut Vec<Effect>) {
        let Some(session) = self.lookup_session(session_key).cloned() else {
            self.status_toast = Some(self.lang.notification_session_missing().into());
            self.dirty = true;
            return;
        };
        if self.tombstones.contains(session_key) {
            self.status_toast = Some(self.lang.notification_session_missing().into());
            self.dirty = true;
            return;
        }
        let visible: HashSet<String> = self
            .visible_session_entries()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        if !visible.contains(session_key) {
            if !self.filter_query.is_empty() {
                self.filter_query.clear();
            }
            if !self.runtime_filters.is_empty() && !self.runtime_filters.contains(&session.runtime)
            {
                self.runtime_filters.clear();
            }
            if !self.project_filters.is_empty() && !self.session_matches_project_filter(&session) {
                self.project_filters.clear();
            }
            if self.quick_filter != QuickFilterMode::Off {
                self.quick_filter = QuickFilterMode::Off;
            }
        }
        if self.is_smart_mode_active() {
            if let Some(section_id) = self
                .smart_snapshot
                .as_ref()
                .and_then(|snap| snap.section_id_for_key(session_key))
            {
                self.smart_section_collapsed.insert(section_id, false);
            }
        }
        if let Some(g) = self
            .data
            .groups
            .iter_mut()
            .find(|g| g.members.iter().any(|m| m == session_key))
        {
            if g.collapsed {
                g.collapsed = false;
                if !self.read_only {
                    effects.push(Effect::SetGroupCollapsed {
                        group_id: g.group_id.clone(),
                        collapsed: false,
                    });
                }
            }
        }
        self.older_expanded = true;
        self.scroll_to_selected = true;
        self.rebuild_rows(Some(session_key));
        self.open_session_or_group(session_key, true);
        self.base_focus = BaseFocus::Pane(self.active_pane_idx);
        self.flush_visible_read_acks();
        self.collect_missing_pane_effects(effects);
        self.dirty = true;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_reloaded_rehydrates_missing_tmux_name_and_adopts_new_name() {
        let (ws, convs, ansi) = crate::infra::data::build_demo_workspace();
        let mut installed = HashMap::new();
        installed.insert("pi".to_string(), true);
        let mut app = AppState::new(
            ws,
            Palette::dark(),
            convs,
            Some(ansi),
            1.0,
            installed,
            true,
            true,
        );
        let key = "pi:rehydrate-test".to_string();
        let mut item = crate::infra::data::SessionItem {
            key: key.clone(),
            runtime: "pi".into(),
            id: "rehydrate-test".into(),
            path: "/tmp/rehydrate.jsonl".into(),
            project_label: "proj".into(),
            cwd: "/tmp/proj".into(),
            title: "Rehydrate".into(),
            mtime: 100.0,
            live: true,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        };
        app.data.sessions.insert(key.clone(), item.clone());
        app.data.order.insert(0, key.clone());
        app.open_single_pane(&key, false);
        assert_eq!(app.panes[0].tmux_name, None);
        assert!(app.is_pane_external_readonly(0));

        // 1. Hosted binding appears in reloaded workspace -> open pane re-hydrates automatically.
        let mut reload1 = app.data.clone();
        item.hosted_tmux_name = Some("corral-pi-pane1".into());
        reload1.sessions.insert(key.clone(), item.clone());
        app.update(Action::WorkspaceReloaded(reload1));
        assert_eq!(app.panes[0].tmux_name.as_deref(), Some("corral-pi-pane1"));
        assert!(!app.is_pane_external_readonly(0));

        // 2. Hosted pane restarts under a new tmux name -> open pane adopts it instead of clearing.
        let mut reload2 = app.data.clone();
        item.hosted_tmux_name = Some("corral-pi-pane2".into());
        reload2.sessions.insert(key.clone(), item);
        app.update(Action::WorkspaceReloaded(reload2));
        assert_eq!(app.panes[0].tmux_name.as_deref(), Some("corral-pi-pane2"));
        assert!(!app.is_pane_external_readonly(0));
    }

    #[test]
    fn sidebar_hover_freezes_background_rebuilds_until_exit_or_explicit_action() {
        let (ws, convs, ansi) = crate::infra::data::build_demo_workspace();
        let mut installed = HashMap::new();
        installed.insert("claude".to_string(), true);
        let mut app = AppState::new(
            ws,
            Palette::dark(),
            convs,
            Some(ansi),
            1.0,
            installed,
            true,
            true,
        );
        app.smart_enabled = false;
        app.quick_filter = QuickFilterMode::Off;
        app.runtime_filters.clear();
        app.project_filters.clear();
        app.filter_query.clear();
        app.data.groups.clear();
        app.data.pinned_sessions.clear();
        app.data.sessions.clear();
        app.data.order.clear();
        let make_item = |key: &str, title: &str, mtime: f64| crate::infra::data::SessionItem {
            key: key.into(),
            runtime: "claude".into(),
            id: key.into(),
            path: format!("/tmp/{key}.jsonl"),
            project_label: "proj".into(),
            cwd: "/tmp/proj".into(),
            title: title.into(),
            mtime,
            live: true,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        app.data.sessions.insert(
            "claude:a".into(),
            make_item("claude:a", "Alpha", now - 60.0),
        );
        app.data.sessions.insert(
            "claude:b".into(),
            make_item("claude:b", "Beta", now - 120.0),
        );
        app.data.order = vec!["claude:a".into(), "claude:b".into()];
        app.hits.sidebar_rect = ratatui::layout::Rect::new(0, 0, 32, 30);
        app.rebuild_rows(None);

        let initial_keys: Vec<String> = app
            .rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(initial_keys, vec!["claude:a", "claude:b"]);

        // Move pointer into sidebar -> activates hover freeze
        app.set_hovering_sidebar(true);
        assert!(app.hovering_sidebar);

        // Background reload pins claude:b (which would move it to top) and updates claude:a title
        let mut reloaded = app.data.clone();
        if let Some(s) = reloaded.sessions.get_mut("claude:a") {
            s.title = "Updated Title In Place".into();
        }
        reloaded.pinned_sessions.insert("claude:b".into(), 1.0);

        app.update(Action::WorkspaceReloaded(reloaded));

        // Structure stays frozen while pointer hovers, while in-place metadata updates live
        assert!(app.sidebar_rebuild_deferred);
        let frozen_keys: Vec<String> = app
            .rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(frozen_keys, vec!["claude:a", "claude:b"]);
        assert_eq!(
            app.lookup_session("claude:a").map(|s| s.title.as_str()),
            Some("Updated Title In Place")
        );

        // Pointer exits sidebar -> deferred structural mutations flush immediately
        let flushed = app.set_hovering_sidebar(false);
        assert!(flushed);
        assert!(!app.sidebar_rebuild_deferred);
        let flushed_keys: Vec<String> = app
            .rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(flushed_keys, vec!["claude:b", "claude:a"]);
    }

    #[test]
    fn sidebar_hover_freeze_handles_alias_migration_scroll_and_focus_flush() {
        let (ws, convs, ansi) = crate::infra::data::build_demo_workspace();
        let mut installed = HashMap::new();
        installed.insert("claude".to_string(), true);
        let mut app = AppState::new(
            ws,
            Palette::dark(),
            convs,
            Some(ansi),
            1.0,
            installed,
            true,
            true,
        );
        app.smart_enabled = false;
        app.quick_filter = QuickFilterMode::Off;
        app.runtime_filters.clear();
        app.project_filters.clear();
        app.filter_query.clear();
        app.data.groups.clear();
        app.data.pinned_sessions.clear();
        app.data.sessions.clear();
        app.data.order.clear();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let make_item = |key: &str, title: &str, mtime: f64, tmux: Option<&str>| SessionItem {
            key: key.to_string(),
            runtime: "claude".into(),
            id: key.to_string(),
            path: "/tmp/p.jsonl".into(),
            project_label: "p".into(),
            cwd: "/tmp/p".into(),
            title: title.into(),
            mtime,
            live: tmux.is_some(),
            hosted_tmux_name: tmux.map(str::to_string),
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        };
        app.data.sessions.insert(
            "claude:pending-1".into(),
            make_item("claude:pending-1", "Starting", now - 5.0, Some("corral_p1")),
        );
        app.data.sessions.insert(
            "claude:b".into(),
            make_item("claude:b", "Beta", now - 60.0, None),
        );
        app.data.order = vec!["claude:pending-1".into(), "claude:b".into()];
        app.hits.sidebar_rect = ratatui::layout::Rect::new(0, 0, 32, 30);
        app.hits.list_rect = ratatui::layout::Rect::new(0, 5, 32, 25);
        app.rebuild_rows(None);
        app.open_single_pane("claude:pending-1", false);
        app.panes[0].tmux_name = Some("corral_p1".into());

        // Moving mouse over top sidebar header (y=2, outside list_rect) must NOT freeze
        let mut effects = Vec::new();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 10,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            &mut effects,
        );
        assert!(!app.hovering_sidebar);

        // Moving mouse into list_rect (y=10) activates hover freeze
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 10,
                row: 10,
                modifiers: KeyModifiers::NONE,
            },
            &mut effects,
        );
        assert!(app.hovering_sidebar);

        // Provisional -> canonical key migration while hovered updates frozen row in place
        let mut reloaded = app.data.clone();
        reloaded.sessions.remove("claude:pending-1");
        reloaded.sessions.insert(
            "claude:real-1".into(),
            make_item(
                "claude:real-1",
                "Canonical Ready",
                now - 2.0,
                Some("corral_p1"),
            ),
        );
        reloaded.pinned_sessions.insert("claude:b".into(), 1.0);
        reloaded.order = vec!["claude:real-1".into(), "claude:b".into()];
        app.recent_created_keys.insert("claude:pending-1".into());
        app.scroll_to_selected = false;

        app.update(Action::WorkspaceReloaded(reloaded));
        assert!(app.sidebar_rebuild_deferred);
        assert!(
            !app.scroll_to_selected,
            "must not jump scroll while pointer hovers over list"
        );
        assert!(app.sidebar_deferred_scroll_to_selected);
        let frozen_keys: Vec<String> = app
            .rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(frozen_keys, vec!["claude:real-1", "claude:b"]);
        assert_eq!(
            app.lookup_session("claude:real-1")
                .map(|s| s.title.as_str()),
            Some("Canonical Ready")
        );

        // Focus loss flushes deferred rebuild and deferred scroll cleanly
        app.update(Action::FocusChanged(false));
        assert!(!app.hovering_sidebar);
        assert!(!app.sidebar_rebuild_deferred);
        assert!(app.scroll_to_selected);
        let flushed_keys: Vec<String> = app
            .rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(flushed_keys, vec!["claude:b", "claude:real-1"]);
    }

    #[test]
    fn search_modal_hover_freezes_disk_resort_until_pointer_exits() {
        let (ws, convs, ansi) = crate::infra::data::build_demo_workspace();
        let mut installed = HashMap::new();
        installed.insert("claude".to_string(), true);
        let mut app = AppState::new(
            ws,
            Palette::dark(),
            convs,
            Some(ansi),
            1.0,
            installed,
            true,
            true,
        );
        app.data.sessions.clear();
        app.data.order.clear();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let make_item = |key: &str, title: &str| SessionItem {
            key: key.to_string(),
            runtime: "claude".into(),
            id: key.to_string(),
            path: "/tmp/p.jsonl".into(),
            project_label: "p".into(),
            cwd: "/tmp/p".into(),
            title: title.into(),
            mtime: now,
            live: false,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            dot: AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        };
        app.data
            .sessions
            .insert("claude:a".into(), make_item("claude:a", "Alpha"));
        app.data
            .sessions
            .insert("claude:b".into(), make_item("claude:b", "Beta"));
        app.data.order = vec!["claude:a".into(), "claude:b".into()];
        app.push_modal(Modal::Search {
            query: "foo".into(),
            hits: vec![
                SearchHit {
                    key: "claude:a".into(),
                    score: 10,
                    title_indices: vec![],
                    snippet: "a".into(),
                    lines: vec![],
                    total_hits: 1,
                },
                SearchHit {
                    key: "claude:b".into(),
                    score: 5,
                    title_indices: vec![],
                    snippet: "b".into(),
                    lines: vec![],
                    total_hits: 1,
                },
            ],
            cursor: 0,
            searching_disk: true,
            total_matched: 2,
            index_progress: None,
        });
        app.hits.modal_item_rects = vec![(ratatui::layout::Rect::new(5, 5, 40, 2), 0)];

        // Hover over search result list
        let mut effects = Vec::new();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &mut effects,
        );
        assert!(app.hovering_search_results);

        // Disk results arrive ranking claude:b above claude:a -> deferred while hovering
        app.update(Action::FulltextResults {
            query: "foo".into(),
            hits: vec![SearchHit {
                key: "claude:b".into(),
                score: 99,
                title_indices: vec![],
                snippet: "strong match".into(),
                lines: vec![],
                total_hits: 3,
            }],
            extra_sessions: vec![],
            total_matched: 2,
            index_progress: None,
            append: false,
        });
        assert!(app.deferred_search_results.is_some());
        if let Some(Modal::Search { hits, .. }) = app.modals.last() {
            assert_eq!(
                hits.iter().map(|h| h.key.as_str()).collect::<Vec<_>>(),
                vec!["claude:a", "claude:b"]
            );
        } else {
            panic!("expected search modal");
        }

        // Pointer exits search result items -> deferred re-sort flushes immediately
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &mut effects,
        );
        assert!(!app.hovering_search_results);
        assert!(app.deferred_search_results.is_none());
        if let Some(Modal::Search { hits, .. }) = app.modals.last() {
            assert_eq!(
                hits.iter().map(|h| h.key.as_str()).collect::<Vec<_>>(),
                vec!["claude:b", "claude:a"]
            );
        } else {
            panic!("expected search modal");
        }
    }
}
