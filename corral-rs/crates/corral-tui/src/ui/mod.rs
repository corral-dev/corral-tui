//! Modular Ratatui rendering layer for `corral-tui-rs`.
//!
//! Hot-path chrome, sidebar, and static preview render directly into Ratatui's
//! cell `Buffer` with zero Cassowary `Layout::split` solver overhead, zero
//! redundant full-screen overdraw, and zero per-frame `Paragraph`/`Graphemes`
//! allocations.

pub mod chat_empty_art;
pub mod chrome;
pub mod modals;
pub mod pane;
pub mod quotas_modal;
pub mod sidebar;

use crate::app::state::{AppState, BaseFocus, HitRegions};
use core::num::NonZeroU16;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const CELL_WIDTH_1: CellDiffOption = CellDiffOption::ForcedWidth(NonZeroU16::new(1).unwrap());
pub const CELL_WIDTH_2: CellDiffOption = CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap());

pub fn render(frame: &mut Frame, app: &mut AppState) -> Option<(u16, u16)> {
    let area = frame.area();
    let pal = app.palette;

    if area.height < 4 || area.width < 20 {
        fill_rect(frame.buffer_mut(), area, pal.foreground, pal.background);
        return None;
    }

    let main_area = Rect::new(area.x, area.y, area.width, area.height - 1);
    let footer_area = Rect::new(area.x, area.y + area.height - 1, area.width, 1);

    app.hits = HitRegions::default();

    let mut drag_preview_x: Option<(u16, u16)> = None;
    let right_area = if app.sidebar_visible && main_area.width > 50 {
        let max_sb_w = main_area.width.saturating_sub(24);
        // While dragging the resizer, keep the underlying sidebar + panes anchored at
        // `drag_start_width` and overlay a 1-column ghost preview rail at `sidebar_width`.
        // This cuts per-frame terminal diff from ~10,000 shifted cells (~32 KB ANSI) down
        // to ~128 cells (~1 KB ANSI), eliminating terminal-emulator (iTerm2/tmux) drag lag.
        let sb_w = if app.dragging_resizer {
            app.drag_start_width.min(max_sb_w)
        } else {
            app.sidebar_width.min(max_sb_w)
        };
        let target_sb_w = app.sidebar_width.min(max_sb_w);
        if app.dragging_resizer {
            drag_preview_x = Some((main_area.x + target_sb_w, target_sb_w));
        }
        let sb_rect = Rect::new(main_area.x, main_area.y, sb_w, main_area.height);
        let resizer_rect = Rect::new(main_area.x + sb_w, main_area.y, 1, main_area.height);
        let right_w = main_area.width.saturating_sub(sb_w + 1);
        let right_rect = Rect::new(
            main_area.x + sb_w + 1,
            main_area.y,
            right_w,
            main_area.height,
        );

        app.hits.sidebar_rect = sb_rect;
        app.hits.resizer_rect = resizer_rect;
        sidebar::render_sidebar(frame, sb_rect, app);

        // Interactive sidebar resizer rail drawn directly into buffer (zero Vec<Line> alloc)
        let (rail_sym, rail_fg, rail_bg, rail_mod) = if app.dragging_resizer && target_sb_w == sb_w
        {
            ("┃", pal.match_fg, pal.selection_bg, Modifier::BOLD)
        } else if app.hovering_resizer && !app.dragging_resizer {
            ("┃", pal.primary, pal.selection_bg, Modifier::BOLD)
        } else {
            ("│", pal.divider, pal.background, Modifier::empty())
        };
        draw_vertical_rail(
            frame.buffer_mut(),
            resizer_rect,
            rail_sym,
            rail_fg,
            rail_bg,
            rail_mod,
        );
        right_rect
    } else {
        main_area
    };

    pane::render_right_area(frame, right_area, app);
    chrome::render_footer(frame, footer_area, app);
    pane::render_update_toast(frame, main_area, app);
    pane::render_notification_toasts(frame, main_area, app);

    // Ghost preview rail overlay while dragging the sidebar resizer
    if let Some((px, target_w)) = drag_preview_x {
        let preview_rect = Rect::new(px, main_area.y, 1, main_area.height);
        let buf = frame.buffer_mut();
        // Clean up any split double-width CJK glyphs straddling the preview rail column
        if px > main_area.x {
            let buf_w = buf.area.width as usize;
            let x_off = (px - buf.area.x) as usize;
            let y_off = (main_area.y - buf.area.y) as usize;
            for dy in 0..main_area.height as usize {
                let idx = (y_off + dy) * buf_w + x_off;
                if buf.content[idx].symbol().is_empty() {
                    let prev = &mut buf.content[idx - 1];
                    prev.set_symbol(" ");
                    prev.diff_option = CELL_WIDTH_1;
                }
                if x_off + 1 < buf_w && buf.content[idx + 1].symbol().is_empty() {
                    let next = &mut buf.content[idx + 1];
                    next.set_symbol(" ");
                    next.diff_option = CELL_WIDTH_1;
                }
            }
        }
        draw_vertical_rail(
            buf,
            preview_rect,
            "┃",
            pal.match_fg,
            pal.selection_bg,
            Modifier::BOLD,
        );
        // Compact width badge next to the top of the preview rail
        let badge = format!(" {target_w} ");
        let bw = badge.len() as u16;
        let max_x = main_area.x.saturating_add(main_area.width);
        let bx = if px.saturating_add(1).saturating_add(bw) <= max_x {
            px + 1
        } else {
            px.saturating_sub(bw)
        };
        draw_str(
            buf,
            bx,
            main_area.y,
            max_x,
            &badge,
            CellStyle::bold(pal.match_fg, pal.primary_muted),
        );
    }

    if let Some(top) = app.top_modal().cloned() {
        modals::render_modal(frame, area, app, &top);
    }

    // Hardware cursor & CJK IME anchor placement
    let mut hidden_ime_cursor = None;
    if app.update_panel_visible {
        return None;
    }
    if app.top_modal().is_some() {
        if let Some((cx, cy)) = app.hits.modal_cursor {
            frame.set_cursor_position((cx, cy));
        }
    } else {
        match app.base_focus {
            BaseFocus::FilterInput => {
                let r = app.hits.filter_input_rect;
                let cx = (r.x + 4 + app.filter_query.width() as u16)
                    .min(r.x + r.width.saturating_sub(1));
                frame.set_cursor_position((cx, r.y));
            }
            BaseFocus::Pane(idx) => {
                if let (Some(p), Some(rect)) = (app.panes.get(idx), app.hits.pane_rects.get(idx)) {
                    if p.is_terminal_view() && p.history_offset == 0 {
                        let (vx, vy) = resolve_pane_cursor(&p.vt, cfg!(windows));
                        let cx = (rect.x + vx).min(rect.x + rect.width.saturating_sub(1));
                        let cy = (rect.y + vy).min(rect.y + rect.height.saturating_sub(1));
                        if p.vt.cursor_visible() {
                            frame.set_cursor_position((cx, cy));
                        } else {
                            // Anchor hidden hardware cursor for macOS CJK IME candidate window
                            hidden_ime_cursor = Some((cx, cy));
                        }
                    } else if p.is_chat_view() {
                        if let Some((cx, cy)) = app.hits.chat_composer_cursor {
                            frame.set_cursor_position((cx, cy));
                        }
                    }
                }
            }
            BaseFocus::Coco => {
                if let Some((cx, cy)) = app.hits.coco_composer_cursor {
                    frame.set_cursor_position((cx, cy));
                }
            }
            BaseFocus::Sidebar => {}
        }
    }
    hidden_ime_cursor
}

