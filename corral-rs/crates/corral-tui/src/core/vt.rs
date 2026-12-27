//! Stateful incremental VT100 / ECMA-48 terminal screen emulator.
//!
//! Replaces stateless full-screen string re-parsing with a persistent 2D cell grid
//! that consumes `tmux -C` `%output` incremental byte streams directly, while also
//! supporting clean full resyncs on initial attach or resize.
//!
//! Performance design:
//! - Inline 64-byte CSI buffer + stack-allocated parameter parsing (zero heap allocs per escape seq)
//! - O(width) ring-buffer row scrolling for full-screen scroll regions
//! - ASCII printable fast path bypassing `unicode-width` table lookups
//! - Direct-to-`Buffer` row-slice rendering with `CellDiffOption::ForcedWidth`

use core::num::NonZeroU16;
use ratatui::buffer::CellDiffOption;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

const WIDTH_1: CellDiffOption = CellDiffOption::ForcedWidth(NonZeroU16::new(1).unwrap());
const WIDTH_2: CellDiffOption = CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VtCell {
    pub ch: char,
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub mods: Modifier,
    /// Display width: 1 for normal, 2 for wide CJK/emoji, 0 for trailing continuation cell.
    pub width: u8,
}

impl Default for VtCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: None,
            bg: None,
            mods: Modifier::empty(),
            width: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParserState {
    Ground,
    Escape,
    EscapeCharset,
    Csi,
    Osc(bool),
    Dcs(bool),
}

/// Persistent 2D virtual terminal screen with DEC Mode 2026 double-buffered VSync.
#[derive(Clone, Debug)]
pub struct VtScreen {
    width: usize,
    height: usize,
    cells: Vec<VtCell>,
    row_origin: usize,
    front_cells: Option<Vec<VtCell>>,
    front_origin: usize,
    in_sync_update: bool,
    sync_started_at: Option<std::time::Instant>,
    cursor_x: usize,
    cursor_y: usize,
    cursor_visible: bool,
    saved_cursor: (usize, usize),
    scroll_top: usize,
    scroll_bottom: usize,
    auto_wrap: bool,
    clip_overflow: bool,
    wrap_pending: bool,
    cur_fg: Option<Color>,
    cur_bg: Option<Color>,
    cur_mods: Modifier,
    last_char: char,
    parser: ParserState,
    csi_buf: [u8; 64],
    csi_len: usize,
    utf8_buf: [u8; 4],
    utf8_len: usize,
}

