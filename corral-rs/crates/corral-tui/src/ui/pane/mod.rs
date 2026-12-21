//! Right split-pane grid: incremental `VtScreen` live panes, direct-to-`Buffer`
//! static previews with true cell-accurate selection highlighting, and cached
//! floating `Your prompts` HUD.

use crate::app::state::{
    chat_scrollbar_thumb_bounds, normalize_selection, AppState, BaseFocus, ChatFocus,
    ChatScrollbarHit, ChatToolGroup, HitRegions,
};
use crate::core::i18n::UiLang;
use crate::core::theme::{runtime_display_name, Palette};
use crate::infra::data::{
    AttentionDot, ConversationMessage, PaneViewMode, SessionItem, ToolCallItem,
};
use crate::ui::{
    chat_empty_art, chrome, draw_line_direct, draw_str, draw_vertical_rail, fill_rect, fill_row,
    fit_cell, truncate_ellipsis, wrap_text, CellStyle, RowSpan,
};
use chrono::{Local, TimeZone};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget,
};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod composer;
mod markdown;
mod overlays;
mod question;

use composer::*;
use markdown::*;
use overlays::*;
pub use overlays::{apply_cell_selection, render_update_toast};
use question::*;

/// Canonical human-prompt classification shared with `corral-remote`.
pub use corral_core::prompts::{is_human_user_prompt, is_injected_user_prompt};

pub fn render_right_area(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let pal = app.palette;
    if area.height < 2 || area.width == 0 {
        fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
        return;
    }

    let top_bar_rect = Rect::new(area.x, area.y, area.width, 1);
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);

    chrome::render_top_bar(frame, top_bar_rect, app);

    if app.panes.is_empty() {
        fill_rect(frame.buffer_mut(), body, pal.foreground, pal.background);
        let right_edge = body.x.saturating_add(body.width);
        let msg = if !app
            .data
            .order
            .iter()
            .any(|key| app.lookup_session(key).is_some())
        {
            app.lang.empty_no_sessions()
        } else {
            app.lang.empty_pick_session()
        };
        let wrap_w = (body.width as usize).saturating_sub(4).max(16);
        let wrapped = wrap_text(msg, wrap_w);
        for (i, line) in wrapped.iter().enumerate() {
            let y = body.y.saturating_add(1 + i as u16);
            if y >= body.y.saturating_add(body.height) {
                break;
            }
            draw_str(
                frame.buffer_mut(),
                body.x.saturating_add(2),
                y,
                right_edge,
                line,
                CellStyle::plain(pal.muted, pal.background),
            );
        }
        return;
    }

    let n = app.panes.len();
    let dividers = n.saturating_sub(1) as u16;
    let avail_w = body.width.saturating_sub(dividers);
    let base_w = avail_w / (n as u16);
    let extra = avail_w % (n as u16);

    let mut cur_x = body.x;
    for i in 0..n {
        if i > 0 {
            let div_rect = Rect::new(cur_x, body.y, 1, body.height);
            draw_vertical_rail(
                frame.buffer_mut(),
                div_rect,
                "│",
                pal.panel,
                pal.background,
                Modifier::empty(),
            );
            cur_x = cur_x.saturating_add(1);
        }
        let pw = base_w + u16::from((i as u16) < extra);
        let slot = Rect::new(cur_x, body.y, pw, body.height);
        render_single_pane(frame, slot, app, i);
        cur_x = cur_x.saturating_add(pw);
    }
}

fn chat_column(width: usize) -> (usize, usize) {
    if width >= 100 {
        let col_w = 92;
        ((width - col_w) / 2, col_w)
    } else {
        let pad = usize::from(width >= 10);
        (pad, width.saturating_sub(pad * 2).max(12.min(width)))
    }
}

/// Wraps composer text into visual lines of at most `max_w` display columns,
/// returning `(lines, cursor_row, cursor_col)` for hardware cursor placement.
fn wrap_composer_lines(
    text: &str,
    cursor_byte: usize,
    max_w: usize,
) -> (Vec<String>, usize, usize) {
    let max_w = max_w.max(4);
    let clamped_cursor = cursor_byte.min(text.len());
    let mut lines: Vec<String> = Vec::new();
    let mut cur_line = String::new();
    let mut cur_w = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_placed = false;

    for (bi, ch) in text.char_indices() {
        if ch == '\n' {
            if bi == clamped_cursor {
                cursor_row = lines.len();
                cursor_col = cur_w;
                cursor_placed = true;
            }
            lines.push(std::mem::take(&mut cur_line));
            cur_w = 0;
            continue;
        }
        let cw = ch.width().unwrap_or(0);
        if cur_w + cw > max_w && !cur_line.is_empty() {
            lines.push(std::mem::take(&mut cur_line));
            cur_w = 0;
        }
        if bi == clamped_cursor {
            cursor_row = lines.len();
            cursor_col = cur_w;
            cursor_placed = true;
        }
        cur_line.push(ch);
        cur_w += cw;
    }
    if !cursor_placed {
        cursor_row = lines.len();
        cursor_col = cur_w;
    }
    lines.push(cur_line);
    (lines, cursor_row, cursor_col)
}

