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
    let is_external_readonly = app.is_pane_external_readonly(idx);

    let (col_pad, col_w) = chat_column(area.width as usize);
    let col_x = area.x + col_pad as u16;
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
            area.height.saturating_sub(5),
        ))
    } else {
        None
    };
    let composer_h = if let Some(layout) = &composer {
        (layout.lines.len().clamp(1, 5) as u16 + 2).min(area.height.saturating_sub(3))
    } else {
        u16::from(is_chat && is_external_readonly && area.height >= 5)
    };

    let content_rect = Rect::new(area.x, area.y, area.width, area.height - 1 - composer_h);
    let bar_rect = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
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
            let show_working = content_rect.height >= 2
                && (app.panes[idx].chat_sending
                    || (app.panes[idx].tmux_name.is_some()
                        && (app.panes[idx].chat_working_status.is_some()
                            || (s.live
                                && s.hosted_tmux_name.is_some()
                                && s.dot == AttentionDot::Working))));
            // Include the footer in the scroll extent used by wheel and keyboard.
            // Reuse the last paragraph gap instead of doubling it.
            let reserved = if show_working { 2 } else { 0 };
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

            // The status row belongs to the composer, never to the scrolling transcript.
            if content_rect.height >= 2 {
                let bottom_y = content_rect.y + content_rect.height - 1;
                let col_right = (col_x + col_w as u16).min(content_rect.x + content_rect.width);
                let mut status_right = col_right;
                if show_working {
                    fill_rect(
                        buf,
                        Rect::new(content_rect.x, bottom_y - 1, content_rect.width, 2),
                        pal.foreground,
                        pal.background,
                    );
                }
                if !app.panes[idx].detail_stick_bottom && offset < max_scroll {
                    let pill = format!(" {} ", app.lang.chat_latest_btn());
                    let pw = pill.width() as u16;
                    if col_right.saturating_sub(col_x) >= pw + if show_working { 12 } else { 0 } {
                        let px = col_right - pw;
                        status_right = px;
                        draw_str(
                            buf,
                            px,
                            bottom_y,
                            col_right,
                            &pill,
                            CellStyle::bold(pal.primary, pal.chat_capsule_bg),
                        );
                        app.hits
                            .chat_latest_rects
                            .push((Rect::new(px, bottom_y, pw, 1), idx));
                    }
                }
                if show_working {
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
                        bottom_y,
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
    let is_shell = session_key.starts_with("shell:");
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

    // Chat mode bottom row: display active model & reasoning effort (clickable -> ModelPicker)
    if is_chat && !is_shell {
        {
            let empty = crate::app::chat_features::SessionModelInfo::default();
            let info = app.session_models.get(&session_key).unwrap_or(&empty);
            let avail_for_model = right_edge_x.saturating_sub(bar_rect.x + 1) as usize;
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
                .filter(|lbl| lbl.width() + 4 + 10 <= avail_for_model)
                .or_else(|| {
                    compact_badge
                        .as_deref()
                        .filter(|lbl| lbl.width() + 4 + 8 <= avail_for_model)
                })
                .or_else(|| {
                    (avail_for_model >= app.lang.chat_model_label().width() + 6)
                        .then(|| app.lang.chat_model_label())
                });
            if let Some(lbl) = chosen_lbl {
                let pill = format!("◇ {lbl} ");
                let pw = pill.width() as u16;
                let mx = right_edge_x.saturating_sub(pw);
                let mut x = mx;
                if let Some((model_part, effort_part)) = lbl.split_once(" · ") {
                    x = draw_str(
                        buf,
                        x,
                        by,
                        right_edge_x,
                        "◇ ",
                        CellStyle::plain(pal.primary, bar_bg),
                    );
                    x = draw_str(
                        buf,
                        x,
                        by,
                        right_edge_x,
                        model_part,
                        CellStyle::bold(pal.foreground, bar_bg),
                    );
                    x = draw_str(
                        buf,
                        x,
                        by,
                        right_edge_x,
                        " · ",
                        CellStyle::plain(pal.muted, bar_bg),
                    );
                    draw_str(
                        buf,
                        x,
                        by,
                        right_edge_x,
                        &format!("{effort_part} "),
                        CellStyle::plain(pal.primary, bar_bg),
                    );
                } else {
                    x = draw_str(
                        buf,
                        x,
                        by,
                        right_edge_x,
                        "◇ ",
                        CellStyle::plain(pal.primary, bar_bg),
                    );
                    draw_str(
                        buf,
                        x,
                        by,
                        right_edge_x,
                        &format!("{lbl} "),
                        CellStyle::bold(pal.foreground, bar_bg),
                    );
                }
                app.hits
                    .pane_model_rects
                    .push((Rect::new(mx, by, pw.saturating_sub(1), 1), idx));
                right_edge_x = mx;
            }
        }
    }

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

#[allow(clippy::too_many_arguments)]
fn render_chat_composer(
    frame: &mut Frame,
    area: Rect,
    col_x: u16,
    col_w: usize,
    app: &mut AppState,
    idx: usize,
    pane_has_kbd: bool,
    is_external_readonly: bool,
    layout: Option<&ChatComposerLayout>,
) {
    let pal = app.palette;
    fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);

    let field_x = col_x.max(area.x);
    let field_w = (col_w as u16).min(area.x + area.width - field_x);
    if field_w < 6 {
        return;
    }

    if is_external_readonly {
        let hint = app.lang.chat_external_readonly_hint();
        let clipped = truncate_ellipsis(hint, field_w as usize);
        draw_str(
            frame.buffer_mut(),
            field_x,
            area.y,
            field_x + field_w,
            &clipped,
            CellStyle::plain(pal.muted, pal.background),
        );
        return;
    }

    let field = Rect::new(field_x, area.y, field_w, area.height);
    app.hits.chat_composer_rects.push((field, idx));

    let focused = pane_has_kbd && app.panes[idx].chat_focus == ChatFocus::Composer;
    let border_color = if focused { pal.primary } else { pal.muted };
    let rule = "─".repeat(field.width as usize);
    let rule_style = CellStyle::plain(border_color, pal.background);
    {
        let buf = frame.buffer_mut();
        draw_str(
            buf,
            field.x,
            field.y,
            field.x + field.width,
            &rule,
            rule_style,
        );
        if field.height >= 2 {
            draw_str(
                buf,
                field.x,
                field.y + field.height - 1,
                field.x + field.width,
                &rule,
                rule_style,
            );
        }
    }
    let inner = Rect::new(
        field.x,
        field.y + 1,
        field.width,
        field.height.saturating_sub(2),
    );

    if inner.width < 4 || inner.height == 0 {
        return;
    }

    let Some(layout) = layout else {
        return;
    };
    let buf = frame.buffer_mut();
    let full_right = inner.x + inner.width;
    let last_y = inner.y + inner.height - 1;
    let mut last_right = full_right;
    if let Some(label) = &layout.stop_label {
        let width = label.width() as u16;
        last_right -= width;
        draw_str(
            buf,
            last_right,
            last_y,
            full_right,
            label,
            CellStyle::bold(pal.error, pal.background),
        );
        app.hits
            .chat_stop_rects
            .push((Rect::new(last_right, last_y, width, 1), idx));
    }

    let prompt_x = draw_str(
        buf,
        inner.x,
        inner.y,
        if last_y == inner.y {
            last_right
        } else {
            full_right
        },
        "› ",
        CellStyle::bold(
            if focused { pal.primary } else { pal.muted },
            pal.background,
        ),
    );

    if layout.lines.len() == 1 && layout.lines[0].is_empty() {
        let rt_name = app
            .lookup_session(&app.panes[idx].session_key)
            .map(|s| runtime_display_name(&s.runtime))
            .unwrap_or("Agent");
        let full_ph = app.lang.chat_composer_placeholder(rt_name);
        let short_ph = app.lang.chat_composer_short_placeholder(rt_name);
        let text_w = last_right.saturating_sub(prompt_x) as usize;
        let ph = if full_ph.width() <= text_w {
            full_ph.as_str()
        } else {
            short_ph.as_str()
        };
        let clipped = truncate_ellipsis(ph, text_w);
        draw_str(
            buf,
            prompt_x,
            inner.y,
            last_right,
            &clipped,
            CellStyle::plain(pal.muted, pal.background),
        );
        if focused {
            app.hits.chat_composer_cursor = Some((prompt_x, inner.y));
        }
    } else {
        let vis_h = inner.height as usize;
        let max_scroll = layout.lines.len().saturating_sub(vis_h);
        let mut scroll_top = (layout.cursor_row + 1).saturating_sub(vis_h);
        // When viewing the middle of a long draft, keep a caret that would
        // land under Stop on the preceding full-width row where possible.
        if vis_h > 1
            && scroll_top < max_scroll
            && layout.cursor_row + 1 == scroll_top + vis_h
            && layout.cursor_col >= last_right.saturating_sub(prompt_x) as usize
        {
            scroll_top += 1;
        }
        let plain_st = CellStyle::plain(pal.foreground, pal.background);
        for (vi, line_txt) in layout.lines.iter().skip(scroll_top).take(vis_h).enumerate() {
            let y = inner.y + vi as u16;
            let right = if y == last_y { last_right } else { full_right };
            draw_str(buf, prompt_x, y, right, line_txt, plain_st);
        }
        if focused {
            let cy = inner.y + layout.cursor_row.saturating_sub(scroll_top) as u16;
            let right = if cy == last_y { last_right } else { full_right };
            let cx = (prompt_x + layout.cursor_col as u16).min(right.saturating_sub(1));
            app.hits.chat_composer_cursor = Some((cx, cy));
        }
    }
}

/// Canonical human-prompt classification shared with `corral-remote`.
pub use corral_core::prompts::{is_human_user_prompt, is_injected_user_prompt};

/// Applies true cell-accurate `(r0, c0)..=(r1, c1)` selection background highlighting
/// to static preview lines (splitting spans at exact display column boundaries).
#[allow(dead_code)]
pub fn apply_cell_selection(
    lines: &mut [Line<'static>],
    (r0, c0, r1, c1): (u16, u16, u16, u16),
    sel_bg: Color,
) {
    for (row_i, line) in lines.iter_mut().enumerate() {
        let r = row_i as u16;
        if r < r0 || r > r1 {
            continue;
        }
        let col_start = if r == r0 { c0 as usize } else { 0 };
        let col_end = if r == r1 { c1 as usize } else { usize::MAX };

        let mut new_spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 2);
        let mut col = 0usize;

        for span in &line.spans {
            let base_style = span.style;
            let sel_style = base_style.bg(sel_bg);
            let mut buf = String::new();
            let mut buf_sel = false;

            for ch in span.content.chars() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                let is_sel = col >= col_start && col <= col_end;
                if !buf.is_empty() && is_sel != buf_sel {
                    new_spans.push(Span::styled(
                        std::mem::take(&mut buf),
                        if buf_sel { sel_style } else { base_style },
                    ));
                }
                buf_sel = is_sel;
                buf.push(ch);
                col += cw;
            }
            if !buf.is_empty() {
                new_spans.push(Span::styled(
                    buf,
                    if buf_sel { sel_style } else { base_style },
                ));
            }
        }
        line.spans = new_spans;
    }
}

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn render_startup_failure_banner(
    buf: &mut ratatui::buffer::Buffer,
    rect: Rect,
    runtime: &str,
    exit_code: Option<i32>,
    output_tail: &[String],
    pal: &Palette,
    lang: UiLang,
) {
    fill_rect(buf, rect, pal.foreground, pal.background);
    let max_x = rect.x.saturating_add(rect.width);
    let max_y = rect.y.saturating_add(rect.height);
    let wrap_w = (rect.width as usize).saturating_sub(4).max(16);
    let mut y = rect.y.saturating_add(1);

    let mut push_line = |y: &mut u16, text: &str, st: CellStyle| {
        for seg in wrap_text(text, wrap_w) {
            if *y >= max_y {
                return;
            }
            draw_str(buf, rect.x.saturating_add(2), *y, max_x, &seg, st);
            *y = y.saturating_add(1);
        }
    };

    let mut headline = format!("⚠ {}", lang.startup_failed_headline(runtime));
    if let Some(code) = exit_code {
        headline.push_str(&format!(" (exit {code})"));
    }
    push_line(
        &mut y,
        &headline,
        CellStyle::bold(pal.error, pal.background),
    );
    y = y.saturating_add(1);

    if y < max_y {
        push_line(
            &mut y,
            lang.startup_last_output(),
            CellStyle::bold(pal.muted, pal.background),
        );
    }
    if output_tail.is_empty() {
        push_line(
            &mut y,
            lang.startup_no_output(),
            CellStyle::plain(pal.muted, pal.background),
        );
    } else {
        for line in output_tail.iter().take(12) {
            push_line(
                &mut y,
                line,
                CellStyle::plain(pal.foreground, pal.background),
            );
        }
    }
    y = y.saturating_add(1);
    if y < max_y {
        push_line(
            &mut y,
            lang.startup_restart_hint(),
            CellStyle::bold(pal.primary, pal.background),
        );
    }
}