impl VtScreen {
    pub fn new(width: usize, height: usize) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            cells: vec![VtCell::default(); w * h],
            row_origin: 0,
            front_cells: None,
            front_origin: 0,
            in_sync_update: false,
            sync_started_at: None,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
            saved_cursor: (0, 0),
            scroll_top: 0,
            scroll_bottom: h - 1,
            auto_wrap: true,
            clip_overflow: false,
            wrap_pending: false,
            cur_fg: None,
            cur_bg: None,
            cur_mods: Modifier::empty(),
            last_char: ' ',
            parser: ParserState::Ground,
            csi_buf: [0; 64],
            csi_len: 0,
            utf8_buf: [0; 4],
            utf8_len: 0,
        }
    }

    #[inline(always)]
    fn phys_row_for(origin: usize, height: usize, y: usize) -> usize {
        let r = origin + y;
        if r >= height {
            r - height
        } else {
            r
        }
    }

    #[inline(always)]
    fn phys_row(&self, y: usize) -> usize {
        Self::phys_row_for(self.row_origin, self.height, y)
    }

    /// Materializes ring-buffer rows in logical order (`row_origin == 0`).
    /// Only needed for rare custom scroll-region operations.
    fn normalize_rows(&mut self) {
        if self.row_origin == 0 {
            return;
        }
        let split = self.row_origin * self.width;
        self.cells.rotate_left(split);
        self.row_origin = 0;
    }

    /// Returns `true` while the inner TUI is inside an unclosed DEC 2026
    /// synchronized update (`\x1b[?2026h` ... `\x1b[?2026l`), bounded by a 50ms
    /// safety cap so a misbehaving app can never freeze display updates.
    pub fn is_sync_active(&self) -> bool {
        self.in_sync_update
            && self
                .sync_started_at
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(50))
    }

    pub fn cursor(&self) -> (u16, u16) {
        (self.cursor_x as u16, self.cursor_y as u16)
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub fn set_cursor(&mut self, x: usize, y: usize) {
        self.cursor_x = x.min(self.width.saturating_sub(1));
        self.cursor_y = y.min(self.height.saturating_sub(1));
        self.wrap_pending = false;
    }

    pub fn set_cursor_visible(&mut self, visible: bool) {
        self.cursor_visible = visible;
    }

    /// Scans bottom-up for a single-grapheme reverse-video (`Modifier::REVERSED`)
    /// software cursor cell (1-cell ASCII/space or 2-cell wide CJK grapheme).
    /// Multi-cell reversed highlights/status bars are ignored.
    pub fn find_software_cursor(&self) -> Option<(u16, u16)> {
        for y in (0..self.height).rev() {
            let row = self.phys_row(y) * self.width;
            let mut x = 0;
            while x < self.width {
                if self.cells[row + x].mods.contains(Modifier::REVERSED) {
                    let start = x;
                    while x < self.width && self.cells[row + x].mods.contains(Modifier::REVERSED) {
                        x += 1;
                    }
                    let run_len = x - start;
                    let is_single_grapheme = run_len == 1
                        || (run_len == 2
                            && self.cells[row + start].width == 2
                            && self.cells[row + start + 1].width == 0);
                    if is_single_grapheme {
                        return Some((start as u16, y as u16));
                    }
                } else {
                    x += 1;
                }
            }
        }
        None
    }

    #[inline]
    fn clear_wide_overlap(&mut self, row_base: usize, x: usize) {
        let cell = self.cells[row_base + x];
        if cell.width == 2 && x + 1 < self.width {
            self.cells[row_base + x + 1] = VtCell::default();
        } else if cell.width == 0 && x > 0 {
            self.cells[row_base + x - 1] = VtCell::default();
        }
    }

    pub fn resize(&mut self, new_w: usize, new_h: usize) {
        let nw = new_w.max(1);
        let nh = new_h.max(1);
        if nw == self.width && nh == self.height {
            return;
        }
        let mut next = vec![VtCell::default(); nw * nh];
        let copy_h = self.height.min(nh);
        let copy_w = self.width.min(nw);
        for y in 0..copy_h {
            let src_off = self.phys_row(y) * self.width;
            let dst_off = y * nw;
            next[dst_off..dst_off + copy_w].copy_from_slice(&self.cells[src_off..src_off + copy_w]);
        }
        self.width = nw;
        self.height = nh;
        self.cells = next;
        self.row_origin = 0;
        self.front_cells = None;
        self.front_origin = 0;
        self.in_sync_update = false;
        self.sync_started_at = None;
        self.scroll_top = 0;
        self.scroll_bottom = nh - 1;
        self.auto_wrap = true;
        self.clip_overflow = false;
        self.cursor_x = self.cursor_x.min(nw - 1);
        self.cursor_y = self.cursor_y.min(nh - 1);
        self.wrap_pending = false;
    }

    pub fn clear_all(&mut self) {
        self.cells.fill(VtCell::default());
        self.row_origin = 0;
        self.front_cells = None;
        self.front_origin = 0;
        self.in_sync_update = false;
        self.sync_started_at = None;
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.cursor_visible = true;
        self.saved_cursor = (0, 0);
        self.scroll_top = 0;
        self.scroll_bottom = self.height.saturating_sub(1);
        self.auto_wrap = true;
        self.clip_overflow = false;
        self.wrap_pending = false;
        self.cur_fg = None;
        self.cur_bg = None;
        self.cur_mods = Modifier::empty();
        self.last_char = ' ';
        self.parser = ParserState::Ground;
        self.csi_len = 0;
        self.utf8_len = 0;
    }

    /// Resets the grid and loads a full ANSI screen capture from `tmux capture-pane -p -e`.
    /// Places each captured line strictly on its physical row `y` with overflow clipping
    /// so trailing newlines never scroll row 0 off-screen and transient resize width
    /// mismatches never wrap and shift subsequent rows.
    pub fn load_full_capture(&mut self, raw_ansi: &str) {
        self.clear_all();
        self.auto_wrap = false;
        self.clip_overflow = true;
        for (y, line) in raw_ansi.split('\n').enumerate() {
            if y >= self.height {
                break;
            }
            self.cursor_y = y;
            self.cursor_x = 0;
            self.wrap_pending = false;
            self.utf8_len = 0;
            let trimmed = line.strip_suffix('\r').unwrap_or(line);
            if !trimmed.is_empty() {
                self.feed(trimmed.as_bytes());
            }
        }
        self.clip_overflow = false;
        self.auto_wrap = true;
        self.wrap_pending = false;
    }

    /// Incrementally feeds raw terminal bytes (e.g. from `tmux -C` `%output`) into the grid.
    pub fn feed(&mut self, data: &[u8]) {
        let mut i = 0;
        let len = data.len();
        while i < len {
            if self.parser == ParserState::Ground && self.utf8_len == 0 {
                // Fast run for contiguous printable ASCII bytes (0x20..=0x7e)
                let b = data[i];
                if (0x20..=0x7e).contains(&b) {
                    if self.wrap_pending {
                        if self.clip_overflow {
                            while i < len && (0x20..=0x7e).contains(&data[i]) {
                                i += 1;
                            }
                            continue;
                        }
                        if self.auto_wrap {
                            self.cursor_x = 0;
                            self.line_feed();
                        }
                        self.wrap_pending = false;
                    }
                    let row_base = self.phys_row(self.cursor_y) * self.width;
                    let width = self.width;
                    let fg = self.cur_fg;
                    let bg = self.cur_bg;
                    let mods = self.cur_mods;
                    let mut cx = self.cursor_x;
                    while i < len {
                        let ch_b = data[i];
                        if !(0x20..=0x7e).contains(&ch_b) {
                            break;
                        }
                        let ch = ch_b as char;
                        self.last_char = ch;
                        if self.cells[row_base + cx].width != 1 {
                            self.clear_wide_overlap(row_base, cx);
                        }
                        self.cells[row_base + cx] = VtCell {
                            ch,
                            fg,
                            bg,
                            mods,
                            width: 1,
                        };
                        i += 1;
                        if cx + 1 >= width {
                            self.cursor_x = cx;
                            if self.auto_wrap || self.clip_overflow {
                                self.wrap_pending = true;
                            }
                            break;
                        }
                        cx += 1;
                    }
                    if !self.wrap_pending {
                        self.cursor_x = cx;
                    }
                    continue;
                }
            }
            self.feed_byte(data[i]);
            i += 1;
        }
    }

    #[inline]
    fn feed_byte(&mut self, b: u8) {
        match self.parser {
            ParserState::Osc(prev_esc) => {
                if b == 0x07 || (prev_esc && b == b'\\') {
                    self.parser = ParserState::Ground;
                } else {
                    self.parser = ParserState::Osc(b == 0x1b);
                }
                return;
            }
            ParserState::Dcs(prev_esc) => {
                if prev_esc && b == b'\\' {
                    self.parser = ParserState::Ground;
                } else {
                    self.parser = ParserState::Dcs(b == 0x1b);
                }
                return;
            }
            ParserState::EscapeCharset => {
                self.parser = ParserState::Ground;
                return;
            }
            ParserState::Escape => {
                match b {
                    b'[' => {
                        self.csi_len = 0;
                        self.parser = ParserState::Csi;
                    }
                    b']' => self.parser = ParserState::Osc(false),
                    b'P' | b'_' | b'^' => self.parser = ParserState::Dcs(false),
                    b'7' => {
                        self.saved_cursor = (self.cursor_x, self.cursor_y);
                        self.parser = ParserState::Ground;
                    }
                    b'8' => {
                        self.cursor_x = self.saved_cursor.0.min(self.width - 1);
                        self.cursor_y = self.saved_cursor.1.min(self.height - 1);
                        self.wrap_pending = false;
                        self.parser = ParserState::Ground;
                    }
                    b'M' => {
                        if self.cursor_y == self.scroll_top {
                            self.scroll_down(1);
                        } else if self.cursor_y > 0 {
                            self.cursor_y -= 1;
                        }
                        self.parser = ParserState::Ground;
                    }
                    b'(' | b')' | b'*' | b'+' => {
                        // Consume the charset designator byte (e.g. 'B' in ESC ( B)
                        self.parser = ParserState::EscapeCharset;
                    }
                    _ => self.parser = ParserState::Ground,
                }
                return;
            }
            ParserState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    let len = self.csi_len;
                    let params = self.csi_buf;
                    self.csi_len = 0;
                    self.parser = ParserState::Ground;
                    self.handle_csi(&params[..len], b);
                } else if self.csi_len < self.csi_buf.len() {
                    self.csi_buf[self.csi_len] = b;
                    self.csi_len += 1;
                }
                return;
            }
            ParserState::Ground => {}
        }

        if b == 0x1b {
            self.utf8_len = 0;
            self.parser = ParserState::Escape;
            return;
        }

        if b < 0x80 {
            self.utf8_len = 0;
            match b {
                b'\r' => {
                    self.cursor_x = 0;
                    self.wrap_pending = false;
                }
                b'\n' | 0x0b | 0x0c => {
                    self.line_feed();
                }
                0x08 => {
                    self.wrap_pending = false;
                    self.cursor_x = self.cursor_x.saturating_sub(1);
                }
                b'\t' => {
                    self.wrap_pending = false;
                    let next = ((self.cursor_x / 8) + 1) * 8;
                    self.cursor_x = next.min(self.width - 1);
                }
                0x00..=0x1f | 0x7f => {}
                _ => self.put_ascii(b as char),
            }
            return;
        }

        if self.utf8_len < 4 {
            self.utf8_buf[self.utf8_len] = b;
            self.utf8_len += 1;
        }
        if let Ok(s) = std::str::from_utf8(&self.utf8_buf[..self.utf8_len]) {
            let ch = s.chars().next();
            self.utf8_len = 0;
            if let Some(c) = ch {
                self.put_char(c);
            }
        } else if self.utf8_len >= 4 {
            self.utf8_len = 0;
        }
    }

    #[inline]
    fn put_ascii(&mut self, ch: char) {
        self.last_char = ch;
        if self.wrap_pending {
            if self.clip_overflow {
                return;
            }
            if self.auto_wrap {
                self.cursor_x = 0;
                self.line_feed();
            }
            self.wrap_pending = false;
        }
        let row_base = self.phys_row(self.cursor_y) * self.width;
        let idx = row_base + self.cursor_x;
        if idx < self.cells.len() {
            if self.cells[idx].width != 1 {
                self.clear_wide_overlap(row_base, self.cursor_x);
            }
            self.cells[idx] = VtCell {
                ch,
                fg: self.cur_fg,
                bg: self.cur_bg,
                mods: self.cur_mods,
                width: 1,
            };
        }
        if self.cursor_x + 1 >= self.width {
            if self.auto_wrap || self.clip_overflow {
                self.wrap_pending = true;
            }
        } else {
            self.cursor_x += 1;
        }
    }

    fn put_char(&mut self, ch: char) {
        if ch.is_ascii() {
            if !ch.is_ascii_control() {
                self.put_ascii(ch);
            }
            return;
        }
        self.last_char = ch;
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cw == 0 {
            return;
        }
        if self.wrap_pending {
            if self.clip_overflow {
                return;
            }
            if self.auto_wrap {
                self.cursor_x = 0;
                self.line_feed();
            }
            self.wrap_pending = false;
        }
        if cw == 2 && self.cursor_x + 1 >= self.width {
            if self.clip_overflow {
                self.wrap_pending = true;
                return;
            }
            if self.auto_wrap {
                self.cursor_x = 0;
                self.line_feed();
            } else {
                return;
            }
        }
        let row_base = self.phys_row(self.cursor_y) * self.width;
        let idx = row_base + self.cursor_x;
        if idx < self.cells.len() {
            if self.cells[idx].width != 1 {
                self.clear_wide_overlap(row_base, self.cursor_x);
            }
            if cw == 2 && self.cursor_x + 1 < self.width && self.cells[idx + 1].width != 1 {
                self.clear_wide_overlap(row_base, self.cursor_x + 1);
            }
            self.cells[idx] = VtCell {
                ch,
                fg: self.cur_fg,
                bg: self.cur_bg,
                mods: self.cur_mods,
                width: cw as u8,
            };
            if cw == 2 && self.cursor_x + 1 < self.width {
                self.cells[idx + 1] = VtCell {
                    ch: ' ',
                    fg: self.cur_fg,
                    bg: self.cur_bg,
                    mods: self.cur_mods,
                    width: 0,
                };
            }
        }
        if self.cursor_x + cw >= self.width {
            if self.auto_wrap || self.clip_overflow {
                self.wrap_pending = true;
            }
        } else {
            self.cursor_x += cw;
        }
    }

    #[inline]
    fn line_feed(&mut self) {
        self.wrap_pending = false;
        if self.cursor_y == self.scroll_bottom {
            self.scroll_up(1);
        } else if self.cursor_y + 1 < self.height {
            self.cursor_y += 1;
        }
    }

    fn scroll_up(&mut self, n: usize) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom.min(self.height - 1);
        if top > bottom || n == 0 {
            return;
        }
        let region_h = bottom - top + 1;
        let shift = n.min(region_h);

        // O(shift * width) ring-buffer rotation for full-screen scroll (the 99% case)
        if top == 0 && bottom == self.height - 1 {
            if shift >= self.height {
                self.cells.fill(VtCell::default());
                self.row_origin = 0;
                return;
            }
            self.row_origin = (self.row_origin + shift) % self.height;
            let w = self.width;
            for y in (self.height - shift)..self.height {
                let start = self.phys_row(y) * w;
                self.cells[start..start + w].fill(VtCell::default());
            }
            return;
        }

        // Custom scroll region: normalize once then do a single contiguous copy_within
        self.normalize_rows();
        let w = self.width;
        if shift < region_h {
            let src_start = (top + shift) * w;
            let src_end = (bottom + 1) * w;
            self.cells.copy_within(src_start..src_end, top * w);
        }
        let clear_start = (bottom + 1 - shift) * w;
        let clear_end = (bottom + 1) * w;
        self.cells[clear_start..clear_end].fill(VtCell::default());
    }

    fn scroll_down(&mut self, n: usize) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom.min(self.height - 1);
        if top > bottom || n == 0 {
            return;
        }
        let region_h = bottom - top + 1;
        let shift = n.min(region_h);

        if top == 0 && bottom == self.height - 1 {
            if shift >= self.height {
                self.cells.fill(VtCell::default());
                self.row_origin = 0;
                return;
            }
            self.row_origin = (self.row_origin + self.height - shift) % self.height;
            let w = self.width;
            for y in 0..shift {
                let start = self.phys_row(y) * w;
                self.cells[start..start + w].fill(VtCell::default());
            }
            return;
        }

        self.normalize_rows();
        let w = self.width;
        if shift < region_h {
            let src_start = top * w;
            let src_end = (bottom + 1 - shift) * w;
            self.cells
                .copy_within(src_start..src_end, (top + shift) * w);
        }
        let clear_start = top * w;
        let clear_end = (top + shift) * w;
        self.cells[clear_start..clear_end].fill(VtCell::default());
    }

    fn handle_csi(&mut self, raw_params: &[u8], final_byte: u8) {
        if let Some(priv_rest) = raw_params.strip_prefix(b"?") {
            if matches!(final_byte, b'h' | b'l') {
                let enable = final_byte == b'h';
                for part in priv_rest.split(|&b| b == b';') {
                    match parse_usize_ascii(part) {
                        7 if !self.clip_overflow => {
                            self.auto_wrap = enable;
                        }
                        25 => self.cursor_visible = enable,
                        2026 => {
                            if enable {
                                if !self.in_sync_update {
                                    self.front_cells = Some(self.cells.clone());
                                    self.front_origin = self.row_origin;
                                    self.in_sync_update = true;
                                }
                                self.sync_started_at = Some(std::time::Instant::now());
                            } else {
                                self.in_sync_update = false;
                                self.sync_started_at = None;
                                self.front_cells = None;
                            }
                        }
                        47 | 1047 | 1049 => {
                            self.cells.fill(VtCell::default());
                            self.row_origin = 0;
                            self.cursor_x = 0;
                            self.cursor_y = 0;
                            self.wrap_pending = false;
                        }
                        _ => {}
                    }
                }
            }
            return;
        }
        if raw_params.starts_with(b">")
            || raw_params.starts_with(b"=")
            || raw_params.contains(&b' ')
        {
            return;
        }
        if final_byte == b'm' {
            self.apply_sgr_bytes(raw_params);
            return;
        }
        let mut nums = [0usize; 16];
        let mut count = 0usize;
        if !raw_params.is_empty() {
            for part in raw_params.split(|&b| b == b';') {
                if count < nums.len() {
                    nums[count] = parse_usize_ascii(part);
                    count += 1;
                }
            }
        }
        let p0 = |default: usize| -> usize {
            if count > 0 && nums[0] > 0 {
                nums[0]
            } else {
                default
            }
        };
        let p1 = |default: usize| -> usize {
            if count > 1 && nums[1] > 0 {
                nums[1]
            } else {
                default
            }
        };

        match final_byte {
            b'H' | b'f' => {
                let row = p0(1).saturating_sub(1).min(self.height - 1);
                let col = p1(1).saturating_sub(1).min(self.width - 1);
                self.cursor_y = row;
                self.cursor_x = col;
                self.wrap_pending = false;
            }
            b'A' => {
                self.cursor_y = self.cursor_y.saturating_sub(p0(1));
                self.wrap_pending = false;
            }
            b'B' => {
                self.cursor_y = (self.cursor_y + p0(1)).min(self.height - 1);
                self.wrap_pending = false;
            }
            b'C' => {
                self.cursor_x = (self.cursor_x + p0(1)).min(self.width - 1);
                self.wrap_pending = false;
            }
            b'D' => {
                self.cursor_x = self.cursor_x.saturating_sub(p0(1));
                self.wrap_pending = false;
            }
            b'E' => {
                self.cursor_y = (self.cursor_y + p0(1)).min(self.height - 1);
                self.cursor_x = 0;
                self.wrap_pending = false;
            }
            b'F' => {
                self.cursor_y = self.cursor_y.saturating_sub(p0(1));
                self.cursor_x = 0;
                self.wrap_pending = false;
            }
            b'G' | b'`' => {
                self.cursor_x = p0(1).saturating_sub(1).min(self.width - 1);
                self.wrap_pending = false;
            }
            b'd' => {
                self.cursor_y = p0(1).saturating_sub(1).min(self.height - 1);
                self.wrap_pending = false;
            }
            b'J' => {
                let mode = if count > 0 { nums[0] } else { 0 };
                let blank = VtCell {
                    bg: self.cur_bg,
                    ..VtCell::default()
                };
                let w = self.width;
                match mode {
                    0 => {
                        let cur_off = self.phys_row(self.cursor_y) * w;
                        self.cells[cur_off + self.cursor_x..cur_off + w].fill(blank);
                        for y in (self.cursor_y + 1)..self.height {
                            let off = self.phys_row(y) * w;
                            self.cells[off..off + w].fill(blank);
                        }
                    }
                    1 => {
                        for y in 0..self.cursor_y {
                            let off = self.phys_row(y) * w;
                            self.cells[off..off + w].fill(blank);
                        }
                        let cur_off = self.phys_row(self.cursor_y) * w;
                        let end = (self.cursor_x + 1).min(w);
                        self.cells[cur_off..cur_off + end].fill(blank);
                    }
                    2 | 3 => {
                        self.cells.fill(blank);
                        self.row_origin = 0;
                    }
                    _ => {}
                }
            }
            b'K' => {
                let mode = if count > 0 { nums[0] } else { 0 };
                let blank = VtCell {
                    bg: self.cur_bg,
                    ..VtCell::default()
                };
                let row_start = self.phys_row(self.cursor_y) * self.width;
                let row_end = row_start + self.width;
                match mode {
                    0 => self.cells[row_start + self.cursor_x..row_end].fill(blank),
                    1 => self.cells[row_start..=row_start + self.cursor_x].fill(blank),
                    2 => self.cells[row_start..row_end].fill(blank),
                    _ => {}
                }
            }
            b'S' => self.scroll_up(p0(1)),
            b'T' => self.scroll_down(p0(1)),
            b'L' if self.cursor_y >= self.scroll_top && self.cursor_y <= self.scroll_bottom => {
                let n = p0(1);
                let old_top = self.scroll_top;
                self.scroll_top = self.cursor_y;
                self.scroll_down(n);
                self.scroll_top = old_top;
                self.cursor_x = 0;
                self.wrap_pending = false;
            }
            b'M' if self.cursor_y >= self.scroll_top && self.cursor_y <= self.scroll_bottom => {
                let n = p0(1);
                let old_top = self.scroll_top;
                self.scroll_top = self.cursor_y;
                self.scroll_up(n);
                self.scroll_top = old_top;
                self.cursor_x = 0;
                self.wrap_pending = false;
            }
            b'P' => {
                let n = p0(1).min(self.width - self.cursor_x);
                let row = self.phys_row(self.cursor_y) * self.width;
                let dst = row + self.cursor_x;
                let src = dst + n;
                let end = row + self.width;
                if src < end {
                    self.cells.copy_within(src..end, dst);
                }
                self.cells[end - n..end].fill(VtCell::default());
            }
            b'@' => {
                let n = p0(1).min(self.width - self.cursor_x);
                let row = self.phys_row(self.cursor_y) * self.width;
                let start = row + self.cursor_x;
                let end = row + self.width;
                if start + n < end {
                    self.cells.copy_within(start..end - n, start + n);
                }
                self.cells[start..start + n].fill(VtCell::default());
            }
            b'X' => {
                let n = p0(1).min(self.width - self.cursor_x);
                let start = self.phys_row(self.cursor_y) * self.width + self.cursor_x;
                let blank = VtCell {
                    bg: self.cur_bg,
                    ..VtCell::default()
                };
                self.cells[start..start + n].fill(blank);
            }
            b'b' => {
                let n = p0(1).min(self.width);
                let ch = self.last_char;
                for _ in 0..n {
                    self.put_char(ch);
                }
            }
            b'r' => {
                let top = p0(1).saturating_sub(1).min(self.height - 1);
                let bottom = p1(self.height).saturating_sub(1).min(self.height - 1);
                if top < bottom {
                    self.scroll_top = top;
                    self.scroll_bottom = bottom;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.height - 1;
                }
                self.cursor_x = 0;
                self.cursor_y = 0;
                self.wrap_pending = false;
            }
            b's' => self.saved_cursor = (self.cursor_x, self.cursor_y),
            b'u' => {
                self.cursor_x = self.saved_cursor.0.min(self.width - 1);
                self.cursor_y = self.saved_cursor.1.min(self.height - 1);
                self.wrap_pending = false;
            }
            _ => {}
        }
    }

    fn apply_sgr_bytes(&mut self, raw: &[u8]) {
        if raw.is_empty() {
            self.cur_fg = None;
            self.cur_bg = None;
            self.cur_mods = Modifier::empty();
            return;
        }
        let mut flat = [0usize; 24];
        let mut flen = 0usize;
        let mut push = |v: usize| {
            if flen < flat.len() {
                flat[flen] = v;
                flen += 1;
            }
        };
        for part in raw.split(|&b| b == b';') {
            if part.contains(&b':') {
                let mut subs = [0usize; 8];
                let mut slen = 0usize;
                for sub in part.split(|&b| b == b':') {
                    if slen < subs.len() {
                        subs[slen] = parse_usize_ascii(sub);
                        slen += 1;
                    }
                }
                let head = subs[0];
                if matches!(head, 38 | 48) {
                    let mode = if slen > 1 { subs[1] } else { 0 };
                    if mode == 5 && slen > 2 {
                        push(head);
                        push(5);
                        push(subs[2]);
                    } else if mode == 2 {
                        let rgb_start = if slen >= 6 { 3 } else { 2 };
                        if slen >= rgb_start + 3 {
                            push(head);
                            push(2);
                            push(subs[rgb_start]);
                            push(subs[rgb_start + 1]);
                            push(subs[rgb_start + 2]);
                        }
                    }
                } else if head == 4 {
                    let style_id = if slen > 1 { subs[1] } else { 1 };
                    push(if style_id == 0 { 24 } else { 4 });
                } else {
                    push(head);
                }
            } else {
                push(parse_usize_ascii(part));
            }
        }
        self.apply_sgr(&flat[..flen]);
    }

    fn apply_sgr(&mut self, nums: &[usize]) {
        if nums.is_empty() {
            self.cur_fg = None;
            self.cur_bg = None;
            self.cur_mods = Modifier::empty();
            return;
        }
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => {
                    self.cur_fg = None;
                    self.cur_bg = None;
                    self.cur_mods = Modifier::empty();
                }
                1 => self.cur_mods |= Modifier::BOLD,
                2 => self.cur_mods |= Modifier::DIM,
                3 => self.cur_mods |= Modifier::ITALIC,
                4 => self.cur_mods |= Modifier::UNDERLINED,
                7 => self.cur_mods |= Modifier::REVERSED,
                9 => self.cur_mods |= Modifier::CROSSED_OUT,
                22 => self.cur_mods.remove(Modifier::BOLD | Modifier::DIM),
                23 => self.cur_mods.remove(Modifier::ITALIC),
                24 => self.cur_mods.remove(Modifier::UNDERLINED),
                27 => self.cur_mods.remove(Modifier::REVERSED),
                29 => self.cur_mods.remove(Modifier::CROSSED_OUT),
                30..=37 => self.cur_fg = Some(ansi_16(nums[i] - 30, false)),
                39 => self.cur_fg = None,
                40..=47 => self.cur_bg = Some(ansi_16(nums[i] - 40, false)),
                49 => self.cur_bg = None,
                90..=97 => self.cur_fg = Some(ansi_16(nums[i] - 90, true)),
                100..=107 => self.cur_bg = Some(ansi_16(nums[i] - 100, true)),
                38 | 48 => {
                    let is_fg = nums[i] == 38;
                    if i + 2 < nums.len() && nums[i + 1] == 5 {
                        let col = Color::Indexed(nums[i + 2].min(255) as u8);
                        if is_fg {
                            self.cur_fg = Some(col);
                        } else {
                            self.cur_bg = Some(col);
                        }
                        i += 2;
                    } else if i + 4 < nums.len() && nums[i + 1] == 2 {
                        let col = Color::Rgb(
                            nums[i + 2].min(255) as u8,
                            nums[i + 3].min(255) as u8,
                            nums[i + 4].min(255) as u8,
                        );
                        if is_fg {
                            self.cur_fg = Some(col);
                        } else {
                            self.cur_bg = Some(col);
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Zero-allocation direct-to-Ratatui-Buffer renderer (bypasses `Paragraph`,
    /// `Vec<Line>`/`String`, `Graphemes`, `Cell::set_symbol(" ")`, and `BufferDiff`
    /// `unicode_width` rescans per frame).
    #[allow(clippy::too_many_arguments)]
    pub fn render_to_buf(
        &self,
        area: ratatui::layout::Rect,
        buf: &mut ratatui::buffer::Buffer,
        default_fg: Color,
        default_bg: Color,
        dimmed: bool,
        selection: Option<(u16, u16, u16, u16)>,
        selection_bg: Color,
    ) {
        let (display_cells, origin): (&[VtCell], usize) = if self.is_sync_active() {
            match self.front_cells.as_deref() {
                Some(fc) => (fc, self.front_origin),
                None => (&self.cells, self.row_origin),
            }
        } else {
            (&self.cells, self.row_origin)
        };
        let buf_area = buf.area;
        let max_y = buf_area.y.saturating_add(buf_area.height);
        let max_x = buf_area.x.saturating_add(buf_area.width);
        if area.x >= max_x || area.y >= max_y {
            return;
        }
        let area_rows = ((max_y - area.y) as usize).min(area.height as usize);
        let area_cols = ((max_x - area.x) as usize).min(area.width as usize);
        let rows = area_rows.min(self.height);
        let cols = area_cols.min(self.width);
        let buf_w = buf_area.width as usize;
        let x_offset = (area.x - buf_area.x) as usize;
        let y_offset = (area.y - buf_area.y) as usize;
        let (dim_default_fg, dim_default_bg, default_fg_rgb, default_bg_rgb, is_dark) = if dimmed {
            let bg_rgb = color_to_rgb(default_bg, (23, 26, 27), true);
            let is_dark = rgb_luma(bg_rgb) < 128;
            let fg_fallback = if is_dark {
                (215, 220, 219)
            } else {
                (37, 42, 43)
            };
            let fg_rgb = color_to_rgb(default_fg, fg_fallback, is_dark);
            let veiled_bg = veil_bg_rgb(bg_rgb, is_dark);
            let veiled_fg = veil_fg_rgb(fg_rgb, veiled_bg, false);
            (
                Color::Rgb(veiled_fg.0, veiled_fg.1, veiled_fg.2),
                Color::Rgb(veiled_bg.0, veiled_bg.1, veiled_bg.2),
                fg_rgb,
                bg_rgb,
                is_dark,
            )
        } else {
            (default_fg, default_bg, (215, 220, 219), (23, 26, 27), true)
        };
        let mut char_buf = [0u8; 4];

        for y in 0..rows {
            let src_off = Self::phys_row_for(origin, self.height, y) * self.width;
            let src_row = &display_cells[src_off..src_off + cols];
            let dst_off = (y_offset + y) * buf_w + x_offset;
            let dst_row = &mut buf.content[dst_off..dst_off + area_cols];

            let (sel_start, sel_end) = match selection {
                Some((r0, c0, r1, c1)) => {
                    let ry = y as u16;
                    if ry < r0 || ry > r1 {
                        (usize::MAX, 0usize)
                    } else if r0 == r1 {
                        (c0 as usize, c1 as usize)
                    } else if ry == r0 {
                        (c0 as usize, usize::MAX)
                    } else if ry == r1 {
                        (0, c1 as usize)
                    } else {
                        (0, usize::MAX)
                    }
                }
                None => (usize::MAX, 0usize),
            };

            let mut x = 0usize;
            while x < cols {
                let cell = src_row[x];
                let in_sel = x >= sel_start && x <= sel_end;
                let (fg, bg) = if dimmed && !in_sel {
                    if cell.fg.is_none() && cell.bg.is_none() && !cell.mods.contains(Modifier::DIM)
                    {
                        (dim_default_fg, dim_default_bg)
                    } else {
                        let raw_bg = cell
                            .bg
                            .map(|c| color_to_rgb(c, default_bg_rgb, is_dark))
                            .unwrap_or(default_bg_rgb);
                        let raw_fg = cell
                            .fg
                            .map(|c| color_to_rgb(c, default_fg_rgb, is_dark))
                            .unwrap_or(default_fg_rgb);
                        let v_bg = veil_bg_rgb(raw_bg, is_dark);
                        let v_fg = veil_fg_rgb(raw_fg, v_bg, cell.mods.contains(Modifier::DIM));
                        (
                            Color::Rgb(v_fg.0, v_fg.1, v_fg.2),
                            Color::Rgb(v_bg.0, v_bg.1, v_bg.2),
                        )
                    }
                } else {
                    let fg = cell.fg.unwrap_or(default_fg);
                    let bg = if in_sel {
                        selection_bg
                    } else {
                        cell.bg.unwrap_or(default_bg)
                    };
                    (fg, bg)
                };
                let mods = cell.mods;

                let dst = &mut dst_row[x];
                if cell.width == 0 || cell.ch == ' ' {
                    // Preserve `symbol: None` on freshly reset cells so we skip CompactString
                    // writes on blank space (typically 50-70% of terminal cells), and never leave
                    // stale glyphs behind if an orphan continuation cell (`width == 0`) appears.
                    if dst.symbol() != " " {
                        dst.reset();
                    }
                    dst.fg = fg;
                    dst.bg = bg;
                    dst.modifier = mods;
                    dst.diff_option = WIDTH_1;
                    x += 1;
                } else {
                    let sym = cell.ch.encode_utf8(&mut char_buf);
                    dst.set_symbol(sym);
                    dst.fg = fg;
                    dst.bg = bg;
                    dst.modifier = mods;
                    if cell.width == 2 && x + 1 < cols {
                        dst.diff_option = WIDTH_2;
                        let cont = &mut dst_row[x + 1];
                        cont.set_symbol("");
                        cont.fg = fg;
                        cont.bg = bg;
                        cont.modifier = mods;
                        cont.diff_option = CellDiffOption::None;
                        x += 2;
                    } else {
                        dst.diff_option = WIDTH_1;
                        x += 1;
                    }
                }
            }
            for dst in &mut dst_row[cols..area_cols] {
                if dst.symbol() != " " {
                    dst.reset();
                }
                dst.fg = dim_default_fg;
                dst.bg = dim_default_bg;
                dst.modifier = Modifier::empty();
                dst.diff_option = WIDTH_1;
            }
        }
        for y in rows..area_rows {
            let dst_off = (y_offset + y) * buf_w + x_offset;
            for dst in &mut buf.content[dst_off..dst_off + area_cols] {
                if dst.symbol() != " " {
                    dst.reset();
                }
                dst.fg = dim_default_fg;
                dst.bg = dim_default_bg;
                dst.modifier = Modifier::empty();
                dst.diff_option = WIDTH_1;
            }
        }
    }

    #[allow(dead_code)]
    pub fn to_ratatui_lines(
        &self,
        default_fg: Color,
        default_bg: Color,
        dimmed: bool,
        selection: Option<(u16, u16, u16, u16)>,
        selection_bg: Color,
    ) -> Vec<Line<'static>> {
        let mut out = Vec::with_capacity(self.height);
        for y in 0..self.height {
            let row_off = self.phys_row(y) * self.width;
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut cur_style: Option<Style> = None;
            let mut cur_text = String::new();

            for x in 0..self.width {
                let cell = self.cells[row_off + x];
                if cell.width == 0 {
                    continue;
                }
                let in_sel = selection.is_some_and(|(r0, c0, r1, c1)| {
                    let ry = y as u16;
                    let cx = x as u16;
                    if ry < r0 || ry > r1 {
                        false
                    } else if r0 == r1 {
                        cx >= c0 && cx <= c1
                    } else if ry == r0 {
                        cx >= c0
                    } else if ry == r1 {
                        cx <= c1
                    } else {
                        true
                    }
                });

                let (fg, bg) = if dimmed && !in_sel {
                    let bg_rgb = color_to_rgb(default_bg, (23, 26, 27), true);
                    let is_dark = rgb_luma(bg_rgb) < 128;
                    let fg_fallback = if is_dark {
                        (215, 220, 219)
                    } else {
                        (37, 42, 43)
                    };
                    let fg_rgb = color_to_rgb(default_fg, fg_fallback, is_dark);
                    let raw_bg = cell
                        .bg
                        .map(|c| color_to_rgb(c, bg_rgb, is_dark))
                        .unwrap_or(bg_rgb);
                    let raw_fg = cell
                        .fg
                        .map(|c| color_to_rgb(c, fg_rgb, is_dark))
                        .unwrap_or(fg_rgb);
                    let v_bg = veil_bg_rgb(raw_bg, is_dark);
                    let v_fg = veil_fg_rgb(raw_fg, v_bg, cell.mods.contains(Modifier::DIM));
                    (
                        Color::Rgb(v_fg.0, v_fg.1, v_fg.2),
                        Color::Rgb(v_bg.0, v_bg.1, v_bg.2),
                    )
                } else {
                    (
                        cell.fg.unwrap_or(default_fg),
                        if in_sel {
                            selection_bg
                        } else {
                            cell.bg.unwrap_or(default_bg)
                        },
                    )
                };
                let style = Style::default().fg(fg).bg(bg).add_modifier(cell.mods);

                if cur_style == Some(style) {
                    cur_text.push(cell.ch);
                } else {
                    if !cur_text.is_empty() {
                        spans.push(Span::styled(
                            std::mem::take(&mut cur_text),
                            cur_style.unwrap(),
                        ));
                    }
                    cur_style = Some(style);
                    cur_text.push(cell.ch);
                }
            }
            if !cur_text.is_empty() {
                spans.push(Span::styled(cur_text, cur_style.unwrap()));
            }
            out.push(Line::from(spans));
        }
        out
    }

    pub fn plain_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.height);
        for y in 0..self.height {
            let row_off = self.phys_row(y) * self.width;
            let mut s = String::with_capacity(self.width);
            for x in 0..self.width {
                let cell = self.cells[row_off + x];
                if cell.width > 0 {
                    s.push(cell.ch);
                }
            }
            out.push(s);
        }
        out
    }
}

#[inline]
fn parse_usize_ascii(bytes: &[u8]) -> usize {
    let mut val = 0usize;
    for &b in bytes {
        if b.is_ascii_digit() {
            val = val.saturating_mul(10).saturating_add((b - b'0') as usize);
        } else {
            return 0;
        }
    }
    val
}

#[cfg(test)]
pub use corral_tmux::unescape_tmux_octal;

fn ansi_16(idx: usize, bright: bool) -> Color {
    match (idx, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        (7, true) => Color::White,
        _ => Color::Reset,
    }
}

#[inline]
fn rgb_luma((r, g, b): (u8, u8, u8)) -> u8 {
    ((77u16 * r as u16 + 150u16 * g as u16 + 29u16 * b as u16) >> 8) as u8
}

#[inline]
fn lerp_u8(a: u8, b: u8, alpha_256: u16) -> u8 {
    let inv = 256u16.saturating_sub(alpha_256);
    ((a as u16 * inv + b as u16 * alpha_256 + 128) >> 8) as u8
}

#[inline]
fn desaturate_rgb((r, g, b): (u8, u8, u8), alpha_256: u16) -> (u8, u8, u8) {
    let y = rgb_luma((r, g, b));
    (
        lerp_u8(r, y, alpha_256),
        lerp_u8(g, y, alpha_256),
        lerp_u8(b, y, alpha_256),
    )
}

/// Subtle neutral grayscale veil for inactive pane backgrounds:
/// gently calms colored highlights and adds a ~5% gray scrim without washing out contrast.
/// Applies the same subtle, contrast-preserving grayscale RGB veil used for
/// inactive Terminal panes (`veil_bg_rgb` + `veil_fg_rgb`) to an already-rendered
/// buffer rectangle (e.g. an inactive Chat split pane body and composer).
pub fn apply_inactive_pane_veil(
    area: ratatui::layout::Rect,
    buf: &mut ratatui::buffer::Buffer,
    default_fg: Color,
    default_bg: Color,
    selection: Option<(u16, u16, u16, u16)>,
    selection_rect: ratatui::layout::Rect,
) {
    let buf_area = buf.area;
    let x0 = area.x.max(buf_area.x);
    let y0 = area.y.max(buf_area.y);
    let x1 = area
        .x
        .saturating_add(area.width)
        .min(buf_area.x.saturating_add(buf_area.width));
    let y1 = area
        .y
        .saturating_add(area.height)
        .min(buf_area.y.saturating_add(buf_area.height));
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let bg_rgb = color_to_rgb(default_bg, (23, 26, 27), true);
    let is_dark = rgb_luma(bg_rgb) < 128;
    let fg_fallback = if is_dark {
        (215, 220, 219)
    } else {
        (37, 42, 43)
    };
    let fg_rgb = color_to_rgb(default_fg, fg_fallback, is_dark);
    let veiled_bg_rgb = veil_bg_rgb(bg_rgb, is_dark);
    let veiled_fg_rgb = veil_fg_rgb(fg_rgb, veiled_bg_rgb, false);
    let dim_default_bg = Color::Rgb(veiled_bg_rgb.0, veiled_bg_rgb.1, veiled_bg_rgb.2);
    let dim_default_fg = Color::Rgb(veiled_fg_rgb.0, veiled_fg_rgb.1, veiled_fg_rgb.2);

    let sel_x1 = selection_rect.x.saturating_add(selection_rect.width);
    let sel_y1 = selection_rect.y.saturating_add(selection_rect.height);
    let buf_w = buf_area.width as usize;

    for y in y0..y1 {
        let in_sel_rect_y = selection.is_some() && y >= selection_rect.y && y < sel_y1;
        let (sel_start, sel_end) = if in_sel_rect_y {
            match selection {
                Some((r0, c0, r1, c1)) => {
                    let ry = y - selection_rect.y;
                    if ry < r0 || ry > r1 {
                        (usize::MAX, 0usize)
                    } else if r0 == r1 {
                        (c0 as usize, c1 as usize)
                    } else if ry == r0 {
                        (c0 as usize, usize::MAX)
                    } else if ry == r1 {
                        (0, c1 as usize)
                    } else {
                        (0, usize::MAX)
                    }
                }
                None => (usize::MAX, 0usize),
            }
        } else {
            (usize::MAX, 0usize)
        };

        let row_off = (y - buf_area.y) as usize * buf_w;
        for x in x0..x1 {
            if in_sel_rect_y && x >= selection_rect.x && x < sel_x1 {
                let cx = (x - selection_rect.x) as usize;
                if cx >= sel_start && cx <= sel_end {
                    continue;
                }
            }
            let dst = &mut buf.content[row_off + (x - buf_area.x) as usize];
            if dst.fg == default_fg && dst.bg == default_bg && !dst.modifier.contains(Modifier::DIM)
            {
                dst.fg = dim_default_fg;
                dst.bg = dim_default_bg;
            } else {
                let raw_bg = color_to_rgb(dst.bg, bg_rgb, is_dark);
                let raw_fg = color_to_rgb(dst.fg, fg_rgb, is_dark);
                let v_bg = veil_bg_rgb(raw_bg, is_dark);
                let v_fg = veil_fg_rgb(raw_fg, v_bg, dst.modifier.contains(Modifier::DIM));
                dst.fg = Color::Rgb(v_fg.0, v_fg.1, v_fg.2);
                dst.bg = Color::Rgb(v_bg.0, v_bg.1, v_bg.2);
            }
        }
    }
}

#[inline]
fn veil_bg_rgb(bg: (u8, u8, u8), is_dark: bool) -> (u8, u8, u8) {
    let calmed = desaturate_rgb(bg, 64); // 25% desaturation
    let scrim = if is_dark {
        (96, 102, 104)
    } else {
        (128, 128, 128)
    };
    let alpha = if is_dark { 13 } else { 15 }; // ~5-6% neutral gray veil
    (
        lerp_u8(calmed.0, scrim.0, alpha),
        lerp_u8(calmed.1, scrim.1, alpha),
        lerp_u8(calmed.2, scrim.2, alpha),
    )
}

/// Contrast-preserving grayscale veil for inactive pane foregrounds.
/// Replaces terminal `Modifier::DIM` (~50% harsh drop) with a subtle 22% blend
/// (tapering down to ~7-8% for already-muted or SGR-dim text so low-contrast
/// comments, hints, and diff context always stay legible).
#[inline]
fn veil_fg_rgb(fg: (u8, u8, u8), bg: (u8, u8, u8), already_dim: bool) -> (u8, u8, u8) {
    let desat = desaturate_rgb(fg, 72); // ~28% desaturation for grayscale veil feel
    let contrast = rgb_luma(desat).abs_diff(rgb_luma(bg)) as u16;
    let alpha: u16 = if already_dim {
        18 // ~7% extra softening when cell already carries SGR 2
    } else if contrast <= 70 {
        20 // ~8% for already low-contrast / muted text
    } else if contrast >= 140 {
        56 // ~22% for high-contrast primary text
    } else {
        20 + (contrast - 70) * 36 / 70
    };
    (
        lerp_u8(desat.0, bg.0, alpha),
        lerp_u8(desat.1, bg.1, alpha),
        lerp_u8(desat.2, bg.2, alpha),
    )
}

#[inline]
fn color_to_rgb(color: Color, fallback: (u8, u8, u8), is_dark: bool) -> (u8, u8, u8) {
    match color {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(idx) => indexed_256_to_rgb(idx, is_dark),
        Color::Black => {
            if is_dark {
                (30, 34, 36)
            } else {
                (37, 42, 43)
            }
        }
        Color::Red => (205, 86, 80),
        Color::Green => (76, 166, 114),
        Color::Yellow => (212, 165, 58),
        Color::Blue => (96, 152, 224),
        Color::Magenta => (186, 120, 208),
        Color::Cyan => (86, 182, 194),
        Color::Gray => {
            if is_dark {
                (176, 182, 181)
            } else {
                (110, 118, 116)
            }
        }
        Color::DarkGray => {
            if is_dark {
                (118, 126, 124)
            } else {
                (140, 148, 146)
            }
        }
        Color::LightRed => (235, 115, 108),
        Color::LightGreen => (116, 204, 150),
        Color::LightYellow => (238, 198, 102),
        Color::LightBlue => (134, 184, 245),
        Color::LightMagenta => (214, 152, 232),
        Color::LightCyan => (124, 210, 222),
        Color::White => {
            if is_dark {
                (232, 236, 235)
            } else {
                (247, 248, 248)
            }
        }
        Color::Reset => fallback,
    }
}

#[inline]
fn indexed_256_to_rgb(idx: u8, is_dark: bool) -> (u8, u8, u8) {
    match idx {
        0..=7 => color_to_rgb(ansi_16(idx as usize, false), (0, 0, 0), is_dark),
        8..=15 => color_to_rgb(ansi_16((idx - 8) as usize, true), (255, 255, 255), is_dark),
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let n = idx - 16;
            let r = LEVELS[(n / 36) as usize];
            let g = LEVELS[((n % 36) / 6) as usize];
            let b = LEVELS[(n % 6) as usize];
            (r, g, b)
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            (v, v, v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_vt_handles_cursor_movement_and_erase() {
        let mut vt = VtScreen::new(20, 4);
        vt.feed(b"Hello World\r\nSecond Line");
        vt.feed(b"\x1b[1;7H\x1b[KRust!");
        let lines = vt.plain_lines();
        assert_eq!(lines[0].trim_end(), "Hello Rust!");
        assert_eq!(lines[1].trim_end(), "Second Line");
    }

    #[test]
    fn charset_designation_consumes_designator_without_leaking_char() {
        let mut vt = VtScreen::new(16, 2);
        vt.feed(b"\x1b(BHello\x1b)0 World");
        assert_eq!(vt.plain_lines()[0].trim_end(), "Hello World");
    }

    #[test]
    fn decodes_tmux_octal_output_into_vt_grid() {
        let raw = unescape_tmux_octal("\\033[38;2;255;100;50mHi\\015\\012Next");
        let mut vt = VtScreen::new(16, 3);
        vt.feed(&raw);
        let lines = vt.plain_lines();
        assert_eq!(lines[0].trim_end(), "Hi");
        assert_eq!(lines[1].trim_end(), "Next");
    }

    #[test]
    fn preserves_wide_cjk_and_cell_selection() {
        let mut vt = VtScreen::new(12, 2);
        vt.feed("你好Rust".as_bytes());
        let lines = vt.to_ratatui_lines(
            Color::White,
            Color::Black,
            false,
            Some((0, 4, 0, 7)),
            Color::Blue,
        );
        assert_eq!(lines[0].spans.len(), 3);
        assert_eq!(lines[0].spans[1].content, "Rust");
        assert_eq!(lines[0].spans[1].style.bg, Some(Color::Blue));
    }

    #[test]
    fn malformed_utf8_never_swallows_following_ascii_and_colon_sgr_works() {
        let mut vt = VtScreen::new(24, 2);
        vt.feed(&[0xe2, b'O', b'K', b' ']);
        vt.feed(b"\x1b[?25l\x1b[38:2::255:128:0mHi");
        assert!(!vt.cursor_visible());
        assert_eq!(vt.plain_lines()[0].trim_end(), "OK Hi");
        let lines = vt.to_ratatui_lines(Color::White, Color::Black, false, None, Color::Blue);
        assert!(lines[0]
            .spans
            .iter()
            .any(|s| s.content == "Hi" && s.style.fg == Some(Color::Rgb(255, 128, 0))));
    }

    #[test]
    fn ring_buffer_scroll_preserves_order_and_custom_region() {
        let mut vt = VtScreen::new(16, 4);
        vt.feed(b"L0\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5");
        let lines = vt.plain_lines();
        assert_eq!(lines[0].trim_end(), "L2");
        assert_eq!(lines[1].trim_end(), "L3");
        assert_eq!(lines[2].trim_end(), "L4");
        assert_eq!(lines[3].trim_end(), "L5");
        // Resize after ring rotation preserves logical row order
        vt.resize(20, 4);
        let resized = vt.plain_lines();
        assert_eq!(resized[0].trim_end(), "L2");
        assert_eq!(resized[3].trim_end(), "L5");
    }

    #[test]
    fn dec_2026_double_buffers_partial_frames_until_sync_end() {
        let mut vt = VtScreen::new(16, 2);
        vt.feed(b"Old Frame");
        assert!(!vt.is_sync_active());

        vt.feed(b"\x1b[?2026h\x1b[H\x1b[2JPartial");
        assert!(vt.is_sync_active());

        let area = ratatui::layout::Rect::new(0, 0, 16, 2);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        vt.render_to_buf(
            area,
            &mut buf,
            Color::White,
            Color::Black,
            false,
            None,
            Color::Blue,
        );
        let row0: String = (0..9).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row0, "Old Frame");

        vt.feed(b" Done\x1b[?2026l");
        assert!(!vt.is_sync_active());
        vt.render_to_buf(
            area,
            &mut buf,
            Color::White,
            Color::Black,
            false,
            None,
            Color::Blue,
        );
        let row0_after: String = (0..12).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row0_after, "Partial Done");
    }

    #[test]
    fn load_full_capture_resets_scroll_region_clips_overflow_and_preserves_top_row() {
        let mut vt = VtScreen::new(10, 4);
        // Simulate an app leaving a custom scroll region active before a snapshot arrives.
        vt.feed(b"\x1b[1;2rOld");
        // 4 rows PLUS trailing newline (exact shape of `tmux capture-pane -p -e` stdout)
        // and a row wider than 10 cols (transient resize width mismatch).
        vt.load_full_capture("Row0\n0123456789EXTRA\nRow2\nRow3\n");
        let lines = vt.plain_lines();
        assert_eq!(lines[0].trim_end(), "Row0");
        assert_eq!(lines[1].trim_end(), "0123456789");
        assert_eq!(lines[2].trim_end(), "Row2");
        assert_eq!(lines[3].trim_end(), "Row3");
    }

    #[test]
    fn overwriting_wide_char_half_never_leaves_ghost_cell_in_buffer() {
        let mut vt = VtScreen::new(8, 2);
        vt.feed("你好AB".as_bytes());
        // Overwrite first half of '你' with ASCII 'X' and second half of '好' with 'Y'.
        vt.feed(b"\x1b[1;1HX\x1b[1;4HY");
        let area = ratatui::layout::Rect::new(0, 0, 8, 2);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        // Pre-seed buffer with sentinel glyphs to verify no stale cell is skipped.
        for x in 0..8 {
            buf[(x, 0)].set_symbol("Z");
        }
        vt.render_to_buf(
            area,
            &mut buf,
            Color::White,
            Color::Black,
            false,
            None,
            Color::Blue,
        );
        let row0: String = (0..6).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row0, "X  YAB");
    }

    #[test]
    fn dimmed_pane_uses_subtle_rgb_veil_instead_of_harsh_sgr_dim() {
        let mut vt = VtScreen::new(16, 2);
        // Normal primary text + low-contrast muted gray text
        vt.feed(b"Hi \x1b[38;2;100;106;105mMuted");
        let area = ratatui::layout::Rect::new(0, 0, 16, 2);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let default_fg = Color::Rgb(215, 220, 219);
        let default_bg = Color::Rgb(23, 26, 27);
        vt.render_to_buf(
            area,
            &mut buf,
            default_fg,
            default_bg,
            true,
            None,
            Color::Rgb(62, 84, 74),
        );
        // Must NOT inject harsh ANSI Modifier::DIM
        assert!(!buf[(0, 0)].modifier.contains(Modifier::DIM));
        // Primary text should be gently softened (~170-185 luma), clearly readable
        let Color::Rgb(r, g, b) = buf[(0, 0)].fg else {
            panic!("expected RGB foreground for dimmed primary text");
        };
        let fg_luma = rgb_luma((r, g, b));
        assert!(
            (160..=195).contains(&fg_luma),
            "expected gentle dim luma in 160..=195, got {fg_luma}"
        );
        // Muted gray text (luma ~104) should retain strong legibility (>= 85 luma)
        let Color::Rgb(mr, mg, mb) = buf[(3, 0)].fg else {
            panic!("expected RGB foreground for dimmed muted text");
        };
        let muted_luma = rgb_luma((mr, mg, mb));
        assert!(
            muted_luma >= 85,
            "muted text dimmed too heavily: luma={muted_luma}"
        );
    }

    #[test]
    fn find_software_cursor_locates_single_grapheme_reversed_caret_and_ignores_bars() {
        let mut vt = VtScreen::new(40, 5);
        // Row 0: multi-cell reversed status bar (must be ignored)
        // Row 2: CJK text followed by 1-cell reversed space caret (Pi style)
        vt.load_full_capture(
            "\x1b[7m STATUS BAR \x1b[0m\n\n测试\x1b[0;7m \x1b[0m       \nFooter\n",
        );
        assert_eq!(vt.find_software_cursor(), Some((4, 2)));

        // Wide CJK grapheme under block cursor (2-cell run with width=2,0)
        vt.load_full_capture("Hi\x1b[7m中\x1b[0m\n");
        assert_eq!(vt.find_software_cursor(), Some((2, 0)));

        // Plain shell without reversed cursor returns None
        vt.load_full_capture("PS C:\\Users> ls\n");
        assert_eq!(vt.find_software_cursor(), None);
    }
}
