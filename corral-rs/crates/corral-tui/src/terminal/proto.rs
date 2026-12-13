//! Terminal escape protocols:
//! - OSC 10+11 foreground/background color query (bounded startup theme detection + tmux DCS passthrough + tcflush)
//! - DEC Mode 2031 live dark/light theme notifications (`CSI ? 997 ; 1|2 n`)
//! - OSC 22 pointer shapes (CSS vs iTerm2/xterm X11 names + tmux DCS passthrough + clean exit reset)
//! - OSC 52 clipboard copy (pure-Rust Base64 + tmux DCS passthrough)

use crate::core::theme::ThemeMode;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
#[cfg(unix)]
use std::io::Read;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerShape {
    Default,
    Pointer,
    EwResize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerStyle {
    Css,
    X11,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Multiplexer {
    None,
    Tmux,
    Screen,
}

impl Multiplexer {
    pub fn from_env() -> Self {
        Self::detect(
            std::env::var("TMUX").ok().as_deref(),
            std::env::var("STY").ok().as_deref(),
        )
    }

    pub fn detect(tmux: Option<&str>, sty: Option<&str>) -> Self {
        if tmux.is_some_and(|v| !v.is_empty()) {
            Self::Tmux
        } else if sty.is_some_and(|v| !v.is_empty()) {
            Self::Screen
        } else {
            Self::None
        }
    }
}

/// Pure, testable snapshot of terminal environment variables used to choose the OSC 22 dialect.
#[derive(Clone, Debug, Default)]
pub struct PointerEnv<'a> {
    pub override_style: Option<&'a str>,
    pub term_program: Option<&'a str>,
    pub lc_terminal: Option<&'a str>,
    pub term: Option<&'a str>,
    pub iterm_session_id: Option<&'a str>,
    pub xterm_version: Option<&'a str>,
    pub kitty_window_id: Option<&'a str>,
    pub ghostty_resources_dir: Option<&'a str>,
}

/// Detects the OSC 22 pointer shape dialect for the active outer terminal.
///
/// Precedence:
/// 1. Explicit `CORRAL_POINTER_STYLE` override (`css` / `x11` / `off` / `none` / `0`).
/// 2. Explicit CSS-native terminal indicators (`ghostty`, `kitty`, `wezterm`, `foot`, `rio`, `contour`, `otty`, `warp`, `alacritty`).
/// 3. iTerm2 (`TERM_PROGRAM` / `LC_TERMINAL` containing `iterm`, or non-empty `ITERM_SESSION_ID`) → X11 cursorfont names.
/// 4. Real xterm (`XTERM_VERSION` non-empty) → X11 cursorfont names.
/// 5. Default → CSS cursor keywords (kitty/Ghostty/WezTerm/foot standard).
pub fn detect_pointer_style(env: &PointerEnv<'_>) -> PointerStyle {
    if let Some(raw) = env.override_style.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "css" => return PointerStyle::Css,
            "x11" | "xterm" | "iterm" | "iterm2" => return PointerStyle::X11,
            "off" | "none" | "0" | "false" | "disabled" => return PointerStyle::Disabled,
            _ => {}
        }
    }

    let term_prog = env
        .term_program
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let lc_term = env
        .lc_terminal
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let term = env.term.unwrap_or_default().trim().to_ascii_lowercase();

    let is_explicit_css_term_program = matches!(
        term_prog.as_str(),
        "ghostty" | "wezterm" | "kitty" | "rio" | "contour" | "otty" | "warpterminal" | "alacritty"
    );
    let is_explicit_css_term = term.starts_with("xterm-ghostty")
        || term.starts_with("xterm-kitty")
        || term == "foot"
        || term.starts_with("foot-");
    let has_css_env = env.kitty_window_id.is_some_and(|v| !v.is_empty())
        || env.ghostty_resources_dir.is_some_and(|v| !v.is_empty());

    if is_explicit_css_term_program || is_explicit_css_term {
        return PointerStyle::Css;
    }

    let is_iterm_direct = term_prog.contains("iterm") || lc_term.contains("iterm");
    if is_iterm_direct {
        return PointerStyle::X11;
    }

    if has_css_env {
        return PointerStyle::Css;
    }

    if env.iterm_session_id.is_some_and(|v| !v.is_empty())
        || env.xterm_version.is_some_and(|v| !v.is_empty())
    {
        return PointerStyle::X11;
    }

    PointerStyle::Css
}

pub struct PointerTracker {
    style: PointerStyle,
    mux: Multiplexer,
    /// `None` until the first OSC 22 sequence is emitted, guaranteeing startup `set(Default)`
    /// always overrides the terminal emulator's initial I-beam pointer.
    current: Option<PointerShape>,
}

impl PointerTracker {
    pub fn from_env() -> Self {
        let override_style = std::env::var("CORRAL_POINTER_STYLE").ok();
        let term_program = std::env::var("TERM_PROGRAM").ok();
        let lc_terminal = std::env::var("LC_TERMINAL").ok();
        let term = std::env::var("TERM").ok();
        let iterm_session_id = std::env::var("ITERM_SESSION_ID").ok();
        let xterm_version = std::env::var("XTERM_VERSION").ok();
        let kitty_window_id = std::env::var("KITTY_WINDOW_ID").ok();
        let ghostty_resources_dir = std::env::var("GHOSTTY_RESOURCES_DIR").ok();
        let style = detect_pointer_style(&PointerEnv {
            override_style: override_style.as_deref(),
            term_program: term_program.as_deref(),
            lc_terminal: lc_terminal.as_deref(),
            term: term.as_deref(),
            iterm_session_id: iterm_session_id.as_deref(),
            xterm_version: xterm_version.as_deref(),
            kitty_window_id: kitty_window_id.as_deref(),
            ghostty_resources_dir: ghostty_resources_dir.as_deref(),
        });
        Self::new(style, Multiplexer::from_env())
    }