#[test]
fn chat_scrollbar_geometry_matches_ratatui_rendering() {
    use crate::app::state::{chat_scrollbar_offset_for_thumb_top, chat_scrollbar_thumb_bounds};
    use ratatui::buffer::Buffer;

    for track_len in 1usize..=12 {
        for view_h in 1usize..=track_len {
            for max_scroll in [1usize, 2, 5, 17, 60, 200] {
                let offsets = [
                    0,
                    max_scroll / 3,
                    max_scroll / 2,
                    max_scroll.saturating_sub(1),
                    max_scroll,
                ];
                for offset in offsets {
                    let mut buf = Buffer::empty(Rect::new(0, 0, 1, track_len as u16));
                    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                        .begin_symbol(None)
                        .end_symbol(None)
                        .track_symbol(Some("│"))
                        .thumb_symbol("┃");
                    let mut state = ScrollbarState::new(max_scroll + 1)
                        .position(offset)
                        .viewport_content_length(view_h);
                    scrollbar.render(Rect::new(0, 0, 1, track_len as u16), &mut buf, &mut state);
                    let (expected_start, expected_len) =
                        chat_scrollbar_thumb_bounds(track_len, view_h, max_scroll, offset);
                    let mut thumb_rows = Vec::new();
                    for y in 0..track_len {
                        let sym = buf[(0, y as u16)].symbol();
                        if sym == "┃" {
                            thumb_rows.push(y);
                        } else {
                            assert_eq!(sym, "│", "track_len={track_len} y={y}");
                        }
                    }
                    assert_eq!(
                        thumb_rows.len(),
                        expected_len,
                        "track={track_len} view={view_h} max={max_scroll} offset={offset}"
                    );
                    assert_eq!(
                        thumb_rows.first().copied().unwrap_or(usize::MAX),
                        expected_start,
                        "track={track_len} view={view_h} max={max_scroll} offset={offset}"
                    );
                }
                let (_, thumb_len) = chat_scrollbar_thumb_bounds(track_len, view_h, max_scroll, 0);
                let max_top = track_len.saturating_sub(thumb_len);
                assert_eq!(
                    chat_scrollbar_offset_for_thumb_top(0, track_len, view_h, max_scroll),
                    0
                );
                if max_top > 0 {
                    assert_eq!(
                        chat_scrollbar_offset_for_thumb_top(max_top, track_len, view_h, max_scroll),
                        max_scroll
                    );
                }
            }
        }
    }
}

#[test]
fn composer_cursor_tracks_wrapped_character() {
    for (text, cursor) in [("abcdx", 4), ("abc图", 3), ("中文a", 6)] {
        let (_, row, col) = wrap_composer_lines(text, cursor, 4);
        assert_eq!((row, col), (1, 0));
    }
    assert_eq!(wrap_composer_lines("ab\nc", 2, 4).2, 2);
}

struct ChatComposerLayout {
    lines: Vec<String>,
    cursor_row: usize,
    cursor_col: usize,
    stop_label: Option<String>,
}

impl ChatComposerLayout {
    fn new(
        text: &str,
        cursor: usize,
        field_w: usize,
        stop_label: Option<String>,
        available_rows: u16,
    ) -> Self {
        let text_w = field_w.saturating_sub(2);
        let stop_label = stop_label.filter(|s| field_w > s.width() + 5);
        let last_w = text_w.saturating_sub(stop_label.as_deref().map_or(0, str::width));
        let wrap_w = if available_rows <= 1 { last_w } else { text_w };
        let (mut lines, mut cursor_row, mut cursor_col) = wrap_composer_lines(text, cursor, wrap_w);
        if last_w < wrap_w {
            // Moving the button to a new final row releases the entire previous row.
            // Reserve that row at the first column exceeding the single-row budget.
            if lines.last().is_some_and(|line| line.width() > last_w) {
                lines.push(String::new());
            }
            // The insertion caret after a full-width final line belongs on the next row.
            if cursor_row + 1 < lines.len() && cursor_col >= text_w && cursor == text.len() {
                cursor_row += 1;
                cursor_col = 0;
            }
        }
        Self {
            lines,
            cursor_row,
            cursor_col,
            stop_label,
        }
    }
}

fn chat_selectable_columns(line: &Line<'_>, pal: &Palette) -> Option<(usize, usize)> {
    if let [lead, left, pad, right] = line.spans.as_slice() {
        let corner = Style::default().fg(pal.chat_user_bg).bg(pal.background);
        let fill = match (left.content.as_ref(), right.content.as_ref()) {
            ("▗", "▖") => Some('▄'),
            ("▝", "▘") => Some('▀'),
            _ => None,
        };
        if lead.content.trim().is_empty()
            && [left, pad, right].iter().all(|span| span.style == corner)
            && fill.is_some_and(|fill| pad.content.chars().all(|ch| ch == fill))
        {
            return None;
        }
    }
    let mut column = 0;
    let mut first = None;
    let mut end = 0;
    for ch in line.spans.iter().flat_map(|span| span.content.chars()) {
        let width = ch.width().unwrap_or(0);
        if width > 0 && !ch.is_whitespace() {
            first.get_or_insert(column);
            end = column + width - 1;
        }
        column += width;
    }
    first.map(|start| (start, end))
}