/// Resolves the live pane's IME/hardware cursor coordinate. On Windows (`psmux` + ConPTY),
/// fullscreen TUI agents hide the hardware cursor and draw a single-grapheme reverse-video
/// software cursor while ConPTY leaves `#{cursor_x}` parked at the far-right edge of the pane;
/// preferring the software cursor anchors Windows IME preedit and candidate windows at the caret.
fn resolve_pane_cursor(vt: &crate::core::vt::VtScreen, prefer_software_cursor: bool) -> (u16, u16) {
    if prefer_software_cursor {
        if let Some(pos) = vt.find_software_cursor() {
            return pos;
        }
    }
    vt.cursor()
}

/// Fills a rectangle directly with spaces (`symbol: None`) and solid fg/bg.
#[inline]
pub fn fill_rect(buf: &mut Buffer, rect: Rect, fg: Color, bg: Color) {
    let ba = buf.area;
    let x0 = rect.x.max(ba.x);
    let y0 = rect.y.max(ba.y);
    let x1 = rect
        .x
        .saturating_add(rect.width)
        .min(ba.x.saturating_add(ba.width));
    let y1 = rect
        .y
        .saturating_add(rect.height)
        .min(ba.y.saturating_add(ba.height));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let bw = ba.width as usize;
    let x_off = (x0 - ba.x) as usize;
    let span = (x1 - x0) as usize;
    for y in y0..y1 {
        let row_start = (y - ba.y) as usize * bw + x_off;
        for cell in &mut buf.content[row_start..row_start + span] {
            if cell.symbol() != " " {
                cell.reset();
            }
            cell.fg = fg;
            cell.bg = bg;
            cell.modifier = Modifier::empty();
            cell.diff_option = CELL_WIDTH_1;
        }
    }
}

