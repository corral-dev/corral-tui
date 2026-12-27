//! Modal overlays: Fuzzy Search, New Session, Session Actions, Delete Confirm, Plugins, Pickers.

use crate::app::modal::{
    ActionChoice, Modal, NewSessionModalState, PluginRow, PluginRowKind, SearchHit,
};
use crate::app::state::sidebar::head_truncate_path;
use crate::app::state::{filtered_model_indices, filtered_projects, AppState};
use crate::core::theme::{runtime_color, runtime_display_name, runtime_label_style, Palette};
use crate::infra::data::{format_relative_time_lang, now_epoch, PaneViewMode, ToolCallItem};
use crate::ui::{fill_rect, fit_cell, highlighted_spans, truncate_ellipsis, CELL_WIDTH_1};
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// Pair the on-screen row with the absolute index used by clicks and keyboard selection.
fn visible_items(count: usize, cursor: usize, capacity: usize) -> std::ops::Range<usize> {
    let start = cursor.saturating_add(1).min(count).saturating_sub(capacity);
    start..(start + capacity).min(count)
}

fn modal_block(border_fg: Color, bg: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_fg).bg(bg))
        .style(Style::default().bg(bg))
}

fn modal_hover_bg(pal: &Palette) -> Color {
    if pal.is_dark {
        Color::Rgb(41, 47, 56) // #292F38 subtle lift above #1F2329 surface
    } else {
        Color::Rgb(230, 236, 240) // #E6ECF0 subtle lift below #EFF2F5 surface
    }
}

fn is_rect_hovered(hovered_cell: Option<(u16, u16)>, rect: Rect) -> bool {
    let Some((x, y)) = hovered_cell else {
        return false;
    };
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.right()
        && y >= rect.y
        && y < rect.bottom()
}

/// Clears a modal region for Ratatui `Paragraph` widgets with `CellDiffOption::None`.
/// Never call `fill_rect` (which forces `CELL_WIDTH_1`) before `Paragraph`, or every
/// double-width CJK/emoji glyph gets split into an extra trailing space cell during `Buffer::diff`.
fn clear_modal_surface(buf: &mut Buffer, rect: Rect, fg: Color, bg: Color) {
    let ba = buf.area;
    let x0 = rect.x.max(ba.x);
    let y0 = rect.y.max(ba.y);
    let x1 = rect.right().min(ba.right());
    let y1 = rect.bottom().min(ba.bottom());
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let bw = ba.width as usize;
    let x_off = (x0 - ba.x) as usize;
    let span = (x1 - x0) as usize;
    for y in y0..y1 {
        let row_start = (y - ba.y) as usize * bw + x_off;
        for cell in &mut buf.content[row_start..row_start + span] {
            cell.reset();
            cell.fg = fg;
            cell.bg = bg;
            cell.diff_option = CellDiffOption::None;
        }
    }
}

/// Clears split double-width CJK continuation cells straddling either vertical edge of a modal.
fn sanitize_modal_edges(buf: &mut Buffer, rect: Rect) {
    let ba = buf.area;
    let bw = ba.width as usize;
    for row_y in rect.y..rect.bottom() {
        if row_y < ba.y || row_y >= ba.bottom() {
            continue;
        }
        let row_base = (row_y - ba.y) as usize * bw;
        if rect.x > ba.x && rect.x < ba.right() {
            let x_off = (rect.x - ba.x) as usize;
            if buf.content[row_base + x_off].symbol().is_empty() {
                let prev = &mut buf.content[row_base + x_off - 1];
                prev.set_symbol(" ");
                prev.diff_option = CELL_WIDTH_1;
            }
        }
        let after_x = rect.right();
        if after_x >= ba.x && after_x < ba.right() {
            let x_off = (after_x - ba.x) as usize;
            if buf.content[row_base + x_off].symbol().is_empty() {
                let next = &mut buf.content[row_base + x_off];
                next.set_symbol(" ");
                next.diff_option = CELL_WIDTH_1;
            }
        }
    }
}

fn modal_hairline(iw: usize, pal: &Palette) -> Line<'static> {
    if iw < 4 {
        return Line::from(Span::styled(
            "─".repeat(iw),
            Style::default().fg(pal.rule).bg(pal.surface),
        ));
    }
    Line::from(vec![
        Span::styled(" ", Style::default().bg(pal.surface)),
        Span::styled(
            "─".repeat(iw.saturating_sub(2)),
            Style::default().fg(pal.rule).bg(pal.surface),
        ),
        Span::styled(" ", Style::default().bg(pal.surface)),
    ])
}

/// Keeps the trailing end of editable text visible so the hardware cursor remains inside the field.
fn tail_fit_input(text: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if text.width() <= max_w {
        return text.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let budget = max_w - 1;
    let mut rev: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in text.chars().rev() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        rev.push(ch);
    }
    rev.reverse();
    let mut out = String::with_capacity(text.len());
    out.push('…');
    for ch in rev {
        out.push(ch);
    }
    out
}

fn modal_footer_line(
    pairs: &[(&str, &str)],
    right_meta: Option<&str>,
    iw: usize,
    pal: &Palette,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let bg = pal.surface;
    let right_str = right_meta.filter(|s| !s.is_empty());
    let right_w = right_str.map_or(0, |s| s.width() + 3); // 1 gap + text + 2 right pad
    let left_budget = iw.saturating_sub(2 + right_w);

    spans.push(Span::styled("  ", Style::default().bg(bg)));
    let mut used = 0usize;
    let mut included = 0usize;

    let mut chosen: Vec<(&str, &str)> = Vec::new();
    for &(k, lbl) in pairs {
        let sep_w = if chosen.is_empty() { 0 } else { 3 };
        let piece_w = k.width() + 1 + lbl.width();
        if used + sep_w + piece_w <= left_budget {
            used += sep_w + piece_w;
            chosen.push((k, lbl));
        }
    }
    // On ultra-narrow windows, try preserving at least Enter and Esc if they fit.
    if chosen.len() < pairs.len() && pairs.len() >= 2 {
        let tail = &pairs[pairs.len() - 2..];
        let tail_w: usize = tail
            .iter()
            .enumerate()
            .map(|(idx, &(k, lbl))| (if idx > 0 { 3 } else { 0 }) + k.width() + 1 + lbl.width())
            .sum();
        if chosen.is_empty() && tail_w <= left_budget {
            chosen = tail.to_vec();
            used = tail_w;
        }
    }

    for (k, lbl) in chosen {
        if included > 0 {
            spans.push(Span::styled("   ", Style::default().bg(bg)));
        }
        spans.push(Span::styled(
            k.to_string(),
            Style::default().fg(pal.soft).bg(bg),
        ));
        spans.push(Span::styled(
            format!(" {lbl}"),
            Style::default().fg(pal.muted).bg(bg),
        ));
        included += 1;
    }

    if let Some(rm) = right_str {
        let pad = iw.saturating_sub(2 + used + rm.width() + 2);
        spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
        spans.push(Span::styled(
            format!("{rm}  "),
            Style::default().fg(pal.muted).bg(bg),
        ));
    } else {
        let pad = iw.saturating_sub(2 + used);
        spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
    }
    Line::from(spans)
}

fn fill_inset_row(
    outer_bg: Color,
    pill_bg: Color,
    content: Vec<Span<'static>>,
    content_w: usize,
    pill_w: usize,
) -> Line<'static> {
    let mut spans = Vec::with_capacity(content.len() + 3);
    spans.push(Span::styled(" ", Style::default().bg(outer_bg)));
    spans.extend(content);
    if content_w < pill_w {
        spans.push(Span::styled(
            " ".repeat(pill_w - content_w),
            Style::default().bg(pill_bg),
        ));
    }
    spans.push(Span::styled(" ", Style::default().bg(outer_bg)));
    Line::from(spans)
}

pub fn render_modal(frame: &mut Frame, area: Rect, app: &mut AppState, modal: &Modal) {
    match modal {
        Modal::Search {
            query,
            hits,
            cursor,
            searching_disk,
            total_matched,
            index_progress,
        } => {
            render_search_modal(
                frame,
                area,
                app,
                query,
                hits,
                *cursor,
                *searching_disk,
                *total_matched,
                *index_progress,
            );
        }
        Modal::NewSession(ns) => render_new_session_modal(frame, area, app, ns),
        Modal::Actions { choices, cursor } => {
            render_actions_modal(frame, area, app, choices, *cursor);
        }
        Modal::ConfirmDelete {
            target_keys,
            group_name,
        } => {
            render_delete_modal(frame, area, app, target_keys, group_name.as_deref());
        }
        Modal::Plugins {
            rows,
            cursor,
            pending_remove,
            status,
        } => {
            render_plugins_modal(
                frame,
                area,
                app,
                rows,
                *cursor,
                pending_remove.as_deref(),
                status,
            );
        }
        Modal::AgentPicker { cursor } => render_agent_picker(frame, area, app, *cursor),
        Modal::ProjectPicker { query, cursor } => {
            render_project_picker(frame, area, app, query, *cursor);
        }
        Modal::NewPaneMenu { cursor } => render_new_pane_menu(frame, area, app, *cursor),
        Modal::Settings { cursor } => render_settings_modal(frame, area, app, *cursor),
        Modal::LanguagePicker { cursor } => render_language_picker_modal(frame, area, app, *cursor),
        Modal::Quotas { scroll } => {
            crate::ui::quotas_modal::render_quotas_modal(frame, area, app, *scroll);
        }
        Modal::ToolActivity {
            tools,
            cursor,
            selected_idx,
            detail_scroll,
            ..
        } => render_tool_activity_modal(
            frame,
            area,
            app,
            tools,
            *cursor,
            *selected_idx,
            *detail_scroll,
        ),
        Modal::ModelPicker {
            runtime,
            models,
            model_filter,
            model_cursor,
            effort_cursor,
            column,
            current_model,
            current_effort,
            ..
        } => render_model_picker_modal(
            frame,
            area,
            app,
            runtime,
            models,
            model_filter,
            *model_cursor,
            *effort_cursor,
            *column,
            current_model.as_deref(),
            current_effort.as_deref(),
        ),
        Modal::CocoMemory {
            records,
            query,
            cursor,
            status,
        } => render_coco_memory_modal(frame, area, app, records, query, *cursor, status),
        Modal::CocoJobs {
            jobs,
            cursor,
            status,
        } => render_coco_jobs_modal(frame, area, app, jobs, *cursor, status),
        Modal::ImageViewer {
            session_key,
            session_cwd,
            raw_ref,
            display_name,
            open_path,
        } => render_image_viewer_modal(
            frame,
            area,
            app,
            session_key,
            session_cwd,
            raw_ref,
            display_name,
            open_path.as_deref(),
        ),
    }
}

fn highlight_ranges(
    text: &str,
    ranges: &[[usize; 2]],
    max_w: usize,
    base: Style,
    match_fg: Color,
) -> Vec<Span<'static>> {
    if ranges.is_empty() {
        return vec![Span::styled(
            fit_cell(&truncate_ellipsis(text, max_w.saturating_sub(1)), max_w),
            base,
        )];
    }
    let char_count = text.chars().count();
    let mut indices = Vec::new();
    for &[s, e] in ranges {
        let lo = s.min(char_count);
        let hi = e.min(char_count);
        for idx in lo..hi {
            indices.push(idx);
        }
    }
    indices.sort_unstable();
    indices.dedup();
    highlighted_spans(text, &indices, max_w, base, match_fg)
}

