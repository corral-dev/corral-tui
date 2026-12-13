//! Right split-pane grid: incremental `VtScreen` live panes, direct-to-`Buffer`
//! static previews with true cell-accurate selection highlighting, and cached
//! floating `Your prompts` HUD.

use crate::app::state::{normalize_selection, AppState, BaseFocus, HitRegions};
use crate::core::i18n::UiLang;
use crate::core::theme::{runtime_color, runtime_display_name, Palette};
use crate::infra::data::{AttentionDot, ConversationMessage, SessionItem};
use crate::ui::{
    chrome, draw_line_direct, draw_str, draw_vertical_rail, fill_rect, fill_row, fit_cell,
    truncate_ellipsis, wrap_text, CellStyle, RowSpan,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const PREVIEW_COMPOSER_HEIGHT: u16 = 3;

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

fn render_single_pane(frame: &mut Frame, area: Rect, app: &mut AppState, idx: usize) {
    let pal = app.palette;
    if area.height < 2 || area.width < 6 {
        fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
        return;
    }
    let show_resume =
        area.height > PREVIEW_COMPOSER_HEIGHT + 1 && app.resumable_preview(idx).is_some();
    let resume_height = u16::from(show_resume) * PREVIEW_COMPOSER_HEIGHT;
    let content_rect = Rect::new(area.x, area.y, area.width, area.height - 1 - resume_height);
    let bar_rect = Rect::new(area.x, area.y + area.height - 1, area.width, 1);

    app.hits.pane_rects.push(content_rect);
    if show_resume {
        render_preview_resume(
            frame,
            Rect::new(
                area.x,
                bar_rect.y - resume_height,
                area.width,
                resume_height,
            ),
            app,
            idx,
        );
    }

    let is_active_pane = idx == app.active_pane_idx;
    let pane_has_kbd = app.modals.is_empty() && app.base_focus == BaseFocus::Pane(idx);
    let is_live = app.panes[idx].tmux_name.is_some();

    let norm_sel = app
        .selection
        .filter(|s| s.pane_idx == idx)
        .map(|s| normalize_selection(s.start, s.end));

    if is_live {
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
                app.lookup_session(&app.panes[idx].session_key)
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
    } else {
        let width_usize = content_rect.width as usize;
        let session_key_owned = app.panes[idx].session_key.clone();
        let session_cloned = app.lookup_session(&session_key_owned).cloned();
        if let Some(s) = session_cloned {
            let msg_count = app
                .conversations
                .get(&session_key_owned)
                .map_or(0, Vec::len);
            let conv_gen = app
                .conv_generations
                .get(&session_key_owned)
                .copied()
                .unwrap_or(0);
            let content_stale = app.panes[idx].preview_cache_msg_count != msg_count
                || app.panes[idx].preview_cache_gen != conv_gen
                || app.panes[idx].preview_cache_dark != pal.is_dark
                || app.panes[idx].preview_cached_lines.is_empty();
            let width_stale = app.panes[idx].preview_cache_width != width_usize;
            // Defer full Markdown reflow until sidebar drag finishes; `draw_line_direct`
            // already clips/pads cached lines cleanly to the transient width.
            let cache_miss = content_stale || (width_stale && !app.dragging_resizer);
            if cache_miss {
                let msgs: &[ConversationMessage] = app
                    .conversations
                    .get(&session_key_owned)
                    .map_or(&[], Vec::as_slice);
                let (preview_lines, anchors) =
                    build_preview_lines(&s, msgs, width_usize, &pal, app.lang);
                let pane = &mut app.panes[idx];
                pane.preview_total_lines = preview_lines.len();
                pane.preview_prompt_anchors = anchors;
                pane.preview_cached_lines = preview_lines;
                pane.preview_cache_width = width_usize;
                pane.preview_cache_msg_count = msg_count;
                pane.preview_cache_gen = conv_gen;
                pane.preview_cache_dark = pal.is_dark;
                app.preview_plain_stamp.remove(&idx);
            }
            let total_lines = app.panes[idx].preview_total_lines;
            let view_h = content_rect.height as usize;
            let max_scroll = total_lines.saturating_sub(view_h);
            let offset = if app.panes[idx].detail_stick_bottom {
                max_scroll
            } else {
                app.panes[idx].detail_offset.min(max_scroll)
            };
            app.panes[idx].detail_offset = offset;

            // Only materialize `rendered_plain_lines` when viewport/content actually changed
            // (skip while actively dragging the sidebar resizer; text selection is inactive).
            let need_plain = !app.dragging_resizer
                && app.preview_plain_stamp.get(&idx).is_none_or(|st| {
                    st.0 != app.panes[idx].session_key
                        || st.1 != offset
                        || st.2 != view_h
                        || st.3 != total_lines
                });
            if need_plain {
                let end = (offset + view_h).min(app.panes[idx].preview_cached_lines.len());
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

            // Direct-to-Buffer rendering: zero Line/Span clone, zero Paragraph/Graphemes
            let buf = frame.buffer_mut();
            let cached = &app.panes[idx].preview_cached_lines;
            let end = (offset + view_h).min(cached.len());
            let mut row_i = 0usize;
            for line in &cached[offset..end] {
                let y = content_rect.y + row_i as u16;
                let row_sel = norm_sel.and_then(|(r0, c0, r1, c1)| {
                    let r = row_i as u16;
                    if r < r0 || r > r1 {
                        None
                    } else {
                        let s0 = if r == r0 { c0 as usize } else { 0 };
                        let s1 = if r == r1 { c1 as usize } else { usize::MAX };
                        Some((s0, s1))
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
        } else {
            fill_rect(
                frame.buffer_mut(),
                content_rect,
                pal.foreground,
                pal.background,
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
                    let hud_expanded = match app.hud_overrides.get(&session_key).copied() {
                        Some(v) => v,
                        None => app.panes[idx].hud_expanded && content_rect.width >= 60,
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
    let (title, is_external_live, badge_lbl) = {
        let session = app.lookup_session(&session_key);
        let t = session
            .map(|s| s.title.clone())
            .or_else(|| app.panes[idx].pending_runtime.clone())
            .unwrap_or_else(|| session_key.clone());
        let ext = !is_live && session.is_some_and(|s| s.live);
        let b = session
            .and_then(|s| s.delegated_run.as_ref())
            .map(|r| r.badge_label());
        (t, ext, b)
    };
    let hint_core = if app.panes[idx].startup_failure.is_some() {
        " Enter retry "
    } else if app.panes[idx].pending_launch {
        " Starting… "
    } else if app.panes[idx].restarting {
        " Restarting… "
    } else if is_live {
        if pane_has_kbd {
            ""
        } else {
            " Enter / click to type "
        }
    } else if is_external_live {
        " External live · preview only "
    } else if show_resume {
        ""
    } else {
        " Preview · Enter resume "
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

    // Always reserve `close_btn` (`×`) AND at least 8 cells for the title on narrow panes
    // so narrow/split panes never drop `×` or squash titles down to 4 chars.
    let usable_w = close_x.saturating_sub(bar_rect.x + 1) as usize;
    let badge_w = badge_lbl.map_or(0, |b| b.width() + 4);
    let full_hint_w = badge_w + hint_core.width();
    let short_hint = if app.panes[idx].startup_failure.is_some() {
        " Retry "
    } else if app.panes[idx].pending_launch {
        " Starting… "
    } else if app.panes[idx].restarting {
        " Restarting… "
    } else if is_live {
        if pane_has_kbd {
            " ^\\ "
        } else {
            " Enter "
        }
    } else if is_external_live {
        " Preview "
    } else if show_resume {
        ""
    } else {
        " Enter resume "
    };

    let (eff_badge, eff_hint): (Option<&str>, &str) = if usable_w >= full_hint_w + 10 {
        (badge_lbl, hint_core)
    } else if usable_w >= short_hint.width() + 8 {
        (None, short_hint)
    } else {
        (None, "")
    };
    let eff_hint_w = eff_badge.map_or(0, |b| b.width() + 4) + eff_hint.width();
    let hint_x = close_x.saturating_sub(eff_hint_w as u16);
    let title_budget = hint_x.saturating_sub(bar_rect.x + 1) as usize;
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
        hx = draw_str(buf, hx, by, close_x, " · ", hint_st);
        hx = draw_str(buf, hx, by, close_x, bl, hint_st);
        hx = draw_str(buf, hx, by, close_x, " ", hint_st);
    }
    if !eff_hint.is_empty() {
        draw_str(buf, hx, by, close_x, eff_hint, hint_st);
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

fn render_preview_resume(frame: &mut Frame, area: Rect, app: &mut AppState, idx: usize) {
    let pal = app.palette;
    fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
    let inset = u16::from(area.width >= 14);
    let field = Rect::new(area.x + inset, area.y, area.width - inset * 2, area.height);
    app.hits.preview_resume_rects.push((field, idx));
    let outline = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(pal.muted).bg(pal.background));
    let inner = outline.inner(field);
    frame.render_widget(outline, field);

    let (label, short_label) = app.lang.preview_resume();
    let right = inner.x + inner.width;
    let mut x = inner.x;
    let buf = frame.buffer_mut();
    if inner.width as usize >= short_label.width() + 3 {
        x = draw_str(
            buf,
            x,
            inner.y,
            right,
            " › ",
            CellStyle::bold(pal.primary, pal.background),
        );
    }
    let label = if label.width() <= (right - x) as usize {
        label
    } else {
        short_label
    };
    draw_str(
        buf,
        x,
        inner.y,
        right,
        label,
        CellStyle::plain(pal.muted, pal.background),
    );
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
    if pane_w < 20 {
        return;
    }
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
        if pane_w < 68 {
            // Narrow / split pane: render a compact 1-row pill flush right so it never buries
            // the session title (row 1) or conversation body (row 2+).
            max_w = header_lbl.width().min(pane_w.saturating_sub(4));
            hud_w = max_w as u16;
            hud_x = pane_rect.x + pane_rect.width.saturating_sub(hud_w);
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
                .min(pane_w / 2)
                .max(header_lbl.width().min(pane_w - 2));
            hud_w = max_w as u16;
            // Flush right so zero stray characters bleed out past the right edge
            hud_x = pane_rect.x + pane_rect.width.saturating_sub(hud_w);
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
        max_w = 52usize.min(pane_w.saturating_sub(2));
        if max_w < 18 {
            return;
        }
        hud_w = max_w as u16;
        hud_x = pane_rect.x + pane_rect.width.saturating_sub(hud_w);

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

fn build_preview_lines(
    session: &SessionItem,
    msgs: &[ConversationMessage],
    width: usize,
    pal: &Palette,
    lang: UiLang,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut out = Vec::with_capacity(msgs.len() * 8 + 8);
    let mut prompt_anchors = Vec::new();
    let rt_name = runtime_display_name(&session.runtime);
    let rt_col = runtime_color(&session.runtime, pal.is_dark);

    let (attn_label, attn_col) = match session.dot {
        AttentionDot::Waiting => (lang.attention_waiting(), pal.warning),
        AttentionDot::Working => (lang.attention_working(), pal.primary),
        AttentionDot::Unread => (lang.attention_unread(), pal.primary),
        AttentionDot::None => {
            if session.live && session.hosted_tmux_name.is_some() {
                (lang.running_hosted(), pal.success)
            } else if session.live {
                (lang.running_external(), pal.warning)
            } else {
                (lang.ended_status(), pal.muted)
            }
        }
    };
    let meta_tail = if session.status_tag.trim().is_empty() {
        format!(" · {} · ", session.project_label)
    } else {
        format!(" · {} · {} · ", session.project_label, session.status_tag)
    };
    out.push(Line::from(vec![
        Span::styled(
            format!(" {rt_name}"),
            Style::default().fg(rt_col).add_modifier(Modifier::BOLD),
        ),
        Span::styled(meta_tail, Style::default().fg(pal.muted)),
        Span::styled(
            attn_label,
            Style::default().fg(attn_col).add_modifier(Modifier::BOLD),
        ),
    ]));
    out.push(Line::from(Span::styled(
        format!(" {}", session.title),
        Style::default()
            .fg(pal.foreground)
            .add_modifier(Modifier::BOLD),
    )));
    if !session.cwd.trim().is_empty() {
        out.push(Line::from(Span::styled(
            format!(" {}", session.cwd),
            Style::default().fg(pal.muted),
        )));
    }
    if session.live && session.hosted_tmux_name.is_none() {
        let banner = match lang {
            UiLang::Zh => " ⚠ 该会话正在外部终端运行（只读预览；如需托管请先退出外部终端后按 Enter 恢复）",
            UiLang::En => " ⚠ Running in an external terminal (read-only preview; exit external terminal then press Enter to host)",
            UiLang::Ja => " ⚠ 外部ターミナルで実行中（読み取り専用プレビュー。管理するには外部ターミナルを終了してから Enter を押してください）",
        };
        out.push(Line::from(Span::styled(
            banner,
            Style::default()
                .fg(pal.warning)
                .add_modifier(Modifier::BOLD),
        )));
    }
    out.push(Line::from(""));

    if msgs.is_empty() {
        out.push(Line::from(Span::styled(
            format!(" {}", lang.loading_conversation()),
            Style::default().fg(pal.muted),
        )));
        return (out, prompt_anchors);
    }

    let rule_w = width.saturating_sub(2).max(10);
    let body_w = width.saturating_sub(2).max(16);
    let rule_str = format!(" {}", "─".repeat(rule_w));
    let fg_style = Style::default().fg(pal.foreground);
    let muted_style = Style::default().fg(pal.muted);

    for (idx, m) in msgs.iter().enumerate() {
        let is_user = m.role == "user";
        let role_color = if is_user { pal.primary } else { rt_col };
        let role_label = if is_user { "You" } else { rt_name };

        if idx > 0 {
            out.push(Line::from(Span::styled(
                rule_str.clone(),
                Style::default().fg(role_color),
            )));
        }
        if is_human_user_prompt(&m.role, &m.text) {
            prompt_anchors.push(out.len());
        }
        let ts = m.timestamp.as_deref().unwrap_or("");
        let gap = rule_w.saturating_sub(role_label.width() + ts.width());
        out.push(Line::from(vec![
            Span::styled(
                format!(" {role_label}"),
                Style::default().fg(role_color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(gap)),
            Span::styled(ts.to_string(), muted_style),
        ]));

        render_markdown_into(&m.text, body_w, fg_style, muted_style, pal, &mut out);
    }
    (out, prompt_anchors)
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

fn render_markdown_into(
    text: &str,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let mut in_code_fence = false;
    let code_style = Style::default().fg(pal.primary).bg(pal.surface);
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            out.push(Line::from(Span::styled(
                format!(" {}", truncate_ellipsis(trimmed, body_w)),
                muted_style,
            )));
            continue;
        }
        if in_code_fence {
            for wrapped in wrap_text(raw_line, body_w.saturating_sub(2).max(12)) {
                out.push(Line::from(Span::styled(
                    format!("   {wrapped}"),
                    code_style,
                )));
            }
            continue;
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push(Line::from(Span::styled(
                format!(" {}", "─".repeat(body_w.min(48))),
                muted_style,
            )));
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
            for wrapped in wrap_text(rest, body_w) {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(parse_inline_md_spans(&wrapped, h_style, pal));
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let q_style = muted_style.add_modifier(Modifier::ITALIC);
            for wrapped in wrap_text(rest, body_w.saturating_sub(2).max(12)) {
                let mut spans = vec![Span::styled(" │ ".to_string(), muted_style)];
                spans.extend(parse_inline_md_spans(&wrapped, q_style, pal));
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some((num_prefix, rest)) = split_ordered_list_item(trimmed) {
            let lead = format!(" {num_prefix}. ");
            let cont = " ".repeat(lead.width());
            let item_w = body_w.saturating_sub(lead.width()).max(12);
            for (li, wrapped) in wrap_text(rest, item_w).into_iter().enumerate() {
                let prefix = if li == 0 {
                    lead.as_str()
                } else {
                    cont.as_str()
                };
                let mut spans = vec![Span::styled(prefix.to_string(), muted_style)];
                spans.extend(parse_inline_md_spans(&wrapped, fg_style, pal));
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            for (li, wrapped) in wrap_text(rest, body_w.saturating_sub(2).max(12))
                .into_iter()
                .enumerate()
            {
                let prefix = if li == 0 { " • " } else { "   " };
                let mut spans = vec![Span::styled(prefix.to_string(), muted_style)];
                spans.extend(parse_inline_md_spans(&wrapped, fg_style, pal));
                out.push(Line::from(spans));
            }
            continue;
        }
        for wrapped in wrap_text(raw_line, body_w) {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(parse_inline_md_spans(&wrapped, fg_style, pal));
            out.push(Line::from(spans));
        }
    }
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