/// Fills a single horizontal span `(x..x+width, y)` with spaces and solid style.
#[inline]
pub fn fill_row(buf: &mut Buffer, x: u16, y: u16, width: u16, fg: Color, bg: Color) {
    let ba = buf.area;
    if width == 0 || y < ba.y || y >= ba.y.saturating_add(ba.height) {
        return;
    }
    let x0 = x.max(ba.x);
    let x1 = x.saturating_add(width).min(ba.x.saturating_add(ba.width));
    if x0 >= x1 {
        return;
    }
    let row_start = (y - ba.y) as usize * ba.width as usize + (x0 - ba.x) as usize;
    let span = (x1 - x0) as usize;
    for cell in &mut buf.content[row_start..row_start + span] {
        if cell.symbol() != " " {
            cell.reset();
        }
        cell.fg = fg;
        cell.bg = bg;
        cell.modifier = Modifier::empty();
        cell.diff_option = CELL_WIDTH_1;
    }
}

/// Draws a 1-column vertical divider rail directly into `buf`.
#[inline]
pub fn draw_vertical_rail(
    buf: &mut Buffer,
    rect: Rect,
    sym: &str,
    fg: Color,
    bg: Color,
    mods: Modifier,
) {
    let ba = buf.area;
    if rect.width == 0 || rect.x < ba.x || rect.x >= ba.x.saturating_add(ba.width) {
        return;
    }
    let y0 = rect.y.max(ba.y);
    let y1 = rect
        .y
        .saturating_add(rect.height)
        .min(ba.y.saturating_add(ba.height));
    let bw = ba.width as usize;
    let x_off = (rect.x - ba.x) as usize;
    for y in y0..y1 {
        let cell = &mut buf.content[(y - ba.y) as usize * bw + x_off];
        cell.set_symbol(sym);
        cell.fg = fg;
        cell.bg = bg;
        cell.modifier = mods;
        cell.diff_option = CELL_WIDTH_1;
    }
}

/// Compact style triplet passed to direct-to-`Buffer` text helpers.
#[derive(Clone, Copy, Debug)]
pub struct CellStyle {
    pub fg: Color,
    pub bg: Color,
    pub mods: Modifier,
}

impl CellStyle {
    #[inline]
    pub const fn new(fg: Color, bg: Color, mods: Modifier) -> Self {
        Self { fg, bg, mods }
    }

    #[inline]
    pub const fn plain(fg: Color, bg: Color) -> Self {
        Self {
            fg,
            bg,
            mods: Modifier::empty(),
        }
    }

    #[inline]
    pub const fn bold(fg: Color, bg: Color) -> Self {
        Self {
            fg,
            bg,
            mods: Modifier::BOLD,
        }
    }
}

/// Horizontal span on a single terminal row (`x..max_x` at row `y`).
#[derive(Clone, Copy, Debug)]
pub struct RowSpan {
    pub x: u16,
    pub y: u16,
    pub max_x: u16,
}