pub fn render_update_toast(frame: &mut Frame, area: Rect, app: &mut AppState) {
    app.hits.update_toast_rect = Rect::default();
    app.hits.update_toast_close_rect = Rect::default();
    if app.update_dismissed {
        return;
    }
    let Some(offer) = app.update_offer.as_ref() else {
        return;
    };
    if area.width < 32 || area.height < 4 {
        return;
    }
    let label = if offer.ready {
        app.lang.update_ready_label(&offer.latest)
    } else {
        app.lang.update_available_label(&offer.latest)
    };
    let close_txt = " × ";
    let toast_w =
        (label.width() + close_txt.width() + 2).min((area.width as usize).saturating_sub(2)) as u16;
    let toast_x = area.x + area.width.saturating_sub(toast_w + 1);
    let toast_y = area.y + area.height.saturating_sub(2);
    let toast_rect = Rect::new(toast_x, toast_y, toast_w, 1);
    let close_x = toast_x + toast_w.saturating_sub(close_txt.width() as u16);
    let close_rect = Rect::new(close_x, toast_y, close_txt.width() as u16, 1);

    app.hits.update_toast_rect = toast_rect;
    app.hits.update_toast_close_rect = close_rect;

    let pal = app.palette;
    let buf = frame.buffer_mut();
    fill_row(buf, toast_x, toast_y, toast_w, pal.foreground, pal.panel);
    let body_budget = close_x.saturating_sub(toast_x + 1) as usize;
    let clipped = truncate_ellipsis(&label, body_budget);
    draw_str(
        buf,
        toast_x + 1,
        toast_y,
        close_x,
        &clipped,
        CellStyle::bold(pal.primary, pal.panel),
    );
    draw_str(
        buf,
        close_x,
        toast_y,
        toast_x + toast_w,
        close_txt,
        CellStyle::plain(pal.muted, pal.panel),
    );
}

