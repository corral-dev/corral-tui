//! Modern surface-ladder sidebar with subtle left accent bar (`▎`) and fuzzy match highlighting.
//!
//! Uses direct-to-`Buffer` rendering and O(log N) prefix-sum scroll indexing to eliminate
//! per-frame `Paragraph`/`Graphemes` overhead, `Layout::split` solver work, and O(N) row scans.

use crate::app::modal::Modal;
use crate::app::state::sidebar::sidebar_row_anim_keys;
use crate::app::state::{
    AppState, BaseFocus, SidebarRow, SidebarRowMotionKind, SidebarSectionAnchor,
};
use crate::core::theme::runtime_display_name;
use crate::infra::data::{
    format_loop_count, format_relative_time_lang, now_epoch, AttentionDot, QuickFilterMode,
};
use crate::ui::{
    draw_repeat_sym, draw_str, draw_str_highlighted_padded, fill_rect, fill_row, truncate_ellipsis,
    CellStyle, RowSpan,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::Frame;
use std::fmt::Write as _;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

pub fn render_sidebar(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let pal = app.palette;
    let lang = app.lang;
    if area.height < 6 || area.width == 0 {
        fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
        return;
    }

    let buf = frame.buffer_mut();
    let x0 = area.x;
    let w = area.width;
    let w_usize = w as usize;
    let right_edge = x0.saturating_add(w);
    let content_right = right_edge.saturating_sub(1).max(x0);

    let y_new = area.y;
    let y_filter = area.y + 2;
    let y_chips = area.y + 3;
    let list_top_y = area.y + 5;
    let total = app
        .data
        .order
        .iter()
        .filter(|key| app.lookup_session(key).is_some())
        .count();
    let smart_mode_active = app.is_smart_mode_active();
    let list_area = Rect::new(
        x0,
        list_top_y,
        w,
        area.y
            .saturating_add(area.height)
            .saturating_sub(list_top_y),
    );

    // 1. ＋ New session (row 0) + owned blank row (row 1)
    app.hits.new_session_rect = Rect::new(x0, y_new, w, 2);
    fill_row(buf, x0, y_new, w, pal.foreground, pal.background);
    fill_row(buf, x0, y_new + 1, w, pal.foreground, pal.background);
    let mut cx = draw_str(
        buf,
        x0,
        y_new,
        right_edge,
        "  + ",
        CellStyle::bold(pal.primary, pal.background),
    );
    let shortcut_reserve = if w >= 6 { 4 } else { 0 };
    draw_str(
        buf,
        cx,
        y_new,
        right_edge.saturating_sub(shortcut_reserve),
        lang.new_session(),
        CellStyle::bold(pal.foreground, pal.background),
    );
    if w >= 6 {
        draw_str(
            buf,
            right_edge - 4,
            y_new,
            right_edge,
            "^N",
            CellStyle::plain(pal.muted, pal.background),
        );
    }

    // 2. Fuzzy filter input (row 2)
    let filter_rect = Rect::new(x0, y_filter, w, 1);
    app.hits.filter_input_rect = filter_rect;
    let filter_active = !app.filter_query.is_empty()
        || !app.runtime_filters.is_empty()
        || !app.project_filters.is_empty()
        || app.quick_filter != QuickFilterMode::Off;
    let is_filter_focused = app.modals.is_empty() && app.base_focus == BaseFocus::FilterInput;
    let input_bg = if is_filter_focused {
        pal.primary_muted
    } else if !app.filter_query.is_empty() {
        pal.surface
    } else {
        pal.background
    };
    fill_row(buf, x0, y_filter, w, pal.foreground, input_bg);

    let visible = app.visible_session_count;
    let mut count_buf = [0u8; 32];
    let mut count_writer = StackStr::new(&mut count_buf);
    if filter_active {
        let _ = write!(count_writer, "{visible}/{total}");
    } else if smart_mode_active {
        let _ = write!(count_writer, "{visible}");
    } else {
        let _ = write!(count_writer, "{total}");
    }
    let count_str = count_writer.as_str();
    let clear_str = if !app.filter_query.is_empty() {
        " ×"
    } else {
        ""
    };
    let clear_w = if clear_str.is_empty() { 0 } else { 2 };
    let right_pad = if clear_str.is_empty() { 2 } else { 1 };
    let right_meta_w = count_str.len() + clear_w + right_pad;
    let text_max_x = right_edge.saturating_sub(right_meta_w as u16);

    let slash_st = if is_filter_focused || !app.filter_query.is_empty() {
        CellStyle::bold(pal.primary, input_bg)
    } else {
        CellStyle::plain(pal.dim, input_bg)
    };
    cx = draw_str(buf, x0, y_filter, right_edge, "  / ", slash_st);
    let text_st = if app.filter_query.is_empty() && !is_filter_focused {
        CellStyle::plain(pal.muted, input_bg)
    } else {
        CellStyle::bold(pal.foreground, input_bg)
    };
    if app.filter_query.is_empty() {
        let lbl = if is_filter_focused {
            "▏"
        } else {
            lang.filter_placeholder()
        };
        let caret_st = if is_filter_focused {
            CellStyle::plain(pal.primary, input_bg)
        } else {
            text_st
        };
        draw_str(buf, cx, y_filter, text_max_x, lbl, caret_st);
    } else {
        cx = draw_str(buf, cx, y_filter, text_max_x, &app.filter_query, text_st);
        if is_filter_focused {
            draw_str(
                buf,
                cx,
                y_filter,
                text_max_x,
                "▏",
                CellStyle::plain(pal.primary, input_bg),
            );
        }
    }
    let meta_x = text_max_x;
    let count_st = if is_filter_focused {
        CellStyle::plain(pal.primary, input_bg)
    } else {
        CellStyle::plain(pal.muted, input_bg)
    };
    let cx2 = draw_str(buf, meta_x, y_filter, right_edge, count_str, count_st);
    if !clear_str.is_empty() {
        draw_str(
            buf,
            cx2,
            y_filter,
            right_edge,
            clear_str,
            CellStyle::plain(pal.soft, input_bg),
        );
    }

    // 3. Filter chips row (row 3) + owned blank row (row 4)
    // Width-budgeted so `Focus`/`Active`/`Smart` NEVER shifts or clips off the right edge:
    // borderless calm controls when unfiltered, crisp mint pill tint only when active.
    fill_row(buf, x0, y_chips, w, pal.foreground, pal.background);
    fill_row(buf, x0, y_chips + 1, w, pal.foreground, pal.background);

    let smart_chip_text = if app.smart_available {
        Some(format!("✦ {}", lang.smart_word()))
    } else {
        None
    };
    let focus_lbl: &str = if let Some(ref s) = smart_chip_text {
        s.as_str()
    } else {
        match app.quick_filter {
            QuickFilterMode::Active => lang.active_word(),
            QuickFilterMode::Off | QuickFilterMode::Focus => lang.focus_word(),
        }
    };
    let focus_slot_w = if let Some(ref s) = smart_chip_text {
        s.width() + 2
    } else {
        lang.focus_word().width().max(lang.active_word().width()) + 2
    };
    let focus_w = (focus_slot_w as u16).min(w);
    let fx = content_right.saturating_sub(focus_w).max(x0);
    let chips_x0 = x0.saturating_add(1).min(fx);
    // Available space for `Agent chip + 1 gap + Project chip` (leaving >=1 blank cell before Focus/Smart)
    let avail_pickers = fx.saturating_sub(chips_x0).saturating_sub(1) as usize;

    let agent_val: String = if app.runtime_filters.is_empty() {
        lang.all_word().to_string()
    } else if app.runtime_filters.len() == 1 {
        let r = app.runtime_filters.iter().next().unwrap();
        runtime_display_name(r).to_string()
    } else {
        format!("+{}", app.runtime_filters.len())
    };
    let agent_selected = !app.runtime_filters.is_empty();
    let proj_selected = !app.project_filters.is_empty();
    let proj_val: String = if app.project_filters.is_empty() {
        lang.all_word().to_string()
    } else if app.project_filters.len() == 1 {
        app.project_chip_display(app.project_filters.iter().next().unwrap())
    } else {
        format!("+{}", app.project_filters.len())
    };

    let (agent_label, proj_label) = format_budgeted_filter_chips(
        lang.agent_prefix(),
        &agent_val,
        agent_selected,
        lang.project_prefix(),
        &proj_val,
        proj_selected,
        avail_pickers,
    );

    let agent_active = agent_selected || matches!(app.top_modal(), Some(Modal::AgentPicker { .. }));
    let proj_active = proj_selected || matches!(app.top_modal(), Some(Modal::ProjectPicker { .. }));
    let agent_bg = if agent_active {
        pal.primary_muted
    } else {
        pal.background
    };
    let agent_fg = if agent_active { pal.primary } else { pal.muted };
    let agent_mod = if agent_active {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let proj_bg = if proj_active {
        pal.primary_muted
    } else {
        pal.background
    };
    let proj_fg = if proj_active { pal.primary } else { pal.muted };
    let proj_mod = if proj_active {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let focus_selected = if app.smart_available {
        app.smart_enabled
    } else {
        app.quick_filter != QuickFilterMode::Off
    };
    let focus_bg = if !app.smart_available && focus_selected {
        pal.primary_muted
    } else {
        pal.background
    };
    let focus_fg = if focus_selected {
        pal.primary
    } else {
        pal.muted
    };

    let agent_w = ((agent_label.width() + 2) as u16).min(fx.saturating_sub(chips_x0));
    let px = (chips_x0 + agent_w + 1).min(fx);
    let proj_max_w = fx.saturating_sub(px).saturating_sub(1);
    let proj_w = ((proj_label.width() + 2) as u16).min(proj_max_w);

    app.hits.agent_chip_rect = Rect::new(chips_x0, y_chips, agent_w, 1);
    app.hits.agent_clear_rect = if agent_selected && agent_w >= 4 {
        Rect::new(chips_x0 + agent_w.saturating_sub(3), y_chips, 3, 1)
    } else {
        Rect::default()
    };
    app.hits.project_chip_rect = Rect::new(px, y_chips, proj_w, 1);
    app.hits.project_clear_rect = if proj_selected && proj_w >= 4 {
        Rect::new(px + proj_w.saturating_sub(3), y_chips, 3, 1)
    } else {
        Rect::default()
    };
    app.hits.focus_chip_rect = Rect::new(fx, y_chips, focus_w, 1);

    draw_chip(
        buf,
        chips_x0,
        y_chips,
        chips_x0.saturating_add(agent_w),
        &agent_label,
        CellStyle::new(agent_fg, agent_bg, agent_mod),
    );
    if proj_w >= 3 {
        draw_chip(
            buf,
            px,
            y_chips,
            px.saturating_add(proj_w),
            &proj_label,
            CellStyle::new(proj_fg, proj_bg, proj_mod),
        );
    }
    let focus_mod = if focus_selected {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    fill_row(buf, fx, y_chips, focus_w, focus_fg, focus_bg);
    let f_pad = (focus_w as usize).saturating_sub(focus_lbl.width()) / 2;
    draw_str(
        buf,
        fx.saturating_add(f_pad as u16),
        y_chips,
        right_edge,
        focus_lbl,
        CellStyle::new(focus_fg, focus_bg, focus_mod),
    );

    // Silent background refresh: classifier progress is never surfaced in the sidebar.
    app.hits.smart_banner_rect = Rect::default();
    let _ = w_usize;

    // 4. Scrollable session list + bidirectional vertical stacked sticky section headers
    app.hits.list_rect = list_area;

    let total_lines = app
        .row_line_offsets
        .last()
        .copied()
        .unwrap_or_else(|| app.rows.iter().map(|r| r.height() as usize).sum());
    let view_h = list_area.height as usize;
    let was_scroll_to_selected = app.scroll_to_selected;
    if app.scroll_to_selected {
        let selected_top = app
            .row_line_offsets
            .get(app.selected_row)
            .copied()
            .unwrap_or(0);
        let selected_h = app
            .rows
            .get(app.selected_row)
            .map_or(3usize, |r| r.height() as usize);
        if selected_top < app.list_scroll_lines {
            app.list_scroll_lines = selected_top;
        } else if selected_top + selected_h > app.list_scroll_lines + view_h {
            app.list_scroll_lines = (selected_top + selected_h).saturating_sub(view_h);
        }
        app.scroll_to_selected = false;
    }
    let rough_max = total_lines.saturating_sub(1);
    app.list_scroll_lines = app.list_scroll_lines.min(rough_max);

    let (mut top_anchors, mut bot_anchors) =
        compute_sticky_sections(&app.section_anchors, app.list_scroll_lines, view_h);
    let mut inner_view_h = view_h.saturating_sub(top_anchors.len() + bot_anchors.len());

    // Keep keyboard-selected row completely visible above the bottom sticky dock,
    // snapping scroll_lines to a row boundary so cards never clip by partial lines.
    if was_scroll_to_selected && inner_view_h > 0 {
        let selected_top = app
            .row_line_offsets
            .get(app.selected_row)
            .copied()
            .unwrap_or(0);
        let selected_h = app
            .rows
            .get(app.selected_row)
            .map_or(3usize, |r| r.height() as usize);
        let target_end = selected_top + selected_h;
        if target_end > app.list_scroll_lines + inner_view_h {
            let needed = target_end.saturating_sub(inner_view_h);
            let snapped = app
                .row_line_offsets
                .iter()
                .copied()
                .find(|&off| off >= needed)
                .unwrap_or(needed);
            let max_inner_scroll = total_lines.saturating_sub(inner_view_h);
            app.list_scroll_lines = snapped.min(max_inner_scroll);
            let next = compute_sticky_sections(&app.section_anchors, app.list_scroll_lines, view_h);
            top_anchors = next.0;
            bot_anchors = next.1;
            inner_view_h = view_h.saturating_sub(top_anchors.len() + bot_anchors.len());
        }
    }
    let max_scroll = total_lines.saturating_sub(inner_view_h.max(1));
    if app.list_scroll_lines > max_scroll {
        app.list_scroll_lines = max_scroll;
        let next = compute_sticky_sections(&app.section_anchors, app.list_scroll_lines, view_h);
        top_anchors = next.0;
        bot_anchors = next.1;
    }

    let top_h = top_anchors.len() as u16;
    let bot_h = bot_anchors.len() as u16;
    for (slot, &sec_idx) in top_anchors.iter().enumerate() {
        let anchor = &app.section_anchors[sec_idx];
        let ay = list_area.y + slot as u16;
        let rect = Rect::new(x0, ay, w, 1);
        app.hits
            .sticky_anchor_rects
            .push((rect, anchor.start_line, anchor.first_row_idx));
        draw_sticky_anchor_row(buf, x0, ay, w, right_edge, anchor, &pal);
    }

    let now = now_epoch();
    let is_split = app.panes.len() >= 2;
    let active_pane_key = app
        .panes
        .get(app.active_pane_idx)
        .map(|p| p.session_key.as_str());
    let selected_group_members: &[String] = match app.rows.get(app.selected_row) {
        Some(SidebarRow::GroupCard { member_keys, .. }) => member_keys.as_slice(),
        _ => &[],
    };

    // Binary search into cumulative offsets: first row whose end offset > list_scroll_lines
    let start_idx = if app.row_line_offsets.len() == app.rows.len() + 1 {
        app.row_line_offsets[1..].partition_point(|&end_y| end_y <= app.list_scroll_lines)
    } else {
        let mut off = 0usize;
        let mut s = 0usize;
        for (i, r) in app.rows.iter().enumerate() {
            let h = r.height() as usize;
            if off + h > app.list_scroll_lines {
                s = i;
                break;
            }
            off += h;
            s = i + 1;
        }
        s
    };

    let body_top = list_area.y.saturating_add(top_h);
    let bottom_y = list_area
        .y
        .saturating_add(list_area.height)
        .saturating_sub(bot_h);

    let anim_plan = app.sidebar_animation.as_ref().and_then(|anim| {
        let now = Instant::now();
        let raw = anim.raw_progress_at(now);
        if raw >= 1.0 {
            return None;
        }
        let t = anim.eased_progress_at(now);
        let keys = sidebar_row_anim_keys(&app.rows);
        let delta = anim.base_scroll as f64 - app.list_scroll_lines as f64;
        let mut rows = Vec::with_capacity(app.rows.len());
        for (i, row) in app.rows.iter().enumerate() {
            let key = keys.get(i).map(String::as_str).unwrap_or("");
            if let Some(m) = anim.rows.get(key) {
                let top = m.from_visual + (m.to_visual - m.from_visual) * t + delta;
                rows.push(AnimatedRowPlan {
                    top,
                    entering: m.kind == SidebarRowMotionKind::Entering,
                    height: row.height(),
                });
            } else {
                let top = app.row_line_offsets.get(i).copied().unwrap_or(0) as f64
                    - app.list_scroll_lines as f64;
                rows.push(AnimatedRowPlan {
                    top,
                    entering: false,
                    height: row.height(),
                });
            }
        }
        let exits = anim
            .exits
            .iter()
            .map(|ex| AnimatedExitPlan {
                row: ex.row.clone(),
                top: ex.from_visual + delta,
                height: ex.height,
            })
            .collect();
        Some(SidebarAnimPlan { t, rows, exits })
    });

    if let Some(plan) = anim_plan {
        fill_rect(
            buf,
            Rect::new(x0, body_top, w, bottom_y.saturating_sub(body_top)),
            pal.foreground,
            pal.background,
        );
        let mut scratch = ratatui::buffer::Buffer::empty(Rect::new(0, 0, w, 3));
        let mut hit_rects: Vec<(Rect, usize)> = Vec::new();
        let ctx = SidebarRowDrawCtx {
            app: &*app,
            pal,
            lang,
            now,
            is_split,
            active_pane_key,
            selected_group_members,
        };
        for exit in &plan.exits {
            if let SidebarRow::SessionCard { session_key, .. } = &exit.row {
                if app.lookup_session(session_key).is_none() {
                    continue;
                }
            }
            let avail = (((1.0 - plan.t) * exit.height as f64).ceil() as u16).min(exit.height);
            if avail == 0 {
                continue;
            }
            let target = (list_area.y as f64 + exit.top).round() as i32;
            if target + avail as i32 <= body_top as i32 || target >= bottom_y as i32 {
                continue;
            }
            fill_rect(
                &mut scratch,
                Rect::new(0, 0, w, 3),
                pal.foreground,
                pal.background,
            );
            let row_rect = Rect::new(0, 0, w, avail);
            draw_sidebar_row(
                &mut scratch,
                0,
                w,
                w,
                0,
                row_rect,
                avail,
                &exit.row,
                false,
                &ctx,
            );
            blit_scratch(buf, &scratch, x0, w, target, avail, body_top, bottom_y);
        }
        let mut order: Vec<usize> = (0..app.rows.len()).collect();
        order.sort_by(|&a, &b| {
            plan.rows[a]
                .top
                .total_cmp(&plan.rows[b].top)
                .then_with(|| a.cmp(&b))
        });
        for idx in order {
            let row = &app.rows[idx];
            let pos = &plan.rows[idx];
            let mut avail = row.height();
            if pos.entering {
                avail = ((plan.t * row.height() as f64).ceil() as u16).min(row.height());
            }
            if avail == 0 {
                continue;
            }
            let target = (list_area.y as f64 + pos.top).round() as i32;
            if target + avail as i32 <= body_top as i32 || target >= bottom_y as i32 {
                continue;
            }
            fill_rect(
                &mut scratch,
                Rect::new(0, 0, w, 3),
                pal.foreground,
                pal.background,
            );
            let row_rect = Rect::new(0, 0, w, avail);
            draw_sidebar_row(
                &mut scratch,
                0,
                w,
                w,
                0,
                row_rect,
                avail,
                row,
                idx == app.selected_row,
                &ctx,
            );
            blit_scratch(buf, &scratch, x0, w, target, avail, body_top, bottom_y);
            let vis_top = target.max(body_top as i32) as u16;
            let vis_bottom = (target + avail as i32).min(bottom_y as i32) as u16;
            if vis_bottom > vis_top {
                hit_rects.push((Rect::new(x0, vis_top, w, vis_bottom - vis_top), idx));
            }
        }
        // Mouse hit-testing selects the first matching rect; record in reverse draw
        // order so a later-painted (topmost) overlapping row wins the click.
        hit_rects.reverse();
        app.hits.list_row_rects.extend(hit_rects);
    } else {
        let mut render_y = body_top;
        for (idx, row) in app.rows.iter().enumerate().skip(start_idx) {
            if render_y >= bottom_y {
                break;
            }
            let avail_h = (bottom_y - render_y).min(row.height());
            let row_rect = Rect::new(x0, render_y, w, avail_h);
            app.hits.list_row_rects.push((row_rect, idx));

            let is_selected = idx == app.selected_row;
            let ctx = SidebarRowDrawCtx {
                app: &*app,
                pal,
                lang,
                now,
                is_split,
                active_pane_key,
                selected_group_members,
            };
            draw_sidebar_row(
                buf,
                x0,
                w,
                right_edge,
                render_y,
                row_rect,
                avail_h,
                row,
                is_selected,
                &ctx,
            );

            render_y = render_y.saturating_add(avail_h);
        }

        // Fill any remaining space below the last visible card
        if render_y < bottom_y {
            fill_rect(
                buf,
                Rect::new(x0, render_y, w, bottom_y - render_y),
                pal.foreground,
                pal.background,
            );
        }
    }

    // Render bottom vertical stacked sticky section headers
    for (slot, &sec_idx) in bot_anchors.iter().enumerate() {
        let anchor = &app.section_anchors[sec_idx];
        let ay = bottom_y + slot as u16;
        let rect = Rect::new(x0, ay, w, 1);
        app.hits
            .sticky_anchor_rects
            .push((rect, anchor.start_line, anchor.first_row_idx));
        draw_sticky_anchor_row(buf, x0, ay, w, right_edge, anchor, &pal);
    }
    app.sidebar_animations_primed = true;
}

struct SidebarRowDrawCtx<'a> {
    app: &'a AppState,
    pal: crate::core::theme::Palette,
    lang: crate::core::i18n::UiLang,
    now: f64,
    is_split: bool,
    active_pane_key: Option<&'a str>,
    selected_group_members: &'a [String],
}

struct AnimatedRowPlan {
    top: f64,
    entering: bool,
    #[allow(dead_code)]
    height: u16,
}

struct AnimatedExitPlan {
    row: SidebarRow,
    top: f64,
    height: u16,
}

struct SidebarAnimPlan {
    t: f64,
    rows: Vec<AnimatedRowPlan>,
    exits: Vec<AnimatedExitPlan>,
}

#[allow(clippy::too_many_arguments)]
fn draw_sidebar_row(
    buf: &mut ratatui::buffer::Buffer,
    x0: u16,
    w: u16,
    right_edge: u16,
    render_y: u16,
    row_rect: Rect,
    avail_h: u16,
    row: &SidebarRow,
    is_selected: bool,
    ctx: &SidebarRowDrawCtx<'_>,
) {
    let app = ctx.app;
    let pal = ctx.pal;
    let lang = ctx.lang;
    let now = ctx.now;
    let is_split = ctx.is_split;
    let active_pane_key = ctx.active_pane_key;
    let selected_group_members = ctx.selected_group_members;
    match row {
        SidebarRow::Separator { label } => {
            draw_section_divider_row(buf, x0, render_y, w, right_edge, label, &pal);
        }
        SidebarRow::Divider => {
            // Smart section headers draw their own quiet inline rule, so dividers act as clean breathing rows.
            fill_row(buf, x0, render_y, w, pal.foreground, pal.background);
        }
        SidebarRow::Spacer => {
            fill_row(buf, x0, render_y, w, pal.foreground, pal.background);
        }
        SidebarRow::SmartSectionHeader {
            title,
            count,
            collapsed,
            status_dot,
            ..
        } => {
            let bg = if is_selected {
                pal.block_cursor
            } else {
                pal.background
            };
            fill_row(buf, x0, render_y, w, pal.muted, bg);
            let rail = if is_selected { "▎ " } else { "  " };
            let rail_st = CellStyle::plain(if is_selected { pal.primary } else { pal.muted }, bg);
            let arrow = if *collapsed { "▸ " } else { "▾ " };
            let arrow_fg = if is_selected { pal.primary } else { pal.muted };
            let title_fg = if is_selected {
                pal.foreground
            } else {
                pal.muted
            };
            let count_fg = if is_selected { pal.soft } else { pal.muted };
            let rule_fg = if is_selected {
                pal.accent_dim
            } else {
                pal.rule
            };
            let dot_color = match status_dot {
                AttentionDot::Unread => Some(pal.error),
                AttentionDot::Waiting => Some(pal.warning),
                AttentionDot::Working => Some(pal.success),
                AttentionDot::None => None,
            };
            let count_txt = format!(" {count}  ");
            let count_w = count_txt.width() as u16;
            let dot_w: u16 = if dot_color.is_some() { 2 } else { 0 }; // " ●"
            let count_x = right_edge.saturating_sub(count_w);
            let right_cluster_x = count_x.saturating_sub(dot_w);
            let mut hx = draw_str(buf, x0, render_y, right_edge, rail, rail_st);
            hx = draw_str(
                buf,
                hx,
                render_y,
                right_cluster_x,
                arrow,
                CellStyle::plain(arrow_fg, bg),
            );
            let title_max = right_cluster_x.saturating_sub(hx) as usize;
            let shown = truncate_ellipsis(title, title_max);
            hx = draw_str(
                buf,
                hx,
                render_y,
                right_cluster_x,
                &shown,
                CellStyle::bold(title_fg, bg),
            );
            // Quiet horizontal fill rule between title and right count cluster
            let rule_end = right_cluster_x.saturating_sub(1);
            if hx.saturating_add(2) < rule_end {
                hx = draw_str(
                    buf,
                    hx,
                    render_y,
                    rule_end,
                    " ",
                    CellStyle::plain(rule_fg, bg),
                );
                let fill_w = rule_end.saturating_sub(hx);
                draw_repeat_sym(
                    buf,
                    hx,
                    render_y,
                    rule_end,
                    fill_w,
                    "─",
                    CellStyle::plain(rule_fg, bg),
                );
            }
            if let Some(col) = dot_color {
                draw_str(
                    buf,
                    right_cluster_x,
                    render_y,
                    count_x,
                    " ●",
                    CellStyle::plain(col, bg),
                );
            }
            draw_str(
                buf,
                count_x,
                render_y,
                right_edge,
                &count_txt,
                CellStyle::plain(count_fg, bg),
            );
        }
        SidebarRow::SmartShowMore {
            hidden_count,
            expanded,
            status_dot,
            ..
        } => {
            let bg = if is_selected {
                pal.block_cursor
            } else {
                pal.background
            };
            fill_row(buf, x0, render_y, w, pal.muted, bg);
            let rail = if is_selected { "▎ " } else { "  " };
            let rail_st = CellStyle::plain(if is_selected { pal.primary } else { pal.muted }, bg);
            let mut mx = draw_str(buf, x0, render_y, right_edge, rail, rail_st);
            mx = draw_str(buf, mx, render_y, right_edge, "  ", rail_st);
            let glyph = if *expanded { "▴ " } else { "▾ " };
            let glyph_fg = if is_selected { pal.primary } else { pal.dim };
            let text_fg = if is_selected {
                pal.foreground
            } else {
                pal.soft
            };
            let label = if *expanded {
                lang.smart_show_less().to_string()
            } else {
                lang.smart_show_more(*hidden_count)
            };
            let dot_col = (!*expanded).then_some(*status_dot).and_then(|d| match d {
                AttentionDot::Unread => Some(pal.error),
                AttentionDot::Waiting => Some(pal.warning),
                AttentionDot::Working => Some(pal.success),
                AttentionDot::None => None,
            });
            let dot_reserve: u16 = if dot_col.is_some() { 4 } else { 2 };
            let label_right = right_edge.saturating_sub(dot_reserve);
            mx = draw_str(
                buf,
                mx,
                render_y,
                label_right,
                glyph,
                CellStyle::plain(glyph_fg, bg),
            );
            draw_str(
                buf,
                mx,
                render_y,
                label_right,
                &truncate_ellipsis(&label, label_right.saturating_sub(mx) as usize),
                CellStyle::plain(text_fg, bg),
            );
            if let Some(col) = dot_col {
                let dx = right_edge.saturating_sub(3);
                let _ = draw_str(
                    buf,
                    dx,
                    render_y,
                    right_edge,
                    "●",
                    CellStyle::plain(col, bg),
                );
            }
        }
        SidebarRow::OlderStack { count, expanded } => {
            let bg = if is_selected {
                pal.block_cursor
            } else {
                pal.surface
            };
            let rail = if is_selected { "▎" } else { " " };
            let rail_st = CellStyle::plain(if is_selected { pal.primary } else { pal.muted }, bg);
            let border_fg = if is_selected {
                pal.accent_dim
            } else {
                pal.rule
            };
            let border_st = CellStyle::plain(border_fg, bg);
            let hint_st = CellStyle::plain(if is_selected { pal.soft } else { pal.muted }, bg);
            let arrow = if *expanded { "▾" } else { "▸" };
            let box_x = x0 + 2;
            let box_w = w.saturating_sub(3) as usize;

            fill_rect(buf, row_rect, pal.foreground, pal.background);
            if box_w >= 10 {
                let inner_w = box_w.saturating_sub(2);
                let box_rect = Rect::new(box_x, render_y, box_w as u16, avail_h);
                fill_rect(buf, box_rect, pal.foreground, bg);
                for dy in 0..avail_h {
                    draw_str(
                        buf,
                        x0,
                        render_y + dy,
                        right_edge,
                        rail,
                        CellStyle::plain(
                            if is_selected { pal.primary } else { pal.muted },
                            pal.background,
                        ),
                    );
                }
                if avail_h >= 1 {
                    let top = format!("╭{}╮", "─".repeat(inner_w));
                    draw_str(buf, box_x, render_y, right_edge, &top, border_st);
                }
                if avail_h >= 2 {
                    let older_txt = truncate_ellipsis(
                        &format!(" {arrow} {}", lang.older_count(*count)),
                        inner_w,
                    );
                    let pad = inner_w.saturating_sub(older_txt.width());
                    let mut cx = draw_str(buf, box_x, render_y + 1, right_edge, "│", border_st);
                    cx = draw_str(
                        buf,
                        cx,
                        render_y + 1,
                        right_edge,
                        &older_txt,
                        CellStyle::bold(pal.foreground, bg),
                    );
                    if pad > 0 {
                        cx = draw_str(
                            buf,
                            cx,
                            render_y + 1,
                            right_edge,
                            &" ".repeat(pad),
                            border_st,
                        );
                    }
                    draw_str(buf, cx, render_y + 1, right_edge, "│", border_st);
                }
                if avail_h >= 3 {
                    let hint_txt = truncate_ellipsis(
                        &format!(" {} ", lang.older_hint(*expanded)),
                        inner_w.saturating_sub(1),
                    );
                    let rem = inner_w.saturating_sub(1 + hint_txt.width());
                    let mut cx = draw_str(buf, box_x, render_y + 2, right_edge, "╰─", border_st);
                    cx = draw_str(buf, cx, render_y + 2, right_edge, &hint_txt, hint_st);
                    if rem > 0 {
                        cx = draw_str(
                            buf,
                            cx,
                            render_y + 2,
                            right_edge,
                            &"─".repeat(rem),
                            border_st,
                        );
                    }
                    draw_str(buf, cx, render_y + 2, right_edge, "╯", border_st);
                }
            } else {
                fill_rect(buf, row_rect, pal.foreground, bg);
                for dy in 0..avail_h {
                    draw_str(buf, x0, render_y + dy, right_edge, rail, rail_st);
                }
                if avail_h >= 2 {
                    let older_txt = format!(" {arrow} {}", lang.older_count(*count));
                    draw_str(
                        buf,
                        x0 + 1,
                        render_y + 1,
                        right_edge,
                        &older_txt,
                        CellStyle::bold(pal.foreground, bg),
                    );
                }
                if avail_h >= 3 {
                    let hint_txt = format!("   {}", lang.older_hint(*expanded));
                    draw_str(buf, x0 + 1, render_y + 2, right_edge, &hint_txt, hint_st);
                }
            }
        }
        SidebarRow::CocoPinned => {
            let content_right = right_edge.saturating_sub(1).max(x0);
            let coco_active = app.coco.active;
            let bg = if coco_active || is_selected {
                pal.block_cursor
            } else {
                pal.background
            };
            let hi = coco_active || is_selected;
            let rail = if coco_active || is_selected {
                "▎ "
            } else {
                "  "
            };
            if avail_h >= 1 {
                fill_row(buf, x0, render_y, w, pal.foreground, bg);
                let mut cx = draw_str(
                    buf,
                    x0,
                    render_y,
                    right_edge,
                    rail,
                    CellStyle::plain(pal.primary, bg),
                );
                cx = draw_str(
                    buf,
                    cx,
                    render_y,
                    right_edge,
                    "✦ ",
                    CellStyle::bold(pal.primary, bg),
                );
                cx = draw_str(
                    buf,
                    cx,
                    render_y,
                    content_right.saturating_sub(2),
                    "Coco",
                    if hi {
                        CellStyle::bold(pal.foreground, bg)
                    } else {
                        CellStyle::bold(pal.soft, bg)
                    },
                );
                let jobs = app.coco.summary.active_jobs_count;
                if jobs > 0 && cx.saturating_add(10) < content_right {
                    let badge = if lang.is_zh() {
                        format!(" · {jobs} 后台")
                    } else {
                        format!(" · {jobs} bg")
                    };
                    cx = draw_str(
                        buf,
                        cx,
                        render_y,
                        content_right.saturating_sub(10),
                        &badge,
                        CellStyle::plain(pal.primary, bg),
                    );
                }
                let _ = cx;
                let dot_str = if app.coco.summary.working || app.coco.summary.unread {
                    "●"
                } else {
                    ""
                };
                let mut meta_right = content_right.saturating_sub(1);
                if !dot_str.is_empty() {
                    let dot_fg = if app.coco.summary.working {
                        pal.success
                    } else {
                        pal.primary
                    };
                    meta_right = content_right.saturating_sub(2);
                    draw_str(
                        buf,
                        meta_right,
                        render_y,
                        right_edge,
                        dot_str,
                        CellStyle::bold(dot_fg, bg),
                    );
                    meta_right = meta_right.saturating_sub(1);
                }
                if app.coco.summary.mtime_secs > 0.0 {
                    let (rel, _, _) =
                        format_relative_time_lang(app.coco.summary.mtime_secs, now_epoch(), lang);
                    let rw = rel.width() as u16;
                    if meta_right > cx.saturating_add(rw + 1) {
                        draw_str(
                            buf,
                            meta_right.saturating_sub(rw),
                            render_y,
                            meta_right,
                            &rel,
                            CellStyle::plain(pal.dim, bg),
                        );
                    }
                }
            }
            if avail_h >= 2 {
                fill_row(buf, x0, render_y + 1, w, pal.foreground, bg);
                let snippet = if !app.coco.summary.last_text.is_empty() {
                    app.coco.summary.last_text.as_str()
                } else if lang.is_zh() {
                    "个人助理 · 即问即答"
                } else {
                    "Personal assistant"
                };
                let max_snip = (content_right.saturating_sub(x0 + 4)) as usize;
                let clipped = truncate_ellipsis(snippet, max_snip.max(4));
                draw_str(
                    buf,
                    x0 + 4,
                    render_y + 1,
                    content_right.saturating_sub(1),
                    &clipped,
                    CellStyle::plain(if hi { pal.soft } else { pal.muted }, bg),
                );
            }
            if avail_h >= 3 {
                fill_row(buf, x0, render_y + 2, w, pal.divider, pal.background);
                if w > 2 {
                    draw_repeat_sym(
                        buf,
                        x0 + 1,
                        render_y + 2,
                        right_edge.saturating_sub(1),
                        w.saturating_sub(2),
                        "─",
                        CellStyle::plain(pal.divider, pal.background),
                    );
                }
            }
        }
        SidebarRow::GroupCard {
            project_label,
            member_count,
            collapsed,
            pinned,
            member_keys,
            ..
        } => {
            let group_in_split = is_split
                && app
                    .panes
                    .iter()
                    .all(|p| member_keys.iter().any(|m| m == &p.session_key));
            let bg = if group_in_split && is_selected {
                pal.split_cursor
            } else if group_in_split {
                pal.split_bg
            } else if is_selected {
                pal.block_cursor
            } else {
                pal.background
            };
            let hi = is_selected || group_in_split;
            let rail = if is_selected { "▎ " } else { "  " };
            let arrow = if *collapsed { "▸ " } else { "▾ " };
            let pin_mark = if *pinned { "↑ " } else { "" };

            let rail_st = CellStyle::plain(pal.primary, bg);
            let title_st = if hi {
                CellStyle::bold(pal.foreground, bg)
            } else {
                CellStyle::bold(pal.soft, bg)
            };
            let muted_st = CellStyle::plain(if hi { pal.soft } else { pal.muted }, bg);
            let tree_st = CellStyle::plain(if hi { pal.accent_dim } else { pal.line }, bg);

            if avail_h >= 1 {
                fill_row(buf, x0, render_y, w, pal.foreground, bg);
                let count_txt = format!(" {member_count}  ");
                let count_x = right_edge.saturating_sub(count_txt.width() as u16);
                let mut gx = draw_str(buf, x0, render_y, count_x, rail, rail_st);
                gx = draw_str(
                    buf,
                    gx,
                    render_y,
                    count_x,
                    arrow,
                    CellStyle::plain(if hi { pal.primary } else { pal.muted }, bg),
                );
                if !pin_mark.is_empty() {
                    gx = draw_str(
                        buf,
                        gx,
                        render_y,
                        count_x,
                        pin_mark,
                        CellStyle::plain(pal.primary, bg),
                    );
                }
                gx = draw_str(buf, gx, render_y, count_x, lang.split_view(), title_st);
                gx = draw_str(
                    buf,
                    gx,
                    render_y,
                    count_x,
                    " · ",
                    CellStyle::plain(if hi { pal.soft } else { pal.dim }, bg),
                );
                let proj_rem = count_x.saturating_sub(gx) as usize;
                let proj_disp = truncate_ellipsis(project_label, proj_rem);
                draw_str(buf, gx, render_y, count_x, &proj_disp, muted_st);
                draw_str(buf, count_x, render_y, right_edge, &count_txt, muted_st);
            }
            if avail_h >= 2 {
                let y2 = render_y + 1;
                fill_row(buf, x0, y2, w, pal.foreground, bg);
                let sx0 = draw_str(buf, x0, y2, right_edge, rail, rail_st);
                if *collapsed {
                    let mut waiting_n = 0usize;
                    let mut working_n = 0usize;
                    let mut unread_n = 0usize;
                    let mut latest = 0.0_f64;
                    for k in member_keys {
                        if let Some(ms) = app.lookup_session(k) {
                            latest = latest.max(ms.mtime);
                            match ms.dot {
                                AttentionDot::Waiting => waiting_n += 1,
                                AttentionDot::Working => working_n += 1,
                                AttentionDot::Unread => unread_n += 1,
                                AttentionDot::None => {}
                            }
                        }
                    }
                    let (t_str, tier, bold_t) = format_relative_time_lang(latest, now, lang);
                    let t_mod = if bold_t {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    };
                    let time_fg = if hi { pal.soft } else { pal.time_tiers[tier] };
                    let tx = right_edge.saturating_sub(t_str.width() as u16 + 2);
                    let sum_max = tx.saturating_sub(1);
                    let mut sx = draw_str(buf, sx0, y2, sum_max, "  ", muted_st);
                    if waiting_n == 0 && working_n == 0 && unread_n == 0 {
                        let all_read = lang.group_all_read(*member_count);
                        draw_str(buf, sx, y2, sum_max, &all_read, muted_st);
                    } else {
                        for (cnt, col) in [
                            (waiting_n, pal.warning),
                            (working_n, pal.success),
                            (unread_n, pal.error),
                        ] {
                            if cnt > 0 && sx + 3 <= sum_max {
                                sx = draw_str(buf, sx, y2, sum_max, "●", CellStyle::plain(col, bg));
                                let num = format!(" {cnt}  ");
                                sx = draw_str(buf, sx, y2, sum_max, &num, muted_st);
                            }
                        }
                    }
                    draw_str(
                        buf,
                        tx,
                        y2,
                        right_edge,
                        &t_str,
                        CellStyle::new(time_fg, bg, t_mod),
                    );
                } else {
                    let sx = draw_str(buf, sx0, y2, right_edge, "│ ", tree_st);
                    let count_lbl = lang.sessions_count(*member_count);
                    draw_str(buf, sx, y2, right_edge, &count_lbl, muted_st);
                }
            }
            if avail_h >= 3 {
                // Breathing gap row on unified canvas; keep subtle tree trunk when expanded.
                let y3 = render_y + 2;
                fill_row(buf, x0, y3, w, pal.foreground, pal.background);
                if !*collapsed {
                    draw_str(
                        buf,
                        x0,
                        y3,
                        right_edge,
                        "  │",
                        CellStyle::plain(pal.line, pal.background),
                    );
                }
            }
        }
        SidebarRow::SessionCard {
            session_key,
            in_group,
            is_last_member,
            title_match_indices,
            ..
        } => {
            if let Some(s) = app.lookup_session(session_key) {
                let in_split = !app.coco.active
                    && is_split
                    && app.panes.iter().any(|p| p.session_key == *session_key);
                let is_active_pane =
                    !app.coco.active && active_pane_key == Some(session_key.as_str());
                let group_selected = !selected_group_members.is_empty()
                    && selected_group_members.iter().any(|m| m == session_key);
                let cursor_hi = is_selected || group_selected;
                let card_hi = cursor_hi || (in_split && is_active_pane);
                let bg = if in_split && is_active_pane && cursor_hi {
                    pal.split_active_cursor
                } else if in_split && is_active_pane {
                    pal.split_active
                } else if in_split && cursor_hi {
                    pal.split_cursor
                } else if in_split {
                    pal.split_bg
                } else if cursor_hi {
                    pal.block_cursor
                } else {
                    pal.background
                };

                let rail = if is_selected || is_active_pane {
                    "▎ "
                } else {
                    "  "
                };
                let rail_fg = if is_selected {
                    pal.primary
                } else if is_active_pane {
                    pal.accent_dim
                } else {
                    pal.muted
                };
                let rail_st = CellStyle::plain(rail_fg, bg);
                let tree_fg = if card_hi { pal.primary } else { pal.line };
                let tree_cont_fg = if card_hi { pal.accent_dim } else { pal.line };
                let tree_st = CellStyle::plain(tree_fg, bg);
                let tree_cont_st = CellStyle::plain(tree_cont_fg, bg);
                let is_multi = !app.multi_selected.is_empty()
                    && app.multi_selected.iter().any(|k| k == session_key);
                let text_right = right_edge.saturating_sub(1).max(x0);

                // Row 0: rail + [multi] + [tree] + fixed 2-col status dot + crisp title
                if avail_h >= 1 {
                    fill_row(buf, x0, render_y, w, pal.foreground, bg);
                    let mut rx = draw_str(buf, x0, render_y, text_right, rail, rail_st);
                    if is_multi {
                        rx = draw_str(
                            buf,
                            rx,
                            render_y,
                            text_right,
                            "✓ ",
                            CellStyle::bold(pal.primary, bg),
                        );
                    }
                    if in_group.is_some() {
                        let branch = if *is_last_member { "└ " } else { "├ " };
                        rx = draw_str(buf, rx, render_y, text_right, branch, tree_st);
                    }
                    // Fixed 2-col status dot lane keeps every session title vertically aligned.
                    match s.dot {
                        AttentionDot::Waiting => {
                            rx = draw_str(
                                buf,
                                rx,
                                render_y,
                                text_right,
                                "● ",
                                CellStyle::plain(pal.warning, bg),
                            );
                        }
                        AttentionDot::Working => {
                            rx = draw_str(
                                buf,
                                rx,
                                render_y,
                                text_right,
                                "● ",
                                CellStyle::plain(pal.success, bg),
                            );
                        }
                        AttentionDot::Unread => {
                            rx = draw_str(
                                buf,
                                rx,
                                render_y,
                                text_right,
                                "● ",
                                CellStyle::plain(pal.error, bg),
                            );
                        }
                        AttentionDot::None => {
                            rx = draw_str(
                                buf,
                                rx,
                                render_y,
                                text_right,
                                "  ",
                                CellStyle::plain(pal.foreground, bg),
                            );
                        }
                    }
                    let title_st = if card_hi || is_active_pane {
                        CellStyle::bold(pal.foreground, bg)
                    } else {
                        CellStyle::plain(pal.foreground, bg)
                    };
                    draw_str_highlighted_padded(
                        buf,
                        RowSpan::new(rx, render_y, text_right),
                        &s.title,
                        title_match_indices,
                        title_st,
                        pal.match_fg,
                    );
                }

                // Row 1: aligned metadata (`Project · Agent · ↻N`) + right-aligned relative time
                if avail_h >= 2 {
                    let y2 = render_y + 1;
                    fill_row(buf, x0, y2, w, pal.foreground, bg);
                    let mut rx = draw_str(buf, x0, y2, right_edge, rail, rail_st);
                    if is_multi {
                        rx = draw_str(buf, rx, y2, right_edge, "  ", rail_st);
                    }
                    if in_group.is_some() {
                        if *is_last_member {
                            rx = draw_str(buf, rx, y2, right_edge, "    ", tree_cont_st);
                        } else {
                            rx = draw_str(buf, rx, y2, right_edge, "│   ", tree_cont_st);
                        }
                    } else {
                        rx = draw_str(buf, rx, y2, right_edge, "  ", rail_st);
                    }

                    let (t_str, tier, bold_t) = format_relative_time_lang(s.mtime, now, lang);
                    let t_mod = if bold_t {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    };
                    let time_fg = if card_hi {
                        pal.soft
                    } else {
                        pal.time_tiers[tier]
                    };
                    let right_margin = if w >= 28 { 2 } else { 1 };
                    let tx = right_edge.saturating_sub(t_str.width() as u16 + right_margin);
                    let meta_max_x = tx.saturating_sub(1);
                    let meta_budget = meta_max_x.saturating_sub(rx) as usize;
                    let meta_st = CellStyle::plain(if card_hi { pal.soft } else { pal.muted }, bg);

                    let rt_name = runtime_display_name(&s.runtime);
                    let loop_suffix = s
                        .loop_count
                        .map(|lc| format!(" · {}", format_loop_count(lc)))
                        .unwrap_or_default();
                    let short_meta = format!("{rt_name}{loop_suffix}");
                    let meta_text = if in_group.is_none() && !s.project_label.is_empty() {
                        let full_meta = format!("{} · {short_meta}", s.project_label);
                        if full_meta.width() <= meta_budget {
                            full_meta
                        } else {
                            short_meta
                        }
                    } else {
                        short_meta
                    };
                    let clipped_meta = truncate_ellipsis(&meta_text, meta_budget);
                    let after_meta = draw_str(buf, rx, y2, meta_max_x, &clipped_meta, meta_st);

                    if let Some(ref run) = s.delegated_run {
                        let badge = run.badge_label();
                        let rem = meta_max_x.saturating_sub(after_meta) as usize;
                        if badge.width() + 3 <= rem {
                            let badge_fg = if run.has_questions || run.execution == "waiting_input"
                            {
                                pal.warning
                            } else {
                                pal.primary
                            };
                            let bx = draw_str(buf, after_meta, y2, meta_max_x, " · ", meta_st);
                            draw_str(
                                buf,
                                bx,
                                y2,
                                meta_max_x,
                                badge,
                                CellStyle::bold(badge_fg, bg),
                            );
                        }
                    }

                    draw_str(
                        buf,
                        tx,
                        y2,
                        right_edge,
                        &t_str,
                        CellStyle::new(time_fg, bg, t_mod),
                    );
                }

                // Row 2: 1-row blank breathing gap on unified canvas (selection wraps only rows 0-1)
                if avail_h >= 3 {
                    let y3 = render_y + 2;
                    fill_row(buf, x0, y3, w, pal.foreground, pal.background);
                    if in_group.is_some() && !*is_last_member {
                        draw_str(
                            buf,
                            x0,
                            y3,
                            right_edge,
                            "  │",
                            CellStyle::plain(pal.line, pal.background),
                        );
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_scratch(
    buf: &mut ratatui::buffer::Buffer,
    scratch: &ratatui::buffer::Buffer,
    x0: u16,
    w: u16,
    target_y: i32,
    rows: u16,
    clip_top: u16,
    clip_bottom: u16,
) {
    if rows == 0 || w == 0 || target_y >= clip_bottom as i32 {
        return;
    }
    let mut start_row = 0u16;
    let mut y = target_y;
    if y < clip_top as i32 {
        let skip = (clip_top as i32 - y) as u16;
        if skip >= rows {
            return;
        }
        start_row = skip;
        y += skip as i32;
    }
    if y < 0 {
        return;
    }
    let max_rows = rows.saturating_sub(start_row);
    let room = (clip_bottom as i32 - y).max(0) as u16;
    let count = max_rows.min(room);
    for r in 0..count {
        let sy = start_row + r;
        let dy = y as u16 + r;
        for c in 0..w {
            let src = &scratch[(c, sy)];
            if let Some(dst) = buf.cell_mut((x0 + c, dy)) {
                *dst = src.clone();
            }
        }
    }
}

/// Computes `(top_docked, bottom_docked)` section indices for bidirectional vertical stacking.
///
/// Reserves at least half the list viewport (minimum 6 lines) for scrollable session cards,
/// and disables stacking when fewer than 2 sections exist or the viewport height is `< 12`.
pub fn compute_sticky_sections(
    anchors: &[SidebarSectionAnchor],
    scroll_top: usize,
    total_view_h: usize,
) -> (Vec<usize>, Vec<usize>) {
    if anchors.len() < 2 || total_view_h < 12 {
        return (Vec::new(), Vec::new());
    }
    let min_body = (total_view_h / 2).max(6);
    let budget = total_view_h.saturating_sub(min_body);
    if budget == 0 {
        return (Vec::new(), Vec::new());
    }
    let max_top = 3usize.min(budget);
    let max_bot = 3usize.min(budget);

    let mut top = Vec::new();
    for (i, sec) in anchors.iter().enumerate() {
        // Inline separators (`Pinned↑`, `Today↑`, `Yesterday↑`) sit at the bottom
        // of each section (`end_line - 1`), so docking only once `end_line <= scroll_top`
        // hands off seamlessly from the inline separator with zero duplication.
        if sec.end_line <= scroll_top {
            top.push(i);
        }
    }
    if top.len() > max_top {
        let keep_tail = top.len() - max_top;
        top.drain(0..keep_tail);
    }

    let top_n = top.len();
    let avail_bot = max_bot.min(budget.saturating_sub(top_n));
    let mut bot = Vec::new();
    if avail_bot > 0 {
        let mut bot_n = 0usize;
        for _ in 0..=avail_bot {
            let body_h = total_view_h.saturating_sub(top_n + bot_n);
            let vis_end = scroll_top.saturating_add(body_h);
            let next: Vec<usize> = anchors
                .iter()
                .enumerate()
                .filter(|(i, sec)| !top.contains(i) && sec.start_line >= vis_end)
                .map(|(i, _)| i)
                .take(avail_bot)
                .collect();
            let next_len = next.len();
            bot = next;
            if next_len == bot_n {
                break;
            }
            bot_n = next_len;
        }
    }

    (top, bot)
}

#[allow(clippy::too_many_arguments)]
fn draw_section_divider_row(
    buf: &mut ratatui::buffer::Buffer,
    x0: u16,
    y: u16,
    w: u16,
    right_edge: u16,
    label: &str,
    pal: &crate::core::theme::Palette,
) {
    fill_row(buf, x0, y, w, pal.muted, pal.background);
    let rule_st = CellStyle::plain(pal.rule, pal.background);
    let lbl_st = CellStyle::bold(pal.muted, pal.background);
    let rule_end = right_edge.saturating_sub(2).max(x0);
    let mut sx = draw_str(buf, x0, y, rule_end, "  ", lbl_st);
    sx = draw_str(buf, sx, y, rule_end, label, lbl_st);
    if sx.saturating_add(1) < rule_end {
        sx = draw_str(buf, sx, y, rule_end, " ", rule_st);
        let fill_w = rule_end.saturating_sub(sx);
        draw_repeat_sym(buf, sx, y, rule_end, fill_w, "─", rule_st);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sticky_anchor_row(
    buf: &mut ratatui::buffer::Buffer,
    x0: u16,
    y: u16,
    w: u16,
    right_edge: u16,
    anchor: &SidebarSectionAnchor,
    pal: &crate::core::theme::Palette,
) {
    let bg = pal.footer_bg;
    fill_row(buf, x0, y, w, pal.soft, bg);
    let dot_color = match anchor
        .status_dot
        .header_dot(crate::infra::data::SmartHeaderSurface::StackedDock)
    {
        AttentionDot::Unread => Some(pal.error),
        AttentionDot::Waiting => Some(pal.warning),
        AttentionDot::Working => Some(pal.success),
        AttentionDot::None => None,
    };
    let count_txt = format!(" {}  ", anchor.count);
    let count_w = count_txt.width() as u16;
    let dot_w: u16 = if dot_color.is_some() { 2 } else { 0 }; // " ●"
    let count_x = right_edge.saturating_sub(count_w);
    let right_cluster_x = count_x.saturating_sub(dot_w);

    let mut hx = draw_str(
        buf,
        x0,
        y,
        right_edge,
        "  ",
        CellStyle::plain(pal.muted, bg),
    );
    let arrow = if anchor.collapsed { "▸ " } else { "▾ " };
    hx = draw_str(
        buf,
        hx,
        y,
        right_cluster_x,
        arrow,
        CellStyle::plain(pal.muted, bg),
    );
    let title_max = right_cluster_x.saturating_sub(hx) as usize;
    let shown = truncate_ellipsis(&anchor.label, title_max);
    hx = draw_str(
        buf,
        hx,
        y,
        right_cluster_x,
        &shown,
        CellStyle::bold(pal.soft, bg),
    );
    let rule_end = right_cluster_x.saturating_sub(1);
    if hx.saturating_add(2) < rule_end {
        hx = draw_str(buf, hx, y, rule_end, " ", CellStyle::plain(pal.rule, bg));
        let fill_w = rule_end.saturating_sub(hx);
        draw_repeat_sym(
            buf,
            hx,
            y,
            rule_end,
            fill_w,
            "─",
            CellStyle::plain(pal.rule, bg),
        );
    }
    if let Some(col) = dot_color {
        draw_str(
            buf,
            right_cluster_x,
            y,
            count_x,
            " ●",
            CellStyle::plain(col, bg),
        );
    }
    draw_str(
        buf,
        count_x,
        y,
        right_edge,
        &count_txt,
        CellStyle::plain(pal.muted, bg),
    );
}

#[inline]
fn draw_chip(
    buf: &mut ratatui::buffer::Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    label: &str,
    style: CellStyle,
) -> u16 {
    let mut cx = draw_str(buf, x, y, max_x, " ", style);
    cx = draw_str(buf, cx, y, max_x, label, style);
    draw_str(buf, cx, y, max_x, " ", style)
}

/// Formats `Agent` and `Project` chip labels to fit cleanly within `avail_cells`
/// (which includes 2 padding cells per chip + 1 gap cell between them).
/// Unfiltered chips stay quiet (`Agent ▾`, `Project ▾`); filtered chips highlight the value (`Codex ×`).
fn format_budgeted_filter_chips(
    agent_prefix: &str,
    agent_val: &str,
    agent_selected: bool,
    proj_prefix: &str,
    proj_val: &str,
    proj_selected: bool,
    avail_cells: usize,
) -> (String, String) {
    // Inner text budget = avail_cells minus 2 spaces per chip (4) minus 1 gap between chips (1) = -5
    let inner_budget = avail_cells.saturating_sub(5);
    let raw_a = if agent_selected {
        format!("{agent_val} ×")
    } else {
        format!("{agent_prefix} ▾")
    };
    let raw_p = if proj_selected {
        format!("{proj_val} ×")
    } else {
        format!("{proj_prefix} ▾")
    };
    if raw_a.width() + raw_p.width() <= inner_budget {
        return (raw_a, raw_p);
    }

    let a_budget = (inner_budget / 2).max(4);
    let p_budget = inner_budget.saturating_sub(a_budget).max(4);

    let fit_one = |prefix: &str, val: &str, selected: bool, budget: usize| -> String {
        let sym = if selected { '×' } else { '▾' };
        let core = if selected { val } else { prefix };
        let full = format!("{core} {sym}");
        if full.width() <= budget {
            return full;
        }
        let compact = format!("{core}{sym}");
        if compact.width() <= budget {
            return compact;
        }
        let val_budget = budget.saturating_sub(2).max(1);
        format!("{} {sym}", truncate_ellipsis(core, val_budget))
    };

    let mut a_str = fit_one(agent_prefix, agent_val, agent_selected, a_budget);
    let p_extra = a_budget.saturating_sub(a_str.width());
    let p_str = fit_one(proj_prefix, proj_val, proj_selected, p_budget + p_extra);
    let a_extra = (p_budget + p_extra).saturating_sub(p_str.width());
    if a_extra > 0 && a_str.width() < raw_a.width() {
        a_str = fit_one(agent_prefix, agent_val, agent_selected, a_budget + a_extra);
    }
    (a_str, p_str)
}

/// Tiny fixed-capacity stack string writer (zero heap allocation for numeric labels).
struct StackStr<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> StackStr<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn as_str(&self) -> &str {
        // SAFETY: only written via `fmt::Write::write_str` with valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

impl std::fmt::Write for StackStr<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        let take = bytes.len().min(avail);
        // Ensure we don't split a UTF-8 codepoint if truncated
        let mut safe_take = take;
        while safe_take > 0 && !s.is_char_boundary(safe_take) {
            safe_take -= 1;
        }
        self.buf[self.len..self.len + safe_take].copy_from_slice(&bytes[..safe_take]);
        self.len += safe_take;
        Ok(())
    }
}