impl RowSpan {
    #[inline]
    pub const fn new(x: u16, y: u16, max_x: u16) -> Self {
        Self { x, y, max_x }
    }
}

/// Draws `count` copies of a single 1-cell-wide symbol directly into `buf` at `(x, y)`.
#[inline]
pub fn draw_repeat_sym(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    count: u16,
    sym: &str,
    style: CellStyle,
) -> u16 {
    let ba = buf.area;
    let end_x = x
        .saturating_add(count)
        .min(max_x)
        .min(ba.x.saturating_add(ba.width));
    if y < ba.y || y >= ba.y.saturating_add(ba.height) || x >= end_x {
        return x;
    }
    let x0 = x.max(ba.x);
    let row_start = (y - ba.y) as usize * ba.width as usize + (x0 - ba.x) as usize;
    let span = (end_x - x0) as usize;
    if sym == " " {
        for cell in &mut buf.content[row_start..row_start + span] {
            if cell.symbol() != " " {
                cell.reset();
            }
            cell.fg = style.fg;
            cell.bg = style.bg;
            cell.modifier = style.mods;
            cell.diff_option = CELL_WIDTH_1;
        }
    } else {
        for cell in &mut buf.content[row_start..row_start + span] {
            cell.set_symbol(sym);
            cell.fg = style.fg;
            cell.bg = style.bg;
            cell.modifier = style.mods;
            cell.diff_option = CELL_WIDTH_1;
        }
    }
    end_x
}

/// Draws `text` directly into `buf` at `(x, y)` clipped to `max_x` with zero heap allocation.
/// Returns the next column `x` after the drawn text.
#[inline]
pub fn draw_str(
    buf: &mut Buffer,
    mut x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    style: CellStyle,
) -> u16 {
    let ba = buf.area;
    let clip_x = max_x.min(ba.x.saturating_add(ba.width));
    if y < ba.y || y >= ba.y.saturating_add(ba.height) || x >= clip_x || text.is_empty() {
        return x;
    }
    let row_base = (y - ba.y) as usize * ba.width as usize;
    let bx = ba.x;

    // Fast path for pure ASCII strings (no unicode_width table lookup, no UTF-8 decoding)
    if text.is_ascii() {
        let mut char_buf = [0u8; 1];
        for &b in text.as_bytes() {
            if x >= clip_x {
                break;
            }
            if b < 0x20 || b == 0x7f {
                continue;
            }
            if x >= bx {
                let cell = &mut buf.content[row_base + (x - bx) as usize];
                if b == b' ' {
                    if cell.symbol() != " " {
                        cell.reset();
                    }
                } else {
                    char_buf[0] = b;
                    // SAFETY: `b` is verified ASCII printable (`0x21..=0x7e`).
                    let s = unsafe { std::str::from_utf8_unchecked(&char_buf) };
                    cell.set_symbol(s);
                }
                cell.fg = style.fg;
                cell.bg = style.bg;
                cell.modifier = style.mods;
                cell.diff_option = CELL_WIDTH_1;
            }
            x = x.saturating_add(1);
        }
        return x;
    }

    let mut char_buf = [0u8; 4];
    for ch in text.chars() {
        let cw = if ch.is_ascii() {
            if ch.is_ascii_control() {
                0
            } else {
                1
            }
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        } as u16;
        if cw == 0 {
            continue;
        }
        if x.saturating_add(cw) > clip_x {
            break;
        }
        if x >= bx {
            let idx = row_base + (x - bx) as usize;
            let cell = &mut buf.content[idx];
            if ch == ' ' {
                if cell.symbol() != " " {
                    cell.reset();
                }
                cell.fg = style.fg;
                cell.bg = style.bg;
                cell.modifier = style.mods;
                cell.diff_option = CELL_WIDTH_1;
            } else {
                let sym = ch.encode_utf8(&mut char_buf);
                cell.set_symbol(sym);
                cell.fg = style.fg;
                cell.bg = style.bg;
                cell.modifier = style.mods;
                if cw == 2 && x + 1 < clip_x {
                    cell.diff_option = CELL_WIDTH_2;
                    let cont = &mut buf.content[idx + 1];
                    cont.set_symbol("");
                    cont.fg = style.fg;
                    cont.bg = style.bg;
                    cont.modifier = style.mods;
                    cont.diff_option = CellDiffOption::None;
                } else {
                    cell.diff_option = CELL_WIDTH_1;
                }
            }
        }
        x = x.saturating_add(cw);
    }
    x
}