fn render_single_pane(frame: &mut Frame, area: Rect, app: &mut AppState, idx: usize) {
    let pal = app.palette;
    if area.height < 2 || area.width < 6 {
        fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
        return;
    }

    let is_active_pane = idx == app.active_pane_idx;
    let pane_has_kbd = app.modals.is_empty() && app.base_focus == BaseFocus::Pane(idx);
    let is_terminal = app.panes[idx].is_terminal_view();
    let is_chat = app.panes[idx].is_chat_view()
        && app.panes[idx].startup_failure.is_none()
        && !app.panes[idx].pending_launch;
    let session_key_owned = app.panes[idx].session_key.clone();
    let is_shell = session_key_owned.starts_with("shell:");
    let is_external_readonly = app.is_pane_external_readonly(idx);

    let (col_pad, col_w) = chat_column(area.width as usize);
    let col_x = area.x + col_pad as u16;
    let composer_top_h = u16::from(is_chat && !is_shell && area.height >= 6);
    let composer = if is_chat && area.height >= 5 && !is_external_readonly {
        let (draft_text, cursor_byte) = app
            .chat_drafts
            .get(&session_key_owned)
            .map(|d| d.display())
            .unwrap_or_default();
        let pane = &app.panes[idx];
        let is_running = pane.chat_sending
            || (pane.tmux_name.is_some()
                && (!pane.chat_streaming_text.is_empty()
                    || pane.chat_working_status.is_some()
                    || app.lookup_session(&session_key_owned).is_some_and(|s| {
                        s.live && s.hosted_tmux_name.is_some() && s.dot == AttentionDot::Working
                    })));
        let stop = is_running.then(|| format!(" [{}]", app.lang.chat_stop_btn()));
        Some(ChatComposerLayout::new(
            &draft_text,
            cursor_byte,
            col_w,
            stop,
            area.height.saturating_sub(5 + composer_top_h),
        ))
    } else {
        None
    };
    let composer_h = if let Some(layout) = &composer {
        (layout.lines.len().clamp(1, 5) as u16 + 2)
            .min(area.height.saturating_sub(3 + composer_top_h))
    } else {
        u16::from(is_chat && is_external_readonly && area.height >= 5)
    };

    let bar_rect = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
    let q_runtime = app
        .lookup_session(&session_key_owned)
        .map(|s| s.runtime.clone())
        .unwrap_or_default();
    let max_question_h = area
        .height
        .saturating_sub(1 + composer_h + composer_top_h + 2);
    let question_h = if is_chat && !is_shell {
        question_panel_height(
            &app.panes[idx].question_panel,
            col_w,
            max_question_h,
            &q_runtime,
        )
    } else {
        0
    };
    let comp_top_y = bar_rect.y - composer_h - composer_top_h;
    let content_rect = Rect::new(
        area.x,
        area.y,
        area.width,
        area.height - 1 - composer_h - composer_top_h - question_h,
    );
    let mut chat_scrollbar_reserve = 0u16;

    app.hits.pane_rects.push(content_rect);
    if composer_h > 0 {
        let comp_area = Rect::new(area.x, bar_rect.y - composer_h, area.width, composer_h);
        render_chat_composer(
            frame,
            comp_area,
            col_x,
            col_w,
            app,
            idx,
            pane_has_kbd,
            is_external_readonly,
            composer.as_ref(),
        );
    }
    if question_h > 0 {
        let q_area = Rect::new(area.x, comp_top_y - question_h, area.width, question_h);
        render_question_panel(
            frame.buffer_mut(),
            app,
            QuestionPanelLayout {
                area: q_area,
                col_x,
                col_w,
                idx,
                pane_has_kbd,
                runtime: &q_runtime,
            },
            &pal,
        );
    }

    let norm_sel = app
        .selection
        .filter(|s| s.pane_idx == idx)
        .map(|s| normalize_selection(s.start, s.end));

    if is_terminal {
        let dimmed = !pane_has_kbd;
        let dragging_resizer = app.dragging_resizer;
        let pane = &mut app.panes[idx];
        if !dragging_resizer {
            pane.vt
                .resize(content_rect.width as usize, content_rect.height as usize);
        }
        pane.vt.render_to_buf(
            content_rect,
            frame.buffer_mut(),
            pal.foreground,
            pal.background,
            dimmed,
            norm_sel,
            pal.selection_bg,
        );
    } else if let Some((exit_code, output_tail)) = app.panes[idx].startup_failure.clone() {
        let rt_name = app.panes[idx]
            .pending_runtime
            .clone()
            .or_else(|| {
                app.lookup_session(&session_key_owned)
                    .map(|s| s.runtime.clone())
            })
            .unwrap_or_else(|| "session".to_string());
        render_startup_failure_banner(
            frame.buffer_mut(),
            content_rect,
            &rt_name,
            exit_code,
            &output_tail,
            &pal,
            app.lang,
        );
    } else if app.panes[idx].pending_launch {
        fill_rect(
            frame.buffer_mut(),
            content_rect,
            pal.foreground,
            pal.background,
        );
        let rt_name = app.panes[idx]
            .pending_runtime
            .clone()
            .unwrap_or_else(|| "session".to_string());
        let pending_chat_art = !app.panes[idx].session_key.starts_with("shell:")
            && app.panes[idx].view_mode == PaneViewMode::Chat
            && chat_empty_art::supports_runtime_art(&rt_name);
        if pending_chat_art {
            chat_empty_art::draw_empty_art(frame.buffer_mut(), content_rect, &rt_name, &pal);
            let pane = &mut app.panes[idx];
            pane.detail_offset = 0;
            pane.detail_stick_bottom = true;
            pane.preview_total_lines = 0;
            pane.preview_cached_lines.clear();
            pane.rendered_plain_lines.clear();
            pane.chat_tool_groups.clear();
            pane.preview_prompt_anchors.clear();
            app.preview_plain_stamp.remove(&idx);
        } else {
            let label = app.lang.starting_pending(&rt_name);
            let y = content_rect.y.saturating_add(1);
            if y < content_rect.y.saturating_add(content_rect.height) {
                draw_str(
                    frame.buffer_mut(),
                    content_rect.x.saturating_add(2),
                    y,
                    content_rect.x.saturating_add(content_rect.width),
                    &label,
                    CellStyle::bold(pal.primary, pal.background),
                );
            }
        }
    } else {
        let width_usize = content_rect.width as usize;
        let session_cloned = app.lookup_session(&session_key_owned).cloned();
        if let Some(s) = session_cloned {
            let msg_count = app
                .conversations
                .get(&session_key_owned)
                .map_or(0, Vec::len);
            let has_empty_transcript = is_chat
                && msg_count == 0
                && app.panes[idx].chat_optimistic_msgs.is_empty()
                && app.panes[idx].chat_streaming_text.is_empty();
            let conv_gen = app
                .conv_generations
                .get(&session_key_owned)
                .copied()
                .unwrap_or(0);
            let show_act = app.show_agent_activity;
            let sel_tool = app.panes[idx].chat_selected_tool_group;
            let opt_count = app.panes[idx].chat_optimistic_msgs.len();
            let stream_hash =
                crate::app::chat_stream::streaming_text_hash(&app.panes[idx].chat_streaming_text);
            let content_stale = app.panes[idx].preview_cache_msg_count != msg_count
                || app.panes[idx].preview_cache_gen != conv_gen
                || app.panes[idx].preview_cache_dark != pal.is_dark
                || app.panes[idx].chat_cache_show_activity != show_act
                || app.panes[idx].chat_cache_selected_tool != sel_tool
                || app.panes[idx].chat_cache_optimistic_count != opt_count
                || app.panes[idx].chat_cache_streaming_hash != stream_hash
                || app.panes[idx].preview_cached_lines.is_empty();
            let width_stale = app.panes[idx].preview_cache_width != width_usize;
            let cache_miss = content_stale || (width_stale && !app.dragging_resizer);
            if cache_miss {
                let msgs: &[ConversationMessage] = app
                    .conversations
                    .get(&session_key_owned)
                    .map_or(&[], Vec::as_slice);
                let opt_msgs: &[ConversationMessage] = &app.panes[idx].chat_optimistic_msgs;
                let stream_text: &str = app.panes[idx].chat_streaming_text.as_str();
                let (chat_lines, anchors, tool_groups) = build_chat_lines(
                    &s,
                    msgs,
                    opt_msgs,
                    stream_text,
                    width_usize,
                    show_act,
                    sel_tool,
                    &pal,
                    app.lang,
                );
                let pane = &mut app.panes[idx];
                let old_max_scroll = pane
                    .preview_total_lines
                    .saturating_sub(content_rect.height as usize);
                if pane.preview_total_lines > 0
                    && !pane.detail_stick_bottom
                    && pane.detail_offset >= old_max_scroll
                {
                    pane.detail_stick_bottom = true;
                }
                pane.preview_prompt_anchors = anchors;
                pane.chat_tool_groups = tool_groups;
                if let Some(sel) = pane.chat_selected_tool_group {
                    if sel >= pane.chat_tool_groups.len() {
                        pane.chat_selected_tool_group = None;
                    }
                }
                pane.preview_cached_lines = chat_lines;
                pane.preview_cache_width = width_usize;
                pane.preview_cache_msg_count = msg_count;
                pane.preview_cache_gen = conv_gen;
                pane.preview_cache_dark = pal.is_dark;
                pane.chat_cache_show_activity = show_act;
                pane.chat_cache_selected_tool = pane.chat_selected_tool_group;
                pane.chat_cache_optimistic_count = opt_count;
                pane.chat_cache_streaming_hash = stream_hash;
                app.preview_plain_stamp.remove(&idx);
            }
            let show_working = (composer_top_h == 1 || content_rect.height >= 2)
                && (app.panes[idx].chat_sending
                    || (app.panes[idx].tmux_name.is_some()
                        && (app.panes[idx].chat_working_status.is_some()
                            || (s.live
                                && s.hosted_tmux_name.is_some()
                                && s.dot == AttentionDot::Working))));
            // When `composer_top_h == 1`, `Working…` renders on `comp_top_y` (directly above the
            // composer top rule), so only the 1-row blank breathing gap lives inside `content_rect`.
            // Reuse the last paragraph gap instead of doubling it.
            let reserved = if show_working {
                if composer_top_h == 1 {
                    usize::from(content_rect.height >= 2)
                } else {
                    2
                }
            } else {
                0
            };
            let cached = &app.panes[idx].preview_cached_lines;
            let trailing_gap = show_working && cached.last().is_some_and(|l| l.width() == 0);
            let total_lines = cached.len().saturating_sub(usize::from(trailing_gap));
            app.panes[idx].preview_total_lines = total_lines + reserved;
            let view_h = (content_rect.height as usize).saturating_sub(reserved);
            let max_scroll = total_lines.saturating_sub(view_h);
            if max_scroll == 0 {
                app.panes[idx].detail_stick_bottom = true;
            }
            let offset = if app.panes[idx].detail_stick_bottom {
                max_scroll
            } else {
                app.panes[idx].detail_offset.min(max_scroll)
            };
            app.panes[idx].detail_offset = offset;

            let need_plain = !app.dragging_resizer
                && app.preview_plain_stamp.get(&idx).is_none_or(|st| {
                    st.0 != app.panes[idx].session_key
                        || st.1 != offset
                        || st.2 != view_h
                        || st.3 != total_lines
                });
            if need_plain {
                let end = (offset + view_h).min(total_lines);
                let plain: Vec<String> = app.panes[idx].preview_cached_lines[offset..end]
                    .iter()
                    .map(|l| {
                        let mut s = String::new();
                        for sp in &l.spans {
                            s.push_str(sp.content.as_ref());
                        }
                        s
                    })
                    .collect();
                let sk = app.panes[idx].session_key.clone();
                app.panes[idx].rendered_plain_lines = plain;
                app.preview_plain_stamp
                    .insert(idx, (sk, offset, view_h, total_lines));
            }

            let buf = frame.buffer_mut();
            let cached = &app.panes[idx].preview_cached_lines;
            let end = (offset + view_h).min(total_lines);
            let mut row_i = 0usize;
            for line in &cached[offset..end] {
                let y = content_rect.y + row_i as u16;
                let row_sel = norm_sel.and_then(|(r0, c0, r1, c1)| {
                    let r = row_i as u16;
                    if r < r0 || r > r1 {
                        None
                    } else {
                        let (text_left, text_right) = chat_selectable_columns(line, &pal)?;
                        let s0 = if r == r0 { c0 as usize } else { 0 }.max(text_left);
                        let s1 = if r == r1 { c1 as usize } else { usize::MAX }.min(text_right);
                        (s0 <= s1).then_some((s0, s1))
                    }
                });
                draw_line_direct(
                    buf,
                    RowSpan::new(
                        content_rect.x,
                        y,
                        content_rect.x.saturating_add(content_rect.width),
                    ),
                    line,
                    pal.foreground,
                    pal.background,
                    row_sel,
                    pal.selection_bg,
                );
                row_i += 1;
            }
            if row_i < view_h {
                fill_rect(
                    buf,
                    Rect::new(
                        content_rect.x,
                        content_rect.y + row_i as u16,
                        content_rect.width,
                        (view_h - row_i) as u16,
                    ),
                    pal.foreground,
                    pal.background,
                );
            }
            if has_empty_transcript {
                let empty_viewport = Rect::new(
                    content_rect.x,
                    content_rect.y,
                    content_rect.width,
                    view_h.min(content_rect.height as usize) as u16,
                );
                chat_empty_art::draw_empty_art(buf, empty_viewport, &s.runtime, &pal);
            }

            // Register clickable hit regions for visible collapsed tool capsules
            for (gi, g) in app.panes[idx].chat_tool_groups.iter().enumerate() {
                if g.line_start >= offset && g.line_start < offset + view_h {
                    let y = content_rect.y + (g.line_start - offset) as u16;
                    app.hits.chat_tool_capsule_rects.push((
                        Rect::new(col_x, y, (col_w as u16).min(content_rect.width), 1),
                        idx,
                        gi,
                    ));
                }
            }

            // Render blank breathing gap (when working) and `[↓ Latest]` inside `content_rect`,
            // plus the unified composer-top row (`Working…` left, clickable `◇ Model` right).
            let col_right = (col_x + col_w as u16).min(content_rect.x + content_rect.width);
            if show_working && reserved > 0 {
                let gap_y = content_rect.y + content_rect.height - reserved as u16;
                fill_rect(
                    buf,
                    Rect::new(content_rect.x, gap_y, content_rect.width, reserved as u16),
                    pal.foreground,
                    pal.background,
                );
            }
            if !app.panes[idx].detail_stick_bottom && offset < max_scroll && view_h >= 1 {
                let latest_y = content_rect.y + (view_h - 1) as u16;
                let pill = format!(" {} ", app.lang.chat_latest_btn());
                let pw = pill.width() as u16;
                if col_right.saturating_sub(col_x) >= pw {
                    let px = col_right - pw;
                    draw_str(
                        buf,
                        px,
                        latest_y,
                        col_right,
                        &pill,
                        CellStyle::bold(pal.primary, pal.chat_capsule_bg),
                    );
                    app.hits
                        .chat_latest_rects
                        .push((Rect::new(px, latest_y, pw, 1), idx));
                }
            }
            let status_row_y = if composer_top_h == 1 {
                Some(comp_top_y)
            } else if content_rect.height >= 2 {
                Some(content_rect.y + content_rect.height - 1)
            } else {
                None
            };
            if let Some(sy) = status_row_y {
                if composer_top_h == 1 {
                    fill_row(buf, area.x, sy, area.width, pal.foreground, pal.background);
                }
                let mut status_right = col_right;
                if composer_top_h == 1 {
                    let empty = crate::app::chat_features::SessionModelInfo::default();
                    let info = app.session_models.get(&session_key_owned).unwrap_or(&empty);
                    let row_w = col_right.saturating_sub(col_x) as usize;
                    let avail_for_model = row_w.saturating_sub(if show_working { 14 } else { 0 });
                    let neutral = info.model.is_none() && !info.switching;
                    let full_badge = if neutral {
                        Some(app.lang.chat_model_label().to_owned())
                    } else {
                        info.format_badge(false)
                    };
                    let compact_badge = if neutral {
                        full_badge.clone()
                    } else {
                        info.format_badge(true)
                    };
                    let chosen_lbl = full_badge
                        .as_deref()
                        .filter(|lbl| lbl.width() + 2 <= avail_for_model)
                        .or_else(|| {
                            compact_badge
                                .as_deref()
                                .filter(|lbl| lbl.width() + 2 <= avail_for_model)
                        })
                        .or_else(|| {
                            (avail_for_model >= app.lang.chat_model_label().width() + 2)
                                .then(|| app.lang.chat_model_label())
                        });
                    if let Some(lbl) = chosen_lbl {
                        let pw = (2 + lbl.width()) as u16; // `◇ {lbl}` flush right
                        let mx = col_right.saturating_sub(pw);
                        let mut x = mx;
                        x = draw_str(
                            buf,
                            x,
                            sy,
                            col_right,
                            "◇ ",
                            CellStyle::plain(pal.primary, pal.background),
                        );
                        if let Some((model_part, effort_part)) = lbl.split_once(" · ") {
                            x = draw_str(
                                buf,
                                x,
                                sy,
                                col_right,
                                model_part,
                                CellStyle::bold(pal.foreground, pal.background),
                            );
                            x = draw_str(
                                buf,
                                x,
                                sy,
                                col_right,
                                " · ",
                                CellStyle::plain(pal.muted, pal.background),
                            );
                            draw_str(
                                buf,
                                x,
                                sy,
                                col_right,
                                effort_part,
                                CellStyle::plain(pal.primary, pal.background),
                            );
                        } else {
                            draw_str(
                                buf,
                                x,
                                sy,
                                col_right,
                                lbl,
                                CellStyle::bold(pal.foreground, pal.background),
                            );
                        }
                        app.hits
                            .pane_model_rects
                            .push((Rect::new(mx, sy, pw, 1), idx));
                        status_right = mx.saturating_sub(2);
                    }
                }
                if show_working && status_right > col_x + 3 {
                    let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                    let tick = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis())
                        / 120) as usize;
                    let sp = frames[tick % frames.len()];
                    let status = app.panes[idx]
                        .chat_working_status
                        .as_deref()
                        .unwrap_or(app.lang.chat_activity_working());
                    let fitted =
                        truncate_ellipsis(status, status_right.saturating_sub(col_x + 3) as usize);
                    draw_str(
                        buf,
                        col_x,
                        sy,
                        status_right,
                        &format!(" {sp} {fitted}"),
                        CellStyle::bold(pal.primary, pal.background),
                    );
                }
            }

            // Chat scrollbar hugs the right edge of the centered chat text column
            // at the first unused column after `chat_column`, so transcript wrapping
            // and text columns never shift. It spans only the transcript viewport
            // (never the working footer or composer).
            let free_cols = (area.width as usize).saturating_sub(col_pad + col_w);
            if is_chat && max_scroll > 0 && view_h > 0 && free_cols > 0 {
                let lane = Rect::new(
                    col_x + col_w as u16,
                    content_rect.y,
                    1,
                    view_h.min(u16::MAX as usize) as u16,
                );
                let hot_width = if free_cols >= 2 { 2 } else { 1 };
                let hot_lane = Rect::new(lane.x, lane.y, hot_width, lane.height);
                let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .track_symbol(Some("│"))
                    .track_style(Style::default().fg(pal.time_tiers[3]).bg(pal.background))
                    .thumb_symbol("┃")
                    .thumb_style(Style::default().fg(pal.muted).bg(pal.background));
                let mut state = ScrollbarState::new(max_scroll + 1)
                    .position(offset)
                    .viewport_content_length(view_h);
                scrollbar.render(lane, buf, &mut state);
                let (thumb_start, thumb_len) =
                    chat_scrollbar_thumb_bounds(lane.height as usize, view_h, max_scroll, offset);
                let expanded = app
                    .dragging_chat_scrollbar
                    .is_some_and(|d| d.pane_idx == idx)
                    || app.hovering_chat_scrollbar == Some(idx);
                if expanded {
                    let track_style = CellStyle::plain(pal.time_tiers[3], pal.background);
                    let thumb_style = CellStyle::plain(pal.muted, pal.background);
                    if hot_width == 2 {
                        let blank_style = CellStyle::plain(pal.foreground, pal.background);
                        for row in 0..lane.height {
                            let y = lane.y + row;
                            let in_thumb = row as usize >= thumb_start
                                && (row as usize) < thumb_start + thumb_len;
                            if in_thumb {
                                draw_str(buf, lane.x, y, lane.x + 1, "▐", thumb_style);
                                draw_str(buf, lane.x + 1, y, lane.x + 2, "▌", thumb_style);
                            } else {
                                draw_str(buf, lane.x, y, lane.x + 1, "│", track_style);
                                draw_str(buf, lane.x + 1, y, lane.x + 2, " ", blank_style);
                            }
                        }
                    } else {
                        for row in thumb_start..thumb_start + thumb_len {
                            draw_str(
                                buf,
                                lane.x,
                                lane.y + row as u16,
                                lane.x + 1,
                                "█",
                                thumb_style,
                            );
                        }
                    }
                }
                app.hits.chat_scrollbar_hits.push(ChatScrollbarHit {
                    pane_idx: idx,
                    lane,
                    hot_lane,
                    thumb_top: lane.y.saturating_add(thumb_start as u16),
                    thumb_len: thumb_len as u16,
                    max_scroll,
                    view_h,
                });
                chat_scrollbar_reserve = free_cols as u16;
            } else if app.hovering_chat_scrollbar == Some(idx) {
                // The pane no longer renders a scrollbar (fit/terminal/no free column).
                app.hovering_chat_scrollbar = None;
            }
        } else {
            fill_rect(
                frame.buffer_mut(),
                content_rect,
                pal.foreground,
                pal.background,
            );
        }
    }

    // Floating `/` skill & `@` file completion popup anchored above the composer
    if is_chat && content_rect.height >= 4 && content_rect.width >= 20 {
        if let Some(comp) = app
            .composer_completion
            .as_ref()
            .filter(|c| c.pane_idx == idx && !c.items.is_empty())
        {
            render_composer_completion_popup(
                frame.buffer_mut(),
                content_rect,
                col_x,
                col_w,
                comp,
                &pal,
                &mut app.hits,
            );
        }
    }

    // Floating top-right `Your prompts` HUD with cached prompt indices (O(1) per frame!)
    let session_key = app.panes[idx].session_key.clone();
    if content_rect.width >= 24 && content_rect.height >= 4 {
        if let Some(msgs) = app.conversations.get(&session_key) {
            let msg_len = msgs.len();
            let cache_valid = app
                .hud_prompt_cache
                .get(&session_key)
                .is_some_and(|(cached_len, _)| *cached_len == msg_len);
            if !cache_valid {
                let indices: Vec<usize> = msgs
                    .iter()
                    .enumerate()
                    .filter_map(|(mi, m)| is_human_user_prompt(&m.role, &m.text).then_some(mi))
                    .collect();
                app.hud_prompt_cache
                    .insert(session_key.clone(), (msg_len, indices));
            }
            if let Some((_, prompt_indices)) = app.hud_prompt_cache.get(&session_key) {
                if !prompt_indices.is_empty() {
                    let hud_expanded = if content_rect.width < 45 {
                        false
                    } else {
                        match app.hud_overrides.get(&session_key).copied() {
                            Some(v) => v,
                            None => app.panes[idx].hud_expanded && content_rect.width >= 60,
                        }
                    };
                    let hud_scroll = app.panes[idx].hud_scroll;
                    let hud_locating = app.panes[idx].hud_locating;
                    let hud_locate_error = app.panes[idx].hud_locate_error.clone();
                    render_hud(
                        frame,
                        content_rect,
                        msgs,
                        prompt_indices,
                        hud_expanded,
                        is_chat,
                        chat_scrollbar_reserve,
                        hud_scroll,
                        hud_locating,
                        hud_locate_error.as_ref(),
                        is_active_pane,
                        &pal,
                        app.lang,
                        &mut app.hits,
                        idx,
                    );
                }
            }
        }
    }

    // Pane footer bar rendered directly into Buffer (zero String/Paragraph alloc)
    let bar_bg = if is_active_pane {
        pal.pane_active
    } else {
        pal.panel
    };
    let (title, badge_lbl) = {
        let session = app.lookup_session(&session_key);
        let t = session
            .map(|s| s.title.clone())
            .or_else(|| app.panes[idx].pending_runtime.clone())
            .unwrap_or_else(|| session_key.clone());
        let b = session
            .and_then(|s| s.delegated_run.as_ref())
            .map(|r| r.badge_label());
        (t, b)
    };
    let cur_mode = if is_terminal {
        PaneViewMode::Terminal
    } else {
        PaneViewMode::Chat
    };

    let close_btn = " × ";
    let close_w = 3u16;
    let close_x = bar_rect.x + bar_rect.width.saturating_sub(close_w);
    app.hits
        .pane_close_rects
        .push((Rect::new(close_x, bar_rect.y, close_w, 1), idx));

    let buf = frame.buffer_mut();
    let by = bar_rect.y;
    let bar_right = bar_rect.x + bar_rect.width;
    fill_row(buf, bar_rect.x, by, bar_rect.width, pal.foreground, bar_bg);

    // Reserve `close_btn` (`×`) AND clickable mode toggle (non-shell) AND ≥8 cols for title
    let usable_w = close_x.saturating_sub(bar_rect.x + 1) as usize;
    let mut right_edge_x = close_x;

    if !is_shell {
        let chat_lbl = app.lang.chat_mode_label();
        let tui_lbl = app.lang.tui_mode_label();
        let seg_chat = format!(" {chat_lbl} ");
        let seg_tui = format!(" {tui_lbl} ");
        let seg_total_w = 1 + seg_chat.width() + 1 + seg_tui.width() + 1; // `[ Chat │ TUI ]` (close_btn has leading space)
        let single_target = if cur_mode == PaneViewMode::Chat {
            PaneViewMode::Terminal
        } else {
            PaneViewMode::Chat
        };
        let single_lbl = if single_target == PaneViewMode::Terminal {
            format!("[ {tui_lbl} ]")
        } else {
            format!("[ {chat_lbl} ]")
        };

        if usable_w >= seg_total_w + 10 {
            let tx = right_edge_x.saturating_sub(seg_total_w as u16);
            let mut x = tx;
            let muted_st = CellStyle::plain(pal.muted, bar_bg);
            let active_st = CellStyle::bold(pal.primary, bar_bg);
            x = draw_str(buf, x, by, right_edge_x, "[", muted_st);
            let chat_x0 = x;
            let chat_st = if cur_mode == PaneViewMode::Chat {
                active_st
            } else {
                muted_st
            };
            x = draw_str(buf, x, by, right_edge_x, &seg_chat, chat_st);
            let chat_w = x.saturating_sub(chat_x0);
            app.hits.pane_mode_toggle_rects.push((
                Rect::new(chat_x0, by, chat_w, 1),
                idx,
                PaneViewMode::Chat,
            ));
            x = draw_str(buf, x, by, right_edge_x, "│", muted_st);
            let tui_x0 = x;
            let tui_st = if cur_mode == PaneViewMode::Terminal {
                active_st
            } else {
                muted_st
            };
            x = draw_str(buf, x, by, right_edge_x, &seg_tui, tui_st);
            let tui_w = x.saturating_sub(tui_x0);
            app.hits.pane_mode_toggle_rects.push((
                Rect::new(tui_x0, by, tui_w, 1),
                idx,
                PaneViewMode::Terminal,
            ));
            draw_str(buf, x, by, right_edge_x, "]", muted_st);
            right_edge_x = tx;
        } else if usable_w >= single_lbl.width() + 8 {
            let sw = single_lbl.width() as u16;
            let tx = right_edge_x.saturating_sub(sw);
            draw_str(
                buf,
                tx,
                by,
                right_edge_x,
                &single_lbl,
                CellStyle::plain(pal.muted, bar_bg),
            );
            app.hits
                .pane_mode_toggle_rects
                .push((Rect::new(tx, by, sw, 1), idx, single_target));
            right_edge_x = tx;
        }
    }

    // Active model chip renders on the composer top-right row in Chat mode (beside Working…).

    let rem_w = right_edge_x.saturating_sub(bar_rect.x + 1) as usize;
    let hint_core = if app.panes[idx].startup_failure.is_some() {
        " Enter retry "
    } else if app.panes[idx].pending_launch {
        " Starting… "
    } else if app.panes[idx].restarting {
        " Restarting… "
    } else if is_chat
        && pane_has_kbd
        && app.panes[idx].chat_focus == ChatFocus::Transcript
        && !is_external_readonly
    {
        app.lang.chat_transcript_mode_hint()
    } else {
        ""
    };

    let badge_w = badge_lbl.map_or(0, |b| b.width() + 4);
    let full_hint_w = badge_w + hint_core.width();
    let (eff_badge, eff_hint): (Option<&str>, &str) = if rem_w >= full_hint_w + 10 {
        (badge_lbl, hint_core)
    } else {
        (None, "")
    };
    let eff_hint_w = eff_badge.map_or(0, |b| b.width() + 4) + eff_hint.width();
    let hint_x = right_edge_x.saturating_sub(eff_hint_w as u16);
    let title_budget = hint_x.saturating_sub(bar_rect.x + 2) as usize;
    let clipped_title = truncate_ellipsis(&title, title_budget);

    draw_str(
        buf,
        bar_rect.x + 1,
        by,
        hint_x,
        &clipped_title,
        CellStyle::bold(pal.foreground, bar_bg),
    );
    let hint_st = CellStyle::plain(pal.muted, bar_bg);
    let mut hx = hint_x;
    if let Some(bl) = eff_badge {
        hx = draw_str(buf, hx, by, right_edge_x, " · ", hint_st);
        hx = draw_str(buf, hx, by, right_edge_x, bl, hint_st);
        hx = draw_str(buf, hx, by, right_edge_x, " ", hint_st);
    }
    if !eff_hint.is_empty() {
        draw_str(buf, hx, by, right_edge_x, eff_hint, hint_st);
    }
    draw_str(
        buf,
        close_x,
        by,
        bar_right,
        close_btn,
        CellStyle::plain(pal.foreground, bar_bg),
    );
}
