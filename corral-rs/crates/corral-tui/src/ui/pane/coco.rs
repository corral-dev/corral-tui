//! Pure right-pane Coco conversation surface for `corral-tui`.
//!
//! Keeps the left coding sidebar visible (with `SidebarRow::CocoPinned` highlighted)
//! while rendering a distraction-free personal assistant chat surface on the right:
//! - Minimal 1-row top bar: sidebar toggle, `✦ Coco`, optional `· N running` jobs pill,
//!   and right-aligned `Memory` button (no `+ New pane`, no runtime chips).
//! - Centered 92-col conversation transcript with left-aligned rounded assistant
//!   bubbles (avatar/name chip, `chat_assistant_bg` surface, Markdown rendered
//!   inside the bubble) and right-aligned half-block user bubbles, a simulated
//!   scrollbar, and a multi-line composer with `[■ Stop]` while working.
//! - Zero coding chrome: no `◇ Model`, no `[ Chat │ >_ TUI ]`, no tool-activity pills,
//!   no `Your prompts` HUD.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::state::{AppState, BaseFocus, ChatFocus};
use crate::core::theme::Palette;
use crate::infra::data::ConversationMessage;
use crate::ui::{
    draw_line_direct, draw_str, fill_rect, fill_row, truncate_ellipsis, CellStyle, RowSpan,
};

use super::markdown::{render_markdown_into, MarkdownImageCtx, MarkdownStyles};
use super::{chat_column, wrap_composer_lines};

/// Avatar chip (` ✦ `) + one gap column to the left of each assistant bubble.
const COCO_AVATAR_GUTTER: usize = 4;
/// One outline column and two inner padding columns on each side of a bubble.
const COCO_BUBBLE_BORDER_X: usize = 1;
const COCO_BUBBLE_PAD_X: usize = 2;
const COCO_BUBBLE_CHROME_X: usize = COCO_BUBBLE_BORDER_X + COCO_BUBBLE_PAD_X;

fn coco_assistant_gutter(col_w: usize) -> usize {
    if col_w >= 28 {
        COCO_AVATAR_GUTTER
    } else {
        0
    }
}

/// Assistant bubble width cap: 74% of the wide conversation column (78% from
/// the avatar gutter), 82% on narrow columns. Bubbles still hug shorter content.
fn coco_assistant_max_bubble_w(col_w: usize, gutter: usize) -> usize {
    let pct = if col_w > 56 { 74 } else { 82 };
    let cap = (col_w * pct / 100).max(16);
    cap.min(col_w.saturating_sub(gutter))
        .max(1)
        .min(col_w.max(1))
}

fn coco_user_max_bubble_w(col_w: usize) -> usize {
    ((col_w * 3) / 4).max(16).min(col_w.saturating_sub(2))
}

fn coco_spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

fn coco_line_blank(line: &Line<'_>) -> bool {
    line.spans.iter().all(|span| span.content.trim().is_empty())
}

fn coco_push_span(out: &mut Vec<Span<'static>>, text: String, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.style == style {
            last.content.to_mut().push_str(&text);
            return;
        }
    }
    out.push(Span::styled(text, style));
}

/// Clips bubble content spans to `max_w` display columns (wide characters are
/// never split) and pads the remainder with the bubble fill so borders line up.
fn coco_clip_spans(spans: &[Span<'static>], max_w: usize, fill: Style) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= max_w {
            break;
        }
        let remain = max_w - used;
        let mut text = String::new();
        let mut w = 0usize;
        let mut overflow = false;
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cw == 0 {
                text.push(ch);
                continue;
            }
            if w + cw > remain {
                overflow = true;
                break;
            }
            text.push(ch);
            w += cw;
        }
        if !text.is_empty() {
            let mut style = span.style;
            if style.bg.is_none() {
                style.bg = fill.bg;
            }
            coco_push_span(&mut out, text, style);
            used += w;
        }
        if overflow {
            break;
        }
    }
    if used < max_w {
        coco_push_span(&mut out, " ".repeat(max_w - used), fill);
    }
    out
}