#[allow(clippy::too_many_arguments)]
fn render_hud(
    frame: &mut Frame,
    pane_rect: Rect,
    msgs: &[ConversationMessage],
    prompt_indices: &[usize],
    hud_expanded: bool,
    is_chat: bool,
    reserve_right: u16,
    hud_scroll: usize,
    hud_locating: Option<(usize, std::time::Instant)>,
    hud_locate_error: Option<&(usize, String, std::time::Instant)>,
    is_active: bool,
    pal: &Palette,
    lang: UiLang,
    hits: &mut HitRegions,
    pane_idx: usize,
) {
    let p_count = prompt_indices.len();
    let pane_w = pane_rect.width as usize;
    let reserve = (reserve_right as usize).min(pane_rect.width.saturating_sub(1) as usize);
    let avail_w = pane_w.saturating_sub(reserve);
    if avail_w < 20 {
        return;
    }
    let hud_right = pane_rect.x + pane_rect.width.saturating_sub(reserve as u16);
    let bg = if is_active {
        pal.hud_active_bg
    } else {
        pal.hud_bg
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(14);
    let max_w: usize;
    let hud_w: u16;
    let hud_x: u16;
    let hud_y = pane_rect.y;

    if !hud_expanded {
        let spinner_suffix = hud_locating.map(|(_, started)| {
            let idx = (started.elapsed().as_millis() / 80) as usize % SPINNER_FRAMES.len();
            format!(" {} ", SPINNER_FRAMES[idx])
        });
        let header_lbl = match spinner_suffix {
            Some(sp) => format!(" ▶ {}{}", lang.prompts_short(p_count), sp),
            None => format!(" ▶ {} ", lang.prompts_short(p_count)),
        };
        if is_chat || pane_w < 68 {
            // Narrow / split pane: render a compact 1-row pill flush right so it never buries
            // the session title (row 1) or conversation body (row 2+).
            max_w = header_lbl.width().min(avail_w.saturating_sub(4));
            hud_w = max_w as u16;
            hud_x = hud_right.saturating_sub(hud_w);
            lines.push(Line::from(Span::styled(
                fit_cell(&header_lbl, max_w),
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )));
        } else {
            let first_lbl = lang.first_label();
            let latest_lbl = lang.latest_label();
            let lbl_w = first_lbl.width().max(latest_lbl.width()) + 1;
            let first_txt = msgs[prompt_indices[0]].text.lines().next().unwrap_or("");
            let latest_txt = msgs[*prompt_indices.last().unwrap()]
                .text
                .lines()
                .next()
                .unwrap_or("");
            let natural_w = header_lbl
                .width()
                .max(lbl_w + first_txt.width() + 1)
                .max(lbl_w + latest_txt.width() + 1);
            // Never occupy more than half the pane width (and cap at 46 cells)
            max_w = natural_w
                .min(46)
                .min(avail_w / 2)
                .max(header_lbl.width().min(avail_w.saturating_sub(2)));
            hud_w = max_w as u16;
            // Flush right (before any reserved scrollbar lane) so zero stray
            // characters bleed out past the right edge.
            hud_x = hud_right.saturating_sub(hud_w);
            let val_w = max_w.saturating_sub(lbl_w + 1);
            lines.push(Line::from(Span::styled(
                fit_cell(&header_lbl, max_w),
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )));
            if p_count > 1 {
                let clipped = truncate_ellipsis(first_txt, val_w);
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {first_lbl}"),
                        Style::default().fg(pal.muted).bg(bg),
                    ),
                    Span::styled(
                        fit_cell(&clipped, val_w + 1),
                        Style::default().fg(pal.foreground).bg(bg),
                    ),
                ]));
            }
            let clipped_latest = truncate_ellipsis(latest_txt, val_w);
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {latest_lbl}"),
                    Style::default().fg(pal.muted).bg(pal.hud_stripe),
                ),
                Span::styled(
                    fit_cell(&clipped_latest, val_w + 1),
                    Style::default().fg(pal.foreground).bg(pal.hud_stripe),
                ),
            ]));
        }
    } else {
        max_w = 52usize.min(avail_w.saturating_sub(2));
        if max_w < 18 {
            return;
        }
        hud_w = max_w as u16;
        hud_x = hud_right.saturating_sub(hud_w);

        let header = format!(" ▼ {}", lang.your_prompts(p_count));
        lines.push(Line::from(Span::styled(
            fit_cell(&truncate_ellipsis(&header, max_w), max_w),
            Style::default()
                .fg(pal.foreground)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        )));
        let max_body = (pane_rect.height as usize).saturating_sub(4).clamp(1, 10);
        let max_scroll = p_count.saturating_sub(max_body);
        let start = max_scroll.saturating_sub(hud_scroll.min(max_scroll));
        let end = (start + max_body).min(p_count);
        let any_ts = prompt_indices[start..end].iter().any(|&mi| {
            msgs[mi]
                .timestamp
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
        });
        for (row_i, p_idx) in (start..end).enumerate() {
            let p = &msgs[prompt_indices[p_idx]];
            let row_bg = if row_i % 2 == 1 { pal.hud_stripe } else { bg };
            let flat_txt: String = p.text.split_whitespace().collect::<Vec<_>>().join(" ");
            let y_pos = hud_y + lines.len() as u16;
            let txt_w = if any_ts {
                max_w.saturating_sub(7)
            } else {
                max_w.saturating_sub(2)
            };
            let mut wrapped_rows = wrap_text(&flat_txt, txt_w.saturating_sub(1).max(8));
            if wrapped_rows.is_empty() {
                wrapped_rows.push(String::new());
            }
            if wrapped_rows.len() > 4 {
                wrapped_rows.truncate(4);
                if let Some(last) = wrapped_rows.last_mut() {
                    *last = truncate_ellipsis(last, txt_w.saturating_sub(1).max(8));
                }
            }
            let mut row_h = wrapped_rows.len() as u16;
            let inline_locating =
                hud_locating
                    .filter(|(li, _)| *li == p_idx)
                    .map(|(_, started)| {
                        let s_idx =
                            (started.elapsed().as_millis() / 80) as usize % SPINNER_FRAMES.len();
                        format!("{} {}", SPINNER_FRAMES[s_idx], lang.locating_prompt())
                    });
            let inline_error = hud_locate_error
                .filter(|(ei, _, _)| *ei == p_idx)
                .map(|(_, reason, _)| format!("✕ {reason}"));
            if inline_locating.is_some() || inline_error.is_some() {
                row_h = row_h.saturating_add(1);
            }
            hits.hud_prompt_rects
                .push((Rect::new(hud_x, y_pos, hud_w, row_h), pane_idx, p_idx));
            let ts = p.timestamp.as_deref().unwrap_or("");
            let short_ts = fit_cell(ts, 5);
            for (wi, seg) in wrapped_rows.iter().enumerate() {
                if any_ts {
                    let prefix = if wi == 0 {
                        format!(" {short_ts} ")
                    } else {
                        "       ".to_string()
                    };
                    lines.push(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(pal.muted).bg(row_bg)),
                        Span::styled(
                            fit_cell(seg, txt_w),
                            Style::default().fg(pal.foreground).bg(row_bg),
                        ),
                    ]));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!(" {}", fit_cell(seg, txt_w)),
                        Style::default().fg(pal.foreground).bg(row_bg),
                    )));
                }
            }
            if let Some(status_txt) = inline_locating {
                let pad = if any_ts { "       " } else { " " };
                lines.push(Line::from(Span::styled(
                    format!("{pad}{}", fit_cell(&status_txt, txt_w)),
                    Style::default()
                        .fg(pal.primary)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                )));
            } else if let Some(err_txt) = inline_error {
                let pad = if any_ts { "       " } else { " " };
                lines.push(Line::from(Span::styled(
                    format!("{pad}{}", fit_cell(&err_txt, txt_w)),
                    Style::default()
                        .fg(pal.warning)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                )));
            }
        }
        let latest_y = hud_y + lines.len() as u16;
        hits.hud_latest_rects
            .push((Rect::new(hud_x, latest_y, hud_w, 1), pane_idx));
        lines.push(Line::from(Span::styled(
            fit_cell(&format!(" {}", lang.back_to_latest()), max_w),
            Style::default()
                .fg(pal.primary)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            fit_cell(&format!(" {}", lang.hud_collapse_hint()), max_w),
            Style::default().fg(pal.muted).bg(bg),
        )));
    }

    let hud_h = (lines.len() as u16).min(pane_rect.height.saturating_sub(1));
    let hud_rect = Rect::new(hud_x, hud_y, hud_w, hud_h);
    hits.hud_rects.push((hud_rect, pane_idx));

    frame.render_widget(Clear, hud_rect);
    frame.render_widget(Paragraph::new(lines), hud_rect);
}

