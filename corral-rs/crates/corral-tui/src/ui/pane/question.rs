//! Docked Chat-mode interactive Question Card rendered directly above `comp_top_y`.

use crate::app::question::QuestionPanelState;
use crate::app::state::AppState;
use crate::core::theme::Palette;
use crate::ui::{draw_str, fill_rect, truncate_ellipsis, wrap_text, CellStyle};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

const MAX_CARD_HEIGHT: u16 = 14;
const MAX_PROMPT_LINES: usize = 3;

/// Computes the vertical row height reserved for the docked Question Card.
pub(super) fn question_panel_height(
    panel: &QuestionPanelState,
    col_w: usize,
    max_h: u16,
    runtime: &str,
) -> u16 {
    if !panel.is_active() || max_h == 0 || col_w < 16 {
        return 0;
    }
    if panel.collapsed || max_h < 3 {
        return 1;
    }
    let Some(q) = panel.active_prompt() else {
        return 0;
    };
    let answerable = QuestionPanelState::can_answer_runtime(runtime);
    let inner_w = col_w.saturating_sub(4).max(12);
    let prompt_lines = wrap_text(&q.prompt, inner_w)
        .len()
        .clamp(1, MAX_PROMPT_LINES);
    let custom_rows = usize::from(answerable && q.allow_custom);
    let notice_rows = usize::from(!answerable || panel.status_notice.is_some());
    let footer_rows = 1usize;
    let header_rows = 1usize;
    let desired =
        header_rows + prompt_lines + q.options.len() + custom_rows + notice_rows + footer_rows;
    (desired as u16).min(MAX_CARD_HEIGHT).min(max_h)
}

pub(super) struct QuestionPanelLayout<'a> {
    pub area: Rect,
    pub col_x: u16,
    pub col_w: usize,
    pub idx: usize,
    pub pane_has_kbd: bool,
    pub runtime: &'a str,
}

