//! Modal overlays: Fuzzy Search, New Session, Session Actions, Delete Confirm, Plugins, Pickers.

use crate::app::modal::{
    ActionChoice, Modal, NewSessionModalState, PluginRow, PluginRowKind, SearchHit,
};
use crate::app::state::sidebar::head_truncate_path;
use crate::app::state::{filtered_projects, AppState};
use crate::core::theme::{runtime_color, runtime_display_name, runtime_label_style};
use crate::infra::data::{format_relative_time_lang, now_epoch, PaneViewMode, ToolCallItem};
use crate::ui::{fill_rect, fit_cell, highlighted_spans, truncate_ellipsis};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

// Pair the on-screen row with the absolute index used by clicks and keyboard selection.
fn visible_items(count: usize, cursor: usize, capacity: usize) -> std::ops::Range<usize> {
    let start = cursor.saturating_add(1).min(count).saturating_sub(capacity);
    start..(start + capacity).min(count)
}

fn modal_block(border_fg: Color, bg: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_fg).bg(bg))
        .style(Style::default().bg(bg))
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
            model_cursor,
            effort_cursor,
            current_model,
            current_effort,
            ..
        } => render_model_picker_modal(
            frame,
            area,
            app,
            runtime,
            models,
            *model_cursor,
            *effort_cursor,
            current_model.as_deref(),
            current_effort.as_deref(),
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
    let w = (area.width * 7 / 10)
        .clamp(48, 94)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 7 / 10)
        .clamp(12, 28)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    app.hits.modal_cursor = Some((
        (inner.x + 9 + query.width() as u16).min(inner.x + inner.width.saturating_sub(1)),
        inner.y,
    ));

    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            " Search: ",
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

    let body_h = (inner.height as usize).saturating_sub(2).max(2);
    let item_height = |h: &SearchHit| -> usize { 1 + h.lines.len().clamp(1, 3) };
    let clamped_cursor = cursor.min(hits.len().saturating_sub(1));
    let mut scroll_start = clamped_cursor;
    let mut used = if let Some(ch) = hits.get(clamped_cursor) {
        item_height(ch)
    } else {
        0
    };
    while scroll_start > 0 {
        let prev_h = item_height(&hits[scroll_start - 1]);
        if used + prev_h > body_h {
            break;
        }
        scroll_start -= 1;
        used += prev_h;
    }

    let shown_total = total_matched.max(hits.len());
    let count_info = if shown_total > hits.len() {
        format!("{}/{}", hits.len(), shown_total)
    } else {
        format!("{}", hits.len())
    };
    let prog_info = match index_progress {
        Some((done, total)) if total > 0 && done < total => {
            format!(" · indexing {done}/{total}")
        }
        _ if searching_disk => " · searching full history…".to_string(),
        _ => String::new(),
    };
    let pos_info = if !hits.is_empty() && hits.len() > 1 {
        format!(" (#{}/{})", clamped_cursor + 1, hits.len())
    } else {
        String::new()
    };
    let match_noun = if shown_total == 1 {
        "session"
    } else {
        "sessions"
    };
    let sub =
        format!(" {count_info} {match_noun} matched{pos_info}{prog_info} · Enter open · Esc close");
    lines.push(Line::from(Span::styled(
        fit_cell(&truncate_ellipsis(&sub, iw), iw),
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    let now = now_epoch();
    let mut y_off = 0usize;
    for (i, hit) in hits.iter().enumerate().skip(scroll_start) {
        let item_h = item_height(hit);
        if y_off > 0 && y_off + item_h > body_h {
            break;
        }
        app.hits.modal_item_rects.push((
            Rect::new(
                inner.x,
                inner.y + 2 + y_off as u16,
                inner.width,
                item_h.min(body_h.saturating_sub(y_off)) as u16,
            ),
            i,
        ));
        let Some(s) = app.lookup_session(&hit.key) else {
            continue;
        };
        let focused = i == cursor;
        let bg = if focused { pal.selection_bg } else { pal.panel };
        let rail = if focused { "▎" } else { " " };
        let rt_lbl = runtime_display_name(&s.runtime);
        let prefix = format!("{rt_lbl} · {}: ", truncate_ellipsis(&s.project_label, 16));
        let (rel_ts, tier, _) = format_relative_time_lang(s.mtime, now, lang);
        let hit_badge = if hit.total_hits == 1 {
            " (1 hit)".to_string()
        } else if hit.total_hits > 1 {
            format!(" ({} hits)", hit.total_hits)
        } else {
            String::new()
        };
        let right_meta = format!("{hit_badge} {rel_ts} ");
        let title_avail = iw.saturating_sub(1 + prefix.width() + right_meta.width());
        let mut r1 = vec![
            Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
            Span::styled(prefix, runtime_label_style(&s.runtime, pal.is_dark).bg(bg)),
        ];
        r1.extend(highlighted_spans(
            &s.title,
            &hit.title_indices,
            title_avail,
            Style::default()
                .fg(pal.foreground)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
            pal.match_fg,
        ));
        if !hit_badge.is_empty() {
            r1.push(Span::styled(
                hit_badge,
                Style::default().fg(pal.primary).bg(bg),
            ));
        }
        r1.push(Span::styled(
            format!(" {rel_ts} "),
            Style::default().fg(pal.time_tiers[tier]).bg(bg),
        ));
        lines.push(Line::from(r1));

        let rt_col = runtime_color(&s.runtime, pal.is_dark);
        if hit.lines.is_empty() {
            let excerpt = if !hit.snippet.is_empty() {
                hit.snippet.as_str()
            } else if !s.last_user_msg.is_empty() {
                s.last_user_msg.lines().next().unwrap_or("")
            } else {
                s.first_user_msg.lines().next().unwrap_or("")
            };
            let bullet = "  ◆ ";
            let ex_avail = iw.saturating_sub(1 + bullet.width());
            lines.push(Line::from(vec![
                Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                Span::styled(bullet, Style::default().fg(rt_col).bg(bg)),
                Span::styled(
                    fit_cell(
                        &truncate_ellipsis(excerpt, ex_avail.saturating_sub(1)),
                        ex_avail,
                    ),
                    Style::default().fg(pal.muted).bg(bg),
                ),
            ]));
        } else {
            for mline in hit.lines.iter().take(3) {
                let is_user = mline.role == "user";
                let (bullet, b_col) = if is_user {
                    ("  ● ", pal.primary)
                } else {
                    ("  ◆ ", rt_col)
                };
                let ex_avail = iw.saturating_sub(1 + bullet.width());
                let mut row_spans = vec![
                    Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                    Span::styled(bullet, Style::default().fg(b_col).bg(bg)),
                ];
                row_spans.extend(highlight_ranges(
                    &mline.text,
                    &mline.spans,
                    ex_avail,
                    Style::default().fg(pal.muted).bg(bg),
                    pal.match_fg,
                ));
                lines.push(Line::from(row_spans));
            }
        }
        y_off += item_h;
    }

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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
    let w = (area.width * 7 / 10)
        .clamp(58, 96)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 7 / 10)
        .clamp(16, 26)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    fill_rect(frame.buffer_mut(), rect, pal.foreground, pal.panel);
    frame.render_widget(block, rect);

    if ns.custom_dir_mode {
        let vchunks = [
            Rect::new(inner.x, inner.y, inner.width, 1),
            Rect::new(
                inner.x,
                inner.y + 1,
                inner.width,
                inner.height.saturating_sub(2),
            ),
            Rect::new(
                inner.x,
                inner.y + inner.height.saturating_sub(1),
                inner.width,
                1,
            ),
        ];
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fit_cell(&format!(" {}", app.lang.open_directory_title()), iw),
                Style::default()
                    .fg(pal.foreground)
                    .bg(pal.pane_active)
                    .add_modifier(Modifier::BOLD),
            ))),
            vchunks[0],
        );
        let focus_in_tree = ns.dir_tree.as_ref().is_some_and(|t| t.focus_in_tree);
        if !focus_in_tree {
            app.hits.modal_cursor = Some((
                (vchunks[1].x + 7 + ns.custom_dir_input.width() as u16)
                    .min(vchunks[1].x + vchunks[1].width.saturating_sub(1)),
                vchunks[1].y + 1,
            ));
        } else {
            app.hits.modal_cursor = None;
        }
        let path_bg = if focus_in_tree {
            pal.surface
        } else {
            pal.primary_muted
        };
        let mut body = vec![
            Line::from(Span::styled(
                " Enter folder path (supports ~) or browse below:",
                Style::default().fg(pal.muted).bg(pal.panel),
            )),
            Line::from(vec![
                Span::styled(
                    " Path: ",
                    Style::default()
                        .fg(pal.primary)
                        .bg(path_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    fit_cell(&ns.custom_dir_input, iw.saturating_sub(7)),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(path_bg)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
        ];
        if let Some(ref err) = ns.custom_dir_error {
            body.push(Line::from(Span::styled(
                fit_cell(&format!(" ⚠ {err}"), iw),
                Style::default().fg(pal.error).bg(pal.panel),
            )));
        }
        let tree_start_row = body.len() as u16;
        if let Some(ref tree) = ns.dir_tree {
            let max_tree_rows = (vchunks[1].height as usize).saturating_sub(body.len());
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
                    let row_y = vchunks[1].y + tree_start_row + row_off as u16;
                    app.hits
                        .ns_dir_tree_rects
                        .push((Rect::new(vchunks[1].x, row_y, vchunks[1].width, 1), ei));
                    let is_cur = ei == clamped;
                    let bg = if is_cur && focus_in_tree {
                        pal.selection_bg
                    } else if is_cur {
                        pal.split_active
                    } else {
                        pal.panel
                    };
                    let rail = if is_cur && focus_in_tree { "▎" } else { " " };
                    let indent = "  ".repeat(entry.depth.min(6));
                    let arrow = if entry.expanded { "▼ " } else { "▶ " };
                    let row_txt = format!("{indent}{arrow}{}", entry.name);
                    body.push(Line::from(vec![
                        Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
                        Span::styled(
                            fit_cell(
                                &truncate_ellipsis(&row_txt, iw.saturating_sub(2)),
                                iw.saturating_sub(1),
                            ),
                            Style::default()
                                .fg(pal.foreground)
                                .bg(bg)
                                .add_modifier(if is_cur {
                                    Modifier::BOLD
                                } else {
                                    Modifier::empty()
                                }),
                        ),
                    ]));
                }
            }
        }
        frame.render_widget(
            Paragraph::new(body).style(Style::default().bg(pal.panel)),
            vchunks[1],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fit_cell(
                    &truncate_ellipsis(
                        " Tab Tree/Input · ←/→ Expand/Collapse · Enter Select · Esc Back",
                        iw,
                    ),
                    iw,
                ),
                Style::default().fg(pal.muted).bg(pal.surface),
            ))),
            vchunks[2],
        );
        return;
    }

    // Lay out Quick Start combinations in a column-aligned table (up to 2 rows x 4 cols).
    const QS_MAX_ROWS: usize = 2;
    const QS_MAX_COLS: usize = 4;
    const QS_COL_GAP: usize = 2;
    let qs_avail = iw.saturating_sub(2);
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
    let body_h = inner.height.saturating_sub(2 + qs_h + err_h);
    let r_title = Rect::new(inner.x, inner.y, inner.width, 1);
    let r_qs = Rect::new(inner.x, inner.y + 1, inner.width, qs_h);
    let r_body = Rect::new(inner.x, inner.y + 1 + qs_h, inner.width, body_h);
    let r_err = Rect::new(inner.x, inner.y + 1 + qs_h + body_h, inner.width, err_h);
    let r_foot = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(1),
        inner.width,
        1,
    );

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fit_cell(&format!(" {}", app.lang.new_session()), iw),
            Style::default()
                .fg(pal.foreground)
                .bg(pal.pane_active)
                .add_modifier(Modifier::BOLD),
        ))),
        r_title,
    );

    if !qs_rows.is_empty() {
        let mut qs_lines = vec![Line::from(Span::styled(
            fit_cell(
                " Quick Start (Click or Tab · Right-click/Del to remove)",
                iw,
            ),
            Style::default().fg(pal.muted).bg(pal.panel),
        ))];
        for (row_idx, row_items) in qs_rows.iter().enumerate() {
            let mut spans = vec![Span::styled(" ", Style::default().bg(pal.panel))];
            let mut used = 1usize;
            let row_y = r_qs.y + 1 + row_idx as u16;
            for (col_idx, &(i, combo)) in row_items.iter().enumerate() {
                let col_w = qs_col_widths.get(col_idx).copied().unwrap_or(0);
                let rt_lbl = runtime_display_name(&combo.runtime_id);
                let chip_x = r_qs.x + used as u16;
                app.hits
                    .ns_qs_rects
                    .push((Rect::new(chip_x, row_y, col_w as u16, 1), i));
                let bg = if ns.quick_cursor == Some(i) {
                    pal.selection_bg
                } else {
                    pal.surface
                };
                let prefix = format!(" {rt_lbl}");
                let sep = " · ";
                let proj_budget = col_w.saturating_sub(prefix.width() + sep.width() + 1);
                let proj_txt = fit_cell(
                    &truncate_ellipsis(&combo.project_label, proj_budget),
                    proj_budget,
                );
                spans.push(Span::styled(
                    prefix,
                    runtime_label_style(&combo.runtime_id, pal.is_dark).bg(bg),
                ));
                spans.push(Span::styled(sep, Style::default().fg(pal.muted).bg(bg)));
                spans.push(Span::styled(
                    format!("{proj_txt} "),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ));
                if col_idx + 1 < row_items.len() {
                    spans.push(Span::styled("  ", Style::default().bg(pal.panel)));
                }
                used += col_w + QS_COL_GAP;
            }
            qs_lines.push(Line::from(spans));
        }
        qs_lines.push(Line::from(Span::styled(
            format!(" {}", "─".repeat(iw.saturating_sub(2))),
            Style::default().fg(pal.muted).bg(pal.panel),
        )));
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

    let left_w = cols[0].width as usize;
    let filtered = filtered_projects(ns);
    let mut left_lines = Vec::new();
    let filter_bg = if left_active {
        pal.primary_muted
    } else {
        pal.surface
    };
    let filter_label_fg = if left_active { pal.primary } else { pal.muted };
    if left_active {
        app.hits.modal_cursor = Some((
            (cols[0].x + 9 + ns.project_filter.width() as u16)
                .min(cols[0].x + cols[0].width.saturating_sub(1)),
            cols[0].y,
        ));
    }
    left_lines.push(Line::from(vec![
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
            fit_cell(&ns.project_filter, left_w.saturating_sub(9)),
            Style::default()
                .fg(pal.foreground)
                .bg(filter_bg)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    let max_proj_rows = (cols[0].height as usize).saturating_sub(2);
    let proj_scroll_start = if max_proj_rows == 0 || filtered.is_empty() {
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
        let row_y = cols[0].y + 1 + row_idx as u16;
        app.hits
            .ns_proj_rects
            .push((Rect::new(cols[0].x, row_y, cols[0].width, 1), i));
        let is_selected = i == ns.project_cursor;
        let is_focused = is_selected && left_active;
        let bg = if is_focused {
            pal.selection_bg
        } else if is_selected {
            pal.split_active
        } else {
            pal.panel
        };
        let marker = if is_focused {
            "▎ "
        } else if is_selected {
            "✓ "
        } else {
            "  "
        };
        let label_max = left_w.saturating_sub(4).max(1);
        let label_txt = format!("{} ", truncate_ellipsis(label, label_max));
        let cwd_avail = left_w.saturating_sub(2 + label_txt.width());
        let cwd_txt = if cwd_avail > 0 {
            fit_cell(&head_truncate_path(cwd, cwd_avail), cwd_avail)
        } else {
            String::new()
        };
        left_lines.push(Line::from(vec![
            Span::styled(
                marker,
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                label_txt,
                Style::default()
                    .fg(pal.foreground)
                    .bg(bg)
                    .add_modifier(if is_selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                cwd_txt,
                Style::default()
                    .fg(if is_focused {
                        pal.foreground
                    } else {
                        pal.muted
                    })
                    .bg(bg),
            ),
        ]));
    }
    let open_y = cols[0].y + left_lines.len() as u16;
    if open_y < cols[0].y + cols[0].height {
        app.hits.ns_open_folder_rect = Rect::new(cols[0].x, open_y, cols[0].width, 1);
        let open_selected = ns.project_cursor >= filtered.len();
        let open_focused = open_selected && left_active;
        let bg = if open_focused {
            pal.selection_bg
        } else if open_selected {
            pal.split_active
        } else {
            pal.surface
        };
        let marker = if open_focused {
            "▎"
        } else if open_selected {
            "✓"
        } else {
            " "
        };
        left_lines.push(Line::from(vec![
            Span::styled(
                marker,
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                fit_cell(app.lang.open_folder_row(), left_w.saturating_sub(1)),
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(left_lines), cols[0]);

    let right_w = cols[1].width as usize;
    let right_hdr_bg = if right_active {
        pal.primary_muted
    } else {
        pal.surface
    };
    let right_hdr_fg = if right_active { pal.primary } else { pal.muted };
    let mut right_lines = vec![Line::from(vec![
        Span::styled("│", Style::default().fg(pal.muted).bg(right_hdr_bg)),
        Span::styled(
            fit_cell(" Assistant", right_w.saturating_sub(1)),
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
    let capacity = cols[1].height.saturating_sub(1) as usize;
    for (row, i) in visible_items(ns.runtimes.len(), ns.runtime_cursor, capacity).enumerate() {
        let rt = &ns.runtimes[i];
        let row_y = cols[1].y + 1 + row as u16;
        if row_y < cols[1].y + cols[1].height {
            app.hits
                .ns_rt_rects
                .push((Rect::new(cols[1].x, row_y, cols[1].width, 1), i));
        }
        let is_selected = i == ns.runtime_cursor;
        let is_focused = is_selected && right_active;
        let bg = if is_focused {
            pal.selection_bg
        } else if is_selected {
            pal.split_active
        } else {
            pal.panel
        };
        let marker = if is_focused {
            "▎ "
        } else if is_selected {
            "✓ "
        } else {
            "  "
        };
        let mut st = runtime_label_style(rt, pal.is_dark).bg(bg);
        if is_selected {
            st = st.add_modifier(Modifier::BOLD);
        }
        let name = runtime_display_name(rt);
        let tail_avail = right_w.saturating_sub(1 + 2 + name.width());
        right_lines.push(Line::from(vec![
            Span::styled("│", Style::default().fg(pal.muted).bg(pal.panel)),
            Span::styled(
                marker,
                Style::default()
                    .fg(pal.primary)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(name, st),
            Span::styled(" ".repeat(tail_avail), Style::default().bg(bg)),
        ]));
    }
    while right_lines.len() < cols[1].height as usize {
        right_lines.push(Line::from(vec![
            Span::styled("│", Style::default().fg(pal.muted).bg(pal.panel)),
            Span::styled(
                fit_cell("", right_w.saturating_sub(1)),
                Style::default().bg(pal.panel),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(right_lines), cols[1]);

    if let Some(ref err) = ns.error_msg {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fit_cell(&format!(" ⚠ {err}"), iw),
                Style::default()
                    .fg(pal.error)
                    .bg(pal.panel)
                    .add_modifier(Modifier::BOLD),
            ))),
            r_err,
        );
    }

    let footer_hint = if iw >= 64 {
        " ←/→ Switch column · ^O Open Folder · Enter Launch · Esc Cancel"
    } else {
        " ←/→ Column · ^O Folder · Enter Start · Esc Cancel"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fit_cell(&truncate_ellipsis(footer_hint, iw), iw),
            Style::default().fg(pal.muted).bg(pal.surface),
        ))),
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

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = vec![Line::from(Span::styled(
        fit_cell(&format!(" {}", app.lang.session_actions_title()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.pane_active)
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
        let bg = if focused { pal.selection_bg } else { pal.panel };
        let rail = if focused { "▎" } else { " " };
        let inner_w = iw.saturating_sub(1);
        match ch {
            ActionChoice::Header(title) => {
                lines.push(Line::from(Span::styled(
                    fit_cell(&format!(" {title}"), iw),
                    Style::default()
                        .fg(pal.muted)
                        .bg(pal.surface)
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
        Style::default().fg(pal.muted).bg(pal.surface),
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

    let block = modal_block(pal.error, pal.panel);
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
            Style::default().bg(pal.panel),
        )),
        Line::from(Span::styled(
            fit_cell(&truncate_ellipsis(&prompt, iw), iw),
            Style::default().fg(pal.foreground).bg(pal.panel),
        )),
        Line::from(Span::styled(
            fit_cell(" Hosted processes will be stopped. Cannot be undone.", iw),
            Style::default().fg(pal.muted).bg(pal.panel),
        )),
        Line::from(Span::styled(
            fit_cell("", iw),
            Style::default().bg(pal.panel),
        )),
        Line::from(Span::styled(
            fit_cell(" Press 'x' to confirm · Esc or click outside to cancel", iw),
            Style::default()
                .fg(pal.warning)
                .bg(pal.surface)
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
    let w = (area.width * 7 / 10)
        .clamp(58, 84)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 6 / 10)
        .clamp(12, 22)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect::new(x, y, w, h);
    app.hits.modal_rect = rect;

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = vec![Line::from(Span::styled(
        fit_cell(&format!(" {}", app.lang.plugins_title()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.pane_active)
            .add_modifier(Modifier::BOLD),
    ))];

    let max_items = (inner.height as usize).saturating_sub(3);
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            fit_cell("  No plugins found", iw),
            Style::default().fg(pal.muted).bg(pal.panel),
        )));
    } else {
        for (offset, i) in visible_items(rows.len(), cursor, max_items).enumerate() {
            let row = &rows[i];
            app.hits.modal_item_rects.push((
                Rect::new(inner.x, inner.y + 1 + offset as u16, inner.width, 1),
                i,
            ));
            let focused = i == cursor;
            let bg = if focused { pal.selection_bg } else { pal.panel };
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
            Style::default().bg(pal.panel),
        )));
    }

    let status_fg = if pending_remove.is_some() {
        pal.warning
    } else {
        pal.muted
    };
    lines.push(Line::from(Span::styled(
        fit_cell(&format!(" {status}"), iw),
        Style::default().fg(status_fg).bg(pal.surface),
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
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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

    let block = modal_block(pal.muted, pal.panel);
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
        let bg = if focused { pal.selection_bg } else { pal.panel };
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
        let bg = if focused { pal.selection_bg } else { pal.panel };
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
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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

    let block = modal_block(pal.muted, pal.panel);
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
        let bg = if focused { pal.selection_bg } else { pal.panel };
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
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::with_capacity(items.len() + 1);
    for i in visible_items(items.len(), cursor, inner.height.saturating_sub(1) as usize) {
        let (rt_id, lbl) = items[i];
        let focused = i == cursor;
        let bg = if focused { pal.selection_bg } else { pal.panel };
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
            runtime_label_style(rt_id, pal.is_dark).bg(bg)
        };
        lines.push(Line::from(vec![
            Span::styled(rail, Style::default().fg(pal.primary).bg(bg)),
            Span::styled(fit_cell(&format!(" {lbl}"), iw.saturating_sub(1)), st),
        ]));
    }
    lines.push(Line::from(Span::styled(
        fit_cell(" Enter open · Esc close", iw),
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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
    let plugins_val = lang.settings_plugins_value();
    let mut rows: Vec<(&str, &str)> = vec![
        (lang.settings_theme_label(), theme_val),
        (lang.settings_language_label(), lang_val.as_str()),
        (lang.settings_default_view_label(), view_val),
        (lang.settings_show_activity_label(), act_val),
        (lang.settings_plugins_label(), plugins_val),
    ];
    if app.quotas_available {
        rows.push((lang.settings_quotas_label(), lang.settings_quotas_value()));
    }
    let w = 56u16.min(area.width.saturating_sub(4));
    let h = ((rows.len() as u16) + 5).min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    app.hits.modal_rect = rect;

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::with_capacity(rows.len() + 3);
    lines.push(Line::from(Span::styled(
        fit_cell(&format!(" {}", lang.settings_title()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.surface)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(pal.muted).bg(pal.panel),
    )));

    for i in visible_items(rows.len(), cursor, inner.height.saturating_sub(3) as usize) {
        let (label, desc) = rows[i];
        let focused = i == cursor;
        let bg = if focused { pal.selection_bg } else { pal.panel };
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
            Span::styled(right, Style::default().fg(pal.muted).bg(bg)),
        ]));
    }

    let hint = lang.settings_hint();
    lines.push(Line::from(Span::styled(
        fit_cell(hint, iw),
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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

    let block = modal_block(pal.muted, pal.panel);
    let inner = block.inner(rect);
    let iw = inner.width as usize;

    let mut lines = Vec::with_capacity(crate::core::i18n::UiLangPref::ALL.len() + 3);
    lines.push(Line::from(Span::styled(
        fit_cell(&format!(" {}", lang.settings_language_label()), iw),
        Style::default()
            .fg(pal.foreground)
            .bg(pal.surface)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(pal.muted).bg(pal.panel),
    )));

    let prefs = crate::core::i18n::UiLangPref::ALL;
    for i in visible_items(prefs.len(), cursor, inner.height.saturating_sub(3) as usize) {
        let pref = prefs[i];
        let focused = i == cursor;
        let selected = pref == app.lang_pref;
        let bg = if focused { pal.selection_bg } else { pal.panel };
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
        Style::default().fg(pal.muted).bg(pal.surface),
    )));

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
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

    let block = modal_block(pal.primary, pal.panel);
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
            .bg(pal.surface)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(pal.muted).bg(pal.panel),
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
                        .bg(pal.chat_capsule_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate_ellipsis(&hdr_rest, rest_w),
                    Style::default()
                        .fg(pal.foreground)
                        .bg(pal.panel)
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
                        .bg(pal.panel)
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
                        .fg(if tool.status == "error" || tool.status == "failed" {
                            pal.error
                        } else {
                            pal.primary
                        })
                        .bg(pal.panel)
                        .add_modifier(Modifier::BOLD),
                )));
                for raw in tool.output.lines() {
                    let st = if tool.status == "error" || tool.status == "failed" {
                        Style::default().fg(pal.error).bg(pal.panel)
                    } else {
                        diff_line_style(raw, &pal)
                    };
                    for wl in crate::ui::wrap_text(raw, content_w) {
                        detail_lines.push(Line::from(Span::styled(format!("  {wl}"), st)));
                    }
                }
            }
            if detail_lines.is_empty() {
                detail_lines.push(Line::from(Span::styled(
                    " (no captured input/output)",
                    Style::default().fg(pal.muted).bg(pal.panel),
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
            Style::default().fg(pal.muted).bg(pal.surface),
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
            let bg = if focused { pal.selection_bg } else { pal.panel };
            let rail = if focused { "▎" } else { " " };
            let row_y = inner.y + 2 + vi as u16;
            app.hits
                .modal_item_rects
                .push((Rect::new(inner.x, row_y, inner.width, 1), i));

            let (icon, icon_fg) = if tool.status == "error" || tool.status == "failed" {
                ("⚠ ", pal.error)
            } else if tool.status == "running" {
                ("⠋ ", pal.primary)
            } else {
                ("✓ ", pal.success)
            };
            let name_part = format!(" {icon}{}", tool.name);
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
                Span::styled(format!(" {icon}"), Style::default().fg(icon_fg).bg(bg)),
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
            Style::default().fg(pal.muted).bg(pal.surface),
        )));
    }

    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(pal.panel)),
        rect,
    );
}

fn diff_line_style(line: &str, pal: &crate::core::theme::Palette) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(pal.success).bg(pal.panel)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(pal.error).bg(pal.panel)
    } else if line.starts_with("@@") {
        Style::default().fg(pal.primary).bg(pal.panel)
    } else {
        Style::default().fg(pal.foreground).bg(pal.panel)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_model_picker_modal(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    runtime: &str,
    models: &[corral_core::model_switch::ModelOption],
    model_cursor: usize,
    effort_cursor: usize,
    current_model: Option<&str>,
    current_effort: Option<&str>,
) {
    let pal = app.palette;
    let w = area.width.saturating_sub(4).clamp(44, 76);
    let list_rows = models.len().clamp(1, 10) as u16;
    let h = (list_rows + 6).min(area.height.saturating_sub(4)).max(8);
    let modal = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w.min(area.width),
        h.min(area.height),
    );
    app.hits.modal_rect = modal;

    let inner_h_est = h.min(area.height).saturating_sub(2);
    let list_h_est = inner_h_est.saturating_sub(3) as usize;
    let scroll_badge = if models.len() > list_h_est && list_h_est > 0 {
        let up_arrow = if model_cursor >= list_h_est {
            "▲"
        } else {
            ""
        };
        let scroll_top_est = if model_cursor >= list_h_est {
            model_cursor + 1 - list_h_est
        } else {
            0
        };
        let dn_arrow = if scroll_top_est + list_h_est < models.len() {
            "▼"
        } else {
            ""
        };
        format!(
            " ({}/{}{}{})",
            model_cursor + 1,
            models.len(),
            up_arrow,
            dn_arrow
        )
    } else {
        String::new()
    };

    frame.render_widget(Clear, modal);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(pal.primary).bg(pal.panel))
        .style(Style::default().bg(pal.panel))
        .title(Span::styled(
            format!(" ◇ Model & Reasoning Effort · {runtime}{scroll_badge} "),
            Style::default()
                .fg(pal.foreground)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 4 || inner.width < 20 {
        return;
    }

    let list_h = inner.height.saturating_sub(3) as usize;
    let scroll_top = if list_h > 0 && model_cursor >= list_h {
        model_cursor + 1 - list_h
    } else {
        0
    };

    if models.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  Loading models…",
                Style::default().fg(pal.muted).bg(pal.panel),
            )))
            .style(Style::default().bg(pal.panel)),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
    }

    for (vi, (mi, opt)) in models
        .iter()
        .enumerate()
        .skip(scroll_top)
        .take(list_h)
        .enumerate()
    {
        let y = inner.y + vi as u16;
        let is_sel = mi == model_cursor;
        let is_cur = current_model
            .is_some_and(|cm| crate::app::chat_features::SessionModelInfo::matches_option(opt, cm));
        let row_bg = if is_sel { pal.pane_active } else { pal.panel };
        let prefix = if is_sel { " ▸ " } else { "   " };
        let dot = if is_cur { "● " } else { "  " };
        let label = if opt.label.trim().is_empty() {
            crate::app::chat_features::shorten_model_label(&opt.id)
        } else {
            crate::app::chat_features::shorten_model_label(&opt.label)
        };
        let mut row_spans = vec![
            Span::styled(prefix, Style::default().fg(pal.primary).bg(row_bg)),
            Span::styled(
                dot,
                Style::default()
                    .fg(if is_cur { pal.primary } else { pal.muted })
                    .bg(row_bg),
            ),
            Span::styled(
                label.clone(),
                Style::default()
                    .fg(pal.foreground)
                    .bg(row_bg)
                    .add_modifier(if is_sel || is_cur {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ];
        if !label.eq_ignore_ascii_case(&opt.id) {
            row_spans.push(Span::styled(
                format!("  {}", opt.id),
                Style::default().fg(pal.muted).bg(row_bg),
            ));
        }
        let line = Line::from(row_spans);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(row_bg)),
            Rect::new(inner.x, y, inner.width, 1),
        );
        app.hits
            .modal_item_rects
            .push((Rect::new(inner.x, y, inner.width, 1), mi));
    }

    // Reasoning effort selector bar for the currently highlighted model
    let eff_y = inner.y + inner.height.saturating_sub(2);
    let prefix_str = " Reasoning: ";
    let mut eff_spans: Vec<Span<'static>> = vec![Span::styled(
        prefix_str,
        Style::default().fg(pal.muted).bg(pal.panel),
    )];
    let mut ex = inner
        .x
        .saturating_add(unicode_width::UnicodeWidthStr::width(prefix_str) as u16);
    let max_x = inner.x.saturating_add(inner.width);
    if let Some(opt) = models.get(model_cursor) {
        if opt.efforts.is_empty() {
            let cur_lbl = current_effort
                .map(crate::app::chat_features::format_effort_label)
                .unwrap_or_else(|| "Default".into());
            eff_spans.push(Span::styled(
                cur_lbl,
                Style::default().fg(pal.foreground).bg(pal.panel),
            ));
        } else {
            for (ei, eff) in opt.efforts.iter().enumerate() {
                let lbl = crate::app::chat_features::format_effort_label(eff);
                let pill_text = format!(" {lbl} ");
                let pill_w = unicode_width::UnicodeWidthStr::width(pill_text.as_str()) as u16;
                if ex < max_x {
                    let clipped_w = pill_w.min(max_x.saturating_sub(ex));
                    if clipped_w > 0 {
                        app.hits
                            .model_effort_rects
                            .push((Rect::new(ex, eff_y, clipped_w, 1), ei));
                    }
                }
                ex = ex.saturating_add(pill_w).saturating_add(1);
                let active = ei == effort_cursor;
                let st = if active {
                    Style::default()
                        .fg(pal.background)
                        .bg(pal.primary)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(pal.muted).bg(pal.panel)
                };
                eff_spans.push(Span::styled(pill_text, st));
                eff_spans.push(Span::styled(" ", Style::default().bg(pal.panel)));
            }
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(eff_spans)),
        Rect::new(inner.x, eff_y, inner.width, 1),
    );

    let hint_y = inner.y + inner.height - 1;
    let hint = Line::from(Span::styled(
        " ↑↓/Wheel Model · ←→/Click Reasoning · Enter Apply · Esc Cancel",
        Style::default().fg(pal.muted).bg(pal.panel),
    ));
    frame.render_widget(
        Paragraph::new(hint),
        Rect::new(inner.x, hint_y, inner.width, 1),
    );
}