fn format_hhmm(ts_epoch: f64) -> Option<String> {
    if ts_epoch <= 0.0 || !ts_epoch.is_finite() {
        return None;
    }
    let secs = ts_epoch as i64;
    let dt = Local.timestamp_opt(secs, 0).single()?;
    Some(dt.format("%H:%M").to_string())
}

fn summarize_tool_group(tools: &[ToolCallItem], lang: UiLang) -> (String, bool, bool) {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    let mut any_error = false;
    let mut any_running = false;
    for t in tools {
        if t.status == "error" || t.status == "failed" {
            any_error = true;
        }
        if t.status == "running" {
            any_running = true;
        }
        if let Some((_, c)) = counts.iter_mut().find(|(n, _)| *n == t.name.as_str()) {
            *c += 1;
        } else {
            counts.push((t.name.as_str(), 1));
        }
    }
    let breakdown = counts
        .into_iter()
        .take(4)
        .map(|(n, c)| {
            if c > 1 {
                format!("{n} {c}")
            } else {
                n.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let steps_lbl = lang.chat_tool_steps_label(tools.len());
    let summary = if breakdown.is_empty() {
        steps_lbl
    } else {
        format!("{steps_lbl} · {breakdown}")
    };
    (summary, any_error, any_running)
}

#[allow(clippy::too_many_arguments)]
fn build_chat_lines(
    _session: &SessionItem,
    messages: &[ConversationMessage],
    optimistic: &[ConversationMessage],
    streaming_text: &str,
    width: usize,
    show_agent_activity: bool,
    selected_tool_group: Option<usize>,
    pal: &Palette,
    lang: UiLang,
) -> (Vec<Line<'static>>, Vec<usize>, Vec<ChatToolGroup>) {
    let (pad_left, col_w) = if width >= 100 {
        let cw = 92usize;
        ((width - cw) / 2, cw)
    } else {
        let pad = usize::from(width >= 10);
        (pad, width.saturating_sub(pad * 2).max(12))
    };
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut anchors: Vec<usize> = Vec::new();
    let mut tool_groups: Vec<ChatToolGroup> = Vec::new();

    let fg_style = Style::default().fg(pal.foreground);
    let muted_style = Style::default().fg(pal.muted);

    let total_msgs = messages.len() + optimistic.len();
    if total_msgs == 0 && streaming_text.is_empty() {
        // The empty transcript is rendered as runtime Braille art anchored to
        // the actual viewport (never as scrollback lines) in render_single_pane.
        return (out, anchors, tool_groups);
    }

    out.push(Line::raw(""));
    let mut last_ts: Option<f64> = None;
    let mut pending_tools: Vec<ToolCallItem> = Vec::new();
    let mut previous_was_user_bubble = false;

    let flush_tools = |pending: &mut Vec<ToolCallItem>,
                       out: &mut Vec<Line<'static>>,
                       groups: &mut Vec<ChatToolGroup>| {
        if pending.is_empty() {
            return;
        }
        let tools = std::mem::take(pending);
        if !show_agent_activity {
            return;
        }
        let group_idx = groups.len();
        let line_idx = out.len();
        let (summary, any_err, any_run) = summarize_tool_group(&tools, lang);
        let is_selected = selected_tool_group == Some(group_idx);
        let icon = if any_err {
            "▸ ⚠ "
        } else if any_run {
            "⠋ "
        } else {
            "▸ "
        };
        let label = format!(" {icon}{summary} ");
        let clipped = truncate_ellipsis(&label, col_w);
        let bg = if is_selected {
            pal.chat_capsule_active_bg
        } else {
            pal.chat_capsule_bg
        };
        let fg = if any_err {
            pal.error
        } else if is_selected {
            pal.primary
        } else {
            pal.muted
        };
        let st = if is_selected {
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(fg).bg(bg)
        };
        out.push(Line::from(vec![
            Span::raw(" ".repeat(pad_left)),
            Span::styled(clipped, st),
        ]));
        out.push(Line::raw(""));
        groups.push(ChatToolGroup {
            line_start: line_idx,
            line_end: line_idx,
            tools,
        });
    };

    for m in messages.iter().chain(optimistic.iter()) {
        // Subtle centered HH:MM divider on first timestamped message or >= 5 min gap
        if let Some(ts) = m.ts_epoch.filter(|&v| v > 0.0) {
            let need_ts = match last_ts {
                None => true,
                Some(prev) => (ts - prev).abs() >= 300.0,
            };
            if need_ts {
                if let Some(hhmm) = format_hhmm(ts) {
                    flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
                    let lw = hhmm.width();
                    let left = pad_left + col_w.saturating_sub(lw) / 2;
                    out.push(Line::from(vec![
                        Span::raw(" ".repeat(left)),
                        Span::styled(hhmm, muted_style),
                    ]));
                    out.push(Line::raw(""));
                    previous_was_user_bubble = false;
                }
            }
            last_ts = Some(ts);
        }

        if m.role == "user" {
            let group_count = tool_groups.len();
            flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
            previous_was_user_bubble &= tool_groups.len() == group_count;
            let (images, body) = crate::app::state::split_pasted_images(m.text.trim_end());
            let compact;
            let raw_text = if images.is_empty() {
                body
            } else {
                compact = crate::app::state::image_labels(images.len()) + body;
                compact.trim_end()
            };
            if raw_text.is_empty() {
                continue;
            }
            if previous_was_user_bubble {
                // The exposed halves of the previous lower cap and this upper cap
                // already produce a whole row of visual separation.
                out.pop();
            }
            if is_human_user_prompt(&m.role, &m.text) {
                anchors.push(out.len());
            }
            // Rounded, right-aligned bubble with half-cell vertical padding.
            let max_bubble_w = if col_w > 56 {
                (col_w * 72 / 100).max(24).min(col_w)
            } else {
                (col_w * 85 / 100).max(12).min(col_w)
            };
            let max_inner_w = max_bubble_w.saturating_sub(4).max(6);
            let mut wrapped_lines: Vec<String> = Vec::new();
            for raw_l in raw_text.lines() {
                if raw_l.is_empty() {
                    wrapped_lines.push(String::new());
                } else {
                    wrapped_lines.extend(wrap_text(raw_l, max_inner_w));
                }
            }
            if wrapped_lines.is_empty() {
                wrapped_lines.push(String::new());
            }
            let content_max_w = wrapped_lines.iter().map(|l| l.width()).max().unwrap_or(0);
            let bubble_w = (content_max_w + 4).min(max_bubble_w).max(6).min(col_w);
            let bubble_left = pad_left + col_w.saturating_sub(bubble_w);
            let lead_spaces = " ".repeat(bubble_left);
            let bubble_style = Style::default().fg(pal.chat_user_fg).bg(pal.chat_user_bg);
            let cap_style = Style::default().fg(pal.chat_user_bg).bg(pal.background);
            let edge_row = |left, fill: &str, right| {
                Line::from(vec![
                    Span::raw(lead_spaces.clone()),
                    Span::styled(left, cap_style),
                    Span::styled(fill.repeat(bubble_w.saturating_sub(2)), cap_style),
                    Span::styled(right, cap_style),
                ])
            };
            out.push(edge_row("▗", "▄", "▖"));
            // Padded message body rows (2-col left/right breathing room)
            for wl in wrapped_lines {
                let lw = wl.width();
                let right_pad = bubble_w.saturating_sub(2 + lw);
                let mut row_spans: Vec<Span<'static>> = vec![
                    Span::raw(lead_spaces.clone()),
                    Span::styled("  ".to_string(), bubble_style),
                ];
                row_spans.push(Span::styled(wl, bubble_style));
                if right_pad > 0 {
                    row_spans.push(Span::styled(" ".repeat(right_pad), bubble_style));
                }
                out.push(Line::from(row_spans));
            }
            out.push(edge_row("▝", "▀", "▘"));
            out.push(Line::raw(""));
            previous_was_user_bubble = true;
        } else {
            if !m.tools.is_empty() {
                pending_tools.extend(m.tools.iter().cloned());
            }
            let body = m.text.trim();
            if !body.is_empty() {
                let group_count = tool_groups.len();
                flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
                previous_was_user_bubble &= tool_groups.len() == group_count;
                let start = out.len();
                render_chat_markdown_into(
                    body,
                    pad_left,
                    col_w,
                    fg_style,
                    muted_style,
                    pal,
                    &mut out,
                );
                if out.len() > start {
                    out.push(Line::raw(""));
                    previous_was_user_bubble = false;
                }
            }
        }
    }

    flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
    let stream_body = streaming_text.trim();
    let last_persisted_asst = if optimistic.is_empty() {
        crate::app::chat_stream::current_reply(messages)
    } else {
        None
    };
    let stream_is_dup = !stream_body.is_empty()
        && last_persisted_asst
            .is_some_and(|la| crate::app::chat_stream::is_already_persisted(stream_body, la));
    if !stream_body.is_empty() && !stream_is_dup {
        let stabilized = crate::app::chat_stream::stabilize_streaming_markdown(stream_body);
        let before_len = out.len();
        render_chat_markdown_into(
            &stabilized,
            pad_left,
            col_w,
            fg_style,
            muted_style,
            pal,
            &mut out,
        );
        if out.len() > before_len {
            if let Some(last_line) = out.last_mut() {
                last_line
                    .spans
                    .push(Span::styled(" ▍", Style::default().fg(pal.primary)));
            }
            out.push(Line::raw(""));
        }
    }
    (out, anchors, tool_groups)
}

fn parse_inline_md_spans(line: &str, base_style: Style, pal: &Palette) -> Vec<Span<'static>> {
    if line.is_empty() {
        return Vec::new();
    }
    if !line.bytes().any(|b| matches!(b, b'`' | b'*' | b'_')) {
        return vec![Span::styled(line.to_string(), base_style)];
    }
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut buf = String::new();
    while i < n {
        if chars[i] == '`' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '`') {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                }
                let code: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                spans.push(Span::styled(
                    code,
                    Style::default().fg(pal.primary).bg(pal.surface),
                ));
                i += end_rel + 2;
                continue;
            }
        }
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end_rel) = chars[i + 2..].windows(2).position(|w| w == ['*', '*']) {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                }
                let bold_txt: String = chars[i + 2..i + 2 + end_rel].iter().collect();
                spans.push(Span::styled(
                    bold_txt,
                    base_style.add_modifier(Modifier::BOLD),
                ));
                i += end_rel + 4;
                continue;
            }
        }
        if chars[i] == '*' && (i + 1 < n && chars[i + 1] != ' ') {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '*') {
                if end_rel > 0 && chars[i + end_rel] != ' ' {
                    if !buf.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                    }
                    let italic_txt: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                    spans.push(Span::styled(
                        italic_txt,
                        base_style.add_modifier(Modifier::ITALIC),
                    ));
                    i += end_rel + 2;
                    continue;
                }
            }
        }
        let prev_is_word = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        if chars[i] == '_'
            && !prev_is_word
            && (i + 1 < n && chars[i + 1] != ' ' && chars[i + 1] != '_')
        {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '_') {
                let after = i + 2 + end_rel;
                let next_is_word = after < n && chars[after].is_alphanumeric();
                if end_rel > 0 && !next_is_word && chars[i + end_rel] != ' ' {
                    if !buf.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                    }
                    let italic_txt: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                    spans.push(Span::styled(
                        italic_txt,
                        base_style.add_modifier(Modifier::ITALIC),
                    ));
                    i += end_rel + 2;
                    continue;
                }
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, base_style));
    }
    spans
}