/// Renders the docked interactive Question Card and populates all question hit regions.
pub(super) fn render_question_panel(
    buf: &mut ratatui::buffer::Buffer,
    app: &mut AppState,
    layout: QuestionPanelLayout<'_>,
    pal: &Palette,
) {
    let QuestionPanelLayout {
        area,
        col_x,
        col_w,
        idx,
        pane_has_kbd,
        runtime,
    } = layout;
    if area.height == 0 || area.width < 12 || col_w < 16 {
        return;
    }
    let panel = app.panes[idx].question_panel.clone();
    let Some(q) = panel.active_prompt() else {
        return;
    };
    let lang = app.lang;
    let answerable = QuestionPanelState::can_answer_runtime(runtime);
    let card_w = (col_w as u16).min(area.width);
    let card_rect = Rect::new(col_x, area.y, card_w, area.height);
    let right = card_rect.x + card_rect.width;
    let accent = if panel.blocks_input() {
        pal.warning
    } else {
        pal.primary
    };
    fill_rect(buf, area, pal.foreground, pal.background);
    fill_rect(buf, card_rect, pal.foreground, pal.surface);
    for dy in 0..card_rect.height {
        draw_str(
            buf,
            card_rect.x,
            card_rect.y + dy,
            card_rect.x + 1,
            "▎",
            CellStyle::plain(accent, pal.surface),
        );
    }
    app.hits.chat_question_card_rects.push((card_rect, idx));

    // --- Header row ---
    let hy = card_rect.y;
    let mut hx = card_rect.x + 2;
    let title = if !q.header.trim().is_empty() && q.header.width() <= 20 {
        q.header.trim().to_string()
    } else {
        lang.chat_question_title().to_string()
    };
    hx = draw_str(
        buf,
        hx,
        hy,
        right.saturating_sub(3),
        &title,
        CellStyle::bold(accent, pal.surface),
    );
    if panel.prompts.len() > 1 {
        hx = draw_str(
            buf,
            hx,
            hy,
            right.saturating_sub(3),
            "  ",
            CellStyle::plain(pal.surface, pal.surface),
        );
        for (qi, pq) in panel.prompts.iter().enumerate() {
            let mark = if panel.is_question_answered(pq) {
                "✓"
            } else if qi == panel.active_idx {
                "●"
            } else {
                "○"
            };
            let pill = format!("[{mark}{}]", qi + 1);
            let pw = pill.width() as u16;
            if hx + pw > right.saturating_sub(3) {
                break;
            }
            let (fg, bg) = if qi == panel.active_idx {
                (pal.foreground, pal.primary_muted)
            } else if panel.is_question_answered(pq) {
                (pal.primary, pal.surface)
            } else {
                (pal.muted, pal.surface)
            };
            let style = if qi == panel.active_idx {
                CellStyle::bold(fg, bg)
            } else {
                CellStyle::plain(fg, bg)
            };
            let end_x = draw_str(buf, hx, hy, right.saturating_sub(3), &pill, style);
            app.hits
                .chat_question_step_rects
                .push((Rect::new(hx, hy, end_x - hx, 1), idx, qi));
            hx = draw_str(
                buf,
                end_x,
                hy,
                right.saturating_sub(3),
                " ",
                CellStyle::plain(pal.surface, pal.surface),
            );
        }
    } else if panel.collapsed {
        let brief = truncate_ellipsis(&q.prompt, right.saturating_sub(hx + 5) as usize);
        draw_str(
            buf,
            hx + 1,
            hy,
            right.saturating_sub(3),
            &brief,
            CellStyle::plain(pal.muted, pal.surface),
        );
    }
    let arrow = if panel.collapsed { "▸" } else { "▾" };
    draw_str(
        buf,
        right.saturating_sub(2),
        hy,
        right,
        arrow,
        CellStyle::plain(pal.muted, pal.surface),
    );
    app.hits
        .chat_question_header_rects
        .push((Rect::new(card_rect.x, hy, card_rect.width, 1), idx));

    if panel.collapsed || card_rect.height < 3 {
        return;
    }

    let inner_x = card_rect.x + 2;
    let inner_w = card_rect.width.saturating_sub(4) as usize;
    let custom_rows = u16::from(answerable && q.allow_custom);
    let notice_rows = u16::from(!answerable || panel.status_notice.is_some());
    let footer_y = card_rect.y + card_rect.height - 1;
    let reserved_bottom = 1 + notice_rows + custom_rows;
    let mut y = card_rect.y + 1;

    // --- Wrapped prompt (up to MAX_PROMPT_LINES) ---
    let mut wrapped = wrap_text(&q.prompt, inner_w.max(8));
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    let prompt_budget =
        (footer_y.saturating_sub(y + reserved_bottom) as usize).clamp(1, MAX_PROMPT_LINES);
    let overflow = wrapped.len() > prompt_budget;
    wrapped.truncate(prompt_budget);
    if overflow {
        if let Some(last) = wrapped.last_mut() {
            *last = truncate_ellipsis(last, inner_w.saturating_sub(1).max(4));
        }
    }
    for line in &wrapped {
        if y >= footer_y {
            break;
        }
        draw_str(
            buf,
            inner_x,
            y,
            right.saturating_sub(1),
            line,
            CellStyle::bold(pal.foreground, pal.surface),
        );
        y += 1;
    }

    // --- Options ---
    let opt_area_bottom = footer_y.saturating_sub(reserved_bottom.saturating_sub(1));
    let max_opt_rows = opt_area_bottom.saturating_sub(y) as usize;
    let total_opts = q.options.len();
    let mut opt_start = 0usize;
    if total_opts > max_opt_rows && max_opt_rows > 0 {
        let cur = panel.option_cursor.min(total_opts.saturating_sub(1));
        if cur >= max_opt_rows {
            opt_start = cur + 1 - max_opt_rows;
        }
    }
    for opt_idx in opt_start..total_opts {
        if y >= opt_area_bottom {
            break;
        }
        let opt = &q.options[opt_idx];
        let selected = panel.is_option_selected(&q.question_id, &opt.id);
        let focused_row = pane_has_kbd && !panel.editing_custom && panel.option_cursor == opt_idx;
        let row_bg = if focused_row {
            pal.primary_muted
        } else {
            pal.surface
        };
        let row_rect = Rect::new(card_rect.x + 1, y, card_rect.width.saturating_sub(2), 1);
        fill_rect(buf, row_rect, pal.foreground, row_bg);
        let marker = if q.multi_select {
            if selected {
                "[✓]"
            } else {
                "[ ]"
            }
        } else if selected {
            "●"
        } else {
            "○"
        };
        let num = if opt_idx < 9 {
            format!("{} ", opt_idx + 1)
        } else {
            "  ".to_string()
        };
        let marker_fg = if selected { pal.primary } else { pal.muted };
        let mut ox = draw_str(
            buf,
            inner_x,
            y,
            right.saturating_sub(1),
            &num,
            CellStyle::plain(pal.muted, row_bg),
        );
        ox = draw_str(
            buf,
            ox,
            y,
            right.saturating_sub(1),
            marker,
            CellStyle::bold(marker_fg, row_bg),
        );
        ox = draw_str(
            buf,
            ox,
            y,
            right.saturating_sub(1),
            " ",
            CellStyle::plain(pal.foreground, row_bg),
        );
        let label_budget = right.saturating_sub(ox + 1) as usize;
        let label = if let Some(desc) = opt.description.as_deref() {
            let full = format!("{} · {desc}", opt.label);
            if full.width() <= label_budget {
                full
            } else {
                truncate_ellipsis(&opt.label, label_budget)
            }
        } else {
            truncate_ellipsis(&opt.label, label_budget)
        };
        let label_style = if selected || focused_row {
            CellStyle::bold(pal.foreground, row_bg)
        } else {
            CellStyle::plain(pal.foreground, row_bg)
        };
        draw_str(buf, ox, y, right.saturating_sub(1), &label, label_style);
        app.hits
            .chat_question_option_rects
            .push((row_rect, idx, opt.id.clone()));
        y += 1;
    }

    // --- Custom write-in row ---
    let mut bottom_cursor = footer_y;
    if notice_rows == 1 && bottom_cursor > card_rect.y + 1 {
        bottom_cursor -= 1;
        let (msg, fg) = if !answerable {
            (lang.chat_question_open_tui_hint(), pal.muted)
        } else {
            (panel.status_notice.as_deref().unwrap_or(""), pal.warning)
        };
        let clipped = truncate_ellipsis(msg, inner_w);
        draw_str(
            buf,
            inner_x,
            bottom_cursor,
            right.saturating_sub(1),
            &clipped,
            CellStyle::plain(fg, pal.surface),
        );
    }

    if custom_rows == 1 && bottom_cursor > card_rect.y + 1 {
        bottom_cursor -= 1;
        let cy = bottom_cursor;
        let focused_custom =
            pane_has_kbd && (panel.editing_custom || panel.option_cursor == q.options.len());
        let bg = if panel.editing_custom && pane_has_kbd {
            pal.primary_muted
        } else {
            pal.panel
        };
        let custom_rect = Rect::new(inner_x, cy, card_rect.width.saturating_sub(4), 1);
        fill_rect(buf, custom_rect, pal.foreground, bg);
        let text = panel.current_custom_text();
        let prefix = if focused_custom { "› " } else { "  " };
        let px = draw_str(
            buf,
            inner_x,
            cy,
            custom_rect.x + custom_rect.width,
            prefix,
            CellStyle::bold(accent, bg),
        );
        let field_w = (custom_rect.x + custom_rect.width).saturating_sub(px) as usize;
        if text.is_empty() {
            let ph = if q.custom_needs_choice {
                lang.chat_question_note_placeholder()
            } else {
                lang.chat_question_custom_placeholder()
            };
            let clipped = truncate_ellipsis(ph, field_w);
            draw_str(
                buf,
                px,
                cy,
                custom_rect.x + custom_rect.width,
                &clipped,
                CellStyle::plain(pal.muted, bg),
            );
            if panel.editing_custom && pane_has_kbd {
                app.hits.chat_composer_cursor = Some((px, cy));
            }
        } else {
            // Keep the tail of long write-in text visible beside the IME cursor.
            let mut visible = text;
            while visible.width() > field_w.saturating_sub(1) {
                if let Some(ch) = visible.chars().next() {
                    visible = &visible[ch.len_utf8()..];
                } else {
                    break;
                }
            }
            let cx = draw_str(
                buf,
                px,
                cy,
                custom_rect.x + custom_rect.width,
                visible,
                CellStyle::plain(pal.foreground, bg),
            );
            if panel.editing_custom && pane_has_kbd {
                app.hits.chat_composer_cursor = Some((
                    cx.min((custom_rect.x + custom_rect.width).saturating_sub(1)),
                    cy,
                ));
            }
        }
        app.hits.chat_question_custom_rects.push((custom_rect, idx));
    }

    // --- Footer row ---
    let mut submit_left = right.saturating_sub(1);
    if answerable {
        let total = panel.prompts.len();
        let answered = panel.answered_count();
        let btn_lbl = if panel.submitting {
            format!(" {} ", lang.chat_question_sending())
        } else if total > 1 {
            format!(" ✓ {} ({answered}/{total}) ", lang.chat_question_submit())
        } else {
            format!(" ✓ {} ", lang.chat_question_submit())
        };
        let bw = btn_lbl.width() as u16;
        if card_rect.width > bw + 4 {
            let bx = right.saturating_sub(bw + 1);
            let can_submit = panel.can_submit();
            let (fg, bg) = if can_submit {
                (pal.primary, pal.chat_user_bg)
            } else {
                (pal.muted, pal.panel)
            };
            draw_str(
                buf,
                bx,
                footer_y,
                right.saturating_sub(1),
                &btn_lbl,
                if can_submit {
                    CellStyle::bold(fg, bg)
                } else {
                    CellStyle::plain(fg, bg)
                },
            );
            if can_submit {
                app.hits
                    .chat_question_submit_rects
                    .push((Rect::new(bx, footer_y, bw, 1), idx));
            }
            submit_left = bx.saturating_sub(1);
        }
    }
    if submit_left > inner_x + 4 {
        let hint_w = submit_left.saturating_sub(inner_x) as usize;
        let clipped_hint = truncate_ellipsis(lang.chat_question_keys_hint(), hint_w);
        draw_str(
            buf,
            inner_x,
            footer_y,
            submit_left,
            &clipped_hint,
            CellStyle::plain(pal.muted, pal.surface),
        );
    }
}