/// One restrained sender line above the first assistant bubble of a group:
/// a soft-mint ` ✦ ` avatar chip followed by the name `Coco`, aligned with the
/// bubble's left border.
fn append_coco_assistant_header(lines: &mut Vec<Line<'static>>, col_w: usize, pal: &Palette) {
    let chip = Style::default()
        .fg(pal.primary)
        .bg(pal.primary_muted)
        .add_modifier(Modifier::BOLD);
    let name = Style::default()
        .fg(pal.muted)
        .bg(pal.background)
        .add_modifier(Modifier::BOLD);
    let spans = vec![
        Span::styled(" \u{2726} ".to_string(), chip),
        Span::raw(" ".to_string()),
        Span::styled("Coco".to_string(), name),
    ];
    let page = Style::default().fg(pal.foreground).bg(pal.background);
    lines.push(Line::from(coco_clip_spans(&spans, col_w.max(1), page)));
}

/// Right-aligned user bubble: Corral TUI's half-block (`▄`/`▀`) padded card,
/// unchanged so the Coco surface keeps the established user-message look.
fn append_coco_user_bubble(
    raw_text: &str,
    lines: &mut Vec<Line<'static>>,
    col_w: usize,
    pal: &Palette,
) {
    let max_bubble_w = coco_user_max_bubble_w(col_w);
    let text_w = max_bubble_w.saturating_sub(4).max(8);
    let wrapped = crate::ui::wrap_text(raw_text, text_w);
    let inner = wrapped
        .iter()
        .map(|l| l.width())
        .max()
        .unwrap_or(0)
        .clamp(4, text_w);
    let bw = inner + 4;
    let pad_left = if col_w <= 56 {
        col_w.saturating_sub(bw).min(2)
    } else {
        col_w.saturating_sub(bw)
    };
    let bubble_bg = pal.chat_user_bg;
    let bubble_fg = pal.chat_user_fg;
    let bubble_style = Style::default().fg(bubble_fg).bg(bubble_bg);
    let cap_style = Style::default().fg(bubble_bg).bg(pal.background);

    let mut top_spans = Vec::new();
    if pad_left > 0 {
        top_spans.push(Span::styled(
            " ".repeat(pad_left),
            Style::default().bg(pal.background),
        ));
    }
    top_spans.push(Span::styled("▄".repeat(bw), cap_style));
    lines.push(Line::from(top_spans));

    for wl in wrapped {
        let lw = wl.width();
        let rpad = inner.saturating_sub(lw);
        let mut sp = Vec::new();
        if pad_left > 0 {
            sp.push(Span::styled(
                " ".repeat(pad_left),
                Style::default().bg(pal.background),
            ));
        }
        sp.push(Span::styled("  ".to_string(), bubble_style));
        sp.push(Span::styled(wl, bubble_style));
        if rpad > 0 {
            sp.push(Span::styled(" ".repeat(rpad), bubble_style));
        }
        sp.push(Span::styled("  ".to_string(), bubble_style));
        lines.push(Line::from(sp));
    }

    let mut bot_spans = Vec::new();
    if pad_left > 0 {
        bot_spans.push(Span::styled(
            " ".repeat(pad_left),
            Style::default().bg(pal.background),
        ));
    }
    bot_spans.push(Span::styled("▀".repeat(bw), cap_style));
    lines.push(Line::from(bot_spans));
}