    pub fn new(style: PointerStyle, mux: Multiplexer) -> Self {
        Self {
            style,
            mux,
            current: None,
        }
    }

    pub fn style(&self) -> PointerStyle {
        self.style
    }

    pub fn current(&self) -> Option<PointerShape> {
        self.current
    }

    pub fn set(&mut self, shape: PointerShape) {
        let mut out = io::stdout();
        self.set_to(shape, &mut out);
    }

    pub fn set_to<W: Write>(&mut self, shape: PointerShape, out: &mut W) {
        if self.current == Some(shape) {
            return;
        }
        self.current = Some(shape);
        if let Some(seq) = format_osc22_for_mux(shape, self.style, self.mux) {
            let _ = out.write_all(seq.as_bytes());
            let _ = out.flush();
        }
    }

    /// Re-emits the current pointer shape (or `Default` if unset) without deduplicating.
    /// Used on `FocusGained` in case the outer terminal or tmux pane switch reset the cursor.
    pub fn reassert(&mut self) {
        let mut out = io::stdout();
        self.reassert_to(&mut out);
    }

    pub fn reassert_to<W: Write>(&mut self, out: &mut W) {
        let shape = self.current.unwrap_or(PointerShape::Default);
        self.current = Some(shape);
        if let Some(seq) = format_osc22_for_mux(shape, self.style, self.mux) {
            let _ = out.write_all(seq.as_bytes());
            let _ = out.flush();
        }
    }

    pub fn reset(&mut self) {
        let mut out = io::stdout();
        self.reset_to(&mut out);
    }

    pub fn reset_to<W: Write>(&mut self, out: &mut W) {
        self.current = None;
        if self.style == PointerStyle::Disabled {
            return;
        }
        let seq = pointer_reset_sequence_for_mux(self.mux);
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }
}

pub fn pointer_reset_sequence(in_tmux: bool) -> String {
    let mux = if in_tmux {
        Multiplexer::Tmux
    } else {
        Multiplexer::None
    };
    pointer_reset_sequence_for_mux(mux)
}

pub fn pointer_reset_sequence_for_mux(mux: Multiplexer) -> String {
    wrap_osc22_for_mux("\x1b]22;\x07", mux)
}

pub fn format_osc22_for_mux(
    shape: PointerShape,
    style: PointerStyle,
    mux: Multiplexer,
) -> Option<String> {
    let name = match (style, shape) {
        (PointerStyle::Disabled, _) => return None,
        (PointerStyle::Css, PointerShape::Default) => "default",
        (PointerStyle::Css, PointerShape::Pointer) => "pointer",
        (PointerStyle::Css, PointerShape::EwResize) => "ew-resize",
        (PointerStyle::X11, PointerShape::Default) => "left_ptr",
        (PointerStyle::X11, PointerShape::Pointer) => "hand2",
        (PointerStyle::X11, PointerShape::EwResize) => "sb_h_double_arrow",
    };
    let raw = format!("\x1b]22;{name}\x07");
    Some(wrap_osc22_for_mux(&raw, mux))
}

fn wrap_osc22_for_mux(raw: &str, mux: Multiplexer) -> String {
    match mux {
        Multiplexer::None => raw.to_string(),
        // Emit bare sequence (for multiplexers that understand OSC 22 natively) followed by
        // the DCS passthrough copy (for the outer terminal emulator).
        Multiplexer::Tmux => format!("{raw}{}", wrap_tmux_passthrough(raw)),
        Multiplexer::Screen => format!("{raw}\x1bP{raw}\x1b\\"),
    }
}

fn wrap_tmux_passthrough(seq: &str) -> String {
    let escaped = seq.replace('\x1b', "\x1b\x1b");
    format!("\x1bPtmux;{escaped}\x1b\\")
}