// Blank Markdown formatting at visual block boundaries must not stack with the
// chat separator; internal paragraph gaps and painted code rows are preserved.
fn render_chat_markdown_into(
    text: &str,
    pad_left: usize,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let start = out.len();
    render_markdown_into(text, pad_left, body_w, fg_style, muted_style, pal, out);
    let unpainted = |line: &Line<'_>| {
        line.style.bg.is_none()
            && line
                .spans
                .iter()
                .all(|span| span.style.bg.is_none() && span.content.trim().is_empty())
    };
    while out.len() > start && out.last().is_some_and(unpainted) {
        out.pop();
    }
    let leading = out[start..]
        .iter()
        .take_while(|line| unpainted(line))
        .count();
    out.drain(start..start + leading);
}

fn render_markdown_into(
    text: &str,
    pad_left: usize,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let mut in_code_fence = false;
    let code_bar_style = Style::default().fg(pal.primary).bg(pal.chat_code_bg);
    let code_style = Style::default().fg(pal.foreground).bg(pal.chat_code_bg);
    let code_hdr_style = Style::default().fg(pal.muted).bg(pal.chat_code_bg);
    let indent = " ".repeat(pad_left);

    let raw_lines: Vec<&str> = text.lines().collect();
    let mut line_idx = 0usize;
    while line_idx < raw_lines.len() {
        let raw_line = raw_lines[line_idx];
        line_idx += 1;
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code_fence {
                in_code_fence = true;
                let lang = rest.trim();
                if !lang.is_empty() {
                    let hdr = format!(" {} ", truncate_ellipsis(lang, body_w.saturating_sub(3)));
                    let fill = body_w.saturating_sub(1 + hdr.width());
                    out.push(Line::from(vec![
                        Span::raw(indent.clone()),
                        Span::styled("▎", code_bar_style),
                        Span::styled(format!("{hdr}{}", " ".repeat(fill)), code_hdr_style),
                    ]));
                }
            } else {
                in_code_fence = false;
            }
            continue;
        }
        if in_code_fence {
            let inner_w = body_w.saturating_sub(3).max(12);
            for wrapped in wrap_text(raw_line, inner_w) {
                let lw = wrapped.width();
                let fill = body_w.saturating_sub(2 + lw);
                out.push(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("▎", code_bar_style),
                    Span::styled(format!(" {wrapped}{}", " ".repeat(fill)), code_style),
                ]));
            }
            continue;
        }
        // GFM Markdown table block: header row + `| --- |` delimiter row + body rows
        if line_idx < raw_lines.len() {
            if let Some(aligns) = parse_md_table_delimiter(raw_lines[line_idx]) {
                if let Some(header_cells) = parse_md_table_row(raw_line) {
                    if !header_cells.is_empty() && !aligns.is_empty() {
                        line_idx += 1; // consume delimiter row
                        let mut body_rows: Vec<Vec<String>> = Vec::new();
                        while line_idx < raw_lines.len() {
                            let candidate = raw_lines[line_idx];
                            let ct = candidate.trim();
                            if ct.is_empty()
                                || ct.starts_with("```")
                                || ct.starts_with('#')
                                || ct == "---"
                                || ct == "***"
                                || ct == "___"
                                || !ct.contains('|')
                            {
                                break;
                            }
                            if let Some(row_cells) = parse_md_table_row(candidate) {
                                body_rows.push(row_cells);
                                line_idx += 1;
                            } else {
                                break;
                            }
                        }
                        render_md_table_into(
                            &header_cells,
                            &aligns,
                            &body_rows,
                            &indent,
                            body_w,
                            fg_style,
                            muted_style,
                            pal,
                            out,
                        );
                        continue;
                    }
                }
            }
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push(Line::from(vec![
                Span::raw(indent.clone()),
                Span::styled("─".repeat(body_w.min(48)), muted_style),
            ]));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            let h_style = Style::default()
                .fg(pal.primary)
                .add_modifier(Modifier::BOLD);
            for wrapped_spans in
                wrap_styled_spans(parse_inline_md_spans(rest, h_style, pal), body_w)
            {
                let mut spans = vec![Span::raw(indent.clone())];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let q_style = muted_style.add_modifier(Modifier::ITALIC);
            for wrapped_spans in wrap_styled_spans(
                parse_inline_md_spans(rest, q_style, pal),
                body_w.saturating_sub(2).max(12),
            ) {
                let mut spans = vec![
                    Span::raw(indent.clone()),
                    Span::styled("│ ".to_string(), muted_style),
                ];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some((num_prefix, rest)) = split_ordered_list_item(trimmed) {
            let lead = format!("{num_prefix}. ");
            let cont = " ".repeat(lead.width());
            let item_w = body_w.saturating_sub(lead.width()).max(12);
            for (li, wrapped_spans) in
                wrap_styled_spans(parse_inline_md_spans(rest, fg_style, pal), item_w)
                    .into_iter()
                    .enumerate()
            {
                let prefix = if li == 0 {
                    lead.as_str()
                } else {
                    cont.as_str()
                };
                let mut spans = vec![
                    Span::raw(indent.clone()),
                    Span::styled(prefix.to_string(), muted_style),
                ];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            for (li, wrapped_spans) in wrap_styled_spans(
                parse_inline_md_spans(rest, fg_style, pal),
                body_w.saturating_sub(2).max(12),
            )
            .into_iter()
            .enumerate()
            {
                let prefix = if li == 0 { "• " } else { "  " };
                let mut spans = vec![
                    Span::raw(indent.clone()),
                    Span::styled(prefix.to_string(), muted_style),
                ];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        for wrapped_spans in
            wrap_styled_spans(parse_inline_md_spans(raw_line, fg_style, pal), body_w)
        {
            let mut spans = vec![Span::raw(indent.clone())];
            spans.extend(wrapped_spans);
            out.push(Line::from(spans));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MdTableAlign {
    Left,
    Center,
    Right,
}

fn parse_md_table_row(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = if inner.ends_with('|') && !inner.ends_with(r"\|") {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if ch == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_string());
    if cells.len() < 2 && !trimmed.starts_with('|') {
        return None;
    }
    Some(cells)
}

fn parse_md_table_delimiter(line: &str) -> Option<Vec<MdTableAlign>> {
    let cells = parse_md_table_row(line)?;
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in &cells {
        let t = cell.trim();
        if t.is_empty() || !t.contains('-') {
            return None;
        }
        if !t.chars().all(|c| c == '-' || c == ':' || c == ' ') {
            return None;
        }
        let left = t.starts_with(':');
        let right = t.ends_with(':');
        let align = match (left, right) {
            (true, true) => MdTableAlign::Center,
            (false, true) => MdTableAlign::Right,
            _ => MdTableAlign::Left,
        };
        aligns.push(align);
    }
    Some(aligns)
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

fn pad_aligned_spans(
    mut spans: Vec<Span<'static>>,
    col_w: usize,
    align: MdTableAlign,
    pad_style: Style,
) -> Vec<Span<'static>> {
    let w = spans_display_width(&spans);
    let slack = col_w.saturating_sub(w);
    if slack == 0 {
        return spans;
    }
    match align {
        MdTableAlign::Left => {
            spans.push(Span::styled(" ".repeat(slack), pad_style));
            spans
        }
        MdTableAlign::Right => {
            let mut out = Vec::with_capacity(spans.len() + 1);
            out.push(Span::styled(" ".repeat(slack), pad_style));
            out.extend(spans);
            out
        }
        MdTableAlign::Center => {
            let left = slack / 2;
            let right = slack - left;
            let mut out = Vec::with_capacity(spans.len() + 2);
            if left > 0 {
                out.push(Span::styled(" ".repeat(left), pad_style));
            }
            out.extend(spans);
            if right > 0 {
                out.push(Span::styled(" ".repeat(right), pad_style));
            }
            out
        }
    }
}

fn table_cell(row: &[String], c: usize) -> &str {
    row.get(c).map(String::as_str).unwrap_or("")
}

#[allow(clippy::too_many_arguments)]
fn render_md_table_into(
    header: &[String],
    aligns: &[MdTableAlign],
    rows: &[Vec<String>],
    indent: &str,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let ncols = header.len().max(aligns.len());
    if ncols == 0 {
        return;
    }
    let header_style = fg_style.add_modifier(Modifier::BOLD);
    let col_align = |c: usize| aligns.get(c).copied().unwrap_or(MdTableAlign::Left);

    // Measure rendered inline-Markdown display widths (excluding raw `**`/` markers).
    let mut natural_w = vec![3usize; ncols];
    for (c, nw) in natural_w.iter_mut().enumerate() {
        let hw = spans_display_width(&parse_inline_md_spans(
            table_cell(header, c),
            header_style,
            pal,
        ));
        *nw = (*nw).max(hw);
        for row in rows {
            let cw = spans_display_width(&parse_inline_md_spans(table_cell(row, c), fg_style, pal));
            *nw = (*nw).max(cw);
        }
    }

    // Box geometry: `╭─…─┬─…─╮` uses 3 * ncols + 1 border/padding columns.
    let overhead = 3 * ncols + 1;
    let min_col_w: Vec<usize> = natural_w
        .iter()
        .map(|&nw| nw.clamp(10, 14).min(nw.max(3)))
        .collect();
    let min_total_w = overhead + min_col_w.iter().sum::<usize>();

    // Automatic narrow-screen / wide-table fallback: structured vertical key-value list
    if ncols > 6 || min_total_w > body_w || body_w < 24 {
        render_md_table_as_list(
            header,
            rows,
            ncols,
            indent,
            body_w,
            fg_style,
            muted_style,
            pal,
            out,
        );
        return;
    }

    let avail = body_w.saturating_sub(overhead);
    let natural_sum: usize = natural_w.iter().sum();
    let col_widths: Vec<usize> = if natural_sum <= avail {
        natural_w.clone()
    } else {
        let mut widths = min_col_w.clone();
        let mut rem = avail.saturating_sub(widths.iter().sum::<usize>());
        let excess: Vec<usize> = (0..ncols)
            .map(|c| natural_w[c].saturating_sub(widths[c]))
            .collect();
        let excess_sum: usize = excess.iter().sum();
        if rem > 0 && excess_sum > 0 {
            for c in 0..ncols {
                let share = (rem * excess[c] / excess_sum).min(excess[c]);
                widths[c] += share;
            }
            let used: usize = widths.iter().sum();
            rem = avail.saturating_sub(used);
            // Distribute rounding remainder to columns still narrower than natural width
            let mut progress = true;
            while rem > 0 && progress {
                progress = false;
                for c in 0..ncols {
                    if rem == 0 {
                        break;
                    }
                    if widths[c] < natural_w[c] {
                        widths[c] += 1;
                        rem -= 1;
                        progress = true;
                    }
                }
            }
        }
        widths
    };

    let border_line = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let mut s = String::new();
        s.push_str(left);
        for (c, &w) in col_widths.iter().enumerate() {
            if c > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(right);
        Line::from(vec![
            Span::raw(indent.to_string()),
            Span::styled(s, muted_style),
        ])
    };

    let render_row_cells = |row: &[String], base_style: Style| -> Vec<Vec<Vec<Span<'static>>>> {
        (0..ncols)
            .map(|c| {
                let spans = parse_inline_md_spans(table_cell(row, c), base_style, pal);
                wrap_styled_spans(spans, col_widths[c])
            })
            .collect()
    };

    let emit_wrapped_row = |wrapped_cols: &[Vec<Vec<Span<'static>>>],
                            base_style: Style,
                            out: &mut Vec<Line<'static>>| {
        let row_h = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for line_i in 0..row_h {
            let mut line_spans: Vec<Span<'static>> = vec![
                Span::raw(indent.to_string()),
                Span::styled("│", muted_style),
            ];
            for (c, col_lines) in wrapped_cols.iter().enumerate() {
                let cell_line = col_lines.get(line_i).cloned().unwrap_or_default();
                let padded = pad_aligned_spans(cell_line, col_widths[c], col_align(c), base_style);
                line_spans.push(Span::styled(" ", base_style));
                line_spans.extend(padded);
                line_spans.push(Span::styled(" ", base_style));
                line_spans.push(Span::styled("│", muted_style));
            }
            out.push(Line::from(line_spans));
        }
    };

    // Pre-wrap body rows so we know if any row wraps to multiple lines
    let wrapped_header = render_row_cells(header, header_style);
    let wrapped_body: Vec<Vec<Vec<Vec<Span<'static>>>>> = rows
        .iter()
        .map(|row| render_row_cells(row, fg_style))
        .collect();
    let any_multiline = wrapped_body
        .iter()
        .any(|r| r.iter().any(|col| col.len() > 1));

    out.push(border_line("╭", "┬", "╮"));
    emit_wrapped_row(&wrapped_header, header_style, out);
    if !wrapped_body.is_empty() {
        out.push(border_line("├", "┼", "┤"));
        for (ri, wrapped_row) in wrapped_body.iter().enumerate() {
            if ri > 0 && any_multiline {
                out.push(border_line("├", "┼", "┤"));
            }
            emit_wrapped_row(wrapped_row, fg_style, out);
        }
    }
    out.push(border_line("╰", "┴", "╯"));
}

#[allow(clippy::too_many_arguments)]
fn render_md_table_as_list(
    header: &[String],
    rows: &[Vec<String>],
    ncols: usize,
    indent: &str,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let title_style = fg_style.add_modifier(Modifier::BOLD);
    let bullet_style = Style::default()
        .fg(pal.primary)
        .add_modifier(Modifier::BOLD);
    let key_style = muted_style.add_modifier(Modifier::BOLD);

    if rows.is_empty() {
        // Header-only fallback
        let joined = header.join(" · ");
        for wl in wrap_styled_spans(parse_inline_md_spans(&joined, title_style, pal), body_w) {
            let mut spans = vec![Span::raw(indent.to_string())];
            spans.extend(wl);
            out.push(Line::from(spans));
        }
        return;
    }

    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push(Line::from(vec![
                Span::raw(indent.to_string()),
                Span::styled("─".repeat(body_w.min(36)), muted_style),
            ]));
        }
        let first_val = table_cell(row, 0).trim();
        let start_col = if !first_val.is_empty() {
            let title_w = body_w.saturating_sub(2).max(8);
            for (li, wl) in
                wrap_styled_spans(parse_inline_md_spans(first_val, title_style, pal), title_w)
                    .into_iter()
                    .enumerate()
            {
                let mut spans = vec![
                    Span::raw(indent.to_string()),
                    if li == 0 {
                        Span::styled("▸ ", bullet_style)
                    } else {
                        Span::raw("  ")
                    },
                ];
                spans.extend(wl);
                out.push(Line::from(spans));
            }
            1
        } else {
            0
        };

        for c in start_col..ncols {
            let val = table_cell(row, c).trim();
            if val.is_empty() {
                continue;
            }
            let key = table_cell(header, c).trim();
            let mut kv_spans: Vec<Span<'static>> = Vec::new();
            if !key.is_empty() {
                kv_spans.push(Span::styled(format!("{key}: "), key_style));
            }
            kv_spans.extend(parse_inline_md_spans(val, fg_style, pal));
            let kv_w = body_w.saturating_sub(2).max(8);
            for wl in wrap_styled_spans(kv_spans, kv_w) {
                let mut spans = vec![Span::raw(indent.to_string()), Span::raw("  ")];
                spans.extend(wl);
                out.push(Line::from(spans));
            }
        }
    }
}

/// Wrap already-styled inline Markdown spans to `max_width` display columns while preserving
/// each span's style across line breaks (so multi-line `code`, **bold**, and *italic* never
/// lose styling or leak raw delimiters on narrow panes).
fn wrap_styled_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Vec<Span<'static>>> {
    let limit = max_width.max(1);
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut cur_line: Vec<Span<'static>> = Vec::new();
    let mut cur_w: usize = 0;

    let push_seg = |line: &mut Vec<Span<'static>>, text: String, style: Style| {
        if text.is_empty() {
            return;
        }
        if let Some(last) = line.last_mut() {
            if last.style == style {
                last.content.to_mut().push_str(&text);
                return;
            }
        }
        line.push(Span::styled(text, style));
    };

    for span in spans {
        let style = span.style;
        let text = span.content.as_ref();
        if text.is_empty() {
            continue;
        }
        // Tokenize into alternating whitespace runs and word/CJK chunks for clean wrapping.
        let mut chars = text.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() {
                let mut ws = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        ws.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let ww = ws.width();
                if cur_w == 0 {
                    // Drop leading whitespace after an automatic wrap, except preserve single
                    // spaces only if the whole input started with indentation on line 0.
                    if lines.is_empty() && cur_line.is_empty() {
                        push_seg(&mut cur_line, ws, style);
                        cur_w += ww;
                    }
                } else if cur_w + ww <= limit {
                    push_seg(&mut cur_line, ws, style);
                    cur_w += ww;
                } else {
                    lines.push(std::mem::take(&mut cur_line));
                    cur_w = 0;
                }
            } else {
                // Collect a non-whitespace token; split CJK/wide chars individually so they wrap cleanly.
                let cw_first = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
                let mut tok = String::new();
                if cw_first > 1 {
                    tok.push(ch);
                    chars.next();
                } else {
                    while let Some(&c) = chars.peek() {
                        if c.is_whitespace()
                            || unicode_width::UnicodeWidthChar::width(c).unwrap_or(1) > 1
                        {
                            break;
                        }
                        tok.push(c);
                        chars.next();
                    }
                }
                let tw = tok.width();
                if cur_w > 0 && cur_w + tw > limit {
                    lines.push(std::mem::take(&mut cur_line));
                    cur_w = 0;
                }
                if tw <= limit {
                    push_seg(&mut cur_line, tok, style);
                    cur_w += tw;
                } else {
                    // Token wider than a full line: break by character width.
                    let mut chunk = String::new();
                    let mut chunk_w = 0usize;
                    for c in tok.chars() {
                        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1);
                        if cur_w + chunk_w + cw > limit && (cur_w > 0 || chunk_w > 0) {
                            push_seg(&mut cur_line, std::mem::take(&mut chunk), style);
                            lines.push(std::mem::take(&mut cur_line));
                            cur_w = 0;
                            chunk_w = 0;
                        }
                        chunk.push(c);
                        chunk_w += cw;
                    }
                    if !chunk.is_empty() {
                        push_seg(&mut cur_line, chunk, style);
                        cur_w += chunk_w;
                    }
                }
            }
        }
    }

    if !cur_line.is_empty() || lines.is_empty() {
        lines.push(cur_line);
    }
    lines
}