/// Left-aligned rounded assistant bubble. Markdown is rendered first into a
/// scratch buffer at `inner_max_w`, then wrapped row-by-row inside the outline
/// with `chat_assistant_bg` fills so code blocks, tables, inline-code chips,
/// lists, quotes and long URLs all stay inside the bubble.
#[allow(clippy::too_many_arguments)]
fn append_coco_assistant_bubble(
    body: &str,
    col_w: usize,
    pal: &Palette,
    force_full_width: bool,
    is_last_in_group: bool,
    mut img_ctx: Option<&mut MarkdownImageCtx<'_>>,
    lines: &mut Vec<Line<'static>>,
) {
    let gutter = coco_assistant_gutter(col_w);
    let max_bubble_w = coco_assistant_max_bubble_w(col_w, gutter);
    let inner_max_w = max_bubble_w.saturating_sub(2 * COCO_BUBBLE_CHROME_X).max(1);
    let bubble_bg = pal.chat_assistant_bg;
    let border_style = Style::default().fg(pal.chat_assistant_border).bg(bubble_bg);
    let fill_style = Style::default().fg(pal.foreground).bg(bubble_bg);
    let muted_style = Style::default().fg(pal.muted).bg(bubble_bg);

    let mut content: Vec<Line<'static>> = Vec::new();
    let mut inner_blocks: Vec<crate::app::state::ChatImageBlock> = Vec::new();
    if let Some(parent) = img_ctx.as_deref_mut() {
        let mut inner_ctx = MarkdownImageCtx {
            session_key: parent.session_key,
            session_cwd: parent.session_cwd,
            cache: &mut *parent.cache,
            blocks: &mut inner_blocks,
            allow_enqueue: parent.allow_enqueue,
            lang: parent.lang,
        };
        render_markdown_into(
            body,
            0,
            inner_max_w,
            MarkdownStyles {
                fg: fill_style,
                muted: muted_style,
                pal,
            },
            &mut content,
            Some(&mut inner_ctx),
        );
    } else {
        render_markdown_into(
            body,
            0,
            inner_max_w,
            MarkdownStyles {
                fg: fill_style,
                muted: muted_style,
                pal,
            },
            &mut content,
            None,
        );
    }

    while content.last().is_some_and(coco_line_blank) {
        content.pop();
    }
    let mut leading_trim = 0usize;
    while leading_trim < content.len() && coco_line_blank(&content[leading_trim]) {
        leading_trim += 1;
    }
    if leading_trim > 0 {
        content.drain(0..leading_trim);
    }
    if content.is_empty() {
        return;
    }

    // Restyle every span for the bubble surface: unstyled text inherits the
    // bubble fill, inline-code/chip fills keep a recessed `chat_code_bg` wash,
    // and code-block/image pixel backgrounds stay untouched.
    for line in &mut content {
        for span in &mut line.spans {
            span.style.bg = Some(match span.style.bg {
                None => pal.chat_assistant_bg,
                Some(bg) if bg == pal.surface => pal.chat_code_bg,
                Some(bg) if bg == pal.background => pal.chat_assistant_bg,
                Some(bg) => bg,
            });
        }
    }

    // Tiny panes cannot fit an outline + padding: fall back to filled rows.
    if col_w < 2 * COCO_BUBBLE_BORDER_X + 2 * COCO_BUBBLE_PAD_X + 2 {
        for line in &content {
            let spans = coco_clip_spans(&line.spans, col_w.max(1), fill_style);
            lines.push(Line::from(spans));
        }
        return;
    }

    let content_max_w = content
        .iter()
        .map(|line| coco_spans_width(&line.spans))
        .max()
        .unwrap_or(0);
    let desired_inner = if force_full_width {
        inner_max_w
    } else {
        content_max_w.clamp(1, inner_max_w)
    };
    let pad_x = if col_w >= desired_inner + 2 * COCO_BUBBLE_BORDER_X + 2 * COCO_BUBBLE_PAD_X {
        COCO_BUBBLE_PAD_X
    } else {
        0
    };
    let bubble_w = (desired_inner + 2 * COCO_BUBBLE_BORDER_X + 2 * pad_x).min(col_w);
    let inner_w = bubble_w
        .saturating_sub(2 * COCO_BUBBLE_BORDER_X + 2 * pad_x)
        .max(1);
    let bubble_left = gutter.min(col_w.saturating_sub(bubble_w));
    let lead = " ".repeat(bubble_left);
    let horizontal = "─".repeat(bubble_w.saturating_sub(2));
    let pad_span = |style: Style| Span::styled(" ".repeat(pad_x), style);

    lines.push(Line::from(vec![
        Span::raw(lead.clone()),
        Span::styled(format!("╭{horizontal}╮"), border_style),
    ]));
    let content_start = lines.len();
    for line in &content {
        let mut spans: Vec<Span<'static>> =
            vec![Span::raw(lead.clone()), Span::styled("│", border_style)];
        if pad_x > 0 {
            spans.push(pad_span(fill_style));
        }
        spans.extend(coco_clip_spans(&line.spans, inner_w, fill_style));
        if pad_x > 0 {
            spans.push(pad_span(fill_style));
        }
        spans.push(Span::styled("│", border_style));
        lines.push(Line::from(spans));
    }

    let col_shift = bubble_left + COCO_BUBBLE_BORDER_X + pad_x;
    if let Some(parent) = img_ctx {
        for mut block in inner_blocks {
            block.line_start = block.line_start.saturating_sub(leading_trim) + content_start;
            block.line_end = block.line_end.saturating_sub(leading_trim) + content_start;
            block.caption_line = block.caption_line.saturating_sub(leading_trim) + content_start;
            if let Some((s, e)) = block.system_open_col_range {
                block.system_open_col_range = Some((s + col_shift, e + col_shift));
            }
            parent.blocks.push(block);
        }
    }

    let mut bottom_spans: Vec<Span<'static>> = Vec::new();
    if is_last_in_group && bubble_left > 0 {
        // Small tail hanging from the bottom-left corner toward the avatar.
        let tail_style = Style::default()
            .fg(pal.chat_assistant_bg)
            .bg(pal.background);
        bottom_spans.push(Span::raw(" ".repeat(bubble_left - 1)));
        bottom_spans.push(Span::styled("▝", tail_style));
    } else {
        bottom_spans.push(Span::raw(lead.clone()));
    }
    bottom_spans.push(Span::styled(format!("╰{horizontal}╯"), border_style));
    lines.push(Line::from(bottom_spans));
}