/// Draws `text` with fuzzy-match character index highlighting directly into `buf`
/// (zero `HashSet`, zero `Vec<Span>`, zero `String`), padding remainder up to `span.max_x` with `style.bg`.
pub fn draw_str_highlighted_padded(
    buf: &mut Buffer,
    span: RowSpan,
    text: &str,
    match_indices: &[usize],
    style: CellStyle,
    match_fg: Color,
) -> u16 {
    let mut x = span.x;
    let y = span.y;
    let max_x = span.max_x;
    if match_indices.is_empty() {
        x = draw_str(buf, x, y, max_x, text, style);
        if x < max_x {
            fill_row(buf, x, y, max_x - x, style.fg, style.bg);
        }
        return max_x;
    }
    let ba = buf.area;
    let clip_x = max_x.min(ba.x.saturating_add(ba.width));
    if y < ba.y || y >= ba.y.saturating_add(ba.height) || x >= clip_x {
        return x;
    }
    let row_base = (y - ba.y) as usize * ba.width as usize;
    let bx = ba.x;
    let hi_mods = style.mods | Modifier::BOLD | Modifier::UNDERLINED;
    let mut char_buf = [0u8; 4];
    let mut mi = 0usize;

    for (ci, ch) in text.chars().enumerate() {
        let cw = if ch.is_ascii() {
            if ch.is_ascii_control() {
                0
            } else {
                1
            }
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        } as u16;
        if cw == 0 {
            continue;
        }
        if x.saturating_add(cw) > clip_x {
            break;
        }
        while mi < match_indices.len() && match_indices[mi] < ci {
            mi += 1;
        }
        let is_hi = mi < match_indices.len() && match_indices[mi] == ci;
        let (cfg, cmod) = if is_hi {
            (match_fg, hi_mods)
        } else {
            (style.fg, style.mods)
        };

        if x >= bx {
            let idx = row_base + (x - bx) as usize;
            let cell = &mut buf.content[idx];
            if ch == ' ' && !is_hi {
                if cell.symbol() != " " {
                    cell.reset();
                }
                cell.fg = cfg;
                cell.bg = style.bg;
                cell.modifier = cmod;
                cell.diff_option = CELL_WIDTH_1;
            } else {
                let sym = ch.encode_utf8(&mut char_buf);
                cell.set_symbol(sym);
                cell.fg = cfg;
                cell.bg = style.bg;
                cell.modifier = cmod;
                if cw == 2 && x + 1 < clip_x {
                    cell.diff_option = CELL_WIDTH_2;
                    let cont = &mut buf.content[idx + 1];
                    cont.set_symbol("");
                    cont.fg = cfg;
                    cont.bg = style.bg;
                    cont.modifier = cmod;
                    cont.diff_option = CellDiffOption::None;
                } else {
                    cell.diff_option = CELL_WIDTH_1;
                }
            }
        }
        x = x.saturating_add(cw);
    }
    if x < clip_x {
        fill_row(buf, x, y, clip_x - x, style.fg, style.bg);
    }
    clip_x
}