#[allow(clippy::too_many_arguments)]
fn render_search_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    query: &str,
    hits: &[SearchHit],
    cursor: usize,
    searching_disk: bool,
    total_matched: usize,
    index_progress: Option<(usize, usize)>,
) {
    let pal = app.palette;
    let lang = app.lang;
    let hovered_cell = app.hovered_cell;
    let w = (area.width * 72 / 100)
        .clamp(52, 96)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 72 / 100)
        .clamp(13, 30)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    // Row 0: Command-palette style borderless `/` input bar on `pal.surface`
    let shown_total = total_matched.max(hits.len());
    let count_info = if shown_total > hits.len() {
        format!("{}/{}", hits.len(), shown_total)
    } else {
        format!("{}", hits.len())
    };
    let (status_txt, status_fg) = match index_progress {
        Some((done, total)) if total > 0 && done < total => (
            format!("{} {done}/{total}", lang.search_indexing_label()),
            pal.primary,
        ),
        _ if searching_disk => (lang.search_searching_label().to_string(), pal.primary),
        _ => (
            lang.search_matches_badge(&count_info, shown_total),
            pal.muted,
        ),
    };
    let prefix = "  / ";
    let prefix_w = prefix.width(); // 4
    let status_pad_w = status_txt.width() + 2;
    let show_status = iw >= prefix_w + status_pad_w + 10;
    let right_reserve = if show_status { status_pad_w + 1 } else { 2 };
    let input_avail = iw.saturating_sub(prefix_w + right_reserve);
    let visible_query = tail_fit_input(query, input_avail.saturating_sub(1).max(1));

    app.hits.modal_cursor = Some((
        (inner.x + prefix_w as u16 + visible_query.width() as u16)
            .min(inner.x + inner.width.saturating_sub(2)),
        inner.y,
    ));

    let mut input_spans = vec![Span::styled(
        prefix,
        Style::default()
            .fg(pal.primary)
            .bg(pal.surface)
            .add_modifier(Modifier::BOLD),
    )];
    let rendered_in_w = if query.is_empty() {
        let ph = truncate_ellipsis(lang.search_placeholder(), input_avail);
        let ph_w = ph.width();
        input_spans.push(Span::styled(
            ph,
            Style::default().fg(pal.muted).bg(pal.surface),
        ));
        ph_w
    } else {
        let q_w = visible_query.width();
        input_spans.push(Span::styled(
            visible_query,
            Style::default()
                .fg(pal.foreground)
                .bg(pal.surface)
                .add_modifier(Modifier::BOLD),
        ));
        q_w
    };
    if show_status {
        let gap = iw.saturating_sub(prefix_w + rendered_in_w + status_pad_w);
        input_spans.push(Span::styled(
            " ".repeat(gap),
            Style::default().bg(pal.surface),
        ));
        input_spans.push(Span::styled(
            format!("{status_txt}  "),
            Style::default().fg(status_fg).bg(pal.surface),
        ));
    } else {
        let gap = iw.saturating_sub(prefix_w + rendered_in_w);
        input_spans.push(Span::styled(
            " ".repeat(gap),
            Style::default().bg(pal.surface),
        ));
    }

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(inner.height as usize);
    lines.push(Line::from(input_spans));
    lines.push(modal_hairline(iw, &pal));

    // Reserve 2 bottom rows for hairline + footer hints
    let body_h = (inner.height as usize).saturating_sub(4).max(2);
    let body_start_y = inner.y + 2;
    let clamped_cursor = cursor.min(hits.len().saturating_sub(1));

    if hits.is_empty() {
        let (title, hint) = if searching_disk {
            (lang.search_searching_empty(), None)
        } else if !query.trim().is_empty() {
            (
                lang.search_no_results(),
                Some(lang.search_no_results_hint()),
            )
        } else {
            (lang.search_no_sessions(), None)
        };
        let block_h = if hint.is_some() { 2 } else { 1 };
        let top_pad = body_h.saturating_sub(block_h) / 2;
        for _ in 0..top_pad {
            lines.push(Line::from(Span::styled(
                " ".repeat(iw),
                Style::default().bg(pal.surface),
            )));
        }
        let draw_centered = |txt: &str, fg: Color| {
            let clipped = truncate_ellipsis(txt, iw.saturating_sub(4));
            let cw = clipped.width();
            let lp = iw.saturating_sub(cw) / 2;
            let rp = iw.saturating_sub(lp + cw);
            Line::from(vec![
                Span::styled(" ".repeat(lp), Style::default().bg(pal.surface)),
                Span::styled(clipped, Style::default().fg(fg).bg(pal.surface)),
                Span::styled(" ".repeat(rp), Style::default().bg(pal.surface)),
            ])
        };
        lines.push(draw_centered(title, pal.soft));
        if let Some(h_txt) = hint {
            lines.push(draw_centered(h_txt, pal.muted));
        }
    } else {
        let is_query_active = !query.trim().is_empty();
        let is_rich_hit = |h: &SearchHit| -> bool {
            is_query_active
                && !h.lines.is_empty()
                && (h.lines.len() > 1 || h.lines.iter().any(|l| !l.spans.is_empty()))
        };
        let item_height = |h: &SearchHit| -> usize {
            if is_rich_hit(h) {
                2 + h.lines.len().min(3)
            } else {
                2
            }
        };
        let use_spacer = body_h >= 10;
        let spacer_h = usize::from(use_spacer);

        let mut scroll_start = clamped_cursor;
        let mut used = item_height(&hits[clamped_cursor]);
        while scroll_start > 0 {
            let prev_h = item_height(&hits[scroll_start - 1]);
            if used + spacer_h + prev_h > body_h {
                break;
            }
            scroll_start -= 1;
            used += spacer_h + prev_h;
        }

        let inset = usize::from(iw >= 8);
        let pill_x = inner.x + inset as u16;
        let pill_w = iw.saturating_sub(inset * 2);
        let hover_bg = modal_hover_bg(&pal);
        let now = now_epoch();
        let mut y_off = 0usize;
        let mut pending_rects: Vec<(Rect, usize)> = Vec::new();

        for (i, hit) in hits.iter().enumerate().skip(scroll_start) {
            let Some(s) = app.lookup_session(&hit.key) else {
                continue;
            };
            let item_h = item_height(hit);
            if y_off > 0 {
                let needed = spacer_h + item_h;
                if y_off + needed > body_h {
                    break;
                }
                if use_spacer {
                    lines.push(Line::from(Span::styled(
                        " ".repeat(iw),
                        Style::default().bg(pal.surface),
                    )));
                    y_off += 1;
                }
            }
            let drawn_h = item_h.min(body_h.saturating_sub(y_off));
            let item_rect = Rect::new(
                pill_x,
                body_start_y + y_off as u16,
                pill_w as u16,
                drawn_h as u16,
            );
            pending_rects.push((item_rect, i));

            let focused = i == clamped_cursor;
            let hovered = !focused && is_rect_hovered(hovered_cell, item_rect);
            let bg = if focused {
                pal.selection_bg
            } else if hovered {
                hover_bg
            } else {
                pal.surface
            };
            let rail = if focused { "▎ " } else { "  " };
            let rail_st = Style::default().fg(pal.primary).bg(bg);

            // Row 1: Hero title + right-aligned [N hits · ]rel_ts
            let (rel_ts, tier, _) = format_relative_time_lang(s.mtime, now, lang);
            let hit_badge = if is_query_active && hit.total_hits > 0 {
                Some(lang.search_hit_count(hit.total_hits))
            } else {
                None
            };
            let right_w = hit_badge.as_deref().map_or(0, |b| b.width() + 3) + rel_ts.width() + 1;
            let title_avail = pill_w.saturating_sub(2 + right_w + 1);
            let title_base = if focused {
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(pal.foreground).bg(bg)
            };
            let clean_title = s.title.lines().next().unwrap_or("");
            let title_spans = if hit.title_indices.is_empty() {
                vec![Span::styled(
                    truncate_ellipsis(clean_title, title_avail),
                    title_base,
                )]
            } else {
                highlighted_spans(
                    clean_title,
                    &hit.title_indices,
                    title_avail,
                    title_base,
                    pal.match_fg,
                )
            };
            let title_drawn_w: usize = title_spans.iter().map(|sp| sp.content.width()).sum();
            let gap = pill_w.saturating_sub(2 + title_drawn_w + right_w);

            let mut r1 = vec![Span::styled(rail, rail_st)];
            r1.extend(title_spans);
            r1.push(Span::styled(" ".repeat(gap), Style::default().bg(bg)));
            if let Some(hb) = hit_badge {
                r1.push(Span::styled(hb, Style::default().fg(pal.accent_dim).bg(bg)));
                r1.push(Span::styled(" · ", Style::default().fg(pal.dim).bg(bg)));
            }
            r1.push(Span::styled(
                format!("{rel_ts} "),
                Style::default().fg(pal.time_tiers[tier]).bg(bg),
            ));
            let r1_line = if inset > 0 {
                fill_inset_row(pal.surface, bg, r1, pill_w, pill_w)
            } else {
                Line::from(r1)
            };
            lines.push(r1_line);

            // Row 2: Project · Runtime (plus quiet excerpt in compact mode)
            let rich = is_rich_hit(hit);
            let proj_fg = if focused { pal.soft } else { pal.muted };
            let rt_lbl = runtime_display_name(&s.runtime);
            let rt_col = runtime_color(&s.runtime, pal.is_dark);
            let proj_max = pill_w.saturating_sub(2 + 3 + rt_lbl.width() + 1).min(18);
            let proj_txt = truncate_ellipsis(&s.project_label, proj_max);
            let mut r2 = vec![
                Span::styled(rail, rail_st),
                Span::styled(proj_txt.clone(), Style::default().fg(proj_fg).bg(bg)),
                Span::styled(" · ", Style::default().fg(pal.dim).bg(bg)),
                Span::styled(rt_lbl, Style::default().fg(rt_col).bg(bg)),
            ];
            let mut r2_w = 2 + proj_txt.width() + 3 + rt_lbl.width();
            if !rich {
                let excerpt = hit
                    .lines
                    .first()
                    .map(|l| l.text.as_str())
                    .filter(|t| !t.is_empty())
                    .or_else(|| (!hit.snippet.is_empty()).then_some(hit.snippet.as_str()))
                    .or_else(|| s.last_user_msg.lines().next())
                    .or_else(|| s.first_user_msg.lines().next())
                    .unwrap_or("");
                let clean_ex = excerpt.lines().next().unwrap_or("").trim();
                let ex_avail = pill_w.saturating_sub(r2_w + 5 + 1);
                if !clean_ex.is_empty() && ex_avail >= 8 {
                    let clipped = truncate_ellipsis(clean_ex, ex_avail);
                    r2_w += 5 + clipped.width();
                    r2.push(Span::styled("  ·  ", Style::default().fg(pal.dim).bg(bg)));
                    r2.push(Span::styled(clipped, Style::default().fg(proj_fg).bg(bg)));
                }
            }
            let r2_line = if inset > 0 {
                fill_inset_row(pal.surface, bg, r2, r2_w, pill_w)
            } else {
                if r2_w < pill_w {
                    r2.push(Span::styled(
                        " ".repeat(pill_w - r2_w),
                        Style::default().bg(bg),
                    ));
                }
                Line::from(r2)
            };
            lines.push(r2_line);

            // Rows 3..5: Rich content match lines (`›` user / `·` assistant)
            if rich {
                let max_match_rows = drawn_h.saturating_sub(2);
                for mline in hit.lines.iter().take(max_match_rows) {
                    let is_user = mline.role == "user";
                    let (bullet, b_col) = if is_user {
                        ("  › ", pal.accent_dim)
                    } else {
                        ("  · ", pal.dim)
                    };
                    let ex_avail = pill_w.saturating_sub(2 + bullet.width() + 1);
                    let mut mr = vec![
                        Span::styled(rail, rail_st),
                        Span::styled(bullet, Style::default().fg(b_col).bg(bg)),
                    ];
                    let match_spans = highlight_ranges(
                        &mline.text,
                        &mline.spans,
                        ex_avail,
                        Style::default().fg(proj_fg).bg(bg),
                        pal.match_fg,
                    );
                    let ms_w: usize = match_spans.iter().map(|sp| sp.content.width()).sum();
                    mr.extend(match_spans);
                    let total_mw = 2 + bullet.width() + ms_w;
                    let mr_line = if inset > 0 {
                        fill_inset_row(pal.surface, bg, mr, total_mw, pill_w)
                    } else {
                        if total_mw < pill_w {
                            mr.push(Span::styled(
                                " ".repeat(pill_w - total_mw),
                                Style::default().bg(bg),
                            ));
                        }
                        Line::from(mr)
                    };
                    lines.push(mr_line);
                }
            }
            y_off += drawn_h;
        }
        app.hits.modal_item_rects.extend(pending_rects);
    }

    // Pad remaining body rows cleanly with `pal.surface`
    while lines.len() < (inner.height as usize).saturating_sub(2) {
        lines.push(Line::from(Span::styled(
            " ".repeat(iw),
            Style::default().bg(pal.surface),
        )));
    }

    let pos_meta = (!hits.is_empty()).then(|| format!("{}/{}", clamped_cursor + 1, hits.len()));
    lines.push(modal_hairline(iw, &pal));
    lines.push(modal_footer_line(
        &[
            ("↑↓", lang.modal_hint_select()),
            ("Enter", lang.modal_hint_open()),
            ("Esc", lang.modal_hint_close()),
        ],
        pos_meta.as_deref(),
        iw,
        &pal,
    ));

    sanitize_modal_edges(frame.buffer_mut(), rect);
    clear_modal_surface(frame.buffer_mut(), rect, pal.foreground, pal.surface);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_new_session_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    ns: &NewSessionModalState,
) {
    let pal = app.palette;
    let lang = app.lang;
    let hovered_cell = app.hovered_cell;
    let hover_bg = modal_hover_bg(&pal);
    let w = (area.width * 7 / 10)
        .clamp(58, 96)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 72 / 100)
        .clamp(17, 28)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    sanitize_modal_edges(frame.buffer_mut(), rect);
    clear_modal_surface(frame.buffer_mut(), rect, pal.foreground, pal.surface);
    frame.render_widget(block, rect);

    if let Some(ref form) = ns.custom_runtime_form {
        use crate::app::modal::CustomRuntimeStep;
        let r_title = Rect::new(inner.x, inner.y, inner.width, 1);
        let r_rule = Rect::new(inner.x, inner.y + 1, inner.width, 1);
        let r_body = Rect::new(
            inner.x,
            inner.y + 2,
            inner.width,
            inner.height.saturating_sub(4),
        );
        let r_foot_rule = Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(2),
            inner.width,
            1,
        );
        let r_foot = Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(1),
            inner.width,
            1,
        );
        app.hits.ns_cr_back_rect = r_title;

        let is_editing = form.editing_id.is_some();
        let (step_title, step_badge) = match form.step {
            CustomRuntimeStep::PickBase => (lang.custom_runtime_title().to_string(), "1/3"),
            CustomRuntimeStep::PickModel => {
                let prefix = if is_editing {
                    lang.custom_runtime_edit_title()
                } else {
                    lang.custom_runtime_step_model_title()
                };
                (
                    format!("{} · {prefix}", runtime_display_name(form.base_runtime())),
                    if is_editing { "1/2" } else { "2/3" },
                )
            }
            CustomRuntimeStep::ConfirmName => (
                lang.custom_runtime_step_name_title().to_string(),
                if is_editing { "2/2" } else { "3/3" },
            ),
        };
        let del_lbl = lang.custom_runtime_hint_delete();
        let del_section = if is_editing {
            format!("{del_lbl}   ")
        } else {
            String::new()
        };
        let right_txt = format!("{del_section}{step_badge}   Esc  ");
        let title_txt =
            truncate_ellipsis(&step_title, iw.saturating_sub(4 + right_txt.width() + 1));
        let t_gap = iw.saturating_sub(4 + title_txt.width() + right_txt.width());
        let mut title_spans = vec![
            Span::styled(
                "  ← ",
                Style::default()
                    .fg(pal.primary)
                    .bg(pal.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title_txt.clone(),
                Style::default()
                    .fg(pal.foreground)
                    .bg(pal.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ".repeat(t_gap), Style::default().bg(pal.surface)),
        ];
        if is_editing {
            let del_x = r_title.x + (4 + title_txt.width() + t_gap) as u16;
            let del_rect = Rect::new(del_x, r_title.y, del_lbl.width() as u16, 1);
            app.hits.ns_cr_delete_rects.push(del_rect);
            app.hits.ns_cr_back_rect =
                Rect::new(r_title.x, r_title.y, del_x.saturating_sub(r_title.x), 1);
            let del_hovered = is_rect_hovered(hovered_cell, del_rect);
            title_spans.push(Span::styled(
                del_lbl,
                Style::default()
                    .fg(pal.error)
                    .bg(pal.surface)
                    .add_modifier(if del_hovered {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            title_spans.push(Span::styled("   ", Style::default().bg(pal.surface)));
        } else {
            app.hits.ns_cr_back_rect = r_title;
        }
        title_spans.push(Span::styled(
            format!("{step_badge}   "),
            Style::default().fg(pal.muted).bg(pal.surface),
        ));
        title_spans.push(Span::styled(
            "Esc  ",
            Style::default().fg(pal.dim).bg(pal.surface),
        ));
        frame.render_widget(Paragraph::new(Line::from(title_spans)), r_title);
        frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_rule);

        app.hits.modal_cursor = None;
        let inset = usize::from(iw >= 8);
        let pill_x = r_body.x + inset as u16;
        let pill_w = iw.saturating_sub(inset * 2);

        match form.step {
            CustomRuntimeStep::PickBase => {
                let mut lines: Vec<Line<'static>> = Vec::new();
                lines.push(Line::from(Span::styled(
                    fit_cell(&format!("  {}", lang.custom_runtime_step_base_title()), iw),
                    Style::default().fg(pal.muted).bg(pal.surface),
                )));
                if r_body.height > 2 {
                    lines.push(modal_hairline(iw, &pal));
                }
                let list_start_row = lines.len();
                let cap = (r_body.height as usize).saturating_sub(list_start_row);
                let vis = visible_items(form.base_runtimes.len(), form.base_idx, cap.max(1));
                for (row_off, bi) in vis.enumerate() {
                    let y = r_body.y + (list_start_row + row_off) as u16;
                    if y >= r_body.y + r_body.height {
                        break;
                    }
                    let rt_id = form.base_runtimes[bi];
                    let hit_rect = Rect::new(pill_x, y, pill_w as u16, 1);
                    app.hits.ns_cr_base_rects.push((hit_rect, bi));
                    let focused = bi == form.base_idx;
                    let hovered = !focused && is_rect_hovered(hovered_cell, hit_rect);
                    let bg = if focused {
                        pal.selection_bg
                    } else if hovered {
                        hover_bg
                    } else {
                        pal.surface
                    };
                    let marker = if focused { "▎ " } else { "  " };
                    let dot_col = runtime_color(rt_id, pal.is_dark);
                    let rt_name =
                        truncate_ellipsis(runtime_display_name(rt_id), pill_w.saturating_sub(8));
                    let cue = if focused { "↵ " } else { "" };
                    let content_w = 2 + 2 + rt_name.width() + cue.width();
                    let gap = pill_w.saturating_sub(content_w);
                    let spans = vec![
                        Span::styled(
                            marker,
                            Style::default()
                                .fg(pal.primary)
                                .bg(bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("● ", Style::default().fg(dot_col).bg(bg)),
                        Span::styled(
                            rt_name,
                            Style::default()
                                .fg(if focused { pal.foreground } else { pal.soft })
                                .bg(bg)
                                .add_modifier(if focused {
                                    Modifier::BOLD
                                } else {
                                    Modifier::empty()
                                }),
                        ),
                        Span::styled(" ".repeat(gap), Style::default().bg(bg)),
                        Span::styled(cue, Style::default().fg(pal.accent_dim).bg(bg)),
                    ];
                    lines.push(fill_inset_row(pal.surface, bg, spans, pill_w, pill_w));
                }
                while lines.len() < r_body.height as usize {
                    lines.push(Line::from(Span::styled(
                        " ".repeat(iw),
                        Style::default().bg(pal.surface),
                    )));
                }
                frame.render_widget(Paragraph::new(lines), r_body);
                frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_foot_rule);
                frame.render_widget(
                    Paragraph::new(modal_footer_line(
                        &[
                            ("↑↓", lang.modal_hint_select()),
                            ("Enter", lang.custom_runtime_hint_next()),
                            ("Esc", lang.new_session_hint_cancel()),
                        ],
                        None,
                        iw,
                        &pal,
                    )),
                    r_foot,
                );
            }
            CustomRuntimeStep::PickModel => {
                // Directly mirrors `render_model_picker_modal` two-column geometry.
                let filtered = filtered_model_indices(&form.models, &form.model_filter);
                let custom_row = form.custom_filter_model(&filtered);
                let total_left = filtered.len() + usize::from(custom_row.is_some());
                let clamped_mc = if total_left == 0 {
                    0
                } else {
                    form.model_cursor.min(total_left - 1)
                };
                let efforts = form.effort_choices_for_current(&filtered);
                let has_efforts = !efforts.is_empty();
                let left_active = form.model_column == 0 || !has_efforts;
                let right_active = form.model_column == 1 && has_efforts;

                let right_col_w = (((r_body.width as u32 * 34) / 100) as u16)
                    .clamp(18, 24)
                    .min(r_body.width.saturating_sub(20).max(12));
                let left_col_w = r_body.width.saturating_sub(right_col_w);
                let cols = [
                    Rect::new(r_body.x, r_body.y, left_col_w, r_body.height),
                    Rect::new(r_body.x + left_col_w, r_body.y, right_col_w, r_body.height),
                ];
                app.hits.model_picker_columns = cols;

                let list_cap = r_body.height.saturating_sub(2) as usize;
                let vis_left = visible_items(total_left, clamped_mc, list_cap.max(1));

                // Left column: borderless `/ Filter` + hairline + scrollable models + optional custom row
                let left_w = cols[0].width as usize;
                let filter_prefix = "  / ";
                let count_badge = if total_left > list_cap && list_cap > 0 {
                    let up = if vis_left.start > 0 { "▲" } else { "" };
                    let dn = if vis_left.end < total_left { "▼" } else { "" };
                    format!("{}/{}{}{}  ", clamped_mc + 1, total_left, up, dn)
                } else if total_left > 0 {
                    format!("{total_left}  ")
                } else {
                    "  ".to_string()
                };
                let input_avail = left_w
                    .saturating_sub(filter_prefix.width() + count_badge.width() + 1)
                    .max(1);
                let visible_filter = tail_fit_input(&form.model_filter, input_avail);
                if left_active {
                    app.hits.modal_cursor = Some((
                        (cols[0].x + filter_prefix.width() as u16 + visible_filter.width() as u16)
                            .min(cols[0].x + cols[0].width.saturating_sub(2)),
                        cols[0].y,
                    ));
                }
                let f_bg = if left_active {
                    pal.primary_muted
                } else {
                    pal.panel
                };
                let mut l_hdr = vec![Span::styled(
                    filter_prefix,
                    Style::default()
                        .fg(if left_active { pal.primary } else { pal.muted })
                        .bg(f_bg)
                        .add_modifier(if left_active {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                )];
                let drawn_f_w = if form.model_filter.is_empty() {
                    let ph =
                        truncate_ellipsis(lang.custom_runtime_filter_placeholder(), input_avail);
                    let w_ph = ph.width();
                    l_hdr.push(Span::styled(ph, Style::default().fg(pal.muted).bg(f_bg)));
                    w_ph
                } else {
                    let w_f = visible_filter.width();
                    l_hdr.push(Span::styled(
                        visible_filter,
                        Style::default()
                            .fg(pal.foreground)
                            .bg(f_bg)
                            .add_modifier(Modifier::BOLD),
                    ));
                    w_f
                };
                let f_gap =
                    left_w.saturating_sub(filter_prefix.width() + drawn_f_w + count_badge.width());
                l_hdr.push(Span::styled(" ".repeat(f_gap), Style::default().bg(f_bg)));
                l_hdr.push(Span::styled(
                    count_badge,
                    Style::default().fg(pal.dim).bg(f_bg),
                ));
                let mut left_lines = vec![Line::from(l_hdr)];
                left_lines.push(Line::from(vec![
                    Span::styled(" ", Style::default().bg(pal.surface)),
                    Span::styled(
                        "─".repeat(left_w.saturating_sub(1)),
                        Style::default().fg(pal.rule).bg(pal.surface),
                    ),
                ]));

                if total_left == 0 {
                    let hint = if form.models.is_empty() && form.has_model_catalog() {
                        lang.custom_runtime_loading_models()
                    } else {
                        lang.custom_runtime_empty_model_hint()
                    };
                    left_lines.push(Line::from(Span::styled(
                        fit_cell(&format!("  {hint}"), left_w),
                        Style::default().fg(pal.muted).bg(pal.surface),
                    )));
                } else {
                    for (row_idx, fi) in vis_left.enumerate() {
                        let row_y = cols[0].y + 2 + row_idx as u16;
                        if row_y >= cols[0].y + cols[0].height {
                            break;
                        }
                        let hit_rect = Rect::new(cols[0].x, row_y, cols[0].width, 1);
                        app.hits.model_picker_model_rects.push((hit_rect, fi));
                        let is_selected = fi == clamped_mc;
                        let is_focused = is_selected && left_active;
                        let hovered = !is_selected && is_rect_hovered(hovered_cell, hit_rect);
                        let bg = if is_focused {
                            pal.selection_bg
                        } else if is_selected {
                            pal.split_active
                        } else if hovered {
                            hover_bg
                        } else {
                            pal.surface
                        };
                        let marker = if is_focused {
                            "▎ "
                        } else if is_selected {
                            "✓ "
                        } else {
                            "  "
                        };
                        if let Some(&mi) = filtered.get(fi) {
                            let opt = &form.models[mi];
                            let is_cur = is_editing
                                && !form.model.is_empty()
                                && opt.id.eq_ignore_ascii_case(&form.model);
                            let dot = if is_cur { "● " } else { "  " };
                            let raw_label = if opt.label.trim().is_empty() {
                                crate::app::chat_features::shorten_model_label(&opt.id)
                            } else {
                                crate::app::chat_features::shorten_model_label(&opt.label)
                            };
                            let right_pad = usize::from(left_w >= 5);
                            let content_budget = left_w.saturating_sub(4 + right_pad);
                            let label_txt = truncate_ellipsis(&raw_label, content_budget);
                            let label_w = label_txt.width();
                            let rem_w = content_budget.saturating_sub(label_w);
                            let show_id = !raw_label.eq_ignore_ascii_case(&opt.id) && rem_w >= 6;
                            let id_txt = if show_id {
                                format!("  {}", truncate_ellipsis(&opt.id, rem_w - 2))
                            } else {
                                String::new()
                            };
                            let tail_pad =
                                content_budget.saturating_sub(label_w + id_txt.width()) + right_pad;
                            let mut spans = vec![
                                Span::styled(
                                    marker,
                                    Style::default()
                                        .fg(pal.primary)
                                        .bg(bg)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    dot,
                                    Style::default()
                                        .fg(if is_cur { pal.primary } else { pal.muted })
                                        .bg(bg),
                                ),
                                Span::styled(
                                    label_txt,
                                    Style::default().fg(pal.foreground).bg(bg).add_modifier(
                                        if is_selected || is_cur {
                                            Modifier::BOLD
                                        } else {
                                            Modifier::empty()
                                        },
                                    ),
                                ),
                            ];
                            if !id_txt.is_empty() {
                                spans.push(Span::styled(
                                    id_txt,
                                    Style::default()
                                        .fg(if is_focused { pal.soft } else { pal.muted })
                                        .bg(bg),
                                ));
                            }
                            if tail_pad > 0 {
                                spans.push(Span::styled(
                                    " ".repeat(tail_pad),
                                    Style::default().bg(bg),
                                ));
                            }
                            left_lines.push(Line::from(spans));
                        } else if let Some(ref custom_id) = custom_row {
                            let label = format!(
                                "+ {}: {custom_id}",
                                lang.custom_runtime_use_custom_model()
                            );
                            let clipped = truncate_ellipsis(&label, left_w.saturating_sub(3));
                            let tail_pad = left_w.saturating_sub(2 + clipped.width());
                            left_lines.push(Line::from(vec![
                                Span::styled(
                                    marker,
                                    Style::default()
                                        .fg(pal.primary)
                                        .bg(bg)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    clipped,
                                    Style::default().fg(pal.primary).bg(bg).add_modifier(
                                        if is_selected {
                                            Modifier::BOLD
                                        } else {
                                            Modifier::empty()
                                        },
                                    ),
                                ),
                                Span::styled(" ".repeat(tail_pad), Style::default().bg(bg)),
                            ]));
                        }
                    }
                }
                while left_lines.len() < cols[0].height as usize {
                    left_lines.push(Line::from(Span::styled(
                        fit_cell("", left_w),
                        Style::default().bg(pal.surface),
                    )));
                }
                frame.render_widget(Paragraph::new(left_lines), cols[0]);

                // Right column: Reasoning effort list (`0 = Default`, `1..=efforts.len()`)
                let right_w = cols[1].width as usize;
                let r_hdr_bg = if right_active {
                    pal.primary_muted
                } else {
                    pal.panel
                };
                let r_hdr_fg = if right_active { pal.primary } else { pal.muted };
                let mut right_lines = vec![Line::from(vec![
                    Span::styled("│", Style::default().fg(pal.rule).bg(r_hdr_bg)),
                    Span::styled(
                        fit_cell(
                            &format!("  {}", lang.custom_runtime_reasoning_header()),
                            right_w.saturating_sub(1),
                        ),
                        Style::default()
                            .fg(r_hdr_fg)
                            .bg(r_hdr_bg)
                            .add_modifier(if right_active {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                ])];
                right_lines.push(Line::from(vec![
                    Span::styled("┼", Style::default().fg(pal.rule).bg(pal.surface)),
                    Span::styled(
                        "─".repeat(right_w.saturating_sub(2)),
                        Style::default().fg(pal.rule).bg(pal.surface),
                    ),
                    Span::styled(" ", Style::default().bg(pal.surface)),
                ]));

                if !has_efforts {
                    right_lines.push(Line::from(vec![
                        Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                        Span::styled(
                            fit_cell(
                                &format!("   {}", lang.custom_runtime_effort_default()),
                                right_w.saturating_sub(1),
                            ),
                            Style::default().fg(pal.muted).bg(pal.surface),
                        ),
                    ]));
                } else {
                    let total_eff = 1 + efforts.len();
                    let clamped_ec = form.effort_cursor.min(efforts.len());
                    for (row_idx, ei) in
                        visible_items(total_eff, clamped_ec, list_cap.max(1)).enumerate()
                    {
                        let row_y = cols[1].y + 2 + row_idx as u16;
                        if row_y >= cols[1].y + cols[1].height {
                            break;
                        }
                        let hit_rect = Rect::new(cols[1].x, row_y, cols[1].width, 1);
                        app.hits.model_effort_rects.push((hit_rect, ei));
                        let is_selected = ei == clamped_ec;
                        let is_focused = is_selected && right_active;
                        let hovered = !is_selected && is_rect_hovered(hovered_cell, hit_rect);
                        let bg = if is_focused {
                            pal.selection_bg
                        } else if is_selected {
                            pal.split_active
                        } else if hovered {
                            hover_bg
                        } else {
                            pal.surface
                        };
                        let marker = if is_focused {
                            "▎ "
                        } else if is_selected {
                            "✓ "
                        } else {
                            "  "
                        };
                        let raw_eff = if ei == 0 {
                            lang.custom_runtime_effort_default().to_string()
                        } else {
                            crate::app::chat_features::format_effort_label(&efforts[ei - 1])
                        };
                        let lbl_budget = right_w.saturating_sub(4);
                        let eff_lbl = truncate_ellipsis(&raw_eff, lbl_budget);
                        let tail_pad = lbl_budget.saturating_sub(eff_lbl.width());
                        right_lines.push(Line::from(vec![
                            Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                            Span::styled(
                                marker,
                                Style::default()
                                    .fg(pal.primary)
                                    .bg(bg)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                eff_lbl,
                                Style::default().fg(pal.foreground).bg(bg).add_modifier(
                                    if is_selected {
                                        Modifier::BOLD
                                    } else {
                                        Modifier::empty()
                                    },
                                ),
                            ),
                            Span::styled(" ".repeat(tail_pad), Style::default().bg(bg)),
                        ]));
                    }
                }
                while right_lines.len() < cols[1].height as usize {
                    right_lines.push(Line::from(vec![
                        Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                        Span::styled(
                            fit_cell("", right_w.saturating_sub(1)),
                            Style::default().bg(pal.surface),
                        ),
                    ]));
                }
                frame.render_widget(Paragraph::new(right_lines), cols[1]);

                frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_foot_rule);
                let mut hints = vec![
                    ("←→", lang.custom_runtime_hint_column()),
                    ("↑↓", lang.modal_hint_select()),
                    ("Enter", lang.custom_runtime_hint_next_or_done()),
                ];
                if is_editing {
                    hints.push(("^D", lang.custom_runtime_hint_delete()));
                }
                hints.push(("Esc", lang.custom_runtime_hint_back()));
                frame.render_widget(
                    Paragraph::new(modal_footer_line(&hints, None, iw, &pal)),
                    r_foot,
                );
            }
            CustomRuntimeStep::ConfirmName => {
                let mut lines: Vec<Line<'static>> = Vec::new();
                let base_rt = form.base_runtime();
                let short_model = form.model.rsplit('/').next().unwrap_or(&form.model);
                let summary_parts = match form.effort.as_deref() {
                    Some(eff) if form.supports_effort() && !eff.is_empty() => {
                        format!(
                            "{}  ·  {short_model}  ·  {}",
                            runtime_display_name(base_rt),
                            crate::app::chat_features::format_effort_label(eff)
                        )
                    }
                    _ => format!("{}  ·  {short_model}", runtime_display_name(base_rt)),
                };
                let summary_clipped = truncate_ellipsis(&summary_parts, pill_w.saturating_sub(4));
                lines.push(Line::from(Span::styled(
                    " ".repeat(iw),
                    Style::default().bg(pal.surface),
                )));
                lines.push(fill_inset_row(
                    pal.surface,
                    pal.surface,
                    vec![
                        Span::styled("  ", Style::default().bg(pal.surface)),
                        Span::styled(
                            "● ",
                            Style::default()
                                .fg(runtime_color(base_rt, pal.is_dark))
                                .bg(pal.surface),
                        ),
                        Span::styled(
                            summary_clipped.clone(),
                            Style::default().fg(pal.soft).bg(pal.surface),
                        ),
                    ],
                    4 + summary_clipped.width(),
                    pill_w,
                ));
                lines.push(Line::from(Span::styled(
                    " ".repeat(iw),
                    Style::default().bg(pal.surface),
                )));

                // Short name input pill (focused when creating; read-only when editing)
                let label_col = 10usize.min(pill_w / 3);
                let lbl_txt = fit_cell(lang.custom_runtime_field_id(), label_col);
                let id_y = r_body.y + lines.len() as u16;
                let id_bg = if is_editing {
                    pal.panel
                } else {
                    pal.primary_muted
                };
                let marker = if is_editing { "  " } else { "▎ " };
                let val_avail = pill_w.saturating_sub(2 + label_col + 2 + 1);
                let placeholder = form.suggested_id_placeholder();
                let shown = if form.id.is_empty() && is_editing {
                    truncate_ellipsis(&placeholder, val_avail)
                } else {
                    tail_fit_input(&form.id, val_avail)
                };
                if !is_editing {
                    app.hits.modal_cursor = Some((
                        (pill_x + 2 + label_col as u16 + 2 + shown.width() as u16)
                            .min(pill_x + pill_w.saturating_sub(1) as u16),
                        id_y,
                    ));
                }
                let id_spans = vec![
                    Span::styled(
                        marker,
                        Style::default()
                            .fg(pal.primary)
                            .bg(id_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        lbl_txt,
                        Style::default()
                            .fg(if is_editing { pal.muted } else { pal.primary })
                            .bg(id_bg)
                            .add_modifier(if is_editing {
                                Modifier::empty()
                            } else {
                                Modifier::BOLD
                            }),
                    ),
                    Span::styled("  ", Style::default().bg(id_bg)),
                    Span::styled(
                        shown.clone(),
                        Style::default()
                            .fg(if is_editing { pal.soft } else { pal.foreground })
                            .bg(id_bg)
                            .add_modifier(if is_editing {
                                Modifier::empty()
                            } else {
                                Modifier::BOLD
                            }),
                    ),
                ];
                lines.push(fill_inset_row(
                    pal.surface,
                    id_bg,
                    id_spans,
                    2 + label_col + 2 + shown.width(),
                    pill_w,
                ));

                // Quiet launch command preview
                lines.push(Line::from(Span::styled(
                    " ".repeat(iw),
                    Style::default().bg(pal.surface),
                )));
                let preview = truncate_ellipsis(&form.command_preview(), pill_w.saturating_sub(2));
                lines.push(fill_inset_row(
                    pal.surface,
                    pal.surface,
                    vec![
                        Span::styled("  ", Style::default().bg(pal.surface)),
                        Span::styled(
                            preview.clone(),
                            Style::default().fg(pal.dim).bg(pal.surface),
                        ),
                    ],
                    2 + preview.width(),
                    pill_w,
                ));
                lines.push(Line::from(Span::styled(
                    " ".repeat(iw),
                    Style::default().bg(pal.surface),
                )));

                // Save action pill
                if (lines.len() as u16) < r_body.height {
                    let y = r_body.y + lines.len() as u16;
                    let save_rect = Rect::new(pill_x, y, pill_w as u16, 1);
                    app.hits.ns_cr_save_rect = save_rect;
                    let hovered = is_rect_hovered(hovered_cell, save_rect);
                    let bg = if hovered { hover_bg } else { pal.selection_bg };
                    let lbl = lang.custom_runtime_save_label();
                    let cue = "↵ ";
                    let gap = pill_w.saturating_sub(2 + lbl.width() + cue.width());
                    lines.push(fill_inset_row(
                        pal.surface,
                        bg,
                        vec![
                            Span::styled(
                                "▎ ",
                                Style::default()
                                    .fg(pal.primary)
                                    .bg(bg)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                lbl,
                                Style::default()
                                    .fg(pal.primary)
                                    .bg(bg)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(" ".repeat(gap), Style::default().bg(bg)),
                            Span::styled(cue, Style::default().fg(pal.accent_dim).bg(bg)),
                        ],
                        pill_w,
                        pill_w,
                    ));
                }

                if is_editing && (lines.len() as u16) < r_body.height {
                    if (lines.len() as u16) + 1 < r_body.height {
                        lines.push(Line::from(Span::styled(
                            " ".repeat(iw),
                            Style::default().bg(pal.surface),
                        )));
                    }
                    let y = r_body.y + lines.len() as u16;
                    let del_rect = Rect::new(pill_x, y, pill_w as u16, 1);
                    app.hits.ns_cr_delete_rects.push(del_rect);
                    let del_hovered = is_rect_hovered(hovered_cell, del_rect);
                    let bg = if del_hovered { hover_bg } else { pal.panel };
                    let lbl = lang.custom_runtime_hint_delete();
                    let cue = "^D ";
                    let gap = pill_w.saturating_sub(2 + lbl.width() + cue.width());
                    lines.push(fill_inset_row(
                        pal.surface,
                        bg,
                        vec![
                            Span::styled("  ", Style::default().bg(bg)),
                            Span::styled(
                                lbl,
                                Style::default().fg(pal.error).bg(bg).add_modifier(
                                    if del_hovered {
                                        Modifier::BOLD
                                    } else {
                                        Modifier::empty()
                                    },
                                ),
                            ),
                            Span::styled(" ".repeat(gap), Style::default().bg(bg)),
                            Span::styled(
                                cue,
                                Style::default()
                                    .fg(if del_hovered { pal.soft } else { pal.dim })
                                    .bg(bg),
                            ),
                        ],
                        pill_w,
                        pill_w,
                    ));
                }

                if let Some(ref err) = form.error {
                    if (lines.len() as u16) < r_body.height {
                        lines.push(Line::from(Span::styled(
                            " ".repeat(iw),
                            Style::default().bg(pal.surface),
                        )));
                        lines.push(Line::from(Span::styled(
                            fit_cell(&format!("  ⚠ {err}"), iw),
                            Style::default()
                                .fg(pal.error)
                                .bg(pal.surface)
                                .add_modifier(Modifier::BOLD),
                        )));
                    }
                }
                while lines.len() < r_body.height as usize {
                    lines.push(Line::from(Span::styled(
                        " ".repeat(iw),
                        Style::default().bg(pal.surface),
                    )));
                }
                frame.render_widget(Paragraph::new(lines), r_body);
                frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_foot_rule);
                let mut hints = vec![];
                if !is_editing {
                    hints.push(("^U", lang.custom_runtime_hint_clear()));
                }
                if is_editing {
                    hints.push(("^D", lang.custom_runtime_hint_delete()));
                }
                hints.push(("Enter", lang.custom_runtime_save_label()));
                hints.push(("Esc", lang.custom_runtime_hint_back()));
                frame.render_widget(
                    Paragraph::new(modal_footer_line(&hints, None, iw, &pal)),
                    r_foot,
                );
            }
        }
        return;
    }

    if ns.custom_dir_mode {
        let r_title = Rect::new(inner.x, inner.y, inner.width, 1);
        let r_rule = Rect::new(inner.x, inner.y + 1, inner.width, 1);
        let r_body = Rect::new(
            inner.x,
            inner.y + 2,
            inner.width,
            inner.height.saturating_sub(4),
        );
        let r_foot_rule = Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(2),
            inner.width,
            1,
        );
        let r_foot = Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(1),
            inner.width,
            1,
        );

        let esc_txt = "Esc  ";
        let title_txt = truncate_ellipsis(
            lang.open_directory_title(),
            iw.saturating_sub(4 + esc_txt.width() + 1),
        );
        let t_gap = iw.saturating_sub(4 + title_txt.width() + esc_txt.width());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    "  ← ",
                    Style::default()
                        .fg(pal.primary)
                        .bg(pal.surface)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    title_txt,
                    Style::default()
                        .fg(pal.foreground)
                        .bg(pal.surface)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ".repeat(t_gap), Style::default().bg(pal.surface)),
                Span::styled(esc_txt, Style::default().fg(pal.dim).bg(pal.surface)),
            ])),
            r_title,
        );
        frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_rule);

        let focus_in_tree = ns.dir_tree.as_ref().is_some_and(|t| t.focus_in_tree);
        let inset = usize::from(iw >= 8);
        let pill_x = r_body.x + inset as u16;
        let pill_w = iw.saturating_sub(inset * 2);
        let path_bg = if focus_in_tree {
            pal.panel
        } else {
            pal.primary_muted
        };
        let path_marker = if focus_in_tree { "  " } else { "▎ " };
        let path_label = lang.open_folder_path_label();
        let tilde_hint = lang.open_folder_tilde_hint();
        let prefix_w = 2 + path_label.width() + 2; // marker + label + 2 spaces
        let show_tilde = pill_w >= prefix_w + tilde_hint.width() + 14;
        let tilde_w = if show_tilde {
            tilde_hint.width() + 1
        } else {
            0
        };
        let input_avail = pill_w.saturating_sub(prefix_w + tilde_w + 1);
        let visible_path = tail_fit_input(&ns.custom_dir_input, input_avail);
        if !focus_in_tree {
            app.hits.modal_cursor = Some((
                (pill_x + prefix_w as u16 + visible_path.width() as u16)
                    .min(pill_x + pill_w.saturating_sub(1) as u16),
                r_body.y,
            ));
        } else {
            app.hits.modal_cursor = None;
        }
        let mut p_spans = vec![
            Span::styled(
                path_marker,
                Style::default()
                    .fg(pal.primary)
                    .bg(path_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{path_label}  "),
                Style::default()
                    .fg(if focus_in_tree {
                        pal.muted
                    } else {
                        pal.primary
                    })
                    .bg(path_bg)
                    .add_modifier(if focus_in_tree {
                        Modifier::empty()
                    } else {
                        Modifier::BOLD
                    }),
            ),
            Span::styled(
                visible_path.clone(),
                Style::default()
                    .fg(pal.foreground)
                    .bg(path_bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        let mut p_w = prefix_w + visible_path.width();
        if show_tilde {
            let gap = pill_w.saturating_sub(p_w + tilde_w);
            p_spans.push(Span::styled(" ".repeat(gap), Style::default().bg(path_bg)));
            p_spans.push(Span::styled(
                format!("{tilde_hint} "),
                Style::default().fg(pal.dim).bg(path_bg),
            ));
            p_w = pill_w;
        }
        let path_line = if inset > 0 {
            fill_inset_row(pal.surface, path_bg, p_spans, p_w, pill_w)
        } else {
            if p_w < pill_w {
                p_spans.push(Span::styled(
                    " ".repeat(pill_w - p_w),
                    Style::default().bg(path_bg),
                ));
            }
            Line::from(p_spans)
        };
        let mut body = vec![path_line];

        if let Some(ref err) = ns.custom_dir_error {
            body.push(Line::from(Span::styled(
                fit_cell(&format!("  ⚠ {err}"), iw),
                Style::default().fg(pal.error).bg(pal.surface),
            )));
        }
        if (r_body.height as usize) > body.len() + 2 {
            body.push(modal_hairline(iw, &pal));
        }

        let tree_start_row = body.len() as u16;
        if let Some(ref tree) = ns.dir_tree {
            let max_tree_rows = (r_body.height as usize).saturating_sub(body.len());
            if max_tree_rows > 0 && !tree.entries.is_empty() {
                let clamped = tree.cursor.min(tree.entries.len().saturating_sub(1));
                let start = if clamped >= max_tree_rows {
                    (clamped + 1).saturating_sub(max_tree_rows)
                } else {
                    0
                };
                for (row_off, (ei, entry)) in tree
                    .entries
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(max_tree_rows)
                    .enumerate()
                {
                    let row_y = r_body.y + tree_start_row + row_off as u16;
                    let item_rect = Rect::new(pill_x, row_y, pill_w as u16, 1);
                    app.hits.ns_dir_tree_rects.push((item_rect, ei));
                    let is_cur = ei == clamped;
                    let hovered = !(is_cur && focus_in_tree)
                        && !is_cur
                        && is_rect_hovered(hovered_cell, item_rect);
                    let bg = if is_cur && focus_in_tree {
                        pal.selection_bg
                    } else if is_cur {
                        pal.split_active
                    } else if hovered {
                        hover_bg
                    } else {
                        pal.surface
                    };
                    let marker = if is_cur && focus_in_tree {
                        "▎ "
                    } else if is_cur {
                        "✓ "
                    } else {
                        "  "
                    };
                    let indent = "  ".repeat(entry.depth.min(6));
                    let arrow = if entry.expanded { "▾ " } else { "▸ " };
                    let arrow_fg = if entry.expanded {
                        pal.primary
                    } else {
                        pal.muted
                    };
                    let name_avail = pill_w.saturating_sub(2 + indent.width() + arrow.width() + 1);
                    let name_txt = truncate_ellipsis(&entry.name, name_avail);
                    let row_w = 2 + indent.width() + arrow.width() + name_txt.width();
                    let row_spans = vec![
                        Span::styled(
                            marker,
                            Style::default()
                                .fg(pal.primary)
                                .bg(bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(indent, Style::default().bg(bg)),
                        Span::styled(arrow, Style::default().fg(arrow_fg).bg(bg)),
                        Span::styled(
                            name_txt,
                            Style::default()
                                .fg(pal.foreground)
                                .bg(bg)
                                .add_modifier(if is_cur {
                                    Modifier::BOLD
                                } else {
                                    Modifier::empty()
                                }),
                        ),
                    ];
                    body.push(if inset > 0 {
                        fill_inset_row(pal.surface, bg, row_spans, row_w, pill_w)
                    } else {
                        let mut rs = row_spans;
                        if row_w < pill_w {
                            rs.push(Span::styled(
                                " ".repeat(pill_w - row_w),
                                Style::default().bg(bg),
                            ));
                        }
                        Line::from(rs)
                    });
                }
            }
        }
        frame.render_widget(
            Paragraph::new(body).style(Style::default().bg(pal.surface)),
            r_body,
        );
        frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_foot_rule);
        frame.render_widget(
            Paragraph::new(modal_footer_line(
                &[
                    ("Tab", lang.open_folder_hint_switch()),
                    ("←→", lang.open_folder_hint_fold()),
                    ("Enter", lang.open_folder_hint_select()),
                    ("Esc", lang.open_folder_hint_back()),
                ],
                None,
                iw,
                &pal,
            )),
            r_foot,
        );
        return;
    }

    // Lay out Quick Start combinations in a column-aligned table (up to 2 rows x 4 cols).
    const QS_MAX_ROWS: usize = 2;
    const QS_MAX_COLS: usize = 4;
    const QS_COL_GAP: usize = 2;
    let qs_avail = iw.saturating_sub(4);
    let mut qs_col_widths: Vec<usize> = Vec::new();
    let mut qs_rows: Vec<Vec<(usize, &crate::infra::data::RecentCombo)>> = Vec::new();
    let mut total_visible_qs = 0usize;
    if !ns.quick_starts.is_empty() && qs_avail >= 8 {
        let max_try_cols = ns.quick_starts.len().min(QS_MAX_COLS);
        let mut chosen: Option<(usize, Vec<usize>)> = None;
        for n_cols in (1..=max_try_cols).rev() {
            let take_n = ns.quick_starts.len().min(n_cols * QS_MAX_ROWS);
            let mut widths = vec![0usize; n_cols];
            for (idx, combo) in ns.quick_starts.iter().take(take_n).enumerate() {
                let rt_lbl = runtime_display_name(&combo.runtime_id);
                let w = rt_lbl.width() + combo.project_label.width() + 5;
                let col = idx % n_cols;
                widths[col] = widths[col].max(w);
            }
            let total_w: usize = widths.iter().sum::<usize>() + QS_COL_GAP * (n_cols - 1);
            if total_w <= qs_avail {
                chosen = Some((n_cols, widths));
                break;
            }
        }
        let (n_cols, widths) = chosen.unwrap_or_else(|| (1, vec![qs_avail]));
        qs_col_widths = widths;
        let take_n = ns.quick_starts.len().min(n_cols * QS_MAX_ROWS);
        total_visible_qs = take_n;
        for (row_idx, chunk) in ns.quick_starts[..take_n].chunks(n_cols).enumerate() {
            let row = chunk
                .iter()
                .enumerate()
                .map(|(col_idx, combo)| (row_idx * n_cols + col_idx, combo))
                .collect();
            qs_rows.push(row);
        }
    }
    if let Some(Modal::NewSession(ns_mut)) = app.modals.last_mut() {
        ns_mut.visible_qs_count = total_visible_qs;
    }

    let qs_h: u16 = if qs_rows.is_empty() {
        0
    } else {
        (qs_rows.len() as u16) + 2
    };
    let err_h: u16 = u16::from(ns.error_msg.is_some());
    // Top: title (1) + hairline (1); Bottom: hairline (1) + footer (1)
    let body_h = inner.height.saturating_sub(4 + qs_h + err_h);
    let r_title = Rect::new(inner.x, inner.y, inner.width, 1);
    let r_title_rule = Rect::new(inner.x, inner.y + 1, inner.width, 1);
    let r_qs = Rect::new(inner.x, inner.y + 2, inner.width, qs_h);
    let r_body = Rect::new(inner.x, inner.y + 2 + qs_h, inner.width, body_h);
    let r_err = Rect::new(inner.x, inner.y + 2 + qs_h + body_h, inner.width, err_h);
    let r_foot_rule = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(2),
        inner.width,
        1,
    );
    let r_foot = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(1),
        inner.width,
        1,
    );

    let filtered = filtered_projects(ns);
    let preview_combo = filtered
        .get(ns.project_cursor)
        .zip(ns.runtimes.get(ns.runtime_cursor))
        .map(|((plbl, _), rt)| (plbl.as_str(), rt.label.as_str()));
    let title_lbl = lang.new_session();
    let title_used = 4 + title_lbl.width();
    let combo_w = preview_combo.map_or(0, |(p, r)| p.width() + 3 + r.width() + 2);
    let show_combo = preview_combo.is_some() && iw >= title_used + combo_w + 4;
    let mut title_spans = vec![
        Span::styled(
            "  + ",
            Style::default()
                .fg(pal.primary)
                .bg(pal.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            title_lbl,
            Style::default()
                .fg(pal.foreground)
                .bg(pal.surface)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if show_combo {
        if let Some((plbl, rlbl)) = preview_combo {
            let gap = iw.saturating_sub(title_used + combo_w);
            title_spans.push(Span::styled(
                " ".repeat(gap),
                Style::default().bg(pal.surface),
            ));
            title_spans.push(Span::styled(
                plbl.to_string(),
                Style::default().fg(pal.muted).bg(pal.surface),
            ));
            title_spans.push(Span::styled(
                " · ",
                Style::default().fg(pal.dim).bg(pal.surface),
            ));
            title_spans.push(Span::styled(
                format!("{rlbl}  "),
                Style::default().fg(pal.muted).bg(pal.surface),
            ));
        }
    } else {
        title_spans.push(Span::styled(
            " ".repeat(iw.saturating_sub(title_used)),
            Style::default().bg(pal.surface),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(title_spans)), r_title);
    frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_title_rule);

    if !qs_rows.is_empty() {
        let qs_hdr = lang.new_session_quick_start_header();
        let qs_hint = lang.new_session_quick_start_hint();
        let show_qs_hint = iw >= 54 && iw >= 2 + qs_hdr.width() + 2 + qs_hint.width() + 2;
        let mut hdr_spans = vec![Span::styled(
            format!("  {qs_hdr}"),
            Style::default().fg(pal.muted).bg(pal.surface),
        )];
        if show_qs_hint {
            let gap = iw.saturating_sub(2 + qs_hdr.width() + qs_hint.width() + 2);
            hdr_spans.push(Span::styled(
                " ".repeat(gap),
                Style::default().bg(pal.surface),
            ));
            hdr_spans.push(Span::styled(
                format!("{qs_hint}  "),
                Style::default().fg(pal.dim).bg(pal.surface),
            ));
        } else {
            let gap = iw.saturating_sub(2 + qs_hdr.width());
            hdr_spans.push(Span::styled(
                " ".repeat(gap),
                Style::default().bg(pal.surface),
            ));
        }
        let mut qs_lines = vec![Line::from(hdr_spans)];

        for (row_idx, row_items) in qs_rows.iter().enumerate() {
            let mut spans = vec![Span::styled("  ", Style::default().bg(pal.surface))];
            let mut used = 2usize;
            let row_y = r_qs.y + 1 + row_idx as u16;
            for (col_idx, &(i, combo)) in row_items.iter().enumerate() {
                let col_w = qs_col_widths.get(col_idx).copied().unwrap_or(0);
                let rt_lbl = runtime_display_name(&combo.runtime_id);
                let chip_x = r_qs.x + used as u16;
                let chip_rect = Rect::new(chip_x, row_y, col_w as u16, 1);
                app.hits.ns_qs_rects.push((chip_rect, i));
                let is_sel = ns.quick_cursor == Some(i);
                let hovered = !is_sel && is_rect_hovered(hovered_cell, chip_rect);
                let bg = if is_sel {
                    pal.selection_bg
                } else if hovered {
                    hover_bg
                } else {
                    pal.panel
                };
                let lead = if is_sel { "▎" } else { " " };
                let sep = " · ";
                let proj_budget = col_w.saturating_sub(1 + rt_lbl.width() + sep.width() + 1);
                let proj_txt = fit_cell(
                    &truncate_ellipsis(&combo.project_label, proj_budget),
                    proj_budget,
                );
                let rt_style = if is_sel {
                    runtime_label_style(&combo.runtime_id, pal.is_dark).bg(bg)
                } else {
                    Style::default()
                        .fg(runtime_color(&combo.runtime_id, pal.is_dark))
                        .bg(bg)
                };
                let proj_style = if is_sel {
                    Style::default()
                        .fg(pal.foreground)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(pal.foreground).bg(bg)
                };
                spans.push(Span::styled(
                    lead,
                    Style::default()
                        .fg(pal.primary)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(rt_lbl, rt_style));
                spans.push(Span::styled(sep, Style::default().fg(pal.dim).bg(bg)));
                spans.push(Span::styled(format!("{proj_txt} "), proj_style));
                if col_idx + 1 < row_items.len() {
                    spans.push(Span::styled("  ", Style::default().bg(pal.surface)));
                }
                used += col_w + QS_COL_GAP;
            }
            qs_lines.push(Line::from(spans));
        }
        qs_lines.push(modal_hairline(iw, &pal));
        frame.render_widget(Paragraph::new(qs_lines), r_qs);
    }

    let left_col_w = ((r_body.width as u32 * 62) / 100) as u16;
    let right_col_w = r_body.width.saturating_sub(left_col_w);
    let cols = [
        Rect::new(r_body.x, r_body.y, left_col_w, r_body.height),
        Rect::new(r_body.x + left_col_w, r_body.y, right_col_w, r_body.height),
    ];

    app.hits.ns_columns = cols;
    let left_active = ns.column == 0 && ns.quick_cursor.is_none();
    let right_active = ns.column == 1 && ns.quick_cursor.is_none();
    let show_sub_rule = r_body.height >= 5;
    let hdr_rows = 1usize + usize::from(show_sub_rule);

    // Left column: borderless `/ Filter projects…` header + inset project pills + Open Folder
    let left_w = cols[0].width as usize;
    let left_pill_x = cols[0].x + 1;
    let left_pill_w = left_w.saturating_sub(2);
    let mut left_lines = Vec::new();
    let count_txt = filtered.len().to_string();
    let l_prefix = "  / ";
    let l_count_w = count_txt.width() + 2;
    let l_input_avail = left_w.saturating_sub(l_prefix.width() + l_count_w + 1);
    let visible_filter = tail_fit_input(&ns.project_filter, l_input_avail.saturating_sub(1).max(1));
    if left_active {
        app.hits.modal_cursor = Some((
            (cols[0].x + l_prefix.width() as u16 + visible_filter.width() as u16)
                .min(cols[0].x + cols[0].width.saturating_sub(2)),
            cols[0].y,
        ));
    }
    let mut l_hdr_spans = vec![Span::styled(
        l_prefix,
        Style::default()
            .fg(if left_active { pal.primary } else { pal.dim })
            .bg(pal.surface)
            .add_modifier(if left_active {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
    )];
    let l_drawn_w = if ns.project_filter.is_empty() {
        let ph = truncate_ellipsis(lang.new_session_filter_placeholder(), l_input_avail);
        let w_ph = ph.width();
        l_hdr_spans.push(Span::styled(
            ph,
            Style::default().fg(pal.muted).bg(pal.surface),
        ));
        w_ph
    } else {
        let w_q = visible_filter.width();
        l_hdr_spans.push(Span::styled(
            visible_filter,
            Style::default()
                .fg(pal.foreground)
                .bg(pal.surface)
                .add_modifier(Modifier::BOLD),
        ));
        w_q
    };
    let l_gap = left_w.saturating_sub(l_prefix.width() + l_drawn_w + l_count_w);
    l_hdr_spans.push(Span::styled(
        " ".repeat(l_gap),
        Style::default().bg(pal.surface),
    ));
    l_hdr_spans.push(Span::styled(
        format!("{count_txt}  "),
        Style::default().fg(pal.dim).bg(pal.surface),
    ));
    left_lines.push(Line::from(l_hdr_spans));

    if show_sub_rule {
        left_lines.push(Line::from(vec![
            Span::styled(" ", Style::default().bg(pal.surface)),
            Span::styled(
                "─".repeat(left_w.saturating_sub(1)),
                Style::default().fg(pal.rule).bg(pal.surface),
            ),
        ]));
    }

    let max_proj_rows = (cols[0].height as usize).saturating_sub(hdr_rows + 1);
    if filtered.is_empty() {
        if max_proj_rows > 0 {
            let empty_txt = truncate_ellipsis(
                lang.new_session_no_projects(),
                left_pill_w.saturating_sub(2),
            );
            left_lines.push(fill_inset_row(
                pal.surface,
                pal.surface,
                vec![
                    Span::styled("  ", Style::default().bg(pal.surface)),
                    Span::styled(
                        empty_txt.clone(),
                        Style::default().fg(pal.muted).bg(pal.surface),
                    ),
                ],
                2 + empty_txt.width(),
                left_pill_w,
            ));
        }
    } else {
        let proj_scroll_start = if max_proj_rows == 0 {
            0
        } else {
            let clamped = ns.project_cursor.min(filtered.len().saturating_sub(1));
            if clamped >= max_proj_rows {
                (clamped + 1).saturating_sub(max_proj_rows)
            } else {
                0
            }
        };
        for (row_idx, (i, (label, cwd))) in filtered
            .iter()
            .enumerate()
            .skip(proj_scroll_start)
            .take(max_proj_rows)
            .enumerate()
        {
            let row_y = cols[0].y + hdr_rows as u16 + row_idx as u16;
            let pill_rect = Rect::new(left_pill_x, row_y, left_pill_w as u16, 1);
            app.hits.ns_proj_rects.push((pill_rect, i));
            let is_selected = i == ns.project_cursor;
            let is_focused = is_selected && left_active;
            let hovered = !is_selected && is_rect_hovered(hovered_cell, pill_rect);
            let bg = if is_focused {
                pal.selection_bg
            } else if is_selected {
                pal.split_active
            } else if hovered {
                hover_bg
            } else {
                pal.surface
            };
            let marker = if is_focused {
                "▎ "
            } else if is_selected {
                "✓ "
            } else {
                "  "
            };
            let label_max = left_pill_w.saturating_sub(4).max(1);
            let label_txt = truncate_ellipsis(label, label_max);
            let gap_str = "  ";
            let cwd_avail = left_pill_w.saturating_sub(2 + label_txt.width() + gap_str.len() + 1);
            let cwd_txt = if cwd_avail >= 6 {
                head_truncate_path(cwd, cwd_avail)
            } else {
                String::new()
            };
            let mut spans = vec![
                Span::styled(
                    marker,
                    Style::default()
                        .fg(pal.primary)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    label_txt.clone(),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(bg)
                        .add_modifier(if is_selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            let mut content_w = 2 + label_txt.width();
            if !cwd_txt.is_empty() {
                let path_gap = left_pill_w
                    .saturating_sub(content_w + cwd_txt.width() + 1)
                    .max(2);
                spans.push(Span::styled(" ".repeat(path_gap), Style::default().bg(bg)));
                spans.push(Span::styled(
                    cwd_txt.clone(),
                    Style::default()
                        .fg(if is_focused { pal.soft } else { pal.muted })
                        .bg(bg),
                ));
                content_w += path_gap + cwd_txt.width();
            }
            left_lines.push(fill_inset_row(
                pal.surface,
                bg,
                spans,
                content_w,
                left_pill_w,
            ));
        }
    }

    // Open Folder action row at bottom of left column (same inset pill language)
    let open_y = cols[0].y + left_lines.len() as u16;
    if open_y < cols[0].y + cols[0].height {
        let open_rect = Rect::new(left_pill_x, open_y, left_pill_w as u16, 1);
        app.hits.ns_open_folder_rect = open_rect;
        let open_selected = ns.project_cursor >= filtered.len();
        let open_focused = open_selected && left_active;
        let hovered = !open_selected && is_rect_hovered(hovered_cell, open_rect);
        let bg = if open_focused {
            pal.selection_bg
        } else if open_selected {
            pal.split_active
        } else if hovered {
            hover_bg
        } else {
            pal.surface
        };
        let marker = if open_focused {
            "▎ "
        } else if open_selected {
            "✓ "
        } else {
            "  "
        };
        let shortcut = "^O ";
        let lbl_avail = left_pill_w.saturating_sub(2 + shortcut.width() + 1);
        let open_lbl = truncate_ellipsis(lang.new_session_open_folder_label(), lbl_avail);
        let gap = left_pill_w.saturating_sub(2 + open_lbl.width() + shortcut.width());
        let spans = vec![
            Span::styled(
                marker,
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                open_lbl,
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(if open_selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(" ".repeat(gap), Style::default().bg(bg)),
            Span::styled(
                shortcut,
                Style::default()
                    .fg(if open_focused { pal.soft } else { pal.dim })
                    .bg(bg),
            ),
        ];
        left_lines.push(fill_inset_row(
            pal.surface,
            bg,
            spans,
            left_pill_w,
            left_pill_w,
        ));
    }
    frame.render_widget(Paragraph::new(left_lines), cols[0]);

    // Right column: quiet `ASSISTANT` header + inset pills with runtime color dot & `↵` cue
    let right_w = cols[1].width as usize;
    let right_pill_w = right_w.saturating_sub(3); // `│` + ` ` + pill + ` `
    let rt_hdr = lang.new_session_assistant_header();
    let rt_cnt = ns.runtimes.len().to_string();
    let r_hdr_fg = if right_active { pal.primary } else { pal.muted };
    let show_rt_cnt = right_w >= 1 + 2 + rt_hdr.width() + 2 + rt_cnt.width() + 2;
    let mut r_hdr_spans = vec![
        Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
        Span::styled(
            format!("  {rt_hdr}"),
            Style::default()
                .fg(r_hdr_fg)
                .bg(pal.surface)
                .add_modifier(if right_active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ];
    if show_rt_cnt {
        let gap = right_w.saturating_sub(1 + 2 + rt_hdr.width() + rt_cnt.width() + 2);
        r_hdr_spans.push(Span::styled(
            " ".repeat(gap),
            Style::default().bg(pal.surface),
        ));
        r_hdr_spans.push(Span::styled(
            format!("{rt_cnt}  "),
            Style::default().fg(pal.dim).bg(pal.surface),
        ));
    } else {
        let gap = right_w.saturating_sub(1 + 2 + rt_hdr.width());
        r_hdr_spans.push(Span::styled(
            " ".repeat(gap),
            Style::default().bg(pal.surface),
        ));
    }
    let mut right_lines = vec![Line::from(r_hdr_spans)];
    if show_sub_rule {
        right_lines.push(Line::from(vec![
            Span::styled("┼", Style::default().fg(pal.rule).bg(pal.surface)),
            Span::styled(
                "─".repeat(right_w.saturating_sub(2)),
                Style::default().fg(pal.rule).bg(pal.surface),
            ),
            Span::styled(" ", Style::default().bg(pal.surface)),
        ]));
    }

    let show_add_rt = !ns.runtimes.is_empty() && cols[1].height > hdr_rows as u16 + 1;
    let capacity = cols[1]
        .height
        .saturating_sub(hdr_rows as u16 + u16::from(show_add_rt)) as usize;
    for (row, i) in visible_items(ns.runtimes.len(), ns.runtime_cursor, capacity).enumerate() {
        let rt = &ns.runtimes[i];
        let row_y = cols[1].y + hdr_rows as u16 + row as u16;
        let hit_rect = Rect::new(cols[1].x + 1, row_y, right_w.saturating_sub(2) as u16, 1);
        if row_y < cols[1].y + cols[1].height {
            app.hits.ns_rt_rects.push((hit_rect, i));
        }
        let is_selected = i == ns.runtime_cursor;
        let is_focused = is_selected && right_active;
        let hovered = !is_selected && is_rect_hovered(hovered_cell, hit_rect);
        let bg = if is_focused {
            pal.selection_bg
        } else if is_selected {
            pal.split_active
        } else if hovered {
            hover_bg
        } else {
            pal.surface
        };
        let marker = if is_focused {
            "▎ "
        } else if is_selected {
            "✓ "
        } else {
            "  "
        };
        let dot_col = runtime_color(&rt.base_runtime, pal.is_dark);
        let name_fg = if is_selected {
            pal.foreground
        } else {
            pal.soft
        };
        let mut row_spans = vec![
            Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
            Span::styled(" ", Style::default().bg(pal.surface)),
            Span::styled(
                marker,
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("● ", Style::default().fg(dot_col).bg(bg)),
        ];
        if rt.is_custom {
            let edit_lbl = format!("{} ", lang.new_session_hint_edit_runtime());
            let edit_w = edit_lbl.width();
            let hit_w = (edit_w + 1).min(right_pill_w) as u16;
            let edit_x = cols[1].x + 2 + right_pill_w.saturating_sub(hit_w as usize) as u16;
            let edit_rect = Rect::new(edit_x, row_y, hit_w, 1);
            if row_y < cols[1].y + cols[1].height {
                app.hits.ns_rt_edit_rects.push((edit_rect, i));
            }
            let edit_hovered = is_rect_hovered(hovered_cell, edit_rect);
            let label_txt =
                truncate_ellipsis(&rt.label, right_pill_w.saturating_sub(4 + edit_w + 1));
            let content_w = 2 + 2 + label_txt.width() + edit_w;
            let gap = right_pill_w.saturating_sub(content_w);
            row_spans.push(Span::styled(
                label_txt,
                Style::default()
                    .fg(name_fg)
                    .bg(bg)
                    .add_modifier(if is_selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            row_spans.push(Span::styled(" ".repeat(gap), Style::default().bg(bg)));
            row_spans.push(Span::styled(
                edit_lbl,
                Style::default()
                    .fg(if edit_hovered {
                        pal.primary
                    } else if is_focused {
                        pal.soft
                    } else {
                        pal.muted
                    })
                    .bg(bg)
                    .add_modifier(if edit_hovered {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
        } else {
            let enter_cue = if is_focused { "↵ " } else { "" };
            let label_txt = truncate_ellipsis(
                &rt.label,
                right_pill_w.saturating_sub(4 + enter_cue.width()),
            );
            let content_w = 2 + 2 + label_txt.width() + enter_cue.width();
            let gap = right_pill_w.saturating_sub(content_w);
            row_spans.push(Span::styled(
                label_txt,
                Style::default()
                    .fg(name_fg)
                    .bg(bg)
                    .add_modifier(if is_selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            row_spans.push(Span::styled(" ".repeat(gap), Style::default().bg(bg)));
            row_spans.push(Span::styled(
                enter_cue,
                Style::default().fg(pal.accent_dim).bg(bg),
            ));
        }
        row_spans.push(Span::styled(" ", Style::default().bg(pal.surface)));
        right_lines.push(Line::from(row_spans));
    }
    if show_add_rt {
        // Anchor `+ Custom runtime… ^R` to the bottom row of the right column with a quiet hairline above it.
        let target_before_add = cols[1].height.saturating_sub(1) as usize;
        if right_lines.len() + 1 < target_before_add {
            while right_lines.len() + 1 < target_before_add {
                right_lines.push(Line::from(vec![
                    Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                    Span::styled(
                        fit_cell("", right_w.saturating_sub(1)),
                        Style::default().bg(pal.surface),
                    ),
                ]));
            }
            right_lines.push(Line::from(vec![
                Span::styled("├", Style::default().fg(pal.rule).bg(pal.surface)),
                Span::styled(
                    "─".repeat(right_w.saturating_sub(2)),
                    Style::default().fg(pal.rule).bg(pal.surface),
                ),
                Span::styled(" ", Style::default().bg(pal.surface)),
            ]));
        } else {
            while right_lines.len() < target_before_add {
                right_lines.push(Line::from(vec![
                    Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                    Span::styled(
                        fit_cell("", right_w.saturating_sub(1)),
                        Style::default().bg(pal.surface),
                    ),
                ]));
            }
        }
        let add_y = cols[1].y + right_lines.len() as u16;
        if add_y < cols[1].y + cols[1].height {
            let add_rect = Rect::new(cols[1].x + 1, add_y, right_w.saturating_sub(2) as u16, 1);
            app.hits.ns_add_runtime_rect = add_rect;
            let add_selected = ns.runtime_cursor >= ns.runtimes.len();
            let add_focused = add_selected && right_active;
            let hovered = !add_selected && is_rect_hovered(hovered_cell, add_rect);
            let bg = if add_focused {
                pal.selection_bg
            } else if add_selected {
                pal.split_active
            } else if hovered {
                hover_bg
            } else {
                pal.surface
            };
            let marker = if add_focused {
                "▎ "
            } else if add_selected {
                "✓ "
            } else {
                "  "
            };
            let shortcut = "^R ";
            let lbl_avail = right_pill_w.saturating_sub(2 + shortcut.width() + 1);
            let add_lbl = truncate_ellipsis(lang.new_session_add_runtime_label(), lbl_avail);
            let gap = right_pill_w.saturating_sub(2 + add_lbl.width() + shortcut.width());
            right_lines.push(Line::from(vec![
                Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                Span::styled(" ", Style::default().bg(pal.surface)),
                Span::styled(
                    marker,
                    Style::default()
                        .fg(pal.primary)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    add_lbl,
                    Style::default()
                        .fg(pal.primary)
                        .bg(bg)
                        .add_modifier(if add_selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(" ".repeat(gap), Style::default().bg(bg)),
                Span::styled(
                    shortcut,
                    Style::default()
                        .fg(if add_focused { pal.soft } else { pal.dim })
                        .bg(bg),
                ),
                Span::styled(" ", Style::default().bg(pal.surface)),
            ]));
        }
    }
    while right_lines.len() < cols[1].height as usize {
        right_lines.push(Line::from(vec![
            Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
            Span::styled(
                fit_cell("", right_w.saturating_sub(1)),
                Style::default().bg(pal.surface),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(right_lines), cols[1]);

    if let Some(ref err) = ns.error_msg {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fit_cell(&format!("  ⚠ {err}"), iw),
                Style::default()
                    .fg(pal.error)
                    .bg(pal.surface)
                    .add_modifier(Modifier::BOLD),
            ))),
            r_err,
        );
    }

    frame.render_widget(Paragraph::new(modal_hairline(iw, &pal)), r_foot_rule);
    let selected_is_custom = ns.column == 1
        && ns
            .runtimes
            .get(ns.runtime_cursor)
            .is_some_and(|r| r.is_custom);
    let mut footer_hints = vec![
        ("←→", lang.new_session_hint_column()),
        ("^O", lang.new_session_hint_folder()),
        ("^R", lang.new_session_hint_custom_runtime()),
    ];
    if selected_is_custom {
        footer_hints.push(("e", lang.new_session_hint_edit_runtime()));
        footer_hints.push(("^D", lang.custom_runtime_hint_delete()));
    }
    footer_hints.push(("Enter", lang.new_session_hint_launch()));
    footer_hints.push(("Esc", lang.new_session_hint_cancel()));
    frame.render_widget(
        Paragraph::new(modal_footer_line(&footer_hints, None, iw, &pal)),
        r_foot,
    );
}

fn render_actions_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    choices: &[ActionChoice],
    cursor: usize,
) {
    let pal = app.palette;
    let w = 56u16.min(area.width.saturating_sub(2));
    let h = ((choices.len() as u16) + 4).min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = vec![Line::from(Span::styled(
        fit_cell(&format!(" {}", app.lang.session_actions_title()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.footer_bg)
            .add_modifier(Modifier::BOLD),
    ))];

    let capacity = inner.height.saturating_sub(2) as usize;
    for (row, i) in visible_items(choices.len(), cursor, capacity).enumerate() {
        let ch = &choices[i];
        if ch.is_selectable() {
            app.hits.modal_item_rects.push((
                Rect::new(inner.x, inner.y + 1 + row as u16, inner.width, 1),
                i,
            ));
        }
        let focused = i == cursor;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        let rail = if focused { "▎" } else { " " };
        let inner_w = iw.saturating_sub(1);
        match ch {
            ActionChoice::Header(title) => {
                lines.push(Line::from(Span::styled(
                    fit_cell(&format!(" {title}"), iw),
                    Style::default()
                        .fg(pal.muted)
                        .bg(pal.panel)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            ActionChoice::SwitchPaneMode {
                to_terminal,
                available,
                unavailable_text,
            } => {
                let raw_lbl = if *to_terminal {
                    app.lang.switch_to_terminal_action()
                } else {
                    app.lang.switch_to_chat_action()
                };
                let lbl = format!("  {raw_lbl}");
                let desc = if !*available {
                    unavailable_text.as_deref().unwrap_or("")
                } else if *to_terminal {
                    app.lang.tui_mode_label()
                } else {
                    app.lang.chat_mode_label()
                };
                let fg = if *available {
                    pal.foreground
                } else {
                    pal.muted
                };
                let desc_fg = if *available { pal.primary } else { pal.muted };
                let pad = inner_w.saturating_sub(lbl.width() + desc.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(
                        lbl,
                        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{desc} "), Style::default().fg(desc_fg).bg(bg)),
                ]));
            }
            ActionChoice::ExportJsonl => {
                let lbl = "  Export session";
                let desc = "copy JSONL path";
                let pad = inner_w.saturating_sub(lbl.width() + desc.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(lbl, Style::default().fg(pal.foreground).bg(bg)),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{desc} "), Style::default().fg(pal.muted).bg(bg)),
                ]));
            }
            ActionChoice::CopySession {
                available,
                unavailable_text,
            } => {
                let lbl = "  Copy session";
                let desc = if *available {
                    "fork with same assistant"
                } else {
                    unavailable_text.as_deref().unwrap_or("unavailable")
                };
                let fg = if *available {
                    pal.foreground
                } else {
                    pal.muted
                };
                let pad = inner_w.saturating_sub(lbl.width() + desc.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(lbl, Style::default().fg(fg).bg(bg)),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{desc} "), Style::default().fg(pal.muted).bg(bg)),
                ]));
            }
            ActionChoice::RestartSession {
                available,
                unavailable_text,
            } => {
                let lbl = "  Restart session";
                let desc = if *available {
                    "restart in place"
                } else {
                    unavailable_text.as_deref().unwrap_or("not hosted")
                };
                let fg = if *available {
                    pal.foreground
                } else {
                    pal.muted
                };
                let pad = inner_w.saturating_sub(lbl.width() + desc.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(lbl, Style::default().fg(fg).bg(bg)),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{desc} "), Style::default().fg(pal.muted).bg(bg)),
                ]));
            }
            ActionChoice::CopyCorralId {
                corral_id,
                available,
                unavailable_text,
            } => {
                let lbl = "  Copy Corral ID";
                let desc = if *available {
                    corral_id.as_str()
                } else {
                    unavailable_text.as_deref().unwrap_or("unavailable")
                };
                let fg = if *available {
                    pal.foreground
                } else {
                    pal.muted
                };
                let pad = inner_w.saturating_sub(lbl.width() + desc.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(lbl, Style::default().fg(fg).bg(bg)),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{desc} "), Style::default().fg(pal.muted).bg(bg)),
                ]));
            }
            ActionChoice::CopySessionLink {
                link,
                available,
                unavailable_text,
            } => {
                let lbl = "  Copy Session Link";
                let desc = if *available {
                    link.as_str()
                } else {
                    unavailable_text.as_deref().unwrap_or("unavailable")
                };
                let fg = if *available {
                    pal.foreground
                } else {
                    pal.muted
                };
                let max_desc = inner_w.saturating_sub(lbl.width() + 2);
                let desc_shown = if desc.width() > max_desc && max_desc > 1 {
                    let mut out = String::new();
                    for ch in desc.chars() {
                        if out.width() + unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0)
                            >= max_desc
                        {
                            break;
                        }
                        out.push(ch);
                    }
                    format!("{out}…")
                } else {
                    desc.to_string()
                };
                let pad = inner_w.saturating_sub(lbl.width() + desc_shown.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(lbl, Style::default().fg(fg).bg(bg)),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(
                        format!("{desc_shown} "),
                        Style::default().fg(pal.muted).bg(bg),
                    ),
                ]));
            }
            ActionChoice::DeleteSession => {
                let lbl = "  Delete session";
                let desc = "remove from history";
                let pad = inner_w.saturating_sub(lbl.width() + desc.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(lbl, Style::default().fg(pal.error).bg(bg)),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{desc} "), Style::default().fg(pal.muted).bg(bg)),
                ]));
            }
            ActionChoice::NewFromHistory {
                runtime,
                same_assistant,
            } => {
                let rt_name = runtime_display_name(runtime);
                let note = if *same_assistant {
                    "same assistant"
                } else {
                    ""
                };
                let st = runtime_label_style(runtime, pal.is_dark).bg(bg);
                let pad = inner_w.saturating_sub(2 + rt_name.width() + note.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled("  ", Style::default().bg(bg)),
                    Span::styled(rt_name, st),
                    Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                    Span::styled(format!("{note} "), Style::default().fg(pal.muted).bg(bg)),
                ]));
            }
        }
    }

    lines.push(Line::from(Span::styled(
        fit_cell(" ↑/↓ Select · Enter Confirm · Esc Cancel", iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_delete_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    target_keys: &[String],
    group_name: Option<&str>,
) {
    let pal = app.palette;
    let w = 62u16.min(area.width.saturating_sub(2));
    let h = 8u16.min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.error, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    // High-contrast white text on crimson banner (>= 5.6:1 WCAG AA in both light and dark modes)
    let banner_bg = if pal.is_dark {
        Color::Rgb(185, 28, 28)
    } else {
        pal.error
    };
    let banner_fg = Color::Rgb(255, 255, 255);

    let heading = if group_name.is_some() {
        format!(" {}", app.lang.delete_group_title())
    } else {
        format!(" {}", app.lang.delete_session_title())
    };
    let prompt = if let Some(gname) = group_name {
        format!(
            " Permanently delete split group \"{gname}\" ({})?",
            app.lang.sessions_count(target_keys.len())
        )
    } else {
        let title = target_keys
            .first()
            .and_then(|k| app.data.sessions.get(k))
            .map(|s| s.title.as_str())
            .unwrap_or("this session");
        format!(" Permanently delete \"{title}\" history?")
    };

    let lines = vec![
        Line::from(Span::styled(
            fit_cell(&heading, iw),
            Style::default()
                .fg(banner_fg)
                .bg(banner_bg)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            fit_cell("", iw),
            Style::default().bg(pal.surface),
        )),
        Line::from(Span::styled(
            fit_cell(&truncate_ellipsis(&prompt, iw), iw),
            Style::default().fg(pal.foreground).bg(pal.surface),
        )),
        Line::from(Span::styled(
            fit_cell(" Hosted processes will be stopped. Cannot be undone.", iw),
            Style::default().fg(pal.muted).bg(pal.surface),
        )),
        Line::from(Span::styled(
            fit_cell("", iw),
            Style::default().bg(pal.surface),
        )),
        Line::from(Span::styled(
            fit_cell(" Press 'x' to confirm · Esc or click outside to cancel", iw),
            Style::default()
                .fg(pal.warning)
                .bg(pal.footer_bg)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_plugins_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    rows: &[PluginRow],
    cursor: usize,
    pending_remove: Option<&str>,
    status: &str,
) {
    let pal = app.palette;
    let w = (area.width * 78 / 100)
        .clamp(64, 92)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 6 / 10)
        .clamp(12, 22)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = vec![Line::from(Span::styled(
        fit_cell(&format!(" {}", app.lang.plugins_title()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.footer_bg)
            .add_modifier(Modifier::BOLD),
    ))];

    let max_items = (inner.height as usize).saturating_sub(3);
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            fit_cell("  No plugins found", iw),
            Style::default().fg(pal.muted).bg(pal.surface),
        )));
    } else {
        for (offset, i) in visible_items(rows.len(), cursor, max_items).enumerate() {
            let row = &rows[i];
            app.hits.modal_item_rects.push((
                Rect::new(inner.x, inner.y + 1 + offset as u16, inner.width, 1),
                i,
            ));
            let focused = i == cursor;
            let bg = if focused {
                pal.selection_bg
            } else {
                pal.surface
            };
            let rail = if focused { "▎" } else { " " };
            let (state_mark, state_fg, kind_badge) = match row.kind {
                PluginRowKind::Installed => (
                    if row.enabled { "●" } else { "○" },
                    if row.enabled { pal.success } else { pal.muted },
                    "[installed]",
                ),
                PluginRowKind::Catalog => ("+", pal.primary, "[catalog]"),
                PluginRowKind::Path => ("▸", pal.warning, "[PATH]"),
            };
            let ver = if row.version.is_empty() {
                String::new()
            } else {
                format!(" v{}", row.version)
            };
            let right_meta = if !row.commands.is_empty() {
                format!("{kind_badge} · corral {} ", row.commands.join(", "))
            } else if !row.status.is_empty() {
                format!("{kind_badge} · {} ", row.status)
            } else if !row.description.is_empty() {
                format!("{kind_badge} · {} ", row.description)
            } else {
                format!("{kind_badge} ")
            };
            let left_txt = format!(" {state_mark} {}{ver}", row.name);
            let avail_right = iw.saturating_sub(1 + left_txt.width() + 2);
            let clipped_right = fit_cell(&truncate_ellipsis(&right_meta, avail_right), avail_right);
            lines.push(Line::from(vec![
                Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                Span::styled(
                    format!(" {state_mark} "),
                    Style::default().fg(state_fg).bg(bg),
                ),
                Span::styled(
                    row.name.clone(),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(ver, Style::default().fg(pal.muted).bg(bg)),
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled(clipped_right, Style::default().fg(pal.muted).bg(bg)),
            ]));
        }
    }

    while lines.len() + 2 < inner.height as usize {
        lines.push(Line::from(Span::styled(
            fit_cell("", iw),
            Style::default().bg(pal.surface),
        )));
    }

    let status_fg = if pending_remove.is_some() {
        pal.warning
    } else {
        pal.muted
    };
    lines.push(Line::from(Span::styled(
        fit_cell(&format!(" {status}"), iw),
        Style::default().fg(status_fg).bg(pal.panel),
    )));
    let can_open_quotas = rows.get(cursor).is_some_and(|row| {
        row.kind == PluginRowKind::Installed
            && row.enabled
            && (row.name == "subswap" || row.commands.iter().any(|c| c == "quotas"))
    });
    let hints_str = if can_open_quotas {
        app.lang.plugins_hints_with_open()
    } else {
        app.lang.plugins_hints()
    };
    lines.push(Line::from(Span::styled(
        fit_cell(&truncate_ellipsis(hints_str, iw), iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_agent_picker(frame: &mut Frame, area: Rect, app: &mut AppState, cursor: usize) {
    let pal = app.palette;
    let runtimes = app.agent_picker_items();
    let anchor = app.hits.agent_chip_rect;
    let w = 28u16.min(area.width.saturating_sub(2));
    let h = ((runtimes.len() as u16) + 4).min(area.height.saturating_sub(anchor.y + 1));
    let rx = anchor.x.min(area.x + area.width.saturating_sub(w));
    let rect = Rect::new(rx, anchor.y + 1, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::new();
    let visible = visible_items(
        runtimes.len() + 1,
        cursor,
        inner.height.saturating_sub(1) as usize,
    );
    if visible.contains(&0) {
        let selected = app.runtime_filters.is_empty();
        let focused = cursor == 0;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        let mark = if selected { "✓ " } else { "  " };
        app.hits
            .modal_item_rects
            .push((Rect::new(inner.x, inner.y, inner.width, 1), 0));
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark}"), Style::default().fg(pal.success).bg(bg)),
            Span::styled(
                fit_cell(app.lang.all_agents_clear(), iw.saturating_sub(3)),
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    for item_idx in visible.filter(|&i| i != 0) {
        let rt = &runtimes[item_idx - 1];
        let selected = app.runtime_filters.contains(*rt);
        let focused = item_idx == cursor;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        let mark = if selected { "✓ " } else { "  " };
        app.hits.modal_item_rects.push((
            Rect::new(inner.x, inner.y + lines.len() as u16, inner.width, 1),
            item_idx,
        ));
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark}"), Style::default().fg(pal.success).bg(bg)),
            Span::styled(
                fit_cell(runtime_display_name(rt), iw.saturating_sub(3)),
                runtime_label_style(rt, pal.is_dark).bg(bg),
            ),
        ]));
    }
    lines.push(Line::from(Span::styled(
        fit_cell(" Click/Space · Esc close", iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_project_picker(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    query: &str,
    cursor: usize,
) {
    let pal = app.palette;
    let projects = app.filtered_project_picker_items(query);
    let anchor = app.hits.project_chip_rect;
    let w = 36u16.min(area.width.saturating_sub(2));
    let total_items = projects.len() + 1;
    let visible_n = total_items
        .min(12)
        .min(area.height.saturating_sub(anchor.y + 5) as usize);
    let clamped_cursor = cursor.min(total_items.saturating_sub(1));
    let visible = visible_items(total_items, clamped_cursor, visible_n);
    let h = ((visible_n as u16) + 4).min(area.height.saturating_sub(anchor.y + 1));
    let rx = anchor.x.min(area.x + area.width.saturating_sub(w));
    let rect = Rect::new(rx, anchor.y + 1, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    app.hits.modal_cursor = Some((
        (inner.x + 9 + query.width() as u16).min(inner.x + inner.width.saturating_sub(1)),
        inner.y,
    ));

    let mut lines = Vec::with_capacity(visible_n + 2);
    lines.push(Line::from(vec![
        Span::styled(
            " Filter: ",
            Style::default()
                .fg(pal.primary)
                .bg(pal.primary_muted)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            fit_cell(query, iw.saturating_sub(9)),
            Style::default()
                .fg(pal.foreground)
                .bg(pal.primary_muted)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    for (row_i, item_idx) in visible.enumerate() {
        let focused = item_idx == clamped_cursor;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        app.hits.modal_item_rects.push((
            Rect::new(inner.x, inner.y + 1 + row_i as u16, inner.width, 1),
            item_idx,
        ));
        if item_idx == 0 {
            let selected = app.project_filters.is_empty();
            let mark = if selected { "✓ " } else { "  " };
            lines.push(Line::from(vec![
                Span::styled(format!(" {mark}"), Style::default().fg(pal.success).bg(bg)),
                Span::styled(
                    fit_cell(app.lang.all_projects_clear(), iw.saturating_sub(3)),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        } else {
            let (lbl, cwd) = &projects[item_idx - 1];
            let selected = app.project_filters.contains(cwd) || app.project_filters.contains(lbl);
            let mark = if selected { "✓ " } else { "  " };
            lines.push(Line::from(vec![
                Span::styled(format!(" {mark}"), Style::default().fg(pal.success).bg(bg)),
                Span::styled(
                    fit_cell(
                        &truncate_ellipsis(lbl, iw.saturating_sub(4)),
                        iw.saturating_sub(3),
                    ),
                    Style::default().fg(pal.foreground).bg(bg),
                ),
            ]));
        }
    }
    let footer = if total_items > visible_n {
        format!(
            " {}/{} · Type to filter · Esc",
            clamped_cursor + 1,
            total_items
        )
    } else {
        " Type to filter · Space · Esc".to_string()
    };
    lines.push(Line::from(Span::styled(
        fit_cell(&truncate_ellipsis(&footer, iw), iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_new_pane_menu(frame: &mut Frame, area: Rect, app: &mut AppState, cursor: usize) {
    let pal = app.palette;
    let items = app.new_pane_menu_items();
    let w = 26u16.min(area.width.saturating_sub(2));
    let h = ((items.len() as u16) + 3).min(area.height.saturating_sub(2));
    let rx = area.x + area.width.saturating_sub(w + 1);
    let ry = area.y + 1;
    let rect = Rect::new(rx, ry, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::with_capacity(items.len() + 1);
    for i in visible_items(items.len(), cursor, inner.height.saturating_sub(1) as usize) {
        let (rt_id, base_rt, lbl) = &items[i];
        let focused = i == cursor;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        let rail = if focused { "▎" } else { " " };
        app.hits.modal_item_rects.push((
            Rect::new(inner.x, inner.y + lines.len() as u16, inner.width, 1),
            i,
        ));
        let st = if rt_id == "shell" {
            Style::default()
                .fg(pal.foreground)
                .bg(bg)
                .add_modifier(Modifier::BOLD)
        } else {
            runtime_label_style(base_rt, pal.is_dark).bg(bg)
        };
        lines.push(Line::from(vec![
            Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
            Span::styled(
                fit_cell(
                    &truncate_ellipsis(&format!(" {lbl}"), iw.saturating_sub(1)),
                    iw.saturating_sub(1),
                ),
                st,
            ),
        ]));
    }
    lines.push(Line::from(Span::styled(
        fit_cell(" Enter open · Esc close", iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_settings_modal(frame: &mut Frame, area: Rect, app: &mut AppState, cursor: usize) {
    let pal = app.palette;
    let lang = app.lang;
    let theme_val = lang.settings_theme_value(pal.is_dark);
    let lang_val = lang.settings_language_row_value(app.lang_pref);
    let view_val = match app.default_pane_mode {
        PaneViewMode::Chat => lang.chat_mode_label(),
        PaneViewMode::Terminal => lang.tui_mode_label(),
    };
    let act_val = if app.show_agent_activity {
        lang.toggle_on_label()
    } else {
        lang.toggle_off_label()
    };
    let collapse_val = if app.auto_collapse_completed_turns {
        lang.toggle_collapse_on_label()
    } else {
        lang.toggle_collapse_off_label()
    };
    let plugins_val = lang.settings_plugins_value();
    let coco_val = if app.coco_enabled {
        lang.toggle_collapse_on_label()
    } else {
        lang.toggle_collapse_off_label()
    };
    let mut rows: Vec<(&str, &str)> = vec![
        (lang.settings_theme_label(), theme_val),
        (lang.settings_language_label(), lang_val.as_str()),
        (lang.settings_default_view_label(), view_val),
        (lang.settings_show_activity_label(), act_val),
        (lang.settings_auto_collapse_turns_label(), collapse_val),
        (lang.settings_plugins_label(), plugins_val),
    ];
    if app.quotas_available {
        rows.push((lang.settings_quotas_label(), lang.settings_quotas_value()));
    }
    rows.push((lang.settings_coco_label(), coco_val));
    let w = 56u16.min(area.width.saturating_sub(4));
    let h = ((rows.len() as u16) + 5).min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::with_capacity(rows.len() + 3);
    lines.push(Line::from(Span::styled(
        fit_cell(&format!(" {}", lang.settings_title()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.footer_bg)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(pal.rule).bg(pal.surface),
    )));

    for i in visible_items(rows.len(), cursor, inner.height.saturating_sub(3) as usize) {
        let (label, desc) = rows[i];
        let focused = i == cursor;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        let rail = if focused { "▎" } else { " " };
        let row_y = inner.y + lines.len() as u16;
        app.hits
            .modal_item_rects
            .push((Rect::new(inner.x, row_y, inner.width, 1), i));

        let left = format!(" {label}");
        let right = format!("{desc} ");
        let left_w = left.width();
        let right_w = right.width();
        let gap = iw.saturating_sub(1 + left_w + right_w).max(1);
        lines.push(Line::from(vec![
            Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
            Span::styled(
                left,
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ".repeat(gap), Style::default().bg(bg)),
            Span::styled(
                right,
                Style::default()
                    .fg(if focused { pal.soft } else { pal.muted })
                    .bg(bg),
            ),
        ]));
    }

    let hint = lang.settings_hint();
    lines.push(Line::from(Span::styled(
        fit_cell(hint, iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_language_picker_modal(frame: &mut Frame, area: Rect, app: &mut AppState, cursor: usize) {
    let pal = app.palette;
    let lang = app.lang;
    let w = 44u16.min(area.width.saturating_sub(4));
    let h = 9u16.min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::with_capacity(crate::core::i18n::UiLangPref::ALL.len() + 3);
    lines.push(Line::from(Span::styled(
        fit_cell(&format!(" {}", lang.settings_language_label()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.footer_bg)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(pal.rule).bg(pal.surface),
    )));

    let prefs = crate::core::i18n::UiLangPref::ALL;
    for i in visible_items(prefs.len(), cursor, inner.height.saturating_sub(3) as usize) {
        let pref = prefs[i];
        let focused = i == cursor;
        let selected = pref == app.lang_pref;
        let bg = if focused {
            pal.selection_bg
        } else {
            pal.surface
        };
        let rail = if focused { "▎" } else { " " };
        let check = if selected { "✓ " } else { "  " };
        let label = lang.settings_language_value(pref);
        let row_y = inner.y + lines.len() as u16;
        app.hits
            .modal_item_rects
            .push((Rect::new(inner.x, row_y, inner.width, 1), i));

        let text = format!(" {check}{label}");
        let pad = iw.saturating_sub(1 + text.width());
        lines.push(Line::from(vec![
            Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
            Span::styled(
                format!(" {check}"),
                Style::default()
                    .fg(if selected { pal.primary } else { pal.muted })
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                label,
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(if focused || selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(" ".repeat(pad), Style::default().bg(bg)),
        ]));
    }

    lines.push(Line::from(Span::styled(
        fit_cell(lang.settings_language_picker_hint(), iw),
        Style::default().fg(pal.muted).bg(pal.footer_bg),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn render_tool_activity_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    tools: &[ToolCallItem],
    cursor: usize,
    selected_idx: Option<usize>,
    detail_scroll: usize,
) {
    let pal = app.palette;
    let lang = app.lang;

    let max_w = area.width.saturating_sub(4).max(20);
    let w = ((area.width as usize * 72 / 100) as u16).clamp(40.min(max_w), 104.min(max_w));
    let max_h = area.height.saturating_sub(2).max(8);
    let h = if selected_idx.is_some() {
        ((area.height as usize * 76 / 100) as u16).clamp(12.min(max_h), 34.min(max_h))
    } else {
        ((tools.len() as u16) + 5).clamp(8.min(max_h), 26.min(max_h))
    };
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    app.hits.modal_rect = rect;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(rect);
    let iw = inner.width as usize;
    let ih = inner.height as usize;
    if iw < 8 || ih < 4 {
        return;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title_str = format!(" {} ", lang.chat_tool_modal_title(tools.len()));
    lines.push(Line::from(Span::styled(
        fit_cell(&title_str, iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.footer_bg)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(pal.rule).bg(pal.surface),
    )));

    let body_h = ih.saturating_sub(3);

    if let Some(si) = selected_idx {
        let back_lbl = format!(" {} ", lang.chat_tool_back_label());
        let back_w = back_lbl.width() as u16;
        let back_y = inner.y + 2;
        app.hits.tool_modal_back_rect = Rect::new(inner.x, back_y, back_w.min(inner.width), 1);

        if let Some(tool) = tools.get(si) {
            let hdr_rest = format!(" {} · {}", tool.name, tool.summary);
            let rest_w = iw.saturating_sub(back_lbl.width());
            lines.push(Line::from(vec![
                Span::styled(
                    back_lbl,
                    Style::default()
                        .fg(pal.primary)
                        .bg(pal.selection_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate_ellipsis(&hdr_rest, rest_w),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(pal.surface)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));

            let mut detail_lines: Vec<Line<'static>> = Vec::new();
            let content_w = iw.saturating_sub(2).max(10);
            if !tool.detail.is_empty() {
                detail_lines.push(Line::from(Span::styled(
                    " Input",
                    Style::default()
                        .fg(pal.primary)
                        .bg(pal.surface)
                        .add_modifier(Modifier::BOLD),
                )));
                for raw in tool.detail.lines() {
                    let st = diff_line_style(raw, &pal);
                    for wl in crate::ui::wrap_text(raw, content_w) {
                        detail_lines.push(Line::from(Span::styled(format!("  {wl}"), st)));
                    }
                }
                detail_lines.push(Line::raw(""));
            }
            if !tool.output.is_empty() {
                detail_lines.push(Line::from(Span::styled(
                    " Output",
                    Style::default()
                        .fg(pal.primary)
                        .bg(pal.surface)
                        .add_modifier(Modifier::BOLD),
                )));
                for raw in tool.output.lines() {
                    let st = diff_line_style(raw, &pal);
                    for wl in crate::ui::wrap_text(raw, content_w) {
                        detail_lines.push(Line::from(Span::styled(format!("  {wl}"), st)));
                    }
                }
            }
            if detail_lines.is_empty() {
                detail_lines.push(Line::from(Span::styled(
                    " (no captured input/output)",
                    Style::default().fg(pal.muted).bg(pal.surface),
                )));
            }

            let detail_vis = body_h.saturating_sub(1);
            let max_scroll = detail_lines.len().saturating_sub(detail_vis);
            if let Some(Modal::ToolActivity {
                max_detail_scroll, ..
            }) = app.modals.last_mut()
            {
                *max_detail_scroll = max_scroll;
            }
            let scroll = detail_scroll.min(max_scroll);
            for dl in detail_lines.into_iter().skip(scroll).take(detail_vis) {
                lines.push(dl);
            }
            while lines.len() < 2 + body_h {
                lines.push(Line::raw(""));
            }
        }
        lines.push(Line::from(Span::styled(
            fit_cell(lang.chat_tool_detail_hint(), iw),
            Style::default().fg(pal.muted).bg(pal.footer_bg),
        )));
    } else {
        let scroll_top = if cursor >= body_h && body_h > 0 {
            cursor + 1 - body_h
        } else {
            0
        };
        for (vi, (i, tool)) in tools
            .iter()
            .enumerate()
            .skip(scroll_top)
            .take(body_h)
            .enumerate()
        {
            let focused = i == cursor;
            let bg = if focused {
                pal.selection_bg
            } else {
                pal.surface
            };
            let rail = if focused { "▎" } else { " " };
            let row_y = inner.y + 2 + vi as u16;
            app.hits
                .modal_item_rects
                .push((Rect::new(inner.x, row_y, inner.width, 1), i));

            let (icon, icon_fg, icon_bold) = if tool.status == "error" || tool.status == "failed" {
                ("⚠", pal.muted, false)
            } else if tool.status == "running" {
                (crate::ui::pane::chat_spinner_frame(), pal.success, true)
            } else {
                ("✓", pal.success, false)
            };
            let icon_st = if icon_bold {
                Style::default()
                    .fg(icon_fg)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(icon_fg).bg(bg)
            };
            let name_part = format!(" {icon} {}", tool.name);
            let arrow = " ▸ ";
            let sum_budget = iw.saturating_sub(1 + name_part.width() + arrow.width() + 2);
            let sum_txt = if tool.summary.is_empty() || sum_budget < 4 {
                String::new()
            } else {
                format!("  {}", truncate_ellipsis(&tool.summary, sum_budget))
            };
            let used = 1 + name_part.width() + sum_txt.width() + arrow.width();
            let gap = iw.saturating_sub(used);

            lines.push(Line::from(vec![
                Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                Span::styled(format!(" {icon} "), icon_st),
                Span::styled(
                    tool.name.clone(),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(sum_txt, Style::default().fg(pal.muted).bg(bg)),
                Span::styled(" ".repeat(gap), Style::default().bg(bg)),
                Span::styled(arrow, Style::default().fg(pal.muted).bg(bg)),
            ]));
        }
        while lines.len() < 2 + body_h {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            fit_cell(lang.chat_tool_list_hint(), iw),
            Style::default().fg(pal.muted).bg(pal.footer_bg),
        )));
    }

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.surface)),
        rect,
    );
}

fn diff_line_style(line: &str, pal: &crate::core::theme::Palette) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(pal.success).bg(pal.surface)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(pal.error).bg(pal.surface)
    } else if line.starts_with("@@") {
        Style::default().fg(pal.primary).bg(pal.surface)
    } else {
        Style::default().fg(pal.foreground).bg(pal.surface)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_model_picker_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    runtime: &str,
    models: &[corral_core::model_switch::ModelOption],
    model_filter: &str,
    model_cursor: usize,
    effort_cursor: usize,
    column: u8,
    current_model: Option<&str>,
    current_effort: Option<&str>,
) {
    let pal = app.palette;
    let max_efforts = models.iter().map(|m| m.efforts.len()).max().unwrap_or(0);
    let content_rows = models.len().max(max_efforts).clamp(5, 10) as u16;
    let w = (area.width * 7 / 10)
        .clamp(56, 86)
        .min(area.width.saturating_sub(2));
    let h = (content_rows + 5).min(area.height.saturating_sub(2)).max(8);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let modal = Rect::new(x, y, w.min(area.width), h.min(area.height));
    app.hits.modal_rect = modal;

    let block = modal_block(pal.rule, pal.surface);
    let inner = block.inner(modal);
    sanitize_modal_edges(frame.buffer_mut(), modal);
    clear_modal_surface(frame.buffer_mut(), modal, pal.foreground, pal.surface);
    frame.render_widget(block, modal);
    if inner.height < 4 || inner.width < 24 {
        return;
    }

    let iw = inner.width as usize;
    let r_title = Rect::new(inner.x, inner.y, inner.width, 1);
    let r_body = Rect::new(
        inner.x,
        inner.y + 1,
        inner.width,
        inner.height.saturating_sub(2),
    );
    let r_foot = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(1),
        inner.width,
        1,
    );

    let filtered = filtered_model_indices(models, model_filter);
    let clamped_mc = if filtered.is_empty() {
        0
    } else {
        model_cursor.min(filtered.len() - 1)
    };
    let selected_model_idx = filtered.get(clamped_mc).copied();
    let selected_model = selected_model_idx.and_then(|mi| models.get(mi));
    let selected_has_efforts = selected_model.is_some_and(|m| !m.efforts.is_empty());
    let left_active = column == 0 || !selected_has_efforts;
    let right_active = column == 1 && selected_has_efforts;

    let right_col_w = (((r_body.width as u32 * 34) / 100) as u16)
        .clamp(18, 24)
        .min(r_body.width.saturating_sub(20).max(12));
    let left_col_w = r_body.width.saturating_sub(right_col_w);
    let cols = [
        Rect::new(r_body.x, r_body.y, left_col_w, r_body.height),
        Rect::new(r_body.x + left_col_w, r_body.y, right_col_w, r_body.height),
    ];
    app.hits.model_picker_columns = cols;

    let list_cap = r_body.height.saturating_sub(1) as usize;
    let vis_models = visible_items(filtered.len(), clamped_mc, list_cap);

    let scroll_badge = if filtered.len() > list_cap && list_cap > 0 {
        let up_arrow = if vis_models.start > 0 { "▲" } else { "" };
        let dn_arrow = if vis_models.end < filtered.len() {
            "▼"
        } else {
            ""
        };
        format!(
            " ({}/{}{}{}) ",
            clamped_mc + 1,
            filtered.len(),
            up_arrow,
            dn_arrow
        )
    } else {
        String::new()
    };

    // Title bar inside the modal border (mirrors NewSession)
    let title_prefix = " ◇ Model & Reasoning Effort · ";
    let rt_name = runtime_display_name(runtime);
    let badge_w = scroll_badge.width();
    let title_left_budget = iw.saturating_sub(badge_w);
    let prefix_txt = truncate_ellipsis(title_prefix, title_left_budget);
    let rt_budget = title_left_budget.saturating_sub(prefix_txt.width());
    let rt_txt = truncate_ellipsis(rt_name, rt_budget);
    let title_used = prefix_txt.width() + rt_txt.width() + badge_w;
    let title_pad = iw.saturating_sub(title_used);
    let mut title_spans = vec![
        Span::styled(
            prefix_txt,
            Style::default()
                .fg(pal.foreground)
                .bg(pal.footer_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            rt_txt,
            runtime_label_style(runtime, pal.is_dark).bg(pal.footer_bg),
        ),
    ];
    if title_pad > 0 {
        title_spans.push(Span::styled(
            " ".repeat(title_pad),
            Style::default().bg(pal.footer_bg),
        ));
    }
    if !scroll_badge.is_empty() {
        title_spans.push(Span::styled(
            scroll_badge,
            Style::default().fg(pal.muted).bg(pal.footer_bg),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(title_spans)), r_title);

    // Left column: Filter + Models
    let left_w = cols[0].width as usize;
    let filter_bg = if left_active {
        pal.primary_muted
    } else {
        pal.panel
    };
    let filter_label_fg = if left_active { pal.primary } else { pal.muted };
    if left_active {
        app.hits.modal_cursor = Some((
            (cols[0].x + 9 + model_filter.width() as u16)
                .min(cols[0].x + cols[0].width.saturating_sub(1)),
            cols[0].y,
        ));
    }
    let mut left_lines = vec![Line::from(vec![
        Span::styled(
            " Filter: ",
            Style::default()
                .fg(filter_label_fg)
                .bg(filter_bg)
                .add_modifier(if left_active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
        Span::styled(
            fit_cell(model_filter, left_w.saturating_sub(9)),
            Style::default()
                .fg(pal.foreground)
                .bg(filter_bg)
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    if models.is_empty() {
        left_lines.push(Line::from(Span::styled(
            fit_cell("  Loading models…", left_w),
            Style::default().fg(pal.muted).bg(pal.surface),
        )));
    } else if filtered.is_empty() {
        left_lines.push(Line::from(Span::styled(
            fit_cell("  No matching models", left_w),
            Style::default().fg(pal.muted).bg(pal.surface),
        )));
    } else {
        for (row_idx, fi) in vis_models.enumerate() {
            let mi = filtered[fi];
            let opt = &models[mi];
            let row_y = cols[0].y + 1 + row_idx as u16;
            app.hits
                .model_picker_model_rects
                .push((Rect::new(cols[0].x, row_y, cols[0].width, 1), fi));

            let is_selected = fi == clamped_mc;
            let is_focused = is_selected && left_active;
            let is_cur = current_model.is_some_and(|cm| {
                crate::app::chat_features::SessionModelInfo::matches_option(opt, cm)
            });
            let bg = if is_focused {
                pal.selection_bg
            } else if is_selected {
                pal.split_active
            } else {
                pal.surface
            };
            let marker = if is_focused {
                "▎ "
            } else if is_selected {
                "✓ "
            } else {
                "  "
            };
            let dot = if is_cur { "● " } else { "  " };
            let raw_label = if opt.label.trim().is_empty() {
                crate::app::chat_features::shorten_model_label(&opt.id)
            } else {
                crate::app::chat_features::shorten_model_label(&opt.label)
            };
            let right_pad = usize::from(left_w >= 5);
            let content_budget = left_w.saturating_sub(4 + right_pad);
            let label_txt = truncate_ellipsis(&raw_label, content_budget);
            let label_w = label_txt.width();
            let rem_w = content_budget.saturating_sub(label_w);
            let show_id = !raw_label.eq_ignore_ascii_case(&opt.id) && rem_w >= 4;
            let id_txt = if show_id {
                format!("  {}", truncate_ellipsis(&opt.id, rem_w - 2))
            } else {
                String::new()
            };
            let tail_pad = content_budget.saturating_sub(label_w + id_txt.width()) + right_pad;

            let mut row_spans = vec![
                Span::styled(
                    marker,
                    Style::default()
                        .fg(pal.primary)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    dot,
                    Style::default()
                        .fg(if is_cur { pal.primary } else { pal.muted })
                        .bg(bg),
                ),
                Span::styled(
                    label_txt,
                    Style::default().fg(pal.foreground).bg(bg).add_modifier(
                        if is_selected || is_cur {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        },
                    ),
                ),
            ];
            if !id_txt.is_empty() {
                row_spans.push(Span::styled(
                    id_txt,
                    Style::default()
                        .fg(if is_focused { pal.soft } else { pal.muted })
                        .bg(bg),
                ));
            }
            if tail_pad > 0 {
                row_spans.push(Span::styled(" ".repeat(tail_pad), Style::default().bg(bg)));
            }
            left_lines.push(Line::from(row_spans));
        }
    }
    while left_lines.len() < cols[0].height as usize {
        left_lines.push(Line::from(Span::styled(
            fit_cell("", left_w),
            Style::default().bg(pal.surface),
        )));
    }
    frame.render_widget(Paragraph::new(left_lines), cols[0]);

    // Right column: Reasoning effort list for the highlighted model
    let right_w = cols[1].width as usize;
    let right_hdr_bg = if right_active {
        pal.primary_muted
    } else {
        pal.panel
    };
    let right_hdr_fg = if right_active { pal.primary } else { pal.muted };
    let mut right_lines = vec![Line::from(vec![
        Span::styled("│", Style::default().fg(pal.rule).bg(right_hdr_bg)),
        Span::styled(
            fit_cell(" Reasoning", right_w.saturating_sub(1)),
            Style::default()
                .fg(right_hdr_fg)
                .bg(right_hdr_bg)
                .add_modifier(if right_active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ])];

    if let Some(opt) = selected_model {
        let is_cur_model = current_model
            .is_some_and(|cm| crate::app::chat_features::SessionModelInfo::matches_option(opt, cm));
        if opt.efforts.is_empty() {
            let cur_lbl = if is_cur_model {
                current_effort
                    .map(crate::app::chat_features::format_effort_label)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Default".into())
            } else {
                "Default".into()
            };
            right_lines.push(Line::from(vec![
                Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                Span::styled(
                    fit_cell(&format!("   {cur_lbl}"), right_w.saturating_sub(1)),
                    Style::default().fg(pal.muted).bg(pal.surface),
                ),
            ]));
        } else {
            let clamped_ec = effort_cursor.min(opt.efforts.len().saturating_sub(1));
            for (row_idx, ei) in visible_items(opt.efforts.len(), clamped_ec, list_cap).enumerate()
            {
                let eff = &opt.efforts[ei];
                let row_y = cols[1].y + 1 + row_idx as u16;
                if row_y < cols[1].y + cols[1].height {
                    app.hits
                        .model_effort_rects
                        .push((Rect::new(cols[1].x, row_y, cols[1].width, 1), ei));
                }
                let is_selected = ei == clamped_ec;
                let is_focused = is_selected && right_active;
                let is_cur_eff =
                    is_cur_model && current_effort.is_some_and(|ce| ce.eq_ignore_ascii_case(eff));
                let bg = if is_focused {
                    pal.selection_bg
                } else if is_selected {
                    pal.split_active
                } else {
                    pal.surface
                };
                let marker = if is_focused {
                    "▎ "
                } else if is_selected {
                    "✓ "
                } else {
                    "  "
                };
                let dot = if is_cur_eff { "● " } else { "  " };
                let lbl_budget = right_w.saturating_sub(5);
                let eff_lbl = truncate_ellipsis(
                    &crate::app::chat_features::format_effort_label(eff),
                    lbl_budget,
                );
                let tail_pad = lbl_budget.saturating_sub(eff_lbl.width());
                let mut spans = vec![
                    Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
                    Span::styled(
                        marker,
                        Style::default()
                            .fg(pal.primary)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        dot,
                        Style::default()
                            .fg(if is_cur_eff { pal.primary } else { pal.muted })
                            .bg(bg),
                    ),
                    Span::styled(
                        eff_lbl,
                        Style::default().fg(pal.foreground).bg(bg).add_modifier(
                            if is_selected || is_cur_eff {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            },
                        ),
                    ),
                ];
                if tail_pad > 0 {
                    spans.push(Span::styled(" ".repeat(tail_pad), Style::default().bg(bg)));
                }
                right_lines.push(Line::from(spans));
            }
        }
    }
    while right_lines.len() < cols[1].height as usize {
        right_lines.push(Line::from(vec![
            Span::styled("│", Style::default().fg(pal.rule).bg(pal.surface)),
            Span::styled(
                fit_cell("", right_w.saturating_sub(1)),
                Style::default().bg(pal.surface),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(right_lines), cols[1]);

    // Footer hint inside modal border (mirrors NewSession)
    let footer_hint = if iw >= 60 {
        " ←/→ Switch column · ↑/↓ Select · Enter Next/Apply · Esc Cancel"
    } else {
        " ←/→ Column · Enter Apply · Esc Cancel"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fit_cell(&truncate_ellipsis(footer_hint, iw), iw),
            Style::default().fg(pal.muted).bg(pal.footer_bg),
        ))),
        r_foot,
    );
}

fn render_coco_memory_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    records: &[corral_core::coco_memory::MemoryRecord],
    query: &str,
    cursor: usize,
    status: &str,
) {
    let pal = app.palette;
    let lang = app.lang;
    let mw = area.width.saturating_sub(6).clamp(40, 88);
    let mh = area.height.saturating_sub(4).clamp(10, 26);
    let mx = area.x + (area.width.saturating_sub(mw)) / 2;
    let my = area.y + (area.height.saturating_sub(mh)) / 2;
    let modal_rect = Rect::new(mx, my, mw, mh);
    app.hits.modal_rect = modal_rect;
    frame.render_widget(Clear, modal_rect);

    let core_count = records.iter().filter(|r| r.pinned).count();
    let recall_count = records.len().saturating_sub(core_count);
    let title = if records.is_empty() {
        if lang.is_zh() {
            " ✦ Coco 记忆 ".to_string()
        } else {
            " ✦ Coco Memory ".to_string()
        }
    } else if lang.is_zh() {
        format!(" ✦ Coco 记忆（核心 {core_count} · 按需 {recall_count}） ")
    } else {
        format!(" ✦ Coco Memory (Core {core_count} · Recall {recall_count}) ")
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(pal.primary).bg(pal.surface))
        .style(Style::default().bg(pal.surface).fg(pal.foreground))
        .title(Span::styled(
            title,
            Style::default()
                .fg(pal.primary)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(modal_rect);
    frame.render_widget(block, modal_rect);
    if inner.height < 4 || inner.width < 12 {
        return;
    }

    let filter_rect = Rect::new(inner.x, inner.y, inner.width, 1);
    let list_h = inner.height.saturating_sub(2);
    let list_rect = Rect::new(inner.x, inner.y + 1, inner.width, list_h);
    let foot_rect = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);

    let ph = if lang.is_zh() {
        "搜索记忆…"
    } else {
        "Filter memories…"
    };
    let ftxt = if query.is_empty() {
        format!(" / {ph}")
    } else {
        format!(" / {query}▏")
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fit_cell(
                &truncate_ellipsis(&ftxt, inner.width as usize),
                inner.width as usize,
            ),
            Style::default()
                .fg(if query.is_empty() {
                    pal.muted
                } else {
                    pal.foreground
                })
                .bg(pal.surface),
        ))),
        filter_rect,
    );

    let q = query.trim().to_ascii_lowercase();
    let filtered: Vec<&corral_core::coco_memory::MemoryRecord> = records
        .iter()
        .filter(|r| {
            q.is_empty()
                || r.id.to_ascii_lowercase().contains(&q)
                || r.content.to_ascii_lowercase().contains(&q)
                || r.kind.as_str().to_ascii_lowercase().contains(&q)
        })
        .collect();

    if filtered.is_empty() {
        let empty = if !status.is_empty() {
            status
        } else if lang.is_zh() {
            "暂无匹配的记忆"
        } else {
            "No matching memories"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {empty}"),
                Style::default().fg(pal.muted).bg(pal.surface),
            ))),
            list_rect,
        );
    } else {
        let vis = list_h as usize;
        let sel = cursor.min(filtered.len().saturating_sub(1));
        let start = if sel >= vis { sel + 1 - vis } else { 0 };
        let mut lines = Vec::new();
        let now_ms = corral_core::coco_memory::now_unix_ms();
        for (i, rec) in filtered.iter().enumerate().skip(start).take(vis) {
            let is_sel = i == sel;
            let bg = if is_sel {
                pal.selection_bg
            } else {
                pal.surface
            };
            let pin = if rec.pinned { "★ " } else { "  " };
            let ttl_tag = rec
                .expires_at
                .map(|exp| {
                    let rem_ms = exp.saturating_sub(now_ms);
                    let days = rem_ms / 86_400_000;
                    if days >= 1 {
                        format!(" ({days}d)")
                    } else {
                        let hours = (rem_ms / 3_600_000).max(1);
                        format!(" ({hours}h)")
                    }
                })
                .unwrap_or_default();
            let row_str = format!(
                "{pin}[{}]{ttl_tag} {}: {}",
                rec.kind.as_str(),
                rec.id,
                rec.content.replace('\n', " ")
            );
            let clipped = truncate_ellipsis(&row_str, inner.width.saturating_sub(1) as usize);
            lines.push(Line::from(Span::styled(
                fit_cell(&clipped, inner.width as usize),
                Style::default()
                    .fg(if is_sel { pal.foreground } else { pal.soft })
                    .bg(bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            )));
            app.hits.modal_item_rects.push((
                Rect::new(
                    list_rect.x,
                    list_rect.y + (i - start) as u16,
                    list_rect.width,
                    1,
                ),
                i,
            ));
        }
        frame.render_widget(Paragraph::new(lines), list_rect);
    }

    let hint = if !status.is_empty() {
        status.to_string()
    } else if lang.is_zh() {
        " ↑/↓ 选择 · x 遗忘 · Esc 关闭".to_string()
    } else {
        " ↑/↓ Select · x Forget · Esc Close".to_string()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fit_cell(
                &truncate_ellipsis(&hint, inner.width as usize),
                inner.width as usize,
            ),
            Style::default().fg(pal.muted).bg(pal.footer_bg),
        ))),
        foot_rect,
    );
}

fn render_coco_jobs_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    jobs: &[corral_core::coco_timeline::CocoJob],
    cursor: usize,
    status: &str,
) {
    let pal = app.palette;
    let lang = app.lang;
    let mw = area.width.saturating_sub(6).clamp(40, 88);
    let mh = area.height.saturating_sub(4).clamp(10, 24);
    let mx = area.x + (area.width.saturating_sub(mw)) / 2;
    let my = area.y + (area.height.saturating_sub(mh)) / 2;
    let modal_rect = Rect::new(mx, my, mw, mh);
    app.hits.modal_rect = modal_rect;
    frame.render_widget(Clear, modal_rect);

    let title = if lang.is_zh() {
        " ✦ Coco 后台任务 "
    } else {
        " ✦ Coco Jobs "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(pal.primary).bg(pal.surface))
        .style(Style::default().bg(pal.surface).fg(pal.foreground))
        .title(Span::styled(
            title,
            Style::default()
                .fg(pal.primary)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(modal_rect);
    frame.render_widget(block, modal_rect);
    if inner.height < 3 || inner.width < 12 {
        return;
    }

    let list_h = inner.height.saturating_sub(1);
    let list_rect = Rect::new(inner.x, inner.y, inner.width, list_h);
    let foot_rect = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);

    if jobs.is_empty() {
        let empty = if !status.is_empty() {
            status
        } else if lang.is_zh() {
            "暂无后台任务"
        } else {
            "No background jobs"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {empty}"),
                Style::default().fg(pal.muted).bg(pal.surface),
            ))),
            list_rect,
        );
    } else {
        let vis = list_h as usize;
        let sel = cursor.min(jobs.len().saturating_sub(1));
        let start = if sel >= vis { sel + 1 - vis } else { 0 };
        let mut lines = Vec::new();
        for (i, job) in jobs.iter().enumerate().skip(start).take(vis) {
            let is_sel = i == sel;
            let bg = if is_sel {
                pal.selection_bg
            } else {
                pal.surface
            };
            let detail = job
                .progress_text
                .as_deref()
                .or(job.result_summary.as_deref())
                .unwrap_or("")
                .replace('\n', " ");
            let row_str = if detail.is_empty() {
                format!(" [{}] {}", job.status, job.title)
            } else {
                format!(" [{}] {} — {}", job.status, job.title, detail)
            };
            let clipped = truncate_ellipsis(&row_str, inner.width.saturating_sub(1) as usize);
            lines.push(Line::from(Span::styled(
                fit_cell(&clipped, inner.width as usize),
                Style::default()
                    .fg(if is_sel { pal.foreground } else { pal.soft })
                    .bg(bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            )));
            app.hits.modal_item_rects.push((
                Rect::new(
                    list_rect.x,
                    list_rect.y + (i - start) as u16,
                    list_rect.width,
                    1,
                ),
                i,
            ));
        }
        frame.render_widget(Paragraph::new(lines), list_rect);
    }

    let hint = if !status.is_empty() {
        status.to_string()
    } else if lang.is_zh() {
        " ↑/↓ 选择 · x 取消任务 · Esc 关闭".to_string()
    } else {
        " ↑/↓ Select · x Cancel · Esc Close".to_string()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fit_cell(
                &truncate_ellipsis(&hint, inner.width as usize),
                inner.width as usize,
            ),
            Style::default().fg(pal.muted).bg(pal.footer_bg),
        ))),
        foot_rect,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_image_viewer_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    session_key: &str,
    session_cwd: &str,
    raw_ref: &str,
    display_name: &str,
    open_path: Option<&std::path::Path>,
) {
    use crate::ui::pane::chat_image::{
        color_to_rgb, ChatImageCacheKey, ChatImageLookup, ImageSymbolTier,
    };
    use crate::ui::{draw_line_direct, draw_str, CellStyle, RowSpan};

    let pal = app.palette;
    let lang = app.lang;
    let backdrop = pal.footer_bg;
    let bg_rgb = color_to_rgb(
        backdrop,
        if pal.is_dark {
            [19, 21, 24]
        } else {
            [236, 239, 242]
        },
    );

    // Clear the full terminal viewport so no underlying pane bleeds through.
    frame.render_widget(Clear, area);
    fill_rect(frame.buffer_mut(), area, pal.foreground, backdrop);
    app.hits.modal_rect = area;
    app.hits.image_viewer_close_rect = Rect::default();
    app.hits.image_viewer_content_rect = Rect::default();
    app.hits.image_viewer_open_rect = Rect::default();

    // Reserve breathing room for the bottom bar and top-right big close button.
    let top_pad = u16::from(area.height >= 6);
    let bottom_bar_h = u16::from(area.height >= 3);
    let side_pad = if area.width >= 16 { 2u16 } else { 1u16 };
    let avail_w = area.width.saturating_sub(side_pad * 2).max(4);
    let avail_h = area
        .height
        .saturating_sub(top_pad + bottom_bar_h + u16::from(area.height >= 8))
        .max(2);

    let tier = if app.chat_images.tier == ImageSymbolTier::Off {
        ImageSymbolTier::Quadrant
    } else {
        app.chat_images.tier
    };
    let key = ChatImageCacheKey {
        session_key: session_key.to_string(),
        raw_ref: raw_ref.to_string(),
        cols: avail_w as usize,
        max_rows: avail_h as usize,
        tier,
        bg_rgb,
        truecolor: app.chat_images.truecolor,
    };

    let rendered_opt =
        match app
            .chat_images
            .lookup_or_enqueue(key, session_cwd, !app.dragging_resizer)
        {
            ChatImageLookup::Ready(r) => Some(r),
            ChatImageLookup::Pending | ChatImageLookup::Failed => None,
        };

    let buf = frame.buffer_mut();
    let right_edge = area.x.saturating_add(area.width);

    if let Some(rendered) = rendered_opt {
        let img_w = (rendered.cols as u16).min(avail_w);
        let img_h = (rendered.rows as u16).min(avail_h);
        let img_x = area.x + side_pad + avail_w.saturating_sub(img_w) / 2;
        let img_y = area.y + top_pad + avail_h.saturating_sub(img_h) / 2;
        let img_right = img_x.saturating_add(img_w).min(right_edge);

        for (ri, line) in rendered.lines.iter().take(img_h as usize).enumerate() {
            draw_line_direct(
                buf,
                RowSpan::new(img_x, img_y + ri as u16, img_right),
                line,
                pal.foreground,
                backdrop,
                None,
                pal.selection_bg,
            );
        }
        app.hits.image_viewer_content_rect = Rect::new(img_x, img_y, img_w, img_h);
    } else {
        let msg = truncate_ellipsis(&format!("▪ {display_name}"), avail_w as usize);
        let mw = msg.width() as u16;
        let mx = area.x + area.width.saturating_sub(mw) / 2;
        let my = area.y + area.height / 2;
        draw_str(
            buf,
            mx,
            my,
            right_edge,
            &msg,
            CellStyle::plain(pal.muted, backdrop),
        );
    }

    // Bottom info & action bar.
    if bottom_bar_h > 0 {
        let by = area.bottom() - 1;
        let esc_label = match lang {
            crate::core::i18n::UiLang::En => " Esc Close ",
            crate::core::i18n::UiLang::Zh => " Esc 关闭 ",
            crate::core::i18n::UiLang::Ja => " Esc 閉じる ",
        };
        let open_label = if open_path.is_some() {
            format!(
                " ↗ {} (o) ",
                lang.chat_image_open_system_btn(area.width < 46)
            )
        } else {
            String::new()
        };
        let esc_w = esc_label.width() as u16;
        let open_w = open_label.width() as u16;
        let right_cluster_w = esc_w + open_w;

        let max_left_w = (area.width as usize).saturating_sub(right_cluster_w as usize + 4);
        let left_raw = format!(" ▸ {display_name}");
        let left_clip = truncate_ellipsis(&left_raw, max_left_w.max(4));
        draw_str(
            buf,
            area.x,
            by,
            right_edge,
            &left_clip,
            CellStyle::plain(pal.soft, backdrop),
        );

        let esc_x = right_edge.saturating_sub(esc_w + 1);
        draw_str(
            buf,
            esc_x,
            by,
            right_edge,
            esc_label,
            CellStyle::plain(pal.muted, backdrop),
        );
        if open_w > 0 && esc_x > area.x + open_w + 6 {
            let open_x = esc_x.saturating_sub(open_w + 1);
            draw_str(
                buf,
                open_x,
                by,
                esc_x,
                &open_label,
                CellStyle::plain(pal.primary, pal.surface),
            );
            app.hits.image_viewer_open_rect = Rect::new(open_x, by, open_w, 1);
        }
    }

    // Prominent top-right big × close button (5×3 elevated geometric X, fallback 3×1).
    if area.width >= 20 && area.height >= 8 {
        let bx = right_edge.saturating_sub(6);
        let by = area.y + 1;
        let close_rect = Rect::new(bx, by, 5, 3);
        fill_rect(buf, close_rect, pal.foreground, pal.panel);
        let st = CellStyle::bold(pal.foreground, pal.panel);
        draw_str(buf, bx, by, right_edge, " ╲ ╱ ", st);
        draw_str(buf, bx, by + 1, right_edge, "  ╳  ", st);
        draw_str(buf, bx, by + 2, right_edge, " ╱ ╲ ", st);
        app.hits.image_viewer_close_rect = close_rect;
    } else if area.width >= 6 && area.height >= 2 {
        let bx = right_edge.saturating_sub(4);
        let by = area.y;
        let close_rect = Rect::new(bx, by, 3, 1);
        draw_str(
            buf,
            bx,
            by,
            right_edge,
            " × ",
            CellStyle::bold(pal.foreground, pal.panel),
        );
        app.hits.image_viewer_close_rect = close_rect;
    }
}
