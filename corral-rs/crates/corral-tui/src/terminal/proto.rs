//! Terminal escape protocols:
//! - OSC 10+11 foreground/background color query (bounded startup theme detection + tmux DCS passthrough + tcflush)
//! - DEC Mode 2031 live dark/light theme notifications (`CSI ? 997 ; 1|2 n`)
//! - OSC 22 pointer shapes (CSS vs iTerm2/xterm X11 names + tmux DCS passthrough + clean exit reset)
//! - OSC 52 clipboard copy (pure-Rust Base64 + tmux DCS passthrough)

use crate::core::theme::ThemeMode;
#[cfg(unix)]
use std::io::Read;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerShape {
    Default,
    Pointer,
    EwResize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerStyle {
    Css,
    X11,
}

pub struct PointerTracker {
    style: PointerStyle,
    in_tmux: bool,
    current: PointerShape,
}

impl PointerTracker {
    pub fn from_env() -> Self {
        let term_prog = std::env::var("TERM_PROGRAM")
            .unwrap_or_default()
            .to_lowercase();
        let lc_terminal = std::env::var("LC_TERMINAL")
            .unwrap_or_default()
            .to_lowercase();
        let has_xterm = std::env::var("XTERM_VERSION").is_ok_and(|v| !v.is_empty());
        let style = if term_prog.contains("iterm")
            || lc_terminal.contains("iterm")
            || term_prog.contains("apple_terminal")
            || has_xterm
        {
            PointerStyle::X11
        } else {
            PointerStyle::Css
        };
        let in_tmux = std::env::var("TMUX").is_ok_and(|v| !v.is_empty());
        Self {
            style,
            in_tmux,
            current: PointerShape::Default,
        }
    }

    pub fn set(&mut self, shape: PointerShape) {
        if shape == self.current {
            return;
        }
        self.current = shape;
        let seq = format_osc22(shape, self.style, self.in_tmux);
        let mut out = io::stdout();
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }

    pub fn reset(&mut self) {
        self.current = PointerShape::Default;
        let seq = pointer_reset_sequence(self.in_tmux);
        let mut out = io::stdout();
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }
}

pub fn pointer_reset_sequence(in_tmux: bool) -> String {
    let raw = "\x1b]22;\x07";
    if in_tmux {
        wrap_tmux_passthrough(raw)
    } else {
        raw.to_string()
    }
}

fn format_osc22(shape: PointerShape, style: PointerStyle, in_tmux: bool) -> String {
    let name = match (style, shape) {
        (PointerStyle::Css, PointerShape::Default) => "default",
        (PointerStyle::Css, PointerShape::Pointer) => "pointer",
        (PointerStyle::Css, PointerShape::EwResize) => "ew-resize",
        (PointerStyle::X11, PointerShape::Default) => "left_ptr",
        (PointerStyle::X11, PointerShape::Pointer) => "hand2",
        (PointerStyle::X11, PointerShape::EwResize) => "sb_h_double_arrow",
    };
    let raw = format!("\x1b]22;{name}\x07");
    if in_tmux {
        wrap_tmux_passthrough(&raw)
    } else {
        raw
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

/// Builds the OSC 10+11 color query, adding tmux DCS passthrough copies when `$TMUX` is active.
pub fn build_osc10_11_probe(in_tmux: bool) -> String {
    let raw = "\x1b]10;?\x07\x1b]11;?\x07";
    if in_tmux {
        format!(
            "{raw}{}{}",
            wrap_tmux_passthrough("\x1b]10;?\x07"),
            wrap_tmux_passthrough("\x1b]11;?\x07")
        )
    } else {
        raw.to_string()
    }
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

    let deadline = Instant::now() + Duration::from_millis(250);
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 128];

    while Instant::now() < deadline {
        if String::from_utf8_lossy(&buf).matches("rgb:").count() >= 2 {
            break;
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(50) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, rem) };
        if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
            if let Ok(n) = io::stdin().read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
        }
    }

    // Brief settle window so late tmux DCS passthrough replies are drained instead of
    // leaking into the TUI's subsequent keyboard input loop.
    let settle_budget = if in_tmux { 120 } else { 30 };
    let settle_dl = Instant::now() + Duration::from_millis(settle_budget);
    while Instant::now() < settle_dl {
        let rem = settle_dl
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(30) as libc::c_int;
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
        let _ = std::process::Command::new("tmux")
            .args(["set", "-p", "allow-passthrough", "on"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Restores `allow-passthrough` on exit when running inside nested tmux.
pub fn restore_nested_passthrough() {
    if std::env::var("TMUX").is_ok_and(|v| !v.is_empty()) {
        let _ = std::process::Command::new("tmux")
            .args(["set", "-pu", "allow-passthrough"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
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
            format_osc22(PointerShape::EwResize, PointerStyle::Css, false),
            "\x1b]22;ew-resize\x07"
        );
        assert_eq!(
            format_osc22(PointerShape::Pointer, PointerStyle::X11, false),
            "\x1b]22;hand2\x07"
        );
        assert_eq!(
            pointer_reset_sequence(true),
            "\x1bPtmux;\x1b\x1b]22;\x07\x1b\\"
        );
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
        assert_eq!(plain, "\x1b]10;?\x07\x1b]11;?\x07");

        let nested = build_osc10_11_probe(true);
        assert!(nested.starts_with("\x1b]10;?\x07\x1b]11;?\x07"));
        assert!(nested.contains("\x1bPtmux;\x1b\x1b]10;?\x07\x1b\\"));
        assert!(nested.contains("\x1bPtmux;\x1b\x1b]11;?\x07\x1b\\"));

        // Outer terminal passthrough (light) arrives after tmux cached reply (dark); last wins.
        let reply = "\x1b]10;rgb:aaaa/aaaa/aaaa\x07\x1b]11;rgb:0000/0000/0000\x07\
                     \x1b]10;rgb:1111/1111/1111\x1b\\\x1b]11;rgb:ffff/ffff/ffff\x1b\\";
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