/// Renders a pre-built Ratatui `Line` directly into `buf` within `span`,
/// with optional cell-column selection `[sel_start..=sel_end]` background highlighting
/// and trailing background fill — zero `Line`/`Span` cloning and zero `Graphemes` scan.
pub fn draw_line_direct(
    buf: &mut Buffer,
    span: RowSpan,
    line: &Line<'_>,
    default_fg: Color,
    default_bg: Color,
    sel: Option<(usize, usize)>,
    sel_bg: Color,
) {
    let x = span.x;
    let y = span.y;
    let ba = buf.area;
    let clip_x = span.max_x.min(ba.x.saturating_add(ba.width));
    if y < ba.y || y >= ba.y.saturating_add(ba.height) || x >= clip_x {
        return;
    }
    let row_base = (y - ba.y) as usize * ba.width as usize;
    let bx = ba.x;
    let mut cur_x = x;
    let mut col = 0usize;
    let (sel_start, sel_end) = sel.unwrap_or((usize::MAX, 0));
    let mut char_buf = [0u8; 4];

    for span in &line.spans {
        if cur_x >= clip_x {
            break;
        }
        let fg = span.style.fg.unwrap_or(default_fg);
        let base_bg = span.style.bg.unwrap_or(default_bg);
        let mods = span.style.add_modifier;

        if span.content.is_ascii() && sel.is_none() {
            let mut ascii_buf = [0u8; 1];
            for &b in span.content.as_bytes() {
                if cur_x >= clip_x {
                    break;
                }
                if b < 0x20 || b == 0x7f {
                    continue;
                }
                if cur_x >= bx {
                    let cell = &mut buf.content[row_base + (cur_x - bx) as usize];
                    if b == b' ' {
                        if cell.symbol() != " " {
                            cell.reset();
                        }
                    } else {
                        ascii_buf[0] = b;
                        let s = unsafe { std::str::from_utf8_unchecked(&ascii_buf) };
                        cell.set_symbol(s);
                    }
                    cell.fg = fg;
                    cell.bg = base_bg;
                    cell.modifier = mods;
                    cell.diff_option = CELL_WIDTH_1;
                }
                cur_x = cur_x.saturating_add(1);
                col += 1;
            }
            continue;
        }

        for ch in span.content.chars() {
            let cw = if ch.is_ascii() {
                if ch.is_ascii_control() {
                    0
                } else {
                    1
                }
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(0)
            };
            if cw == 0 {
                continue;
            }
            let cw_u16 = cw as u16;
            if cur_x.saturating_add(cw_u16) > clip_x {
                break;
            }
            let in_sel = col.saturating_add(cw) > sel_start && col <= sel_end;
            let bg = if in_sel { sel_bg } else { base_bg };
            if cur_x >= bx {
                let idx = row_base + (cur_x - bx) as usize;
                let cell = &mut buf.content[idx];
                if ch == ' ' {
                    if cell.symbol() != " " {
                        cell.reset();
                    }
                    cell.fg = fg;
                    cell.bg = bg;
                    cell.modifier = mods;
                    cell.diff_option = CELL_WIDTH_1;
                } else {
                    let sym = ch.encode_utf8(&mut char_buf);
                    cell.set_symbol(sym);
                    cell.fg = fg;
                    cell.bg = bg;
                    cell.modifier = mods;
                    if cw == 2 && cur_x + 1 < clip_x {
                        cell.diff_option = CELL_WIDTH_2;
                        let cont = &mut buf.content[idx + 1];
                        cont.set_symbol("");
                        cont.fg = fg;
                        cont.bg = bg;
                        cont.modifier = mods;
                        cont.diff_option = CellDiffOption::None;
                    } else {
                        cell.diff_option = CELL_WIDTH_1;
                    }
                }
            }
            cur_x = cur_x.saturating_add(cw_u16);
            col += cw;
        }
    }

    if cur_x < clip_x {
        fill_row(buf, cur_x, y, clip_x - cur_x, default_fg, default_bg);
    }
}

/// Renders `text` fitted to `max_width` with inline highlight for fuzzy-matched char indices.
/// Uses O(1) sorted-index cursor instead of allocating a `HashSet`.
pub fn highlighted_spans(
    text: &str,
    match_indices: &[usize],
    max_width: usize,
    base_style: Style,
    match_fg: Color,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    if match_indices.is_empty() {
        return vec![Span::styled(fit_cell(text, max_width), base_style)];
    }
    let hi_style = base_style
        .fg(match_fg)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);

    let mut spans = Vec::new();
    let mut cur = String::new();
    let mut cur_hi = false;
    let mut used_w = 0usize;
    let mut mi = 0usize;

    for (ci, ch) in text.chars().enumerate() {
        let cw = if ch.is_ascii() {
            if ch.is_ascii_control() {
                0
            } else {
                1
            }
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if used_w + cw > max_width {
            break;
        }
        while mi < match_indices.len() && match_indices[mi] < ci {
            mi += 1;
        }
        let is_hi = mi < match_indices.len() && match_indices[mi] == ci;
        if !cur.is_empty() && is_hi != cur_hi {
            spans.push(Span::styled(
                std::mem::take(&mut cur),
                if cur_hi { hi_style } else { base_style },
            ));
        }
        cur_hi = is_hi;
        cur.push(ch);
        used_w += cw;
    }
    if !cur.is_empty() {
        spans.push(Span::styled(
            cur,
            if cur_hi { hi_style } else { base_style },
        ));
    }
    if used_w < max_width {
        spans.push(Span::styled(" ".repeat(max_width - used_w), base_style));
    }
    spans
}