/// Sends text to the host terminal clipboard via OSC 52 (with tmux DCS passthrough when nested).
pub fn copy_to_clipboard(text: &str) {
    let in_tmux = std::env::var("TMUX").is_ok_and(|v| !v.is_empty());
    let seq = build_osc52_sequence(text, in_tmux);
    let mut out = io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

pub fn build_osc52_sequence(text: &str, in_tmux: bool) -> String {
    let b64 = base64_encode(text.as_bytes());
    let raw = format!("\x1b]52;c;{b64}\x07");
    if in_tmux {
        wrap_tmux_passthrough(&raw)
    } else {
        raw
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalColors {
    pub mode: ThemeMode,
    /// Last received OSC 10 foreground report sequence (`\x1b]10;...\x07`), if any.
    pub fg: Option<String>,
    /// Last received OSC 11 background report sequence (`\x1b]11;...\x07`), if any.
    pub bg: Option<String>,
}

/// Builds the OSC 10+11 color query fenced by a DA1 (`CSI c`) sentinel, adding tmux DCS
/// passthrough copies when `$TMUX` is active. Terminals process queries in order, so receiving
/// the DA1 reply guarantees all preceding OSC 10/11 replies have already arrived.
pub fn build_osc10_11_probe(in_tmux: bool) -> String {
    let raw = "\x1b]10;?\x07\x1b]11;?\x07\x1b[c";
    if in_tmux {
        format!(
            "{raw}{}{}{}",
            wrap_tmux_passthrough("\x1b]10;?\x07"),
            wrap_tmux_passthrough("\x1b]11;?\x07"),
            wrap_tmux_passthrough("\x1b[c")
        )
    } else {
        raw.to_string()
    }
}

/// Counts complete DA1 (`\x1b[?...c` or `\x1b[...c`) sentinel responses in `resp`.
pub fn count_da1_responses(resp: &str) -> usize {
    let bytes = resp.as_bytes();
    let mut i = 0usize;
    let mut count = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            if j < bytes.len() && bytes[j] == b'?' {
                j += 1;
            }
            let params_start = j;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j > params_start && j < bytes.len() && bytes[j] == b'c' {
                count += 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    count
}

/// Extracts all `\x1b]<code_str>;...(\x07|\x1b\\)` OSC segments and returns the last `(fg, bg)` pair.
fn split_osc10_11_reports(resp: &str) -> (Option<String>, Option<String>) {
    let mut fg: Option<String> = None;
    let mut bg: Option<String> = None;
    let mut search_from = 0usize;
    while let Some(rel) = resp[search_from..].find("\x1b]") {
        let start = search_from + rel;
        let rest = &resp[start + 2..];
        let end_rel = if let Some(bel) = rest.find('\x07') {
            if let Some(st) = rest.find("\x1b\\") {
                if st < bel {
                    Some(st + 2)
                } else {
                    Some(bel + 1)
                }
            } else {
                Some(bel + 1)
            }
        } else {
            rest.find("\x1b\\").map(|st| st + 2)
        };
        let Some(end_rel) = end_rel else {
            break;
        };
        let seg = &resp[start..start + 2 + end_rel];
        if seg.starts_with("\x1b]10;") {
            fg = Some(seg.to_string());
        } else if seg.starts_with("\x1b]11;") {
            bg = Some(seg.to_string());
        }
        search_from = start + 2 + end_rel;
    }
    (fg, bg)
}

/// Parses OSC 10+11 replies into `TerminalColors`, preferring the last OSC 11 segment
/// (in nested tmux, the outer terminal's passthrough reply arrives after tmux's cached value).
pub fn parse_osc10_11_response(resp: &str) -> Option<TerminalColors> {
    let (fg, bg) = split_osc10_11_reports(resp);
    let mode = bg
        .as_deref()
        .and_then(parse_osc11_response)
        .or_else(|| parse_osc11_response(resp))?;
    Some(TerminalColors { mode, fg, bg })
}

/// Bounded OSC 10+11 foreground/background probe with tmux DCS passthrough and `tcflush`.
/// Never blocks startup; returns `None` when piped or unresponsive.
#[cfg(not(unix))]
pub fn probe_terminal_colors() -> Option<TerminalColors> {
    None
}

#[cfg(unix)]
pub fn probe_terminal_colors() -> Option<TerminalColors> {
    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    unsafe {
        if libc::isatty(fd) == 0 || libc::isatty(io::stdout().as_raw_fd()) == 0 {
            return None;
        }
    }

    let in_tmux = std::env::var("TMUX").is_ok_and(|v| !v.is_empty());
    let probe = build_osc10_11_probe(in_tmux);

    let _ = crossterm::terminal::enable_raw_mode();
    let mut out = io::stdout();
    let _ = out.write_all(probe.as_bytes());
    let _ = out.flush();

    let deadline = Instant::now() + Duration::from_millis(350);
    let target_da1 = if in_tmux { 2 } else { 1 };
    let mut first_da1_at: Option<Instant> = None;
    let mut buf = Vec::with_capacity(256);
    let mut tmp = [0u8; 256];

    loop {
        let now = Instant::now();
        let active_deadline = match first_da1_at {
            Some(t) if in_tmux => deadline.min(t + Duration::from_millis(150)),
            _ => deadline,
        };
        if now >= active_deadline {
            break;
        }
        let rem = active_deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(50) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, rem) };
        if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
            match io::stdin().read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    let da1 = count_da1_responses(&String::from_utf8_lossy(&buf));
                    if da1 >= target_da1 {
                        break;
                    }
                    if da1 >= 1 && first_da1_at.is_none() {
                        first_da1_at = Some(Instant::now());
                    }
                }
            }
        }
    }

    // Brief drain so any trailing bytes already in flight after the sentinel are consumed
    // rather than leaking into the TUI's subsequent keyboard input loop.
    let drain_dl = Instant::now() + Duration::from_millis(15);
    while Instant::now() < drain_dl {
        let rem = drain_dl
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(15) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, rem) };
        if ready <= 0 || (pfd.revents & libc::POLLIN) == 0 {
            break;
        }
        match io::stdin().read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }

    let _ = crossterm::terminal::disable_raw_mode();
    // Discard any remaining unread OSC reply bytes still sitting in the tty input queue.
    unsafe {
        let _ = libc::tcflush(fd, libc::TCIFLUSH);
    }

    let resp = String::from_utf8_lossy(&buf);
    parse_osc10_11_response(&resp)
}

/// Bounded OSC 10+11 startup theme detection.
/// Never blocks startup; returns `None` when piped or unresponsive.
pub fn probe_terminal_theme() -> Option<ThemeMode> {
    probe_terminal_colors().map(|c| c.mode)
}