/// Rendered transcript item (already stripped/normalized; empty turns skipped).
enum CocoRenderItem {
    User(String),
    Assistant(String),
}

fn coco_render_items(msgs: &[ConversationMessage]) -> Vec<CocoRenderItem> {
    let mut items = Vec::with_capacity(msgs.len());
    for m in msgs {
        if m.role == "user" {
            items.push(CocoRenderItem::User(m.text.clone()));
        } else {
            let normalized = corral_core::chat_projection::normalize_chat_line_endings(&m.text);
            let body = normalized.trim();
            if !body.is_empty() {
                items.push(CocoRenderItem::Assistant(body.to_string()));
            }
        }
    }
    items
}

pub fn render_coco_surface(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let pal = app.palette;
    let lang = app.lang;
    if area.height < 3 || area.width == 0 {
        fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
        return;
    }

    let top_rect = Rect::new(area.x, area.y, area.width, 1);
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
    let right_edge = area.x.saturating_add(area.width);

    // 1. Minimal 1-row header bar
    let buf = frame.buffer_mut();
    fill_row(
        buf,
        top_rect.x,
        top_rect.y,
        top_rect.width,
        pal.foreground,
        pal.footer_bg,
    );
    let actually_shown = app.sidebar_visible && app.hits.sidebar_rect.width > 0;
    let toggle = if actually_shown { " ◀ " } else { " ▶ " };
    app.hits.sidebar_toggle_rect = Rect::new(top_rect.x, top_rect.y, 3, 1);
    let mut cx = draw_str(
        buf,
        top_rect.x,
        top_rect.y,
        right_edge,
        toggle,
        CellStyle::plain(
            if actually_shown {
                pal.soft
            } else {
                pal.primary
            },
            pal.footer_bg,
        ),
    );
    cx = draw_str(
        buf,
        cx,
        top_rect.y,
        right_edge,
        "✦ ",
        CellStyle::bold(pal.primary, pal.footer_bg),
    );
    cx = draw_str(
        buf,
        cx,
        top_rect.y,
        right_edge,
        "Coco",
        CellStyle::bold(pal.foreground, pal.footer_bg),
    );

    let jobs_count = app.coco.summary.active_jobs_count;
    if jobs_count > 0 {
        let j_label = if lang.is_zh() {
            format!(" · {jobs_count} 运行中 ")
        } else {
            format!(" · {jobs_count} running ")
        };
        let jw = j_label.width() as u16;
        if cx.saturating_add(jw + 12) < right_edge {
            let jx = cx.saturating_add(1);
            draw_str(
                buf,
                jx,
                top_rect.y,
                right_edge,
                &j_label,
                CellStyle::plain(pal.primary, pal.surface),
            );
            app.hits.coco_jobs_btn_rect = Rect::new(jx, top_rect.y, jw, 1);
        }
    }

    let mem_label = if lang.is_zh() { " 记忆 " } else { " Memory " };
    let mem_w = mem_label.width() as u16;
    let mem_x = right_edge.saturating_sub(mem_w + 1);
    draw_str(
        buf,
        mem_x,
        top_rect.y,
        right_edge,
        mem_label,
        CellStyle::plain(pal.soft, pal.surface),
    );
    app.hits.coco_memory_btn_rect = Rect::new(mem_x, top_rect.y, mem_w, 1);

    // 2. Body canvas
    fill_rect(frame.buffer_mut(), body, pal.foreground, pal.background);
    let (col_off, col_w) = chat_column(body.width as usize);
    let col_x = body.x.saturating_add(col_off as u16);

    // Reserve composer height (1..=5 text lines + 2 border lines + 1 bottom pad)
    let is_working = app.coco.summary.working;
    let stop_label = if lang.is_zh() {
        " ■ 停止 "
    } else {
        " ■ Stop "
    };
    let stop_w = if is_working { stop_label.width() } else { 0 };
    let inner_w = col_w.saturating_sub(4).max(8);
    let (draft_display, cursor_byte, prefix_len) = app.coco.draft.display_with_prefix_len();
    let (wrapped_lines, _row_hits, cursor_row, cursor_col) =
        wrap_composer_lines(&draft_display, cursor_byte, inner_w, prefix_len);
    let text_h = wrapped_lines.len().clamp(1, 5) as u16;
    let composer_h = (text_h + 2).min(body.height.saturating_sub(2).max(3));
    let composer_y = body
        .y
        .saturating_add(body.height.saturating_sub(composer_h + 1));
    let status_h = u16::from(is_working || app.coco.error.is_some());
    let top_pad = u16::from(body.height >= 8);
    let transcript_y = body.y.saturating_add(top_pad);
    let transcript_h = composer_y
        .saturating_sub(transcript_y)
        .saturating_sub(status_h + u16::from(status_h > 0));

    // 3. Build transcript lines: left-aligned rounded assistant bubbles with a
    // restrained ` ✦ Coco` sender line, right-aligned half-block user bubbles.
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut coco_img_blocks: Vec<crate::app::state::ChatImageBlock> = Vec::new();
    let coco_cwd = corral_core::paths::home_dir().display().to_string();
    let mut msgs: Vec<ConversationMessage> = app.coco.messages.clone();
    if let Some(ref pending) = app.coco.pending_user_text {
        let already = msgs
            .last()
            .is_some_and(|m| m.role == "user" && m.text.trim() == pending.trim());
        if !already {
            msgs.push(ConversationMessage::text_only(
                "user",
                pending.clone(),
                None,
            ));
        }
    }

    let items = coco_render_items(&msgs);
    for (idx, item) in items.iter().enumerate() {
        let prev_is_user = match idx.checked_sub(1).map(|p| &items[p]) {
            Some(CocoRenderItem::User(_)) => Some(true),
            Some(CocoRenderItem::Assistant(_)) => Some(false),
            None => None,
        };
        let is_user = matches!(item, CocoRenderItem::User(_));
        if let Some(prev) = prev_is_user {
            // Consecutive bubbles of one speaker stack tightly: user halves keep
            // their merged half-block caps and assistant bubbles their outline
            // seam; speaker changes keep one blank row.
            if prev != is_user {
                lines.push(Line::default());
            }
        }
        match item {
            CocoRenderItem::User(text) => {
                append_coco_user_bubble(text, &mut lines, col_w, &pal);
            }
            CocoRenderItem::Assistant(body) => {
                let is_first_in_group = prev_is_user != Some(false);
                let is_last_in_group =
                    !matches!(items.get(idx + 1), Some(CocoRenderItem::Assistant(_)));
                let is_trailing_working =
                    is_last_in_group && idx + 1 == items.len() && app.coco.summary.working;
                if is_first_in_group {
                    append_coco_assistant_header(&mut lines, col_w, &pal);
                }
                let mut local_ctx = MarkdownImageCtx {
                    session_key: "coco",
                    session_cwd: &coco_cwd,
                    cache: &mut app.chat_images,
                    blocks: &mut coco_img_blocks,
                    allow_enqueue: !app.dragging_resizer,
                    lang,
                };
                append_coco_assistant_bubble(
                    body,
                    col_w,
                    &pal,
                    is_trailing_working,
                    is_last_in_group,
                    Some(&mut local_ctx),
                    &mut lines,
                );
            }
        }
    }

    // 4. Draw transcript or calm empty state
    let buf = frame.buffer_mut();
    let total = lines.len();
    let view_h = transcript_h as usize;
    let max_scroll = total.saturating_sub(view_h);
    app.coco.max_scroll = max_scroll;
    if app.coco.stick_bottom || app.coco.scroll_offset > max_scroll {
        app.coco.scroll_offset = max_scroll;
    }
    let offset = app.coco.scroll_offset;

    if msgs.is_empty() && transcript_h >= 3 {
        let mid_y = transcript_y
            .saturating_add(transcript_h / 2)
            .saturating_sub(1);
        let headline = "✦ Coco";
        let sub = if lang.is_zh() {
            "直接说需求，我来快回或派后台任务。"
        } else {
            "Ask anything — I reply fast or dispatch background jobs."
        };
        let hx = col_x.saturating_add((col_w.saturating_sub(headline.width()) / 2) as u16);
        draw_str(
            buf,
            hx,
            mid_y,
            right_edge,
            headline,
            CellStyle::bold(pal.primary, pal.background),
        );
        let sub_clip = truncate_ellipsis(sub, col_w.saturating_sub(2));
        let sx = col_x.saturating_add((col_w.saturating_sub(sub_clip.width()) / 2) as u16);
        draw_str(
            buf,
            sx,
            mid_y + 1,
            right_edge,
            &sub_clip,
            CellStyle::plain(pal.muted, pal.background),
        );
    } else {
        for row_i in 0..view_h {
            let line_idx = offset + row_i;
            if line_idx >= total {
                break;
            }
            let y = transcript_y.saturating_add(row_i as u16);
            let span = RowSpan::new(col_x, y, col_x.saturating_add(col_w as u16).min(right_edge));
            draw_line_direct(
                buf,
                span,
                &lines[line_idx],
                pal.foreground,
                pal.background,
                None,
                pal.selection_bg,
            );
        }
        let vis_end = offset + view_h;
        for b in &coco_img_blocks {
            let b_end = b.caption_line.max(b.line_end);
            if b_end < offset || b.line_start >= vis_end {
                continue;
            }
            let vis_s = b.line_start.max(offset);
            let vis_e = b_end.min(vis_end.saturating_sub(1));
            let y = transcript_y.saturating_add((vis_s - offset) as u16);
            let h = (vis_e.saturating_sub(vis_s) + 1) as u16;
            app.hits.chat_image_rects.push((
                Rect::new(
                    col_x,
                    y,
                    (col_w as u16).min(right_edge.saturating_sub(col_x)),
                    h,
                ),
                b.target.clone(),
            ));
            if b.caption_line >= offset && b.caption_line < vis_end {
                if let (Some((s, e)), Some(ref path)) =
                    (b.system_open_col_range, &b.target.open_path)
                {
                    let chip_x = col_x.saturating_add(s as u16);
                    let chip_end = col_x.saturating_add(e as u16).min(right_edge);
                    if chip_end > chip_x {
                        let cap_y = transcript_y.saturating_add((b.caption_line - offset) as u16);
                        app.hits
                            .chat_image_open_rects
                            .push((Rect::new(chip_x, cap_y, chip_end - chip_x, 1), path.clone()));
                    }
                }
            }
        }
    }

    // Optional scrollbar immediately after `col_x + col_w`
    if max_scroll > 0 && view_h > 0 && col_x.saturating_add(col_w as u16) < right_edge {
        let sb_x = col_x.saturating_add(col_w as u16);
        let sb_rect = Rect::new(sb_x, transcript_y, 1, transcript_h);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(Style::default().fg(pal.divider).bg(pal.background))
            .thumb_style(Style::default().fg(pal.muted).bg(pal.background));
        let mut sb_state = ScrollbarState::new(max_scroll + 1)
            .position(offset)
            .viewport_content_length(view_h);
        scrollbar.render(sb_rect, buf, &mut sb_state);
    }

    // 5. Working / error line directly above composer
    if status_h > 0 {
        let sy = composer_y.saturating_sub(1);
        if let Some(ref err) = app.coco.error {
            let clipped = truncate_ellipsis(err, col_w.saturating_sub(2));
            draw_str(
                buf,
                col_x,
                sy,
                right_edge,
                &clipped,
                CellStyle::plain(pal.error, pal.background),
            );
        } else if is_working {
            let label = if lang.is_zh() {
                "◊ 正在回复…"
            } else {
                "◊ Working…"
            };
            draw_str(
                buf,
                col_x,
                sy,
                right_edge,
                label,
                CellStyle::plain(pal.primary, pal.background),
            );
        }
    }

    // 6. Composer box
    let composer_rect = Rect::new(col_x, composer_y, col_w as u16, composer_h);
    app.hits.coco_composer_rect = composer_rect;
    let is_focused = app.modals.is_empty()
        && app.base_focus == BaseFocus::Coco
        && app.coco.chat_focus == ChatFocus::Composer;
    let border_fg = if is_focused { pal.primary } else { pal.muted };
    let inner_bg = pal.surface;
    fill_rect(buf, composer_rect, pal.foreground, inner_bg);
    let cx1 = composer_rect.x + composer_rect.width.saturating_sub(1);
    let cy1 = composer_rect.y + composer_rect.height.saturating_sub(1);
    let bs = CellStyle::plain(border_fg, inner_bg);
    draw_str(buf, composer_rect.x, composer_rect.y, right_edge, "╭", bs);
    draw_str(buf, cx1, composer_rect.y, right_edge, "╮", bs);
    draw_str(buf, composer_rect.x, cy1, right_edge, "╰", bs);
    draw_str(buf, cx1, cy1, right_edge, "╯", bs);
    for x in (composer_rect.x + 1)..cx1 {
        draw_str(buf, x, composer_rect.y, right_edge, "─", bs);
        draw_str(buf, x, cy1, right_edge, "─", bs);
    }
    for y in (composer_rect.y + 1)..cy1 {
        draw_str(buf, composer_rect.x, y, right_edge, "│", bs);
        draw_str(buf, cx1, y, right_edge, "│", bs);
    }

    let vis_h = composer_h.saturating_sub(2) as usize;
    let scroll_top = if cursor_row >= vis_h {
        cursor_row + 1 - vis_h
    } else {
        0
    };
    let field_x = composer_rect.x.saturating_add(2);
    let field_w = inner_w;
    app.hits.coco_composer_hits.clear();
    if draft_display.is_empty() {
        let ph = if lang.is_zh() {
            "和 Coco 说点什么… (Enter 发送)"
        } else {
            "Message Coco… (Enter to send)"
        };
        let ph_clip = truncate_ellipsis(ph, field_w.saturating_sub(stop_w + 1));
        draw_str(
            buf,
            field_x,
            composer_rect.y + 1,
            cx1,
            &ph_clip,
            CellStyle::plain(pal.dim, inner_bg),
        );
    } else {
        for r in 0..vis_h {
            let li = scroll_top + r;
            if li >= wrapped_lines.len() {
                break;
            }
            let y = composer_rect.y + 1 + r as u16;
            let row_txt = &wrapped_lines[li];
            let max_draw_x = if is_working && r + 1 == vis_h {
                cx1.saturating_sub(stop_w as u16 + 1)
            } else {
                cx1
            };
            draw_str(
                buf,
                field_x,
                y,
                max_draw_x,
                row_txt,
                CellStyle::plain(pal.foreground, inner_bg),
            );
        }
    }

    if is_working && field_w > stop_w + 4 {
        let sy = composer_rect.y + composer_rect.height.saturating_sub(2);
        let sx = cx1.saturating_sub(stop_w as u16 + 1);
        draw_str(
            buf,
            sx,
            sy,
            cx1,
            stop_label,
            CellStyle::bold(pal.foreground, pal.primary_muted),
        );
        app.hits.coco_stop_rect = Rect::new(sx, sy, stop_w as u16, 1);
    }

    if is_focused {
        let vis_row = cursor_row
            .saturating_sub(scroll_top)
            .min(vis_h.saturating_sub(1));
        let cur_x = field_x.saturating_add(cursor_col.min(field_w.saturating_sub(1)) as u16);
        let cur_y = composer_rect.y + 1 + vis_row as u16;
        app.hits.coco_composer_cursor = Some((cur_x.min(cx1.saturating_sub(1)), cur_y));
    }
}
