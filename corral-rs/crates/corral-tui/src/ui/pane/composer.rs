use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_chat_composer(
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
        let stop_rect = Rect::new(last_right, last_y, width, 1);
        let hovered = app.modals.is_empty()
            && app
                .hovered_cell
                .is_some_and(|(hx, hy)| hit(stop_rect, hx, hy));
        let bg = if hovered {
            error_tint_bg(&pal)
        } else {
            pal.background
        };
        draw_str(
            buf,
            last_right,
            last_y,
            full_right,
            label,
            CellStyle::plain(pal.error, bg),
        );
        app.hits.chat_stop_rects.push((stop_rect, idx));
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
        app.hits.chat_composer_hits.push(ChatComposerHit {
            pane_idx: idx,
            field,
            inner,
            text_x: prompt_x,
            rows: vec![ChatComposerRowHit {
                cells: Vec::new(),
                end_byte: 0,
            }],
        });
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
        app.hits.chat_composer_hits.push(ChatComposerHit {
            pane_idx: idx,
            field,
            inner,
            text_x: prompt_x,
            rows: layout
                .row_hits
                .iter()
                .skip(scroll_top)
                .take(vis_h)
                .cloned()
                .collect(),
        });
        if focused {
            let cy = inner.y + layout.cursor_row.saturating_sub(scroll_top) as u16;
            let right = if cy == last_y { last_right } else { full_right };
            let cx = (prompt_x + layout.cursor_col as u16).min(right.saturating_sub(1));
            app.hits.chat_composer_cursor = Some((cx, cy));
        }
    }
}

fn error_tint_bg(pal: &Palette) -> Color {
    match (pal.error, pal.background) {
        (Color::Rgb(er, eg, eb), Color::Rgb(br, bg, bb)) => {
            let mix = |error: u8, base: u8| -> u8 {
                ((u16::from(error) * 16 + u16::from(base) * 84 + 50) / 100) as u8
            };
            Color::Rgb(mix(er, br), mix(eg, bg), mix(eb, bb))
        }
        _ => pal.background,
    }
}

pub(super) fn render_composer_completion_popup(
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
    let bg = pal.surface;
    fill_rect(buf, popup_rect, pal.foreground, bg);

    let border_st = CellStyle::plain(pal.rule, bg);
    let inner_w = popup_w.saturating_sub(2) as usize;
    let title = match comp.kind {
        crate::app::chat_features::CompletionKind::Skill => {
            let any_cmd = comp.items.iter().any(|i| i.action.is_some());
            let all_cmd = any_cmd && comp.items.iter().all(|i| i.action.is_some());
            if all_cmd {
                format!(" / Commands ({}) ", comp.items.len())
            } else if any_cmd {
                format!(" / Commands & Skills ({}) ", comp.items.len())
            } else {
                format!(" / Skills ({}) ", comp.items.len())
            }
        }
        crate::app::chat_features::CompletionKind::File => {
            format!(" @ Files ({}) ", comp.items.len())
        }
    };
    let clipped_title = truncate_ellipsis(&title, inner_w.saturating_sub(2));
    let top_dash = inner_w.saturating_sub(clipped_title.width() + 1);
    let mut tx = draw_str(buf, px, py, px + popup_w, "╭─", border_st);
    tx = draw_str(
        buf,
        tx,
        py,
        px + popup_w,
        &clipped_title,
        CellStyle::bold(pal.primary, bg),
    );
    draw_str(
        buf,
        tx,
        py,
        px + popup_w,
        &format!("{}╮", "─".repeat(top_dash)),
        border_st,
    );

    let hint = if comp
        .items
        .get(comp.cursor)
        .is_some_and(|i| i.action.is_some())
    {
        " ↑↓ Select · Enter Open · Tab Complete · Esc Close "
    } else {
        " ↑↓ Select · Tab/Enter Insert · Esc Close "
    };
    let clipped_hint = truncate_ellipsis(hint, inner_w.saturating_sub(2));
    let bot_dash = inner_w.saturating_sub(clipped_hint.width() + 1);
    let mut bx = draw_str(buf, px, py + popup_h - 1, px + popup_w, "╰─", border_st);
    bx = draw_str(
        buf,
        bx,
        py + popup_h - 1,
        px + popup_w,
        &clipped_hint,
        CellStyle::plain(pal.muted, bg),
    );
    draw_str(
        buf,
        bx,
        py + popup_h - 1,
        px + popup_w,
        &format!("{}╯", "─".repeat(bot_dash)),
        border_st,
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
        let row_bg = if selected { pal.selection_bg } else { bg };
        draw_str(buf, px, ry, px + 1, "│", border_st);
        draw_str(buf, px + popup_w - 1, ry, px + popup_w, "│", border_st);
        fill_row(buf, px + 1, ry, popup_w - 2, pal.foreground, row_bg);

        let row_right = px + popup_w - 1;
        let mut cx = px + 1;
        let lead = if selected { "▎ " } else { "  " };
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
                    CellStyle::plain(if selected { pal.soft } else { pal.muted }, row_bg),
                );
                avail_right = bx;
            }
        }

        let label = format!("{sigil}{}", item.name);
        let name_st = if selected {
            CellStyle::bold(pal.foreground, row_bg)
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
                CellStyle::plain(if selected { pal.soft } else { pal.muted }, row_bg),
            );
        }

        hits.chat_completion_rects.push((
            Rect::new(px + 1, ry, popup_w.saturating_sub(2), 1),
            comp.pane_idx,
            item_idx,
        ));
    }
}