pub fn parse_osc11_response(resp: &str) -> Option<ThemeMode> {
    let idx = resp
        .rfind("11;rgb:")
        .map(|i| i + 7)
        .or_else(|| resp.rfind("rgb:").map(|i| i + 4))?;
    let rest = &resp[idx..];
    let end = rest
        .find(|c: char| c == '\x07' || c == '\x1b' || c.is_whitespace())
        .unwrap_or(rest.len());
    let parts: Vec<&str> = rest[..end].split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    let parse_chan = |s: &str| -> Option<f64> {
        let v = u32::from_str_radix(s, 16).ok()?;
        let max = (1u32 << (s.len() * 4)) - 1;
        Some(v as f64 / max.max(1) as f64)
    };
    let r = parse_chan(parts[0])?;
    let g = parse_chan(parts[1])?;
    let b = parse_chan(parts[2])?;
    // BT.709 relative luminance
    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    Some(if lum >= 0.5 {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    })
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// DEC Mode 2031 enable/disable sequences for live terminal dark/light theme notifications.
#[allow(dead_code)]
pub const DEC_2031_ENABLE: &str = "\x1b[?2031h";
#[allow(dead_code)]
pub const DEC_2031_DISABLE: &str = "\x1b[?2031l";

/// Builds the DEC 2031 enable sequence (with tmux DCS passthrough copy when nested).
pub fn build_dec2031_enable_sequence(in_tmux: bool) -> String {
    if in_tmux {
        format!(
            "{DEC_2031_ENABLE}{}",
            wrap_tmux_passthrough(DEC_2031_ENABLE)
        )
    } else {
        DEC_2031_ENABLE.to_string()
    }
}

/// Builds the DEC 2031 disable sequence (with tmux DCS passthrough copy when nested).
pub fn build_dec2031_disable_sequence(in_tmux: bool) -> String {
    if in_tmux {
        format!(
            "{DEC_2031_DISABLE}{}",
            wrap_tmux_passthrough(DEC_2031_DISABLE)
        )
    } else {
        DEC_2031_DISABLE.to_string()
    }
}

/// Parses a DEC 2031 theme report (`CSI ? 997 ; 1 n` = dark, `CSI ? 997 ; 2 n` = light).
/// When multiple reports are present in a chunk, returns the latest one.
#[allow(dead_code)]
pub fn parse_dec2031_theme_report(seq: &str) -> Option<ThemeMode> {
    let dark_pos = seq.rfind("\x1b[?997;1n").or_else(|| seq.rfind("?997;1n"));
    let light_pos = seq.rfind("\x1b[?997;2n").or_else(|| seq.rfind("?997;2n"));
    match (dark_pos, light_pos) {
        (Some(d), Some(l)) => Some(if l > d {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        }),
        (Some(_), None) => Some(ThemeMode::Dark),
        (None, Some(_)) => Some(ThemeMode::Light),
        (None, None) => None,
    }
}

/// Enables `allow-passthrough on` on the outer tmux pane when running inside nested tmux.
pub fn enable_nested_passthrough() {
    if std::env::var("TMUX").is_ok_and(|v| !v.is_empty()) {
        let mut cmd = std::process::Command::new("tmux");
        cmd.args(["set", "-p"]);
        if let Ok(pane) = std::env::var("TMUX_PANE") {
            if !pane.is_empty() {
                cmd.args(["-t", &pane]);
            }
        }
        let _ = cmd
            .args(["allow-passthrough", "on"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Restores `allow-passthrough` on exit when running inside nested tmux.
pub fn restore_nested_passthrough() {
    if std::env::var("TMUX").is_ok_and(|v| !v.is_empty()) {
        let mut cmd = std::process::Command::new("tmux");
        cmd.args(["set", "-pu"]);
        if let Ok(pane) = std::env::var("TMUX_PANE") {
            if !pane.is_empty() {
                cmd.args(["-t", &pane]);
            }
        }
        let _ = cmd
            .arg("allow-passthrough")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Output produced by [`TerminalReplyFilter`] when processing a `crossterm` event.
#[derive(Debug)]
pub struct FilteredEvents {
    /// Normal user events to forward to the TUI state machine.
    pub events: Vec<Event>,
    /// Late/unsolicited OSC 11 theme mode extracted from a swallowed terminal reply.
    pub theme_mode: Option<ThemeMode>,
    /// Late/unsolicited OSC 10 foreground report sequence (`\x1b]10;...\x07`).
    pub fg_report: Option<String>,
    /// Late/unsolicited OSC 11 background report sequence (`\x1b]11;...\x07`).
    pub bg_report: Option<String>,
}

impl FilteredEvents {
    fn empty() -> Self {
        Self {
            events: Vec::new(),
            theme_mode: None,
            fg_report: None,
            bg_report: None,
        }
    }

    fn single(ev: Event) -> Self {
        Self {
            events: vec![ev],
            theme_mode: None,
            fg_report: None,
            bg_report: None,
        }
    }
}

#[derive(Debug)]
enum ReplyFilterState {
    Idle {
        last_esc_at: Option<Instant>,
    },
    /// Saw `Alt+]` (or `Esc` followed immediately by `]`) and waiting to see if `10;` or `11;` follows.
    MaybeOsc {
        buf: Vec<Event>,
        prefix: String,
        started: Instant,
    },
    /// Confirmed OSC 10/11 reply (`10;` or `11;` already matched); consuming payload until ST or BEL.
    InOsc {
        payload: String,
        started: Instant,
    },
    /// Inside `InOsc` and saw a bare `Esc` (first byte of ST `\x1b\\`).
    InOscSawEsc {
        payload: String,
        started: Instant,
    },
}

/// Filters late or unsolicited terminal OSC 10/11 color replies out of `crossterm::event::EventStream`.
///
/// `crossterm` does not parse OSC 10/11 responses and splits them into `Alt+]` followed by
/// printable key events (`10;rgb:rrrr/gggg/bbbb`, `Alt+\`). Without this filter, the `/` inside
/// `rgb:rrrr/gggg/bbbb` opens the sidebar filter box and dumps the rest of the reply into it.
pub struct TerminalReplyFilter {
    state: ReplyFilterState,
}

impl Default for TerminalReplyFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalReplyFilter {
    const MAYBE_TIMEOUT: Duration = Duration::from_millis(30);
    const OSC_TIMEOUT: Duration = Duration::from_millis(200);
    const SPLIT_ESC_WINDOW: Duration = Duration::from_millis(30);
    const MAX_PAYLOAD_LEN: usize = 64;

    pub fn new() -> Self {
        Self {
            state: ReplyFilterState::Idle { last_esc_at: None },
        }
    }

    /// Returns the deadline by which a tentative `MaybeOsc` buffer should be flushed
    /// if no further bytes arrive.
    pub fn pending_deadline(&self) -> Option<Instant> {
        match &self.state {
            ReplyFilterState::MaybeOsc { started, .. } => Some(*started + Self::MAYBE_TIMEOUT),
            ReplyFilterState::InOsc { started, .. }
            | ReplyFilterState::InOscSawEsc { started, .. } => Some(*started + Self::OSC_TIMEOUT),
            ReplyFilterState::Idle { .. } => None,
        }
    }

    /// Flushes any expired tentative buffer back to the caller as normal events.
    pub fn flush_expired(&mut self, now: Instant) -> Vec<Event> {
        match &self.state {
            ReplyFilterState::MaybeOsc { started, .. }
                if now.saturating_duration_since(*started) >= Self::MAYBE_TIMEOUT =>
            {
                let old = std::mem::replace(
                    &mut self.state,
                    ReplyFilterState::Idle { last_esc_at: None },
                );
                if let ReplyFilterState::MaybeOsc { buf, .. } = old {
                    buf
                } else {
                    Vec::new()
                }
            }
            ReplyFilterState::InOsc { started, .. }
            | ReplyFilterState::InOscSawEsc { started, .. }
                if now.saturating_duration_since(*started) >= Self::OSC_TIMEOUT =>
            {
                self.state = ReplyFilterState::Idle { last_esc_at: None };
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn is_alt_char(ev: &Event, target: char) -> bool {
        matches!(
            ev,
            Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            }) if *c == target && *modifiers == KeyModifiers::ALT
        )
    }

    fn plain_char(ev: &Event) -> Option<char> {
        match ev {
            Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            }) if *modifiers == KeyModifiers::NONE || *modifiers == KeyModifiers::SHIFT => Some(*c),
            _ => None,
        }
    }

    fn is_bel(ev: &Event) -> bool {
        matches!(
            ev,
            Event::Key(KeyEvent {
                code: KeyCode::Char('g' | 'G'),
                modifiers,
                ..
            }) if *modifiers == KeyModifiers::CONTROL
        )
    }

    fn is_bare_esc(ev: &Event) -> bool {
        matches!(
            ev,
            Event::Key(KeyEvent {
                code: KeyCode::Esc,
                modifiers,
                ..
            }) if *modifiers == KeyModifiers::NONE
        )
    }

    fn finish_osc(payload: &str) -> FilteredEvents {
        let mut out = FilteredEvents::empty();
        let seq = format!("\x1b]{payload}\x07");
        if payload.starts_with("10;") {
            out.fg_report = Some(seq);
        } else if payload.starts_with("11;") {
            out.theme_mode = parse_osc11_response(&seq);
            out.bg_report = Some(seq);
        }
        out
    }

    pub fn push(&mut self, ev: Event, now: Instant) -> FilteredEvents {
        let expired = self.flush_expired(now);
        let state = std::mem::replace(
            &mut self.state,
            ReplyFilterState::Idle { last_esc_at: None },
        );

        let mut out = match state {
            ReplyFilterState::Idle { last_esc_at } => {
                if Self::is_alt_char(&ev, ']') {
                    self.state = ReplyFilterState::MaybeOsc {
                        buf: vec![ev],
                        prefix: String::new(),
                        started: now,
                    };
                    FilteredEvents::empty()
                } else if Self::is_bare_esc(&ev) {
                    self.state = ReplyFilterState::Idle {
                        last_esc_at: Some(now),
                    };
                    FilteredEvents::single(ev)
                } else if Self::plain_char(&ev) == Some(']')
                    && last_esc_at
                        .is_some_and(|t| now.saturating_duration_since(t) <= Self::SPLIT_ESC_WINDOW)
                {
                    self.state = ReplyFilterState::MaybeOsc {
                        buf: vec![ev],
                        prefix: String::new(),
                        started: now,
                    };
                    FilteredEvents::empty()
                } else {
                    FilteredEvents::single(ev)
                }
            }
            ReplyFilterState::MaybeOsc {
                mut buf,
                mut prefix,
                started,
            } => {
                if let Some(ch) = Self::plain_char(&ev) {
                    let mut candidate = prefix.clone();
                    candidate.push(ch);
                    if candidate == "10;" || candidate == "11;" {
                        self.state = ReplyFilterState::InOsc {
                            payload: candidate,
                            started,
                        };
                        FilteredEvents::empty()
                    } else if "10;".starts_with(&candidate) || "11;".starts_with(&candidate) {
                        buf.push(ev);
                        prefix = candidate;
                        self.state = ReplyFilterState::MaybeOsc {
                            buf,
                            prefix,
                            started,
                        };
                        FilteredEvents::empty()
                    } else {
                        let mut res = self.push(ev, now);
                        buf.append(&mut res.events);
                        res.events = buf;
                        res
                    }
                } else {
                    let mut res = self.push(ev, now);
                    buf.append(&mut res.events);
                    res.events = buf;
                    res
                }
            }
            ReplyFilterState::InOsc {
                mut payload,
                started,
            } => {
                if Self::is_alt_char(&ev, '\\') || Self::is_bel(&ev) {
                    Self::finish_osc(&payload)
                } else if Self::is_bare_esc(&ev) {
                    self.state = ReplyFilterState::InOscSawEsc { payload, started };
                    FilteredEvents::empty()
                } else if let Some(ch) = Self::plain_char(&ev) {
                    if payload.len() < Self::MAX_PAYLOAD_LEN
                        && (ch.is_ascii_alphanumeric() || matches!(ch, ':' | '/' | ';' | '-' | '#'))
                    {
                        payload.push(ch);
                        self.state = ReplyFilterState::InOsc { payload, started };
                        FilteredEvents::empty()
                    } else {
                        // Unexpected character: abort OSC consumption and process normally.
                        self.push(ev, now)
                    }
                } else {
                    // Non-character event (e.g. another Alt+], Resize, Mouse, Ctrl+Q): abort and process.
                    self.push(ev, now)
                }
            }
            ReplyFilterState::InOscSawEsc { payload, .. } => {
                if Self::plain_char(&ev) == Some('\\') {
                    Self::finish_osc(&payload)
                } else {
                    let mut out = Self::finish_osc(&payload);
                    let mut next = self.push(ev, now);
                    out.events.append(&mut next.events);
                    if next.theme_mode.is_some() {
                        out.theme_mode = next.theme_mode;
                    }
                    if next.fg_report.is_some() {
                        out.fg_report = next.fg_report;
                    }
                    if next.bg_report.is_some() {
                        out.bg_report = next.bg_report;
                    }
                    out
                }
            }
        };

        if !expired.is_empty() {
            let mut combined = expired;
            combined.append(&mut out.events);
            out.events = combined;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_light_and_dark_from_osc11() {
        assert_eq!(
            parse_osc11_response("\x1b]11;rgb:1a1a/1b1b/2626\x07"),
            Some(ThemeMode::Dark)
        );
        assert_eq!(
            parse_osc11_response("\x1b]11;rgb:ffff/ffff/ffff\x1b\\"),
            Some(ThemeMode::Light)
        );
        assert_eq!(parse_osc11_response("garbage"), None);
    }

    #[test]
    fn formats_osc22_for_iterm_and_ghostty_and_tmux() {
        assert_eq!(
            format_osc22_for_mux(PointerShape::EwResize, PointerStyle::Css, Multiplexer::None)
                .as_deref(),
            Some("\x1b]22;ew-resize\x07")
        );
        assert_eq!(
            format_osc22_for_mux(PointerShape::Pointer, PointerStyle::X11, Multiplexer::None)
                .as_deref(),
            Some("\x1b]22;hand2\x07")
        );
        assert_eq!(
            format_osc22_for_mux(PointerShape::Default, PointerStyle::X11, Multiplexer::None)
                .as_deref(),
            Some("\x1b]22;left_ptr\x07")
        );
        assert_eq!(
            format_osc22_for_mux(PointerShape::EwResize, PointerStyle::X11, Multiplexer::None)
                .as_deref(),
            Some("\x1b]22;sb_h_double_arrow\x07")
        );
        assert_eq!(
            format_osc22_for_mux(
                PointerShape::Pointer,
                PointerStyle::Disabled,
                Multiplexer::None
            ),
            None
        );

        // tmux emits bare OSC 22 + DCS passthrough copy (with doubled ESC)
        assert_eq!(
            format_osc22_for_mux(PointerShape::Pointer, PointerStyle::X11, Multiplexer::Tmux)
                .as_deref(),
            Some("\x1b]22;hand2\x07\x1bPtmux;\x1b\x1b]22;hand2\x07\x1b\\")
        );
        assert_eq!(
            pointer_reset_sequence(true),
            "\x1b]22;\x07\x1bPtmux;\x1b\x1b]22;\x07\x1b\\"
        );

        // GNU screen emits bare OSC 22 + screen DCS passthrough copy
        assert_eq!(
            format_osc22_for_mux(
                PointerShape::Pointer,
                PointerStyle::Css,
                Multiplexer::Screen
            )
            .as_deref(),
            Some("\x1b]22;pointer\x07\x1bP\x1b]22;pointer\x07\x1b\\")
        );
        assert_eq!(
            pointer_reset_sequence_for_mux(Multiplexer::Screen),
            "\x1b]22;\x07\x1bP\x1b]22;\x07\x1b\\"
        );

        // Owner ruling: Corral TUI never emits I-beam (`text` or `xterm`).
        for style in [PointerStyle::Css, PointerStyle::X11] {
            for shape in [
                PointerShape::Default,
                PointerShape::Pointer,
                PointerShape::EwResize,
            ] {
                let seq = format_osc22_for_mux(shape, style, Multiplexer::None).unwrap();
                assert!(
                    !seq.contains(";text\x07"),
                    "must never emit CSS text I-beam"
                );
                assert!(
                    !seq.contains(";xterm\x07"),
                    "must never emit X11 xterm I-beam"
                );
            }
        }
    }

    #[test]
    fn detects_pointer_style_across_terminals_and_overrides() {
        // Direct iTerm2
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                term_program: Some("iTerm.app"),
                ..Default::default()
            }),
            PointerStyle::X11
        );
        // iTerm2 inside tmux / SSH (TERM_PROGRAM overwritten to tmux, LC_TERMINAL preserved)
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                term_program: Some("tmux"),
                lc_terminal: Some("iTerm2"),
                ..Default::default()
            }),
            PointerStyle::X11
        );
        // iTerm2 fallback via ITERM_SESSION_ID
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                term_program: Some("tmux"),
                iterm_session_id: Some("w0t0p0:ABC"),
                ..Default::default()
            }),
            PointerStyle::X11
        );
        // Real xterm
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                xterm_version: Some("XTerm(388)"),
                ..Default::default()
            }),
            PointerStyle::X11
        );
        // CSS-native terminals: Ghostty, kitty, WezTerm, foot
        for env in [
            PointerEnv {
                term_program: Some("ghostty"),
                ..Default::default()
            },
            PointerEnv {
                term: Some("xterm-ghostty"),
                ..Default::default()
            },
            PointerEnv {
                ghostty_resources_dir: Some("/Applications/Ghostty.app/Contents/Resources/ghostty"),
                ..Default::default()
            },
            PointerEnv {
                term_program: Some("kitty"),
                ..Default::default()
            },
            PointerEnv {
                term: Some("xterm-kitty"),
                ..Default::default()
            },
            PointerEnv {
                kitty_window_id: Some("1"),
                ..Default::default()
            },
            PointerEnv {
                term_program: Some("WezTerm"),
                ..Default::default()
            },
            PointerEnv {
                term: Some("foot-extra"),
                ..Default::default()
            },
        ] {
            assert_eq!(detect_pointer_style(&env), PointerStyle::Css, "env={env:?}");
        }
        // Explicit Ghostty TERM_PROGRAM overrides stale ITERM_SESSION_ID from an attached tmux
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                term_program: Some("ghostty"),
                iterm_session_id: Some("w0t0p0:stale"),
                ..Default::default()
            }),
            PointerStyle::Css
        );
        // Explicit CORRAL_POINTER_STYLE overrides
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                override_style: Some("css"),
                term_program: Some("iTerm.app"),
                ..Default::default()
            }),
            PointerStyle::Css
        );
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                override_style: Some("x11"),
                term_program: Some("ghostty"),
                ..Default::default()
            }),
            PointerStyle::X11
        );
        assert_eq!(
            detect_pointer_style(&PointerEnv {
                override_style: Some("off"),
                term_program: Some("iTerm.app"),
                ..Default::default()
            }),
            PointerStyle::Disabled
        );
        // Multiplexer detection
        assert_eq!(Multiplexer::detect(None, None), Multiplexer::None);
        assert_eq!(
            Multiplexer::detect(Some("/tmp/tmux-501/default,1,0"), None),
            Multiplexer::Tmux
        );
        assert_eq!(
            Multiplexer::detect(None, Some("1234.pts-0.host")),
            Multiplexer::Screen
        );
        assert_eq!(
            Multiplexer::detect(Some("/tmp/tmux,1,0"), Some("1234.pts-0")),
            Multiplexer::Tmux
        );
    }

    #[test]
    fn pointer_tracker_emits_initial_default_deduplicates_reasserts_and_resets() {
        // Regression: initial `set(Default)` MUST emit so startup overrides terminal I-beam.
        let mut tracker = PointerTracker::new(PointerStyle::X11, Multiplexer::None);
        assert_eq!(tracker.current(), None);

        let mut buf = Vec::new();
        tracker.set_to(PointerShape::Default, &mut buf);
        assert_eq!(
            String::from_utf8(buf.clone()).unwrap(),
            "\x1b]22;left_ptr\x07"
        );
        assert_eq!(tracker.current(), Some(PointerShape::Default));

        // Duplicate `set(Default)` is deduplicated (zero bytes written).
        buf.clear();
        tracker.set_to(PointerShape::Default, &mut buf);
        assert!(buf.is_empty());

        // Transition to Pointer emits hand2.
        tracker.set_to(PointerShape::Pointer, &mut buf);
        assert_eq!(String::from_utf8(buf.clone()).unwrap(), "\x1b]22;hand2\x07");

        // `reassert_to` (FocusGained) re-emits current shape even without a transition.
        buf.clear();
        tracker.reassert_to(&mut buf);
        assert_eq!(String::from_utf8(buf.clone()).unwrap(), "\x1b]22;hand2\x07");

        // `reset_to` emits empty OSC 22 and clears tracked state so next `set` emits again.
        buf.clear();
        tracker.reset_to(&mut buf);
        assert_eq!(String::from_utf8(buf.clone()).unwrap(), "\x1b]22;\x07");
        assert_eq!(tracker.current(), None);

        buf.clear();
        tracker.set_to(PointerShape::Default, &mut buf);
        assert_eq!(
            String::from_utf8(buf.clone()).unwrap(),
            "\x1b]22;left_ptr\x07"
        );

        // Disabled tracker emits nothing on set, reassert, or reset.
        let mut disabled = PointerTracker::new(PointerStyle::Disabled, Multiplexer::Tmux);
        buf.clear();
        disabled.set_to(PointerShape::Pointer, &mut buf);
        disabled.reassert_to(&mut buf);
        disabled.reset_to(&mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn encodes_osc52_base64_cleanly() {
        assert_eq!(
            build_osc52_sequence("hello", false),
            "\x1b]52;c;aGVsbG8=\x07"
        );
        assert_eq!(
            build_osc52_sequence("hi", true),
            "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"
        );
    }

    #[test]
    fn builds_and_parses_osc10_11_probes_with_tmux_passthrough() {
        let plain = build_osc10_11_probe(false);
        assert_eq!(plain, "\x1b]10;?\x07\x1b]11;?\x07\x1b[c");

        let nested = build_osc10_11_probe(true);
        assert!(nested.starts_with("\x1b]10;?\x07\x1b]11;?\x07\x1b[c"));
        assert!(nested.contains("\x1bPtmux;\x1b\x1b]10;?\x07\x1b\\"));
        assert!(nested.contains("\x1bPtmux;\x1b\x1b]11;?\x07\x1b\\"));
        assert!(nested.contains("\x1bPtmux;\x1b\x1b[c\x1b\\"));

        // Outer terminal passthrough (light) arrives after tmux cached reply (dark); last wins.
        let reply = "\x1b]10;rgb:aaaa/aaaa/aaaa\x07\x1b]11;rgb:0000/0000/0000\x07\x1b[?1;2c\
                     \x1b]10;rgb:1111/1111/1111\x1b\\\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;22c";
        assert_eq!(count_da1_responses(reply), 2);
        let colors = parse_osc10_11_response(reply).expect("colors parsed");
        assert_eq!(colors.mode, ThemeMode::Light);
        assert_eq!(
            colors.fg.as_deref(),
            Some("\x1b]10;rgb:1111/1111/1111\x1b\\")
        );
        assert_eq!(
            colors.bg.as_deref(),
            Some("\x1b]11;rgb:ffff/ffff/ffff\x1b\\")
        );
    }

    #[test]
    fn counts_da1_responses_accurately() {
        assert_eq!(count_da1_responses(""), 0);
        assert_eq!(count_da1_responses("\x1b]11;rgb:fafa/fafa/f8f8\x1b\\"), 0);
        assert_eq!(count_da1_responses("\x1b[?62;22c"), 1);
        assert_eq!(count_da1_responses("\x1b[1;2c\x1b[?64;1;2;6;9c"), 2);
        // Incomplete DA1 without final 'c' is not counted
        assert_eq!(count_da1_responses("\x1b[?62;22"), 0);
    }

    #[test]
    fn reply_filter_swallows_late_osc10_11_and_extracts_theme() {
        let mut filter = TerminalReplyFilter::new();
        let now = Instant::now();
        let key =
            |code: KeyCode, modifiers: KeyModifiers| Event::Key(KeyEvent::new(code, modifiers));

        // Exact crossterm key stream for:
        // \x1b]10;rgb:2929/2929/2f2f\x1b\\\x1b]11;rgb:fafa/fafa/f8f8\x1b\\
        let mut stream = Vec::new();
        stream.push(key(KeyCode::Char(']'), KeyModifiers::ALT));
        for ch in "10;rgb:2929/2929/2f2f".chars() {
            stream.push(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        stream.push(key(KeyCode::Char('\\'), KeyModifiers::ALT));
        stream.push(key(KeyCode::Char(']'), KeyModifiers::ALT));
        for ch in "11;rgb:fafa/fafa/f8f8".chars() {
            stream.push(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        stream.push(key(KeyCode::Char('\\'), KeyModifiers::ALT));

        let mut leaked = Vec::new();
        let mut got_fg = None;
        let mut got_bg = None;
        let mut got_mode = None;
        for ev in stream {
            let out = filter.push(ev, now);
            leaked.extend(out.events);
            if out.fg_report.is_some() {
                got_fg = out.fg_report;
            }
            if out.bg_report.is_some() {
                got_bg = out.bg_report;
            }
            if out.theme_mode.is_some() {
                got_mode = out.theme_mode;
            }
        }

        assert!(
            leaked.is_empty(),
            "OSC reply must not leak into key events: {leaked:?}"
        );
        assert_eq!(got_fg.as_deref(), Some("\x1b]10;rgb:2929/2929/2f2f\x07"));
        assert_eq!(got_bg.as_deref(), Some("\x1b]11;rgb:fafa/fafa/f8f8\x07"));
        assert_eq!(got_mode, Some(ThemeMode::Light));
    }

    #[test]
    fn reply_filter_handles_bel_and_split_esc_and_preserves_normal_keys() {
        let mut filter = TerminalReplyFilter::new();
        let now = Instant::now();
        let key =
            |code: KeyCode, modifiers: KeyModifiers| Event::Key(KeyEvent::new(code, modifiers));

        // Normal '/' passes through immediately.
        let slash = filter.push(key(KeyCode::Char('/'), KeyModifiers::NONE), now);
        assert_eq!(slash.events.len(), 1);

        // BEL-terminated dark OSC 11 reply.
        let mut leaked = Vec::new();
        let mut mode = None;
        let mut seq = vec![key(KeyCode::Char(']'), KeyModifiers::ALT)];
        seq.extend(
            "11;rgb:1a1a/1b1b/2626"
                .chars()
                .map(|c| key(KeyCode::Char(c), KeyModifiers::NONE)),
        );
        seq.push(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        for ev in seq {
            let out = filter.push(ev, now);
            leaked.extend(out.events);
            if out.theme_mode.is_some() {
                mode = out.theme_mode;
            }
        }
        assert!(leaked.is_empty());
        assert_eq!(mode, Some(ThemeMode::Dark));

        // Non-OSC Alt+] followed by 'x' flushes both keys cleanly.
        let r1 = filter.push(key(KeyCode::Char(']'), KeyModifiers::ALT), now);
        assert!(r1.events.is_empty());
        let r2 = filter.push(key(KeyCode::Char('x'), KeyModifiers::NONE), now);
        assert_eq!(r2.events.len(), 2);

        // Standalone Alt+] flushes after timeout.
        let r3 = filter.push(key(KeyCode::Char(']'), KeyModifiers::ALT), now);
        assert!(r3.events.is_empty());
        assert!(filter.pending_deadline().is_some());
        let flushed = filter.flush_expired(now + Duration::from_millis(50));
        assert_eq!(flushed.len(), 1);
    }

    #[test]
    fn builds_and_parses_dec2031_sequences_and_reports() {
        assert_eq!(build_dec2031_enable_sequence(false), "\x1b[?2031h");
        assert_eq!(
            build_dec2031_enable_sequence(true),
            "\x1b[?2031h\x1bPtmux;\x1b\x1b[?2031h\x1b\\"
        );
        assert_eq!(
            build_dec2031_disable_sequence(true),
            "\x1b[?2031l\x1bPtmux;\x1b\x1b[?2031l\x1b\\"
        );

        assert_eq!(
            parse_dec2031_theme_report("\x1b[?997;1n"),
            Some(ThemeMode::Dark)
        );
        assert_eq!(
            parse_dec2031_theme_report("\x1b[?997;2n"),
            Some(ThemeMode::Light)
        );
        assert_eq!(
            parse_dec2031_theme_report("\x1b[?997;1n\x1b[?997;2n"),
            Some(ThemeMode::Light)
        );
        assert_eq!(parse_dec2031_theme_report("noise"), None);
    }
}
