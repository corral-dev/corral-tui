use super::*;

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

pub(super) const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) fn render_startup_failure_banner(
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
    fill_row(buf, toast_x, toast_y, toast_w, pal.foreground, pal.surface);
    let body_budget = close_x.saturating_sub(toast_x + 1) as usize;
    let clipped = truncate_ellipsis(&label, body_budget);
    draw_str(
        buf,
        toast_x + 1,
        toast_y,
        close_x,
        &clipped,
        CellStyle::bold(pal.primary, pal.surface),
    );
    draw_str(
        buf,
        close_x,
        toast_y,
        toast_x + toast_w,
        close_txt,
        CellStyle::plain(pal.muted, pal.surface),
    );
}

/// Renders top-right borderless elevated notification cards (stacked flush with zero
/// blank rows between cards), smooth right-edge slide-in/shrink-out transitions,
/// CJK split-cell cleanup, and subtle surface-ladder hover lift.
pub fn render_notification_toasts(frame: &mut Frame, area: Rect, app: &mut AppState) {
    use crate::app::notifications::NotificationKind;
    use crate::ui::CELL_WIDTH_1;

    app.hits.notification_toast_rects.clear();
    app.hits.notification_toast_close_rects.clear();
    if app.notifications.toasts.is_empty() || area.width < 28 || area.height < 6 {
        return;
    }

    let now = std::time::Instant::now();
    let pal = app.palette;
    let lang = app.lang;
    let full_w = 40u16.min(area.width.saturating_sub(4)).max(26);
    let card_h = 3u16;
    let right_edge = area.x.saturating_add(area.width.saturating_sub(2));
    let max_bottom = area.y.saturating_add(area.height.saturating_sub(2));
    let mut cur_y = area.y.saturating_add(2);

    let buf = frame.buffer_mut();
    let ba = buf.area;
    let bw = ba.width as usize;

    let (primary_bg, alt_bg, hover_bg, title_fg, body_fg, close_muted_fg) = if pal.is_dark {
        (
            pal.panel,              // #262B33 lifted graphite base
            Color::Rgb(42, 48, 56), // #2A3038 subtle adjacent step
            Color::Rgb(49, 58, 67), // #313A43 soft hover lift
            pal.foreground,         // #E4E7EB
            pal.soft,               // #B4BCC7
            pal.muted,              // #858D99
        )
    } else {
        (
            pal.surface,               // #EFF2F5 separates from #F8F9FA chat canvas
            pal.panel,                 // #E6EAEF subtle adjacent step
            Color::Rgb(249, 252, 251), // #F9FCFB soft hover lift
            pal.foreground,
            pal.soft,
            pal.muted,
        )
    };

    for (stack_idx, toast) in app.notifications.toasts.iter().enumerate() {
        if cur_y.saturating_add(card_h) > max_bottom {
            break;
        }
        let frac = toast.width_fraction(now);
        if frac <= 0.0 {
            continue;
        }
        let vis_w = ((full_w as f64) * frac).round().clamp(1.0, full_w as f64) as u16;
        let toast_x = right_edge.saturating_sub(vis_w);
        let rect = Rect::new(toast_x, cur_y, vis_w, card_h);

        // Sanitize any split double-width CJK glyphs straddling either vertical edge.
        for row_y in cur_y..cur_y.saturating_add(card_h) {
            if row_y < ba.y || row_y >= ba.y.saturating_add(ba.height) {
                continue;
            }
            let row_base = (row_y - ba.y) as usize * bw;
            if toast_x > ba.x && toast_x < ba.x.saturating_add(ba.width) {
                let x_off = (toast_x - ba.x) as usize;
                if buf.content[row_base + x_off].symbol().is_empty() {
                    let prev = &mut buf.content[row_base + x_off - 1];
                    prev.set_symbol(" ");
                    prev.diff_option = CELL_WIDTH_1;
                }
            }
            let after_x = toast_x.saturating_add(vis_w);
            if after_x >= ba.x && after_x < ba.x.saturating_add(ba.width) {
                let x_off = (after_x - ba.x) as usize;
                if buf.content[row_base + x_off].symbol().is_empty() {
                    let next = &mut buf.content[row_base + x_off];
                    next.set_symbol(" ");
                    next.diff_option = CELL_WIDTH_1;
                }
            }
        }

        let accent = match toast.kind {
            NotificationKind::Completed => pal.success,
            NotificationKind::Waiting => pal.warning,
            NotificationKind::Aborted => pal.error,
        };
        let hovered = toast.is_hovered();
        let bg = if hovered {
            hover_bg
        } else if stack_idx.is_multiple_of(2) {
            primary_bg
        } else {
            alt_bg
        };
        let rail_sym = if hovered { "▌" } else { "▎" };
        let rail_st = CellStyle::plain(accent, bg);

        fill_rect(buf, rect, title_fg, bg);

        let max_x = toast_x.saturating_add(vis_w);
        for row_y in cur_y..cur_y.saturating_add(card_h) {
            draw_str(buf, toast_x, row_y, max_x, rail_sym, rail_st);
        }

        let mut close_hit: Option<Rect> = None;
        if vis_w >= 10 {
            let inner_x = toast_x.saturating_add(2);
            let inner_max_x = max_x.saturating_sub(1);
            let inner_w = inner_max_x.saturating_sub(inner_x) as usize;
            let kind_lbl = lang.notification_kind_title(toast.kind);

            // Row 0: Bold session title + right-aligned muted × close affordance.
            let close_x = inner_max_x.saturating_sub(1);
            let close_st = CellStyle::plain(close_muted_fg, bg);
            draw_str(buf, close_x, cur_y, inner_max_x, "×", close_st);
            let hit_x = close_x.saturating_sub(1);
            close_hit = Some(Rect::new(
                hit_x,
                cur_y,
                3.min(max_x.saturating_sub(hit_x)),
                1,
            ));

            let title_max_x = close_x.saturating_sub(1);
            let title_w = title_max_x.saturating_sub(inner_x) as usize;
            let title_src = if toast.title.trim().is_empty() {
                kind_lbl
            } else {
                toast.title.as_str()
            };
            let title_txt = truncate_ellipsis(title_src, title_w);
            draw_str(
                buf,
                inner_x,
                cur_y,
                title_max_x,
                &title_txt,
                CellStyle::bold(title_fg, bg),
            );

            // Row 1: Single-line Markdown-stripped body preview.
            let body_src = if toast.body.trim().is_empty() {
                lang.notification_fallback_body(toast.kind)
            } else {
                toast.body.as_str()
            };
            let body_txt = truncate_ellipsis(body_src, inner_w);
            draw_str(
                buf,
                inner_x,
                cur_y + 1,
                inner_max_x,
                &body_txt,
                CellStyle::plain(body_fg, bg),
            );

            // Row 2: Left-aligned compact `status · runtime` cluster. Keep the
            // full status before runtime; omit separator/runtime together when
            // they do not fit so nothing dangles or truncates.
            let foot_y = cur_y + 2;
            let status_lbl = kind_lbl;
            let status_w = status_lbl.width();
            let rt_lbl = runtime_display_name(&toast.runtime);
            let rt_w = rt_lbl.width();
            let sep = " · ";
            let sep_w = sep.width();
            let draw_rt = status_w.saturating_add(sep_w).saturating_add(rt_w) <= inner_w;
            let status_txt = truncate_ellipsis(status_lbl, inner_w);
            let status_end = draw_str(
                buf,
                inner_x,
                foot_y,
                inner_max_x,
                &status_txt,
                CellStyle::plain(accent, bg),
            );
            if draw_rt {
                let sep_end = draw_str(
                    buf,
                    status_end,
                    foot_y,
                    inner_max_x,
                    sep,
                    CellStyle::plain(pal.muted, bg),
                );
                draw_str(
                    buf,
                    sep_end,
                    foot_y,
                    inner_max_x,
                    rt_lbl,
                    CellStyle::plain(pal.muted, bg),
                );
            }
        }

        if !toast.is_collapsing() {
            app.hits.notification_toast_rects.push((rect, toast.id));
            if let Some(cr) = close_hit {
                app.hits.notification_toast_close_rects.push((cr, toast.id));
            }
        }
        cur_y = cur_y.saturating_add(card_h);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_hud(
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
            Some(sp) => format!(" ▸ {}{}", lang.prompts_short(p_count), sp),
            None => format!(" ▸ {} ", lang.prompts_short(p_count)),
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

        let header = format!(" ▾ {}", lang.your_prompts(p_count));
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