pub fn fit_cell(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(max_width);
    let mut w = 0usize;
    if s.is_ascii() {
        for &b in s.as_bytes() {
            if b < 0x20 || b == 0x7f {
                continue;
            }
            if w + 1 > max_width {
                break;
            }
            out.push(b as char);
            w += 1;
        }
    } else {
        for ch in s.chars() {
            let cw = if ch.is_ascii() {
                if ch.is_ascii_control() {
                    0
                } else {
                    1
                }
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(0)
            };
            if w + cw > max_width {
                break;
            }
            out.push(ch);
            w += cw;
        }
    }
    if w < max_width {
        out.extend(std::iter::repeat_n(' ', max_width - w));
    }
    out
}

pub fn truncate_hard(s: &str, max_width: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_width));
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = if ch.is_ascii() {
            if ch.is_ascii_control() {
                0
            } else {
                1
            }
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if w + cw > max_width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

pub fn truncate_ellipsis(s: &str, max_width: usize) -> String {
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut out = truncate_hard(s, max_width - 1);
    out.push('…');
    out
}

pub fn wrap_text(line: &str, max_width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    if max_width == 0 {
        return vec![String::new()];
    }
    // Fast path for short ASCII lines
    if line.is_ascii() && line.len() <= max_width && !line.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return vec![line.to_string()];
    }
    // Word-boundary wrapping for ASCII lines (avoids splitting words mid-token)
    if line.is_ascii() {
        let mut out = Vec::with_capacity(line.len().div_ceil(max_width));
        let bytes = line.as_bytes();
        let mut start = 0usize;
        while start < bytes.len() {
            let rem = bytes.len() - start;
            if rem <= max_width {
                out.push(line[start..].to_string());
                break;
            }
            let slice_end = start + max_width;
            // Search backward for a clean space break (keep at least 35% of line width)
            let min_break = start + (max_width / 3).max(1);
            let mut break_at = None;
            for idx in (min_break..=slice_end).rev() {
                if bytes[idx - 1] == b' ' {
                    break_at = Some(idx);
                    break;
                }
            }
            if let Some(b_idx) = break_at {
                out.push(line[start..b_idx].trim_end().to_string());
                start = b_idx;
                while start < bytes.len() && bytes[start] == b' ' {
                    start += 1;
                }
            } else {
                out.push(line[start..slice_end].to_string());
                start = slice_end;
            }
        }
        if out.is_empty() {
            out.push(String::new());
        }
        return out;
    }

    // Unicode / CJK word-aware wrap
    let mut out = Vec::with_capacity(line.len().div_ceil(max_width).max(1));
    let mut cur = String::with_capacity(max_width.min(line.len()));
    let mut w = 0usize;
    let mut last_space_byte: Option<usize> = None;
    for ch in line.chars() {
        let cw = if ch.is_ascii() {
            if ch.is_ascii_control() {
                0
            } else {
                1
            }
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if cw == 0 {
            continue;
        }
        if w + cw > max_width && !cur.is_empty() {
            if let Some(sp) = last_space_byte.filter(|&b| b > 0 && cur.len() - b < max_width / 2) {
                let tail = cur[sp..].trim_start().to_string();
                out.push(cur[..sp].trim_end().to_string());
                w = tail.width();
                cur = tail;
                last_space_byte = None;
            } else {
                out.push(std::mem::take(&mut cur));
                cur.reserve(max_width);
                w = 0;
                last_space_byte = None;
            }
        }
        if ch == ' ' {
            last_space_byte = Some(cur.len());
        }
        cur.push(ch);
        w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