fn split_ordered_list_item(trimmed: &str) -> Option<(&str, &str)> {
    let dot_pos = trimmed.find(". ")?;
    if dot_pos == 0 || dot_pos > 4 {
        return None;
    }
    let num = &trimmed[..dot_pos];
    if num.chars().all(|c| c.is_ascii_digit()) {
        Some((num, &trimmed[dot_pos + 2..]))
    } else {
        None
    }
}

fn render_composer_completion_popup(
    buf: &mut ratatui::buffer::Buffer,
    content_rect: Rect,
    col_x: u16,
    col_w: usize,
    comp: &crate::app::chat_features::ComposerCompletionState,
    pal: &Palette,
    hits: &mut crate::app::state::HitRegions,
) {
    let max_visible = (content_rect.height.saturating_sub(3) as usize).clamp(1, 8);
    let visible_n = comp.items.len().min(max_visible);
    if visible_n == 0 {
        return;
    }
    let popup_h = (visible_n + 2) as u16;
    let popup_w = (col_w as u16).min(content_rect.width);
    if popup_w < 16 || content_rect.height < popup_h {
        return;
    }
    let px = col_x.max(content_rect.x);
    let py = content_rect.y + content_rect.height - popup_h;
    let popup_rect = Rect::new(px, py, popup_w, popup_h);
    hits.chat_completion_popup = Some((popup_rect, comp.pane_idx));
    let bg = pal.panel;
    fill_rect(buf, popup_rect, pal.foreground, bg);

    let border_st = CellStyle::plain(pal.primary, bg);
    let inner_w = popup_w.saturating_sub(2) as usize;
    let title = match comp.kind {
        crate::app::chat_features::CompletionKind::Skill => {
            format!(" / Skills ({}) ", comp.items.len())
        }
        crate::app::chat_features::CompletionKind::File => {
            format!(" @ Files ({}) ", comp.items.len())
        }
    };
    let clipped_title = truncate_ellipsis(&title, inner_w.saturating_sub(2));
    let top_dash = inner_w.saturating_sub(clipped_title.width() + 1);
    let top_line = format!("╭─{clipped_title}{}╮", "─".repeat(top_dash));
    draw_str(buf, px, py, px + popup_w, &top_line, border_st);

    let hint = " ↑↓ Select · Tab/Enter Insert · Esc Close ";
    let clipped_hint = truncate_ellipsis(hint, inner_w.saturating_sub(2));
    let bot_dash = inner_w.saturating_sub(clipped_hint.width() + 1);
    let bot_line = format!("╰─{clipped_hint}{}╯", "─".repeat(bot_dash));
    draw_str(
        buf,
        px,
        py + popup_h - 1,
        px + popup_w,
        &bot_line,
        CellStyle::plain(pal.muted, bg),
    );

    let scroll_top = if comp.cursor >= visible_n {
        comp.cursor + 1 - visible_n
    } else {
        0
    };
    let sigil = match comp.kind {
        crate::app::chat_features::CompletionKind::Skill => "/",
        crate::app::chat_features::CompletionKind::File => "@",
    };

    for (vi, (item_idx, item)) in comp
        .items
        .iter()
        .enumerate()
        .skip(scroll_top)
        .take(visible_n)
        .enumerate()
    {
        let ry = py + 1 + vi as u16;
        let selected = item_idx == comp.cursor;
        let row_bg = if selected { pal.pane_active } else { bg };
        draw_str(buf, px, ry, px + 1, "│", border_st);
        draw_str(buf, px + popup_w - 1, ry, px + popup_w, "│", border_st);
        fill_row(buf, px + 1, ry, popup_w - 2, pal.foreground, row_bg);

        let row_right = px + popup_w - 1;
        let mut cx = px + 1;
        let lead = if selected { " ▸ " } else { "   " };
        cx = draw_str(
            buf,
            cx,
            ry,
            row_right,
            lead,
            CellStyle::bold(pal.primary, row_bg),
        );

        let mut avail_right = row_right;
        if !item.badge.is_empty() && inner_w >= 34 {
            let b_str = format!(" [{}] ", item.badge);
            let bw = b_str.width() as u16;
            if avail_right > cx + bw + 8 {
                let bx = avail_right - bw;
                draw_str(
                    buf,
                    bx,
                    ry,
                    avail_right,
                    &b_str,
                    CellStyle::plain(pal.muted, row_bg),
                );
                avail_right = bx;
            }
        }

        let label = format!("{sigil}{}", item.name);
        let name_st = if selected {
            CellStyle::bold(pal.background, pal.primary)
        } else {
            CellStyle::bold(pal.primary, row_bg)
        };
        let max_label_w = (avail_right.saturating_sub(cx) as usize).min(28);
        let clipped_label = truncate_ellipsis(&label, max_label_w);
        cx = draw_str(buf, cx, ry, avail_right, &clipped_label, name_st);

        if !item.detail.is_empty() && avail_right > cx + 4 {
            cx = draw_str(
                buf,
                cx,
                ry,
                avail_right,
                "  ",
                CellStyle::plain(pal.muted, row_bg),
            );
            let desc_w = avail_right.saturating_sub(cx).saturating_sub(1) as usize;
            let clipped_desc = truncate_ellipsis(&item.detail, desc_w);
            draw_str(
                buf,
                cx,
                ry,
                avail_right,
                &clipped_desc,
                CellStyle::plain(pal.muted, row_bg),
            );
        }

        hits.chat_completion_rects.push((
            Rect::new(px + 1, ry, popup_w.saturating_sub(2), 1),
            comp.pane_idx,
            item_idx,
        ));
    }
}
