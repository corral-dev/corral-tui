//! Modern terminal lifecycle & protocol management.
//!
//! Enables:
//! - Alternate screen, SGR mouse capture, bracketed paste
//! - Synchronized Output (DEC Mode 2026) around every frame draw to eliminate tearing/flicker
//! - 64 KiB `BufWriter` over `Stdout` so an entire synchronized frame flushes in one `write()`
//! - `Viewport::Fixed` eliminating per-frame `open("/dev/tty") + ioctl(TIOCGWINSZ)` syscalls
//! - Kitty Keyboard Protocol (`DISAMBIGUATE_ESCAPE_CODES`) for unambiguous `Tab`/`Ctrl+I`, `Shift+Enter`, etc.
//! - Focus change events (`EnableFocusChange`) so unfocused windows drop to 0% idle work
//! - OSC 11 startup theme detection, OSC 22 pointer shapes, OSC 52 clipboard copy

pub mod proto;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, size as terminal_size, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use std::io::{self, BufWriter, Write};

/// DEC Mode 2026: Begin Synchronized Update (supported by Ghostty, iTerm2, Kitty, WezTerm, Alacritty).
pub const SYNC_UPDATE_BEGIN: &[u8] = b"\x1b[?2026h";
/// DEC Mode 2026: End Synchronized Update.
pub const SYNC_UPDATE_END: &[u8] = b"\x1b[?2026l";

/// RAII guard for the modern terminal session. Ensures clean teardown even on early return.
pub struct TerminalSession {
    pub terminal: Terminal<CrosstermBackend<BufWriter<io::Stdout>>>,
    kitty_keyboard_enabled: bool,
    sync_output_enabled: bool,
    last_size: (u16, u16),
    torn_down: bool,
}

impl TerminalSession {
    pub fn enter() -> Result<Self> {
        proto::enable_nested_passthrough();
        enable_raw_mode()?;
        let mut stdout = BufWriter::with_capacity(64 * 1024, io::stdout());
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;

        // Try enabling Kitty Keyboard Protocol unless explicitly opted out
        let disable_kitty = std::env::var("CORRAL_DISABLE_KITTY_KEY")
            .or_else(|_| std::env::var("TEXTUAL_DISABLE_KITTY_KEY"))
            .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"));
        let kitty_keyboard_enabled = if disable_kitty {
            false
        } else {
            execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        };
        let in_tmux = std::env::var("TMUX").is_ok_and(|v| !v.is_empty());
        let dec2031_en = proto::build_dec2031_enable_sequence(in_tmux);
        let _ = stdout.write_all(dec2031_en.as_bytes());
        let _ = stdout.flush();

        let (w, h) = terminal_size().unwrap_or((120, 40));
        let backend = CrosstermBackend::new(stdout);
        // `Viewport::Fixed` skips Ratatui's per-frame `autoresize()` (`open("/dev/tty")` + `ioctl`),
        // relying on `Event::Resize(w, h)` and focus-gain `sync_size()` instead.
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, w.max(1), h.max(1))),
            },
        )?;
        let sync_output_enabled = std::env::var("CORRAL_DISABLE_SYNC_OUTPUT")
            .ok()
            .as_deref()
            .map(str::trim)
            != Some("1");
        Ok(Self {
            terminal,
            kitty_keyboard_enabled,
            sync_output_enabled,
            last_size: (w.max(1), h.max(1)),
            torn_down: false,
        })
    }

    /// Resizes the fixed viewport when `Event::Resize(w, h)` arrives.
    pub fn handle_resize(&mut self, w: u16, h: u16) -> Result<()> {
        let next = (w.max(1), h.max(1));
        if next != self.last_size {
            self.last_size = next;
            self.terminal.resize(Rect::new(0, 0, next.0, next.1))?;
        }
        Ok(())
    }

    /// Safety size reconciliation (e.g. on `FocusGained`) in case a resize arrived while unfocused.
    pub fn sync_size(&mut self) -> Result<()> {
        if let Ok((w, h)) = terminal_size() {
            self.handle_resize(w, h)?;
        }
        Ok(())
    }

    /// Draws one frame atomically inside DEC Mode 2026 Synchronized Output markers.
    /// If `hidden_ime_cursor` is `Some((x, y))`, moves the hidden hardware cursor
    /// there while keeping DECTCEM off so macOS CJK IME candidate windows anchor
    /// directly at the inner agent's caret without drawing a duplicate cursor.
    pub fn draw_synchronized<F>(&mut self, render_fn: F) -> Result<()>
    where
        F: FnOnce(&mut Frame) -> Option<(u16, u16)>,
    {
        let sync_enabled = self.sync_output_enabled;
        if sync_enabled {
            let _ = self.terminal.backend_mut().write_all(SYNC_UPDATE_BEGIN);
        }
        let mut hidden_ime_cursor = None;
        let res = self
            .terminal
            .draw(|f| {
                hidden_ime_cursor = render_fn(f);
            })
            .map(|_| ());
        if let Some((cx, cy)) = hidden_ime_cursor {
            let mut seq = [0u8; 32];
            let len = format_hidden_cursor(&mut seq, cx, cy);
            let _ = self.terminal.backend_mut().write_all(&seq[..len]);
        }
        if sync_enabled {
            let _ = self.terminal.backend_mut().write_all(SYNC_UPDATE_END);
        }
        let _ = self.terminal.backend_mut().flush();
        res?;
        Ok(())
    }

    pub fn leave(mut self) {
        self.teardown();
    }

    fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        let _ = disable_raw_mode();
        let mux = proto::Multiplexer::from_env();
        let in_tmux = mux == proto::Multiplexer::Tmux;
        let reset_ptr = proto::pointer_reset_sequence_for_mux(mux);
        let dec2031_dis = proto::build_dec2031_disable_sequence(in_tmux);
        let out = self.terminal.backend_mut();
        let _ = out.write_all(SYNC_UPDATE_END);
        let _ = out.write_all(dec2031_dis.as_bytes());
        let _ = out.write_all(reset_ptr.as_bytes());
        if self.kitty_keyboard_enabled {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
            self.kitty_keyboard_enabled = false;
        }
        let _ = execute!(
            out,
            DisableFocusChange,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = out.flush();
        // Restore tmux `allow-passthrough` AFTER flushing the reset DCS sequence so tmux
        // actually forwards the OSC 22 reset to the outer terminal.
        proto::restore_nested_passthrough();
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn format_hidden_cursor(buf: &mut [u8; 32], cx: u16, cy: u16) -> usize {
    use std::io::Write as _;
    let mut cur = io::Cursor::new(&mut buf[..]);
    let _ = write!(
        cur,
        "\x1b[?25l\x1b[{};{}H",
        cy.saturating_add(1),
        cx.saturating_add(1)
    );
    cur.position() as usize
}

/// Panic-safe raw terminal restoration (used inside `std::panic::set_hook`).
pub fn restore_terminal_raw() {
    let _ = disable_raw_mode();
    let mux = proto::Multiplexer::from_env();
    let in_tmux = mux == proto::Multiplexer::Tmux;
    let reset_ptr = proto::pointer_reset_sequence_for_mux(mux);
    let dec2031_dis = proto::build_dec2031_disable_sequence(in_tmux);
    let mut stdout = io::stdout();
    let _ = stdout.write_all(SYNC_UPDATE_END);
    let _ = stdout.write_all(dec2031_dis.as_bytes());
    let _ = stdout.write_all(reset_ptr.as_bytes());
    let _ = execute!(
        stdout,
        PopKeyboardEnhancementFlags,
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    );
    let _ = stdout.flush();
    proto::restore_nested_passthrough();
}
