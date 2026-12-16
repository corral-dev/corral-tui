//! Real-time interactive terminal streaming (`tmux -C` persistent control channel),
//! full 19-field `PaneState` snapshot reconstruction (alternate screen + scrollback +
//! mouse/cursor modes), ordered command/output barrier, adaptive coalescing/backpressure,
//! zero-fork raw byte input (`send-keys -H` over `-C`), and host project shells (`shell.*`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};

use crate::protocol::ChannelId;

pub const DEFAULT_HISTORY_LINES: usize = 1500;
pub const MAX_HISTORY_LINES: usize = 10_000;
const COALESCE_WINDOW: Duration = Duration::from_millis(12);
const SYNC_COMPLETE_WINDOW: Duration = Duration::from_millis(4);
const COALESCE_BYPASS_BYTES: usize = 2 * 1024;
const MAX_EVENT_BYTES: usize = 256 * 1024;
const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const MAINTENANCE_TICK: Duration = Duration::from_secs(1);
const SIGWINCH_SETTLE_MS: u64 = 35;

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// Scans raw terminal bytes for DEC 2026 synchronized output markers.
/// Returns `(has_sync_end, ends_in_open_sync)`:
/// - `has_sync_end`: at least one `\x1b[?2026l` appears in `bytes`.
/// - `ends_in_open_sync`: the last sync marker in `bytes` is `\x1b[?2026h`
///   (meaning a synchronized frame is still incomplete).
fn scan_sync_markers(bytes: &[u8]) -> (bool, bool) {
    let mut last_begin: Option<usize> = None;
    let mut last_end: Option<usize> = None;
    let mut i = 0;
    while i + 8 <= bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' && bytes[i + 2] == b'?' {
            let slice = &bytes[i..i + 8];
            if slice == SYNC_BEGIN {
                last_begin = Some(i);
                i += 8;
                continue;
            }
            if slice == SYNC_END {
                last_end = Some(i);
                i += 8;
                continue;
            }
        }
        i += 1;
    }
    let has_end = last_end.is_some();
    let open = match (last_begin, last_end) {
        (Some(b), Some(e)) => b > e,
        (Some(_), None) => true,
        _ => false,
    };
    (has_end, open)
}

const STATE_FORMAT: &str = concat!(
    "#{pane_width}|#{pane_height}|#{cursor_x}|#{cursor_y}|",
    "#{cursor_flag}|#{alternate_on}|#{keypad_cursor_flag}|#{keypad_flag}|",
    "#{mouse_standard_flag}|#{mouse_button_flag}|#{mouse_all_flag}|",
    "#{mouse_sgr_flag}|#{mouse_utf8_flag}|#{insert_flag}|#{wrap_flag}|",
    "#{scroll_region_upper}|#{scroll_region_lower}|#{cursor_shape}|#{cursor_blinking}"
);

pub fn tmux_bin() -> &'static str {
    if Path::new("/opt/homebrew/bin/tmux").exists() {
        "/opt/homebrew/bin/tmux"
    } else if Path::new("/usr/local/bin/tmux").exists() {
        "/usr/local/bin/tmux"
    } else {
        "tmux"
    }
}

/// Ensures `window-size manual` is active on `socket` so attaching a `tmux -C`
/// control-mode client (which reports 80x24) never shrinks hosted panes.
pub fn ensure_manual_window_size(socket: &str) {
    static DONE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let set = DONE.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(guard) = set.lock() {
        if guard.contains(socket) {
            return;
        }
    }
    let ok = corral_tmux::tmux_cmd_for_socket(socket)
        .args(["set-option", "-g", "window-size", "manual"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        if let Ok(mut guard) = set.lock() {
            guard.insert(socket.to_string());
        }
    }
}

fn tmux_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' | '\\' | '$' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Builds OSC 11 (+ OSC 10) color report bytes from `#rrggbb` hex strings.
pub fn theme_report(background: &str, foreground: &str) -> Option<Vec<u8>> {
    fn parse_hex(raw: &str) -> Option<String> {
        let s = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
        if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let lower = s.to_ascii_lowercase();
        let r = &lower[0..2];
        let g = &lower[2..4];
        let b = &lower[4..6];
        Some(format!("{r}{r}/{g}{g}/{b}{b}"))
    }
    let bg = parse_hex(background)?;
    let mut out = format!("\x1b]11;rgb:{bg}\x07");
    if let Some(fg) = parse_hex(foreground) {
        out.push_str(&format!("\x1b]10;rgb:{fg}\x07"));
    }
    Some(out.into_bytes())
}

/// Infers whether an OSC 11 background report represents a light (`true`) or dark
/// (`false`) terminal surface using standard Rec. 601 perceived luminance.
pub fn background_is_light(osc_report: &[u8]) -> Option<bool> {
    let text = std::str::from_utf8(osc_report).ok()?;
    let marker = "\x1b]11;rgb:";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find(['\x07', '\x1b']).unwrap_or(rest.len());
    let mut parts = rest[..end].split('/');
    let parse_chan = |hex: &str| -> Option<f64> {
        if hex.len() < 2 || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let byte = u8::from_str_radix(&hex[..2], 16).ok()?;
        Some(f64::from(byte))
    };
    let r = parse_chan(parts.next()?)?;
    let g = parse_chan(parts.next()?)?;
    let b = parse_chan(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
    Some(luma >= 128.0)
}

/// Returns tmux `-e KEY=VAL` env pairs advertising 24-bit TrueColor and seeding
/// `COLORFGBG` from the client's OSC 11 background luminance when known.
pub fn theme_env_pairs(osc_report: Option<&[u8]>) -> Vec<String> {
    let mut pairs = vec!["-e".to_string(), "COLORTERM=truecolor".to_string()];
    if let Some(light) = osc_report.and_then(background_is_light) {
        pairs.push("-e".to_string());
        pairs.push(if light {
            "COLORFGBG=0;15".to_string()
        } else {
            "COLORFGBG=15;0".to_string()
        });
    }
    pairs
}

/// Delivers an initial OSC 11/10 theme report to a newly spawned pane via a
/// short-lived `tmux -C` control channel (`refresh-client -r`).
pub fn send_theme_to_pane(pane: &str, report: &[u8]) {
    if pane.trim().is_empty() || report.is_empty() {
        return;
    }
    if let Some(ctrl) = TmuxControlChannel::open(pane) {
        let _ = ctrl.send_theme(report);
        ctrl.close();
    }
}

/// Parsed 19-field tmux pane state needed to restore a reset emulator (SwiftTerm)
/// into the pane's exact cursor, alternate screen, scroll region, and mouse modes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneState {
    pub cols: u64,
    pub rows: u64,
    pub cursor_x: u64,
    pub cursor_y: u64,
    pub cursor_visible: bool,
    pub alternate: bool,
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub mouse_standard: bool,
    pub mouse_button: bool,
    pub mouse_all: bool,
    pub mouse_sgr: bool,
    pub mouse_utf8: bool,
    pub insert: bool,
    pub wrap: bool,
    pub region_upper: u64,
    pub region_lower: u64,
    pub cursor_shape: String,
    pub cursor_blinking: bool,
}

impl PaneState {
    pub fn parse(line: &str) -> Option<Self> {
        let parts: Vec<&str> = line.trim().split('|').collect();
        if parts.len() != 19 {
            return None;
        }
        let u = |idx: usize| parts[idx].parse::<u64>().unwrap_or(0);
        let b = |idx: usize| parts[idx] == "1";
        Some(Self {
            cols: u(0),
            rows: u(1),
            cursor_x: u(2),
            cursor_y: u(3),
            cursor_visible: b(4),
            alternate: b(5),
            app_cursor: b(6),
            app_keypad: b(7),
            mouse_standard: b(8),
            mouse_button: b(9),
            mouse_all: b(10),
            mouse_sgr: b(11),
            mouse_utf8: b(12),
            insert: b(13),
            wrap: b(14),
            region_upper: u(15),
            region_lower: u(16),
            cursor_shape: parts[17].to_string(),
            cursor_blinking: b(18),
        })
    }

    /// Escape sequences that put a freshly reset terminal emulator into this pane's modes.
    pub fn modes(&self) -> Vec<u8> {
        let mut out = String::with_capacity(96);
        if self.rows > 0
            && (self.region_upper != 0 || self.region_lower != self.rows.saturating_sub(1))
        {
            out.push_str(&format!(
                "\x1b[{};{}r",
                self.region_upper + 1,
                self.region_lower + 1
            ));
        }
        out.push_str(&format!(
            "\x1b[{};{}H",
            self.cursor_y + 1,
            self.cursor_x + 1
        ));
        if !self.cursor_visible {
            out.push_str("\x1b[?25l");
        }
        if self.app_cursor {
            out.push_str("\x1b[?1h");
        }
        if self.app_keypad {
            out.push_str("\x1b=");
        }
        if self.insert {
            out.push_str("\x1b[4h");
        }
        if !self.wrap {
            out.push_str("\x1b[?7l");
        }
        for (enabled, mode) in [
            (self.mouse_standard, 1000),
            (self.mouse_button, 1002),
            (self.mouse_all, 1003),
            (self.mouse_utf8, 1005),
            (self.mouse_sgr, 1006),
        ] {
            if enabled {
                out.push_str(&format!("\x1b[?{mode}h"));
            }
        }
        let shape_base = match self.cursor_shape.as_str() {
            "block" => Some(1),
            "underline" => Some(3),
            "bar" => Some(5),
            _ => None,
        };
        if let Some(base) = shape_base {
            let code = if self.cursor_blinking { base } else { base + 1 };
            out.push_str(&format!("\x1b[{code} q"));
        }
        out.into_bytes()
    }
}

/// Builds complete emulator reset + screen redraw + mode restoration bytes.
pub fn build_snapshot(
    state: &PaneState,
    main_lines: &[String],
    alt_lines: Option<&[String]>,
) -> Vec<u8> {
    let reset_line = "\x1b[0m\r\n";
    let mut out = String::with_capacity(4096);
    out.push_str("\x1b[0m\x1b[H\x1b[2J");
    out.push_str(&main_lines.join(reset_line));
    out.push_str("\x1b[0m");
    if let Some(alt) = alt_lines {
        out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
        out.push_str(&alt.join(reset_line));
        out.push_str("\x1b[0m");
    }
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(&state.modes());
    bytes
}

/// Sends arbitrary raw bytes directly to a tmux pane via subprocess fallback
/// (used only when no persistent `tmux -C` stream is attached for the key).
pub fn send_raw_terminal_bytes(pane: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let socket = corral_core::paths::socket_for_session_name(pane);
    for chunk in bytes.chunks(256) {
        let mut cmd = Command::new(tmux_bin());
        cmd.args(["-L", &socket, "send-keys", "-t", pane, "-H"]);
        for b in chunk {
            cmd.arg(format!("{b:02x}"));
        }
        let status = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .status()
            .map_err(|e| format!("failed invoking tmux send-keys -H: {e}"))?;
        if !status.success() {
            return Err(format!("tmux send-keys -H failed for pane {pane}"));
        }
    }
    Ok(())
}

/// Pastes text directly into a hosted tmux pane using a unique buffer and
/// `paste-buffer -p -d` so tmux honors the pane's live bracketed-paste mode
/// without waiting on chat-composer readiness or dialog heuristics.
pub fn paste_raw_terminal_text(pane: &str, text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    static PASTE_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = PASTE_SEQ.fetch_add(1, Ordering::Relaxed);
    let buf_name = format!("corral-paste-{}-{seq}", std::process::id());
    let socket = corral_core::paths::socket_for_session_name(pane);

    let mut load = Command::new(tmux_bin())
        .args(["-L", &socket, "load-buffer", "-b", &buf_name, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed invoking tmux load-buffer: {e}"))?;
    if let Some(mut stdin) = load.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| format!("failed writing tmux paste buffer: {e}"))?;
    }
    let load_out = load
        .wait_with_output()
        .map_err(|e| format!("failed waiting on tmux load-buffer: {e}"))?;
    if !load_out.status.success() {
        let stderr = String::from_utf8_lossy(&load_out.stderr);
        return Err(format!(
            "tmux load-buffer failed for pane {pane}: {}",
            stderr.trim()
        ));
    }

    let paste_out = Command::new(tmux_bin())
        .args([
            "-L",
            &socket,
            "paste-buffer",
            "-p",
            "-d",
            "-b",
            &buf_name,
            "-t",
            pane,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed invoking tmux paste-buffer: {e}"))?;
    if !paste_out.status.success() {
        let _ = Command::new(tmux_bin())
            .args(["-L", &socket, "delete-buffer", "-b", &buf_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let stderr = String::from_utf8_lossy(&paste_out.stderr);
        return Err(format!(
            "tmux paste-buffer failed for pane {pane}: {}",
            stderr.trim()
        ));
    }
    Ok(())
}

/// Unescapes a raw tmux control-mode `%output` / `%extended-output` byte payload.
/// Tmux encodes characters < 0x20 and `\` as 3-digit octal sequences `\ooo` while
/// passing bytes >= 0x80 (such as UTF-8 multi-byte sequences) through verbatim.
/// Operating directly on raw bytes preserves multi-byte UTF-8 characters split across
/// arbitrary `%output` chunk boundaries without `U+FFFD` replacement corruption.
pub fn unescape_tmux_control_output_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'3').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let val = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Unescapes a tmux control-mode `%output` / `%extended-output` string payload.
pub fn unescape_tmux_control_output(raw: &str) -> Vec<u8> {
    unescape_tmux_control_output_bytes(raw.as_bytes())
}

fn first_nonempty_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

fn run_tmux_lines_result(socket: &str, args: &[&str]) -> Result<Vec<String>, String> {
    let out = corral_tmux::tmux_cmd_for_socket(socket)
        .args(args)
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("spawn tmux failed: {e}"))?;
    if !out.status.success() {
        let err = first_nonempty_line(&out.stderr);
        return Err(if err.is_empty() {
            format!("tmux exited {}", out.status)
        } else {
            err
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.lines().map(str::to_string).collect())
}

/// One-shot barrier-verified snapshot with full 19-field `PaneState`, alt-screen,
/// and scrollback (used by `terminal.peek` and fallback paths), preserving the
/// exact tmux stderr on failure for diagnostics.
pub fn peek_snapshot_with_reason(
    pane: &str,
    history_lines: Option<usize>,
) -> Result<(u64, u64, Vec<u8>), String> {
    let socket = corral_core::paths::socket_for_session_name(pane);
    let hist = history_lines
        .unwrap_or(DEFAULT_HISTORY_LINES)
        .min(MAX_HISTORY_LINES);
    let hist_arg = format!("-{hist}");
    let mut last_best: Option<(u64, u64, Vec<u8>)> = None;

    for _ in 0..4 {
        let before = run_tmux_lines_result(
            &socket,
            &["display-message", "-p", "-t", pane, STATE_FORMAT],
        )
        .map_err(|e| format!("display-message: {e}"))?;
        let Some(state_line) = before.first() else {
            return Err("display-message returned empty output".to_string());
        };
        let Some(state) = PaneState::parse(state_line) else {
            return Err("invalid pane state format".to_string());
        };
        let (main, alt) = if state.alternate {
            let main = run_tmux_lines_result(
                &socket,
                &["capture-pane", "-p", "-e", "-J", "-a", "-q", "-t", pane],
            )
            .map_err(|e| format!("capture-pane -a: {e}"))?;
            let alt =
                run_tmux_lines_result(&socket, &["capture-pane", "-p", "-e", "-J", "-t", pane])
                    .map_err(|e| format!("capture-pane: {e}"))?;
            (main, Some(alt))
        } else {
            let main = run_tmux_lines_result(
                &socket,
                &[
                    "capture-pane",
                    "-p",
                    "-e",
                    "-J",
                    "-S",
                    &hist_arg,
                    "-t",
                    pane,
                ],
            )
            .map_err(|e| format!("capture-pane: {e}"))?;
            (main, None)
        };
        let after = run_tmux_lines_result(
            &socket,
            &["display-message", "-p", "-t", pane, STATE_FORMAT],
        )
        .map_err(|e| format!("display-message(after): {e}"))?;
        let data = build_snapshot(&state, &main, alt.as_deref());
        if after == before {
            return Ok((state.cols, state.rows, data));
        }
        last_best = Some((state.cols, state.rows, data));
    }
    last_best.ok_or_else(|| "snapshot unstable".to_string())
}

/// One-shot barrier-verified snapshot with full 19-field `PaneState`, alt-screen,
/// and scrollback (used by `terminal.peek` and fallback paths).
pub fn peek_snapshot(pane: &str, history_lines: Option<usize>) -> Option<(u64, u64, Vec<u8>)> {
    peek_snapshot_with_reason(pane, history_lines).ok()
}

/// Legacy helper kept for tests/callers expecting a captured ANSI string.
pub fn capture_pane_ansi(pane: &str, history_lines: Option<usize>) -> Option<String> {
    let (_, _, bytes) = peek_snapshot(pane, history_lines)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn resize_tmux_window(pane: &str, cols: u64, rows: u64) -> bool {
    let socket = corral_core::paths::socket_for_session_name(pane);
    ensure_manual_window_size(&socket);
    corral_tmux::tmux_cmd_for_socket(&socket)
        .args([
            "resize-window",
            "-t",
            pane,
            "-x",
            &cols.to_string(),
            "-y",
            &rows.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// ---------------------------------------------------------------------------
// Persistent `tmux -C` Control Channel with Ordered Command/Output Barrier
// ---------------------------------------------------------------------------

type PendingCmdReply = (Result<Vec<String>, String>, u64);

struct PendingCmd {
    tx: Option<oneshot::Sender<PendingCmdReply>>,
}

#[derive(Default)]
struct OutputBuffer {
    chunks: VecDeque<(u64, Vec<u8>)>,
    total_bytes: usize,
    overflowed: bool,
    layout_changed: bool,
    exited: bool,
}

struct TmuxControlChannel {
    pane: String,
    stdin: Mutex<Option<ChildStdin>>,
    pending: Arc<Mutex<VecDeque<PendingCmd>>>,
    alive: Arc<AtomicBool>,
    output_buf: Arc<Mutex<OutputBuffer>>,
    output_notify: Arc<Notify>,
    child: Mutex<Option<Child>>,
}

impl TmuxControlChannel {
    fn open(pane: &str) -> Option<Arc<Self>> {
        Self::open_with_reason(pane).ok()
    }

    fn open_with_reason(pane: &str) -> Result<Arc<Self>, String> {
        let socket = corral_core::paths::socket_for_session_name(pane);
        let _ = corral_tmux::ensure_truecolor_on_socket(&socket);
        ensure_manual_window_size(&socket);

        let mut child = corral_tmux::tmux_cmd_for_socket(&socket)
            .args(["-C", "attach-session", "-t", pane])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn tmux -C failed: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing stdout".to_string())?;
        let stderr = child.stderr.take();
        let first_stderr: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        if let Some(stderr_pipe) = stderr {
            let slot = first_stderr.clone();
            let _ = thread::Builder::new()
                .name(format!("tmux-err-{}", &pane[..pane.len().min(14)]))
                .spawn(move || {
                    let mut r = BufReader::new(stderr_pipe);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match r.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    if let Ok(mut guard) = slot.lock() {
                                        if guard.is_none() {
                                            *guard = Some(trimmed.chars().take(120).collect());
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
        }

        let pending: Arc<Mutex<VecDeque<PendingCmd>>> = Arc::new(Mutex::new(VecDeque::new()));
        let (init_tx, init_rx) = oneshot::channel();
        pending
            .lock()
            .unwrap()
            .push_back(PendingCmd { tx: Some(init_tx) });

        let alive = Arc::new(AtomicBool::new(true));
        let output_buf = Arc::new(Mutex::new(OutputBuffer::default()));
        let output_notify = Arc::new(Notify::new());

        let chan = Arc::new(Self {
            pane: pane.to_string(),
            stdin: Mutex::new(Some(stdin)),
            pending: pending.clone(),
            alive: alive.clone(),
            output_buf: output_buf.clone(),
            output_notify: output_notify.clone(),
            child: Mutex::new(Some(child)),
        });

        let chan_reader = chan.clone();
        thread::Builder::new()
            .name(format!("tmux-ctrl-{}", &pane[..pane.len().min(16)]))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut raw_line: Vec<u8> = Vec::with_capacity(512);
                let mut active_guard: Option<String> = None;
                let mut resp_lines: Vec<String> = Vec::new();
                let mut output_seq: u64 = 0;

                loop {
                    raw_line.clear();
                    match reader.read_until(b'\n', &mut raw_line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    // Strip trailing \r\n on raw bytes first so `%output` is NEVER
                    // dropped while a `send-keys -H` `%begin ... %end` guard is active.
                    let mut end = raw_line.len();
                    while end > 0 && (raw_line[end - 1] == b'\n' || raw_line[end - 1] == b'\r') {
                        end -= 1;
                    }
                    let trimmed_bytes = &raw_line[..end];
                    if let Some(rest) = trimmed_bytes.strip_prefix(b"%output ") {
                        if let Some(sp) = rest.iter().position(|&b| b == b' ') {
                            let raw = unescape_tmux_control_output_bytes(&rest[sp + 1..]);
                            if !raw.is_empty() {
                                output_seq += 1;
                                Self::push_output(&output_buf, &output_notify, output_seq, raw);
                            }
                        }
                        continue;
                    }
                    if let Some(rest) = trimmed_bytes.strip_prefix(b"%extended-output ") {
                        if let Some(pos) = rest.windows(3).position(|w| w == b" : ") {
                            let raw = unescape_tmux_control_output_bytes(&rest[pos + 3..]);
                            if !raw.is_empty() {
                                output_seq += 1;
                                Self::push_output(&output_buf, &output_notify, output_seq, raw);
                            }
                        }
                        continue;
                    }
                    if trimmed_bytes.starts_with(b"%layout-change ") {
                        if let Ok(mut buf) = output_buf.lock() {
                            buf.layout_changed = true;
                        }
                        output_notify.notify_one();
                        continue;
                    }

                    let line = String::from_utf8_lossy(trimmed_bytes);
                    let trimmed = line.as_ref();

                    if active_guard.is_none() {
                        if let Some(rest) = trimmed.strip_prefix("%begin ") {
                            let mut parts = rest.split_whitespace();
                            let ts = parts.next().unwrap_or("");
                            let num = parts.next().unwrap_or("");
                            active_guard = Some(format!("{ts} {num}"));
                            resp_lines.clear();
                            continue;
                        }
                        if let Some(rest) = trimmed.strip_prefix("%pause ") {
                            let pane_id = rest.trim();
                            if !pane_id.is_empty() {
                                let _ = chan_reader
                                    .send_command(&format!("refresh-client -A {pane_id}:continue"));
                            }
                            continue;
                        }
                        if trimmed == "%exit" || trimmed.starts_with("%exit ") {
                            if let Ok(mut buf) = output_buf.lock() {
                                buf.exited = true;
                            }
                            output_notify.notify_one();
                            break;
                        }
                    } else {
                        if let Some(rest) = trimmed.strip_prefix("%end ") {
                            let mut parts = rest.split_whitespace();
                            let guard = format!(
                                "{} {}",
                                parts.next().unwrap_or(""),
                                parts.next().unwrap_or("")
                            );
                            if active_guard.as_deref() == Some(guard.as_str()) {
                                active_guard = None;
                                let lines_out = std::mem::take(&mut resp_lines);
                                if let Some(req) = pending.lock().unwrap().pop_front() {
                                    if let Some(tx) = req.tx {
                                        let _ = tx.send((Ok(lines_out), output_seq));
                                    }
                                }
                                continue;
                            }
                        }
                        if let Some(rest) = trimmed.strip_prefix("%error ") {
                            let mut parts = rest.split_whitespace();
                            let guard = format!(
                                "{} {}",
                                parts.next().unwrap_or(""),
                                parts.next().unwrap_or("")
                            );
                            if active_guard.as_deref() == Some(guard.as_str()) {
                                active_guard = None;
                                let err_msg = std::mem::take(&mut resp_lines).join("\n");
                                if let Some(req) = pending.lock().unwrap().pop_front() {
                                    if let Some(tx) = req.tx {
                                        let _ = tx.send((Err(err_msg), output_seq));
                                    }
                                }
                                continue;
                            }
                        }
                        resp_lines.push(trimmed.to_string());
                    }
                }

                alive.store(false, Ordering::SeqCst);
                if let Ok(mut buf) = output_buf.lock() {
                    buf.exited = true;
                }
                output_notify.notify_one();
                let mut q = pending.lock().unwrap();
                while let Some(req) = q.pop_front() {
                    if let Some(tx) = req.tx {
                        let _ = tx.send((Err("control channel closed".to_string()), output_seq));
                    }
                }
            })
            .map_err(|e| format!("spawn tmux reader thread failed: {e}"))?;

        // Wait briefly for the initial `attach-session` %begin/%end handshake.
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut init_rx = init_rx;
        loop {
            match init_rx.try_recv() {
                Ok((Ok(_), _)) => return Ok(chan),
                Ok((Err(msg), _)) => {
                    chan.close();
                    let stderr_note = first_stderr.lock().ok().and_then(|g| g.clone());
                    return Err(stderr_note.unwrap_or(msg));
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    chan.close();
                    // Give the stderr drainer a brief moment to capture the exit line.
                    thread::sleep(Duration::from_millis(10));
                    let stderr_note = first_stderr.lock().ok().and_then(|g| g.clone());
                    return Err(stderr_note.unwrap_or_else(|| "control channel closed".to_string()));
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        chan.close();
                        let stderr_note = first_stderr.lock().ok().and_then(|g| g.clone());
                        return Err(
                            stderr_note.unwrap_or_else(|| "attach handshake timed out".to_string())
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn push_output(
        output_buf: &Mutex<OutputBuffer>,
        output_notify: &Notify,
        seq: u64,
        raw: Vec<u8>,
    ) {
        if let Ok(mut buf) = output_buf.lock() {
            buf.total_bytes += raw.len();
            if buf.total_bytes > MAX_PENDING_BYTES {
                buf.chunks.clear();
                buf.total_bytes = 0;
                buf.overflowed = true;
            } else {
                buf.chunks.push_back((seq, raw));
            }
        }
        output_notify.notify_one();
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Writes a fire-and-forget command onto the persistent `-C` stdin (zero fork/exec).
    fn send_command(&self, cmd: &str) -> bool {
        if !self.is_alive() {
            return false;
        }
        let mut stdin_guard = self.stdin.lock().unwrap();
        let Some(stdin) = stdin_guard.as_mut() else {
            return false;
        };
        self.pending
            .lock()
            .unwrap()
            .push_back(PendingCmd { tx: None });
        if writeln!(stdin, "{cmd}").is_err() || stdin.flush().is_err() {
            drop(stdin_guard);
            self.close();
            return false;
        }
        true
    }

    /// Sends a command and awaits `(lines, barrier_output_seq)` strictly ordered with `%output`.
    async fn request_ordered(&self, cmd: &str) -> Result<(Vec<String>, u64), String> {
        if !self.is_alive() {
            return Err("channel dead".to_string());
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut stdin_guard = self.stdin.lock().unwrap();
            let Some(stdin) = stdin_guard.as_mut() else {
                return Err("stdin closed".to_string());
            };
            self.pending
                .lock()
                .unwrap()
                .push_back(PendingCmd { tx: Some(tx) });
            if writeln!(stdin, "{cmd}").is_err() || stdin.flush().is_err() {
                drop(stdin_guard);
                self.close();
                return Err("write failed".to_string());
            }
        }
        match tokio::time::timeout(Duration::from_millis(1500), rx).await {
            Ok(Ok((Ok(lines), barrier))) => Ok((lines, barrier)),
            Ok(Ok((Err(e), _))) => Err(e),
            _ => Err("request timeout".to_string()),
        }
    }

    /// Sends a batch of commands in a single stdin write+flush so `tmux -C`
    /// executes them back-to-back without yielding to PTY reads in between,
    /// returning `(lines, barrier_output_seq)` for each command in order.
    async fn request_ordered_batch(
        &self,
        cmds: &[&str],
    ) -> Result<Vec<(Vec<String>, u64)>, String> {
        if !self.is_alive() {
            return Err("channel dead".to_string());
        }
        if cmds.is_empty() {
            return Ok(Vec::new());
        }
        let mut rxs = Vec::with_capacity(cmds.len());
        let mut payload = String::new();
        for cmd in cmds {
            payload.push_str(cmd);
            payload.push('\n');
        }
        {
            let mut stdin_guard = self.stdin.lock().unwrap();
            let Some(stdin) = stdin_guard.as_mut() else {
                return Err("stdin closed".to_string());
            };
            let mut pending = self.pending.lock().unwrap();
            for _ in cmds {
                let (tx, rx) = oneshot::channel();
                pending.push_back(PendingCmd { tx: Some(tx) });
                rxs.push(rx);
            }
            drop(pending);
            if stdin.write_all(payload.as_bytes()).is_err() || stdin.flush().is_err() {
                drop(stdin_guard);
                self.close();
                return Err("write failed".to_string());
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        let mut results = Vec::with_capacity(rxs.len());
        for rx in rxs {
            match tokio::time::timeout_at(deadline, rx).await {
                Ok(Ok((Ok(lines), barrier))) => results.push((lines, barrier)),
                Ok(Ok((Err(e), _))) => return Err(e),
                _ => return Err("request timeout".to_string()),
            }
        }
        Ok(results)
    }

    /// Sends raw terminal bytes (`send-keys -H`) directly over `-C` stdin (zero fork/exec!).
    fn send_raw_bytes(&self, bytes: &[u8]) -> Result<(), String> {
        use std::fmt::Write as _;
        if bytes.is_empty() {
            return Ok(());
        }
        let target = tmux_quote(&self.pane);
        for chunk in bytes.chunks(256) {
            let mut cmd = String::with_capacity(20 + target.len() + chunk.len() * 3);
            let _ = write!(cmd, "send-keys -t {target} -H");
            for b in chunk {
                let _ = write!(cmd, " {b:02x}");
            }
            if !self.send_command(&cmd) {
                return Err("control channel closed while sending input".to_string());
            }
        }
        Ok(())
    }

    fn send_resize(&self, cols: u64, rows: u64) -> bool {
        let target = tmux_quote(&self.pane);
        self.send_command(&format!("resize-window -t {target} -x {cols} -y {rows}"))
    }

    fn send_theme(&self, report: &[u8]) -> bool {
        let text = String::from_utf8_lossy(report);
        self.send_command(&format!("refresh-client -r {}", tmux_quote(&text)))
    }

    /// Captures full 19-field `PaneState` + screen with an atomic, gap-free output barrier.
    ///
    /// Pipelining `capture-pane` and the post-capture `display-message` in one stdin write
    /// ensures `tmux -C` executes them back-to-back without interleaving `%output` chunks,
    /// and always pairs the captured screen with its post-capture `PaneState` and
    /// `capture_barrier` so active TUI animations never drop mid-frame `%output`.
    async fn capture_ordered_snapshot(
        &self,
        history_lines: usize,
    ) -> Option<(PaneState, Vec<u8>, u64)> {
        let target = tmux_quote(&self.pane);
        let state_cmd = format!(
            "display-message -p -t {target} {}",
            tmux_quote(STATE_FORMAT)
        );
        let hist = history_lines.min(MAX_HISTORY_LINES);
        let main_alt_cmd = format!("capture-pane -p -e -J -a -q -t {target}");
        let alt_cmd = format!("capture-pane -p -e -J -t {target}");
        let main_hist_cmd = format!("capture-pane -p -e -J -S -{hist} -t {target}");
        let mut last_best: Option<(PaneState, Vec<u8>, u64)> = None;

        for _ in 0..4 {
            let (probe_lines, _) = self.request_ordered(&state_cmd).await.ok()?;
            let probe_state = PaneState::parse(probe_lines.first()?)?;

            let (main_lines, alt_lines, capture_barrier, after_lines, after_barrier) =
                if probe_state.alternate {
                    let mut batch = self
                        .request_ordered_batch(&[&main_alt_cmd, &alt_cmd, &state_cmd])
                        .await
                        .ok()?;
                    let (after_lines, after_barrier) = batch.pop()?;
                    let (alt_lines, capture_barrier) = batch.pop()?;
                    let (main_lines, _) = batch.pop()?;
                    (
                        main_lines,
                        Some(alt_lines),
                        capture_barrier,
                        after_lines,
                        after_barrier,
                    )
                } else {
                    let mut batch = self
                        .request_ordered_batch(&[&main_hist_cmd, &state_cmd])
                        .await
                        .ok()?;
                    let (after_lines, after_barrier) = batch.pop()?;
                    let (main_lines, capture_barrier) = batch.pop()?;
                    (
                        main_lines,
                        None,
                        capture_barrier,
                        after_lines,
                        after_barrier,
                    )
                };

            let effective_state = after_lines
                .first()
                .and_then(|line| PaneState::parse(line))
                .unwrap_or_else(|| probe_state.clone());
            let data = build_snapshot(&effective_state, &main_lines, alt_lines.as_deref());
            if after_barrier == capture_barrier
                && effective_state.alternate == probe_state.alternate
            {
                return Some((effective_state, data, capture_barrier));
            }
            last_best = Some((effective_state, data, capture_barrier));
        }
        last_best
    }

    fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let stdin = self.stdin.lock().unwrap().take();
        let child = self.child.lock().unwrap().take();
        drop(stdin);
        if let Some(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for TmuxControlChannel {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// TerminalStreamManager
// ---------------------------------------------------------------------------

fn remote_viewer_id(ch: &ChannelId) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(7 + ch.len() * 2);
    out.push_str("remote:");
    for b in ch {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Returns `true` for passive terminal responses (focus reports, OSC color replies,
/// DA/DSR replies) that must NOT steal multi-client pane sizing.
fn is_passive_terminal_input(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if bytes == b"\x1b[I" || bytes == b"\x1b[O" {
        return true;
    }
    if bytes.starts_with(b"\x1b]") {
        return true;
    }
    if (bytes.starts_with(b"\x1b[?") || bytes.starts_with(b"\x1b[>")) && bytes.ends_with(b"c") {
        return true;
    }
    if bytes.starts_with(b"\x1b[") && bytes.ends_with(b"R") && bytes.len() <= 16 {
        return true;
    }
    false
}

enum StreamCommand {
    Resize {
        cols: u64,
        rows: u64,
        active: bool,
        vote: bool,
    },
    Activate,
    ApplyDesiredSize {
        cols: u64,
        rows: u64,
    },
    ExternalResize {
        cols: u64,
        rows: u64,
    },
    Resync {
        history: usize,
        done: Option<oneshot::Sender<()>>,
    },
    Theme(Vec<u8>),
    ReturnToLatest {
        runtime: String,
    },
}

struct ActiveTerminalStream {
    pane: String,
    channel: Arc<TmuxControlChannel>,
    cmd_tx: mpsc::UnboundedSender<StreamCommand>,
    last_activate_ms: Arc<AtomicU64>,
    vote: bool,
    task: tokio::task::JoinHandle<()>,
}

/// RAII guard that suppresses intermediate `%output` frames for a pane during
/// guarded native prompt navigation and forces a fresh ordered snapshot on drop.
pub struct NavigationHoldGuard {
    holds: Arc<Mutex<HashMap<String, usize>>>,
    streams: Arc<Mutex<HashMap<(ChannelId, String), ActiveTerminalStream>>>,
    pane: String,
}

impl Drop for NavigationHoldGuard {
    fn drop(&mut self) {
        let released = if let Ok(mut guard) = self.holds.lock() {
            if let Some(cnt) = guard.get_mut(&self.pane) {
                if *cnt > 1 {
                    *cnt -= 1;
                    false
                } else {
                    guard.remove(&self.pane);
                    true
                }
            } else {
                true
            }
        } else {
            true
        };
        if released {
            if let Ok(guard) = self.streams.lock() {
                for stream in guard.values() {
                    if stream.pane == self.pane {
                        let _ = stream.cmd_tx.send(StreamCommand::Resync {
                            history: DEFAULT_HISTORY_LINES,
                            done: None,
                        });
                    }
                }
            }
        }
    }
}

fn is_nav_held(holds: &Arc<Mutex<HashMap<String, usize>>>, pane: &str) -> bool {
    holds
        .lock()
        .ok()
        .is_some_and(|g| g.get(pane).copied().unwrap_or(0) > 0)
}

/// Manages active persistent `tmux -C` streaming subscriptions keyed by
/// `(ChannelId, session_key)`. Automatically kills child `tmux -C` processes
/// on detach or channel disconnect.
#[derive(Clone, Default)]
pub struct TerminalStreamManager {
    streams: Arc<Mutex<HashMap<(ChannelId, String), ActiveTerminalStream>>>,
    nav_holds: Arc<Mutex<HashMap<String, usize>>>,
}

impl TerminalStreamManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Suppresses intermediate `%output` frames for `pane` across all attached
    /// streams until the returned guard drops, then triggers an ordered snapshot.
    pub fn begin_navigation_hold(&self, pane: &str) -> NavigationHoldGuard {
        if let Ok(mut guard) = self.nav_holds.lock() {
            *guard.entry(pane.to_string()).or_insert(0) += 1;
        }
        NavigationHoldGuard {
            holds: self.nav_holds.clone(),
            streams: self.streams.clone(),
            pane: pane.to_string(),
        }
    }

    /// Attaches a persistent `tmux -C` stream for `(ch, key)`, resizes the pane
    /// (when `active`), waits briefly for `SIGWINCH` redraw, captures a full
    /// ordered `PaneState` snapshot, pushes `snapshot` on `term:<key>`, and spawns
    /// the coalescing live output + maintenance loop.
    #[allow(clippy::too_many_arguments)]
    pub fn attach(
        &self,
        ch: ChannelId,
        key: String,
        pane: String,
        cols: u64,
        rows: u64,
        active: bool,
        vote: bool,
        theme: Option<Vec<u8>>,
        push_tx: mpsc::UnboundedSender<Value>,
    ) -> Result<(u64, u64, u64, Vec<u8>), String> {
        // Detach any prior stream for the same (ch, key) first so old events stop.
        self.detach(&ch, &key);
        let viewer_id = remote_viewer_id(&ch);
        let pid = std::process::id();
        let desired = if vote {
            corral_core::host_viewers::record_viewer(
                &pane,
                &viewer_id,
                cols.min(u16::MAX as u64) as u16,
                rows.min(u16::MAX as u64) as u16,
                pid,
                active,
            )
        } else {
            None
        };
        let (win_cols, win_rows) = desired
            .map(|(w, h)| (u64::from(w), u64::from(h)))
            .unwrap_or((cols, rows));

        let ctrl = match TmuxControlChannel::open_with_reason(&pane) {
            Ok(c) => c,
            Err(open_err) => {
                // Fallback: one-shot peek if control channel failed to open.
                // Never fabricate an empty snapshot when capture fails: doing so
                // tricks clients into `phase = .live` on a blank white screen.
                if vote && (active || desired.is_some()) {
                    resize_tmux_window(&pane, win_cols, win_rows);
                    thread::sleep(Duration::from_millis(SIGWINCH_SETTLE_MS));
                }
                let (actual_cols, actual_rows, data) =
                    match peek_snapshot_with_reason(&pane, Some(DEFAULT_HISTORY_LINES)) {
                        Ok(res) => res,
                        Err(peek_err) => {
                            return Err(format!(
                                "failed capturing tmux pane (open: {open_err}; peek: {peek_err})"
                            ));
                        }
                    };
                let snap_evt = json!({
                    "t": "evt",
                    "c": format!("term:{key}"),
                    "d": {
                        "kind": "snapshot",
                        "seq": 1,
                        "cols": actual_cols,
                        "rows": actual_rows,
                        "data": BASE64_STD.encode(&data),
                    }
                });
                let _ = push_tx.send(snap_evt);
                return Ok((actual_cols, actual_rows, 1, data));
            }
        };

        if let Some(ref report) = theme {
            let _ = ctrl.send_theme(report);
        }
        if vote
            && (active
                || desired
                    == Some((
                        cols.min(u16::MAX as u64) as u16,
                        rows.min(u16::MAX as u64) as u16,
                    )))
        {
            let _ = ctrl.send_resize(win_cols, win_rows);
            thread::sleep(Duration::from_millis(SIGWINCH_SETTLE_MS));
        }

        // Capture the initial ordered snapshot synchronously via the runtime handle
        // so the first frame is barrier-aligned with the live `%output` stream.
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<StreamCommand>();
        let term_channel = format!("term:{key}");
        let wire_seq = Arc::new(AtomicU64::new(0));

        // Take an initial snapshot via `peek_snapshot` only if we aren't inside a tokio runtime;
        // when inside tokio (normal worker path), let the spawned task emit the barrier-aligned
        // initial snapshot immediately so `attach` never blocks the caller thread!
        let ctrl_bg = ctrl.clone();
        let seq_bg = wire_seq.clone();
        let push_bg = push_tx.clone();
        let channel_bg = term_channel.clone();
        let cmd_tx_bg = cmd_tx.clone();
        let viewer_id_bg = viewer_id.clone();
        let maintenance_in_flight = Arc::new(AtomicBool::new(false));
        let last_activate_ms = Arc::new(AtomicU64::new(0));
        let nav_holds_bg = self.nav_holds.clone();

        let task = tokio::spawn(async move {
            let mut barrier: u64 = 0;
            let mut last_size: (u64, u64) = (0, 0);
            let mut my_size: (u64, u64) = (cols, rows);
            let mut history_lines = DEFAULT_HISTORY_LINES;
            let mut need_snapshot = true;
            let mut snapshot_waiters: Vec<oneshot::Sender<()>> = Vec::new();
            let mut was_nav_held = false;
            let mut last_flush_at = Instant::now() - COALESCE_WINDOW;
            let mut sync_wait_started: Option<Instant> = None;
            let mut tick = tokio::time::interval(MAINTENANCE_TICK);
            tick.tick().await;

            loop {
                let held_now = is_nav_held(&nav_holds_bg, &ctrl_bg.pane);
                if held_now {
                    was_nav_held = true;
                    // Discard intermediate navigation/scroll frames so clients hold their last good frame.
                    if let Ok(mut buf) = ctrl_bg.output_buf.lock() {
                        buf.chunks.clear();
                        buf.total_bytes = 0;
                        buf.overflowed = false;
                        buf.layout_changed = false;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(35)) => {}
                        cmd = cmd_rx.recv() => {
                            if !handle_stream_cmd(
                                cmd,
                                &ctrl_bg,
                                &cmd_tx_bg,
                                &viewer_id_bg,
                                &mut StreamCmdState {
                                    my_size: &mut my_size,
                                    last_size: &mut last_size,
                                    history_lines: &mut history_lines,
                                    need_snapshot: &mut need_snapshot,
                                    snapshot_waiters: &mut snapshot_waiters,
                                },
                            ).await {
                                break;
                            }
                        }
                    }
                    continue;
                }
                if was_nav_held {
                    was_nav_held = false;
                    need_snapshot = true;
                }

                if need_snapshot {
                    need_snapshot = false;
                    sync_wait_started = None;
                    if let Some((state, data, snap_barrier)) =
                        ctrl_bg.capture_ordered_snapshot(history_lines).await
                    {
                        barrier = snap_barrier;
                        last_size = (state.cols, state.rows);
                        if let Ok(mut buf) = ctrl_bg.output_buf.lock() {
                            buf.chunks.retain(|(s, _)| *s > barrier);
                            buf.total_bytes = buf.chunks.iter().map(|(_, b)| b.len()).sum();
                            buf.overflowed = false;
                            buf.layout_changed = false;
                        }
                        let next_seq = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
                        let evt = json!({
                            "t": "evt",
                            "c": channel_bg,
                            "d": {
                                "kind": "snapshot",
                                "seq": next_seq,
                                "cols": state.cols,
                                "rows": state.rows,
                                "data": BASE64_STD.encode(&data),
                            }
                        });
                        if push_bg.send(evt).is_err() {
                            break;
                        }
                        last_flush_at = Instant::now();
                    } else {
                        let pane_fallback = ctrl_bg.pane.clone();
                        let hist_fallback = history_lines;
                        let fallback = tokio::task::spawn_blocking(move || {
                            peek_snapshot(&pane_fallback, Some(hist_fallback))
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some((f_cols, f_rows, f_data)) = fallback {
                            last_size = (f_cols, f_rows);
                            let next_seq = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            let evt = json!({
                                "t": "evt",
                                "c": channel_bg,
                                "d": {
                                    "kind": "snapshot",
                                    "seq": next_seq,
                                    "cols": f_cols,
                                    "rows": f_rows,
                                    "data": BASE64_STD.encode(&f_data),
                                }
                            });
                            if push_bg.send(evt).is_err() {
                                break;
                            }
                            last_flush_at = Instant::now();
                        } else if !ctrl_bg.is_alive() {
                            let next_seq = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            let _ = push_bg.send(json!({
                                "t": "evt",
                                "c": channel_bg,
                                "d": {
                                    "kind": "ended",
                                    "seq": next_seq,
                                }
                            }));
                            for waiter in snapshot_waiters.drain(..) {
                                let _ = waiter.send(());
                            }
                            break;
                        } else {
                            // Transient capture miss: retry on next tick instead of leaving client blank.
                            need_snapshot = true;
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                    for waiter in snapshot_waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                    // Reset extended history back to default after one extended resync.
                    history_lines = DEFAULT_HISTORY_LINES;
                }

                // Check pending output buffer and apply DEC 2026 sync-aware adaptive coalescing.
                let (
                    pending_bytes,
                    overflowed,
                    layout_changed,
                    exited,
                    has_sync_end,
                    ends_in_open_sync,
                ) = {
                    let mut buf = ctrl_bg.output_buf.lock().unwrap();
                    let lc = buf.layout_changed;
                    buf.layout_changed = false;
                    let mut any_end = false;
                    let mut open_sync = false;
                    for (s, chunk) in &buf.chunks {
                        if *s <= barrier {
                            continue;
                        }
                        let (he, op) = scan_sync_markers(chunk);
                        if he {
                            any_end = true;
                        }
                        if op {
                            open_sync = true;
                        } else if he {
                            open_sync = false;
                        }
                    }
                    (
                        buf.total_bytes,
                        buf.overflowed,
                        lc,
                        buf.exited,
                        any_end,
                        open_sync,
                    )
                };

                if overflowed {
                    need_snapshot = true;
                    continue;
                }

                // Event-driven external resize detection: when another viewer resizes
                // the shared tmux window while an agent is continuously streaming/spinning,
                // `%layout-change` fires immediately so clients never feed wide `%output`
                // into a stale narrow SwiftTerm grid.
                if layout_changed {
                    tokio::time::sleep(Duration::from_millis(SIGWINCH_SETTLE_MS)).await;
                    need_snapshot = true;
                    continue;
                }

                if pending_bytes > 0 {
                    // 1. If a DEC 2026 synchronized frame is still open (`\x1b[?2026h` without
                    //    its closing `\x1b[?2026l`), wait briefly (up to 4ms) for the tail chunk
                    //    from `tmux -C` so SwiftTerm receives the complete frame atomically.
                    if ends_in_open_sync && pending_bytes < MAX_EVENT_BYTES {
                        let started = *sync_wait_started.get_or_insert_with(Instant::now);
                        let elapsed = started.elapsed();
                        if elapsed < SYNC_COMPLETE_WINDOW {
                            let rem = SYNC_COMPLETE_WINDOW.saturating_sub(elapsed);
                            tokio::select! {
                                _ = tokio::time::sleep(rem) => {}
                                _ = ctrl_bg.output_notify.notified() => {
                                    continue;
                                }
                                cmd = cmd_rx.recv() => {
                                    if !handle_stream_cmd(
                                        cmd,
                                        &ctrl_bg,
                                        &cmd_tx_bg,
                                        &viewer_id_bg,
                                        &mut StreamCmdState {
                                            my_size: &mut my_size,
                                            last_size: &mut last_size,
                                            history_lines: &mut history_lines,
                                            need_snapshot: &mut need_snapshot,
                                            snapshot_waiters: &mut snapshot_waiters,
                                        },
                                    ).await {
                                        break;
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    sync_wait_started = None;

                    // 2. If the buffer contains `\x1b[?2026l` (closing a synchronized redraw),
                    //    flush IMMEDIATELY (0ms delay) regardless of byte size so SwiftTerm
                    //    never sits frozen waiting for the 12ms coalescing window!
                    // 3. Otherwise apply standard 12ms / 2KB adaptive coalescing.
                    let should_wait = !has_sync_end
                        && pending_bytes < COALESCE_BYPASS_BYTES
                        && last_flush_at.elapsed() < COALESCE_WINDOW;
                    if should_wait {
                        let rem = COALESCE_WINDOW.saturating_sub(last_flush_at.elapsed());
                        tokio::select! {
                            _ = tokio::time::sleep(rem) => {}
                            _ = ctrl_bg.output_notify.notified() => {
                                continue;
                            }
                            cmd = cmd_rx.recv() => {
                                if !handle_stream_cmd(
                                    cmd,
                                    &ctrl_bg,
                                    &cmd_tx_bg,
                                    &viewer_id_bg,
                                    &mut StreamCmdState {
                                        my_size: &mut my_size,
                                        last_size: &mut last_size,
                                        history_lines: &mut history_lines,
                                        need_snapshot: &mut need_snapshot,
                                        snapshot_waiters: &mut snapshot_waiters,
                                    },
                                ).await {
                                    break;
                                }
                                continue;
                            }
                        }
                    }

                    // Drain all chunks strictly newer than `barrier`.
                    let blob = {
                        let mut buf = ctrl_bg.output_buf.lock().unwrap();
                        let mut combined = Vec::with_capacity(buf.total_bytes);
                        while let Some((s, chunk)) = buf.chunks.pop_front() {
                            if s > barrier {
                                combined.extend_from_slice(&chunk);
                            }
                        }
                        buf.total_bytes = 0;
                        combined
                    };

                    if !blob.is_empty() {
                        let mut send_failed = false;
                        for part in blob.chunks(MAX_EVENT_BYTES) {
                            let next_seq = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            let evt = json!({
                                "t": "evt",
                                "c": channel_bg,
                                "d": {
                                    "kind": "output",
                                    "seq": next_seq,
                                    "first_seq": next_seq,
                                    "data": BASE64_STD.encode(part),
                                }
                            });
                            if push_bg.send(evt).is_err() {
                                send_failed = true;
                                break;
                            }
                        }
                        if send_failed {
                            break;
                        }
                        last_flush_at = Instant::now();
                    }
                    continue;
                }

                sync_wait_started = None;

                if exited || !ctrl_bg.is_alive() {
                    let next_seq = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    let evt = json!({
                        "t": "evt",
                        "c": channel_bg,
                        "d": {
                            "kind": "ended",
                            "seq": next_seq,
                        }
                    });
                    let _ = push_bg.send(evt);
                    break;
                }

                // Idle: wait for `%output`, a control command, or the 1s maintenance tick.
                tokio::select! {
                    _ = ctrl_bg.output_notify.notified() => {}
                    cmd = cmd_rx.recv() => {
                        if !handle_stream_cmd(
                            cmd,
                            &ctrl_bg,
                            &cmd_tx_bg,
                            &viewer_id_bg,
                            &mut StreamCmdState {
                                my_size: &mut my_size,
                                last_size: &mut last_size,
                                history_lines: &mut history_lines,
                                need_snapshot: &mut need_snapshot,
                                snapshot_waiters: &mut snapshot_waiters,
                            },
                        ).await {
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        // Skip maintenance probes while the pane is actively streaming/scrolling
                        // so `display-message` and SQLite never contend with live `%output`.
                        if last_flush_at.elapsed() >= Duration::from_secs(2)
                            && maintenance_in_flight
                                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                                .is_ok()
                        {
                            let ctrl_m = ctrl_bg.clone();
                            let tx_m = cmd_tx_bg.clone();
                            let flag_m = maintenance_in_flight.clone();
                            let vid_m = viewer_id_bg.clone();
                            let pane_m = ctrl_m.pane.clone();
                            let (mw, mh) = my_size;
                            tokio::spawn(async move {
                                if vote {
                                    let _ = tokio::task::spawn_blocking(move || {
                                        corral_core::host_viewers::record_viewer(
                                            &pane_m,
                                            &vid_m,
                                            mw.min(u16::MAX as u64) as u16,
                                            mh.min(u16::MAX as u64) as u16,
                                            std::process::id(),
                                            false,
                                        )
                                    })
                                    .await;
                                }
                                let target = tmux_quote(&ctrl_m.pane);
                                if let Ok((lines, _)) = ctrl_m
                                    .request_ordered(&format!(
                                        "display-message -p -t {target} \"#{{pane_width}}|#{{pane_height}}\""
                                    ))
                                    .await
                                {
                                    if let Some(first) = lines.first() {
                                        if let Some((w_str, h_str)) = first.trim().split_once('|') {
                                            if let (Ok(w), Ok(h)) =
                                                (w_str.parse::<u64>(), h_str.parse::<u64>())
                                            {
                                                let _ = tx_m.send(StreamCommand::ExternalResize {
                                                    cols: w,
                                                    rows: h,
                                                });
                                            }
                                        }
                                    }
                                }
                                flag_m.store(false, Ordering::SeqCst);
                            });
                        }
                    }
                }
            }
            ctrl_bg.close();
        });

        if let Ok(mut guard) = self.streams.lock() {
            if let Some(old) = guard.insert(
                (ch, key),
                ActiveTerminalStream {
                    pane,
                    channel: ctrl,
                    cmd_tx,
                    last_activate_ms,
                    vote,
                    task,
                },
            ) {
                old.task.abort();
                old.channel.close();
            }
        }

        // The barrier-aligned snapshot event is emitted immediately by the stream task above.
        Ok((cols, rows, 1, Vec::new()))
    }

    /// Zero-fork hot path for `terminal.input`: writes `send-keys -H` directly
    /// onto the already-attached `tmux -C` control channel stdin (`< 0.1ms`).
    /// Returns `None` if `(ch, key)` is not currently attached on this manager.
    pub fn send_input(
        &self,
        ch: &ChannelId,
        key: &str,
        bytes: &[u8],
        passive: bool,
    ) -> Option<Result<String, String>> {
        let (pane, ctrl, cmd_tx, last_act, vote) = {
            let guard = self.streams.lock().ok()?;
            let active = guard.get(&(*ch, key.to_string()))?;
            (
                active.pane.clone(),
                active.channel.clone(),
                active.cmd_tx.clone(),
                active.last_activate_ms.clone(),
                active.vote,
            )
        };
        if !ctrl.is_alive() {
            return None;
        }
        let res = ctrl.send_raw_bytes(bytes).map(|()| pane);
        if res.is_ok() && vote && !passive && !is_passive_terminal_input(bytes) {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let prev = last_act.load(Ordering::Relaxed);
            if now_ms.saturating_sub(prev) >= 2500
                && last_act
                    .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                let _ = cmd_tx.send(StreamCommand::Activate);
            }
        }
        Some(res)
    }

    /// Resizes the pane and triggers a fresh ordered `snapshot` push on `term:<key>`.
    #[allow(clippy::too_many_arguments)]
    pub fn resize(
        &self,
        ch: &ChannelId,
        key: &str,
        pane: &str,
        cols: u64,
        rows: u64,
        active: bool,
        vote: bool,
    ) {
        if let Ok(guard) = self.streams.lock() {
            if let Some(stream) = guard.get(&(*ch, key.to_string())) {
                let _ = stream.cmd_tx.send(StreamCommand::Resize {
                    cols,
                    rows,
                    active,
                    vote: vote && stream.vote,
                });
                return;
            }
        }
        if !vote {
            return;
        }
        let viewer_id = remote_viewer_id(ch);
        let desired = corral_core::host_viewers::record_viewer(
            pane,
            &viewer_id,
            cols.min(u16::MAX as u64) as u16,
            rows.min(u16::MAX as u64) as u16,
            std::process::id(),
            active,
        );
        if let Some((w, h)) = desired {
            if active || (u64::from(w), u64::from(h)) == (cols, rows) {
                resize_tmux_window(pane, u64::from(w), u64::from(h));
            }
        } else if active {
            resize_tmux_window(pane, cols, rows);
        }
    }

    /// Injects OSC 11/10 theme report into the pane via `refresh-client -r`.
    pub fn set_theme(&self, ch: &ChannelId, key: &str, report: Vec<u8>) {
        if let Ok(guard) = self.streams.lock() {
            if let Some(stream) = guard.get(&(*ch, key.to_string())) {
                let _ = stream.cmd_tx.send(StreamCommand::Theme(report));
            }
        }
    }

    /// Triggers an ordered `snapshot` resync (with optional extended scrollback history).
    pub fn resync(
        &self,
        ch: &ChannelId,
        key: &str,
        pane: &str,
        history: Option<usize>,
        push_tx: &mpsc::UnboundedSender<Value>,
    ) -> bool {
        let hist = history
            .unwrap_or(DEFAULT_HISTORY_LINES)
            .min(MAX_HISTORY_LINES);
        if let Ok(guard) = self.streams.lock() {
            if let Some(stream) = guard.get(&(*ch, key.to_string())) {
                return stream
                    .cmd_tx
                    .send(StreamCommand::Resync {
                        history: hist,
                        done: None,
                    })
                    .is_ok();
            }
        }
        let (cols, rows, data) = peek_snapshot(pane, Some(hist)).unwrap_or((120, 36, Vec::new()));
        let evt = json!({
            "t": "evt",
            "c": format!("term:{key}"),
            "d": {
                "kind": "snapshot",
                "seq": 1,
                "cols": cols,
                "rows": rows,
                "data": BASE64_STD.encode(&data),
            }
        });
        push_tx.send(evt).is_ok()
    }

    /// Triggers an ordered `snapshot` resync and blocks briefly (up to `timeout`)
    /// until the stream has enqueued the fresh snapshot on the wire.
    pub fn resync_and_wait(
        &self,
        ch: &ChannelId,
        key: &str,
        pane: &str,
        history: Option<usize>,
        push_tx: &mpsc::UnboundedSender<Value>,
        timeout: Duration,
    ) -> bool {
        let hist = history
            .unwrap_or(DEFAULT_HISTORY_LINES)
            .min(MAX_HISTORY_LINES);
        let rx = if let Ok(guard) = self.streams.lock() {
            guard.get(&(*ch, key.to_string())).and_then(|stream| {
                let (done_tx, done_rx) = oneshot::channel();
                stream
                    .cmd_tx
                    .send(StreamCommand::Resync {
                        history: hist,
                        done: Some(done_tx),
                    })
                    .ok()
                    .map(|()| done_rx)
            })
        } else {
            None
        };
        if let Some(mut done_rx) = rx {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                match done_rx.try_recv() {
                    Ok(()) => return true,
                    Err(oneshot::error::TryRecvError::Closed) => return true,
                    Err(oneshot::error::TryRecvError::Empty) => {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            return true;
        }
        self.resync(ch, key, pane, history, push_tx)
    }

    /// Returns a live pane (normal or fullscreen alt-screen) to the latest output
    /// and pushes a fresh ordered snapshot.
    pub fn return_to_latest(
        &self,
        ch: &ChannelId,
        key: &str,
        pane: &str,
        runtime: &str,
        push_tx: &mpsc::UnboundedSender<Value>,
    ) -> bool {
        if let Ok(guard) = self.streams.lock() {
            if let Some(stream) = guard.get(&(*ch, key.to_string())) {
                return stream
                    .cmd_tx
                    .send(StreamCommand::ReturnToLatest {
                        runtime: runtime.to_string(),
                    })
                    .is_ok();
            }
        }
        let socket = corral_core::paths::socket_for_session_name(pane);
        let _ = Command::new(tmux_bin())
            .args(["-L", &socket, "send-keys", "-t", pane, "-X", "cancel"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        self.resync(ch, key, pane, None, push_tx)
    }

    pub fn detach(&self, ch: &ChannelId, key: &str) -> bool {
        let removed = self
            .streams
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&(*ch, key.to_string())));
        if let Some(active) = removed {
            active.task.abort();
            active.channel.close();
            let viewer_id = remote_viewer_id(ch);
            if let Some((w, h)) =
                corral_core::host_viewers::release_viewer(&active.pane, &viewer_id)
            {
                resize_tmux_window(&active.pane, u64::from(w), u64::from(h));
            }
            return true;
        }
        false
    }

    pub fn detach_all_for_channel(&self, ch: &ChannelId) {
        let removed: Vec<ActiveTerminalStream> = if let Ok(mut guard) = self.streams.lock() {
            let keys: Vec<(ChannelId, String)> =
                guard.keys().filter(|(c, _)| c == ch).cloned().collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        } else {
            Vec::new()
        };
        for active in removed {
            active.task.abort();
            active.channel.close();
        }
        let viewer_id = remote_viewer_id(ch);
        for (pane, (w, h)) in corral_core::host_viewers::release_all_for_viewer(&viewer_id) {
            resize_tmux_window(&pane, u64::from(w), u64::from(h));
        }
    }

    pub fn active_count(&self) -> usize {
        self.streams.lock().map(|g| g.len()).unwrap_or(0)
    }
}

struct StreamCmdState<'a> {
    my_size: &'a mut (u64, u64),
    last_size: &'a mut (u64, u64),
    history_lines: &'a mut usize,
    need_snapshot: &'a mut bool,
    snapshot_waiters: &'a mut Vec<oneshot::Sender<()>>,
}

async fn handle_stream_cmd(
    cmd: Option<StreamCommand>,
    ctrl: &Arc<TmuxControlChannel>,
    cmd_tx: &mpsc::UnboundedSender<StreamCommand>,
    viewer_id: &str,
    state: &mut StreamCmdState<'_>,
) -> bool {
    let my_size = &mut *state.my_size;
    let last_size = &mut *state.last_size;
    let history_lines = &mut *state.history_lines;
    let need_snapshot = &mut *state.need_snapshot;
    let Some(cmd) = cmd else {
        return false;
    };
    match cmd {
        StreamCommand::Resize {
            cols,
            rows,
            active,
            vote,
        } => {
            *my_size = (cols, rows);
            if !vote {
                return true;
            }
            let pane = ctrl.pane.clone();
            let vid = viewer_id.to_string();
            let desired = tokio::task::spawn_blocking(move || {
                corral_core::host_viewers::record_viewer(
                    &pane,
                    &vid,
                    cols.min(u16::MAX as u64) as u16,
                    rows.min(u16::MAX as u64) as u16,
                    std::process::id(),
                    active,
                )
            })
            .await
            .ok()
            .flatten();
            let target = desired
                .map(|(w, h)| (u64::from(w), u64::from(h)))
                .unwrap_or((cols, rows));
            if target != *last_size || (active && *last_size == (0, 0)) {
                let _ = ctrl.send_resize(target.0, target.1);
                tokio::time::sleep(Duration::from_millis(SIGWINCH_SETTLE_MS)).await;
                *need_snapshot = true;
            }
        }
        StreamCommand::Activate => {
            // Run SQLite viewer claim completely off the `%output` flush loop so
            // scrolling never stalls on disk/lock I/O.
            let pane = ctrl.pane.clone();
            let vid = viewer_id.to_string();
            let (mw, mh) = *my_size;
            let tx = cmd_tx.clone();
            tokio::task::spawn_blocking(move || {
                if let Some((w, h)) = corral_core::host_viewers::record_viewer(
                    &pane,
                    &vid,
                    mw.min(u16::MAX as u64) as u16,
                    mh.min(u16::MAX as u64) as u16,
                    std::process::id(),
                    true,
                ) {
                    let _ = tx.send(StreamCommand::ApplyDesiredSize {
                        cols: u64::from(w),
                        rows: u64::from(h),
                    });
                }
            });
        }
        StreamCommand::ApplyDesiredSize { cols, rows } => {
            if *last_size != (0, 0) && (cols, rows) != *last_size {
                let _ = ctrl.send_resize(cols, rows);
                tokio::time::sleep(Duration::from_millis(SIGWINCH_SETTLE_MS)).await;
                *need_snapshot = true;
            }
        }
        StreamCommand::ExternalResize { cols, rows } => {
            if *last_size != (0, 0) && (cols, rows) != *last_size {
                *need_snapshot = true;
            }
        }
        StreamCommand::Resync { history, done } => {
            *history_lines = (*history_lines).max(history).min(MAX_HISTORY_LINES);
            *need_snapshot = true;
            if let Some(tx) = done {
                state.snapshot_waiters.push(tx);
            }
        }
        StreamCommand::Theme(report) => {
            let _ = ctrl.send_theme(&report);
        }
        StreamCommand::ReturnToLatest { runtime } => {
            let target = tmux_quote(&ctrl.pane);
            let is_alt = ctrl
                .request_ordered(&format!(
                    "display-message -p -t {target} \"#{{alternate_on}}\""
                ))
                .await
                .ok()
                .and_then(|(lines, _)| lines.first().map(|s| s.trim() == "1"))
                .unwrap_or(false);
            if is_alt {
                match runtime.as_str() {
                    "opencode" => {
                        let _ = ctrl.send_command(&format!("send-keys -t {target} C-M-g"));
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    "pi" => {
                        let _ = ctrl.send_raw_bytes(b"\x1b[1;5F");
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    "antigravity" => {
                        let pane_name = ctrl.pane.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let cancel = AtomicBool::new(false);
                            let h = corral_tmux::prompt_nav::query_pane_height(&pane_name)
                                .unwrap_or(36);
                            corral_tmux::prompt_nav::return_to_latest_cancellable(
                                &pane_name,
                                "antigravity",
                                h,
                                &cancel,
                            );
                        })
                        .await;
                    }
                    _ => {
                        let _ = ctrl.send_command(&format!("send-keys -t {target} C-End"));
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                }
            } else {
                let _ = ctrl.send_command(&format!("send-keys -t {target} -X cancel"));
            }
            *need_snapshot = true;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Project Shells (`shell.open`, `shell.list`, `shell.close`)
// ---------------------------------------------------------------------------

const SHELL_TMUX_PREFIX: &str = "corral-shell-";

pub fn find_shell_pane_for_key(key: &str) -> Option<String> {
    let id = key.strip_prefix("shell:")?;
    if id.is_empty() {
        return None;
    }
    let tmux_name = format!("{SHELL_TMUX_PREFIX}{id}");
    let socket = corral_core::paths::socket_for_session_name(&tmux_name);
    let ok = Command::new(tmux_bin())
        .args(["-L", &socket, "has-session", "-t", &tmux_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(tmux_name)
}

pub fn list_project_shells() -> Vec<Value> {
    let socket = corral_core::paths::socket_for_session_name("corral-shell-0");
    let out = Command::new(tmux_bin())
        .args([
            "-L",
            &socket,
            "list-panes",
            "-a",
            "-F",
            "#{session_name}\t#{pane_current_path}\t#{pane_current_command}\t#{session_created}",
        ])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut shells = Vec::new();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 4 {
            continue;
        }
        let Some(id) = parts[0].strip_prefix(SHELL_TMUX_PREFIX) else {
            continue;
        };
        let cwd = parts[1].to_string();
        let command = parts[2].to_string();
        let created = parts[3].parse::<i64>().unwrap_or(0);
        let name = Path::new(&cwd)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("~")
            .to_string();
        let idle_shells = ["zsh", "bash", "fish", "sh", "-zsh", "-bash"];
        let busy = !command.is_empty() && !idle_shells.contains(&command.as_str());
        shells.push(json!({
            "key": format!("shell:{id}"),
            "project": cwd,
            "name": name,
            "cwd": cwd,
            "command": command,
            "busy": busy,
            "created": created,
        }));
    }
    shells
}

pub fn open_project_shell(cwd: &str) -> Result<Value, String> {
    open_project_shell_with_options(cwd, 120, 36, None)
}

pub fn open_project_shell_with_options(
    cwd: &str,
    cols: u16,
    rows: u16,
    theme: Option<&[u8]>,
) -> Result<Value, String> {
    let effective_cwd = if Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        corral_core::paths::home_dir().display().to_string()
    };
    let mut rand_bytes = [0u8; 4];
    let _ = getrandom::getrandom(&mut rand_bytes);
    let id = format!("{:08x}", u32::from_be_bytes(rand_bytes));
    let tmux_name = format!("{SHELL_TMUX_PREFIX}{id}");
    let socket = corral_core::paths::socket_for_session_name(&tmux_name);
    let login_shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let cols_s = cols.clamp(20, 400).to_string();
    let rows_s = rows.clamp(8, 200).to_string();
    let conf_path = corral_tmux::prepare_keepalive_server(&socket);
    let theme_env = theme_env_pairs(theme);

    let status = corral_tmux::tmux_cmd_for_socket(&socket)
        .arg("-f")
        .arg(&conf_path)
        .args([
            "new-session",
            "-d",
            "-s",
            &tmux_name,
            "-x",
            &cols_s,
            "-y",
            &rows_s,
            "-c",
            &effective_cwd,
        ])
        .args(&theme_env)
        .args([&login_shell, "-l"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed spawning shell tmux: {e}"))?;

    if !status.success() {
        return Err("tmux new-session failed for project shell".to_string());
    }
    let _ = corral_tmux::ensure_truecolor_on_socket(&socket);
    ensure_manual_window_size(&socket);
    if let Some(report) = theme {
        send_theme_to_pane(&tmux_name, report);
    }

    let name = Path::new(&effective_cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("~")
        .to_string();
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cmd_name = Path::new(&login_shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("zsh");

    Ok(json!({
        "key": format!("shell:{id}"),
        "project": effective_cwd,
        "name": name,
        "cwd": effective_cwd,
        "command": cmd_name,
        "busy": false,
        "created": created,
    }))
}

pub fn close_project_shell(key: &str) -> bool {
    let Some(pane) = find_shell_pane_for_key(key) else {
        return false;
    };
    let socket = corral_core::paths::socket_for_session_name(&pane);
    corral_core::scanner::kill_tmux_session_and_reap(&socket, &pane)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_sync_markers_detects_open_and_closed_frames() {
        assert_eq!(scan_sync_markers(b"plain text"), (false, false));
        assert_eq!(scan_sync_markers(b"\x1b[?2026hpartial"), (false, true));
        assert_eq!(
            scan_sync_markers(b"\x1b[?2026hfull\x1b[?2026l"),
            (true, false)
        );
        assert_eq!(
            scan_sync_markers(b"\x1b[?2026hframe1\x1b[?2026l\x1b[?2026hframe2"),
            (true, true)
        );
    }

    #[test]
    fn unescape_tmux_control_output_decodes_octal_escapes() {
        let raw = r"\033[32mhello\033[0m\015\012\134ok";
        let decoded = unescape_tmux_control_output(raw);
        assert_eq!(decoded, b"\x1b[32mhello\x1b[0m\r\n\\ok");
    }

    #[test]
    fn unescape_tmux_control_output_bytes_preserves_split_utf8_across_chunks() {
        let chunk1: &[u8] = &[b'\\', b'0', b'3', b'3', b'[', b'0', b'm', 0xe2, 0x94];
        let chunk2: &[u8] = &[0x80, 0xe9];
        let chunk3: &[u8] = &[0x85, 0x8d, b'\\', b'0', b'1', b'2'];
        let mut combined = Vec::new();
        combined.extend_from_slice(&unescape_tmux_control_output_bytes(chunk1));
        combined.extend_from_slice(&unescape_tmux_control_output_bytes(chunk2));
        combined.extend_from_slice(&unescape_tmux_control_output_bytes(chunk3));
        assert_eq!(combined, "\x1b[0m─配\n".as_bytes());
    }

    #[test]
    fn pane_state_restores_alt_screen_cursor_and_sgr_mouse_modes() {
        let line = "92|48|4|45|0|1|1|0|1|0|0|1|0|0|1|0|47|bar|0";
        let st = PaneState::parse(line).expect("parse PaneState");
        assert_eq!(st.cols, 92);
        assert_eq!(st.rows, 48);
        assert!(st.alternate);
        assert!(st.mouse_standard);
        assert!(st.mouse_sgr);
        assert!(!st.cursor_visible);
        let snap = build_snapshot(
            &st,
            &["main line".to_string()],
            Some(&["alt line".to_string()]),
        );
        let text = String::from_utf8_lossy(&snap);
        assert!(text.contains("\x1b[?1049h"), "must enter alternate screen");
        assert!(text.contains("\x1b[46;5H"), "must restore cursor position");
        assert!(text.contains("\x1b[?25l"), "must restore hidden cursor");
        assert!(text.contains("\x1b[?1h"), "must restore app cursor mode");
        assert!(text.contains("\x1b[?1000h"), "must restore mouse tracking");
        assert!(text.contains("\x1b[?1006h"), "must restore SGR mouse mode");
        assert!(text.contains("\x1b[6 q"), "must restore steady bar cursor");
    }

    #[test]
    fn theme_report_formats_osc_11_and_10() {
        let bytes = theme_report("#1e1e1e", "#d4d4d4").expect("valid theme");
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            "\x1b]11;rgb:1e1e/1e1e/1e1e\x07\x1b]10;rgb:d4d4/d4d4/d4d4\x07"
        );
    }

    #[test]
    fn background_is_light_and_theme_env_pairs_derive_colorfgbg() {
        let dark = theme_report("#15171b", "#e1e4e8").unwrap();
        let light = theme_report("#fafbfb", "#222926").unwrap();
        assert_eq!(background_is_light(&dark), Some(false));
        assert_eq!(background_is_light(&light), Some(true));
        assert_eq!(background_is_light(b"invalid"), None);

        assert_eq!(
            theme_env_pairs(Some(&dark)),
            vec!["-e", "COLORTERM=truecolor", "-e", "COLORFGBG=15;0"]
        );
        assert_eq!(
            theme_env_pairs(Some(&light)),
            vec!["-e", "COLORTERM=truecolor", "-e", "COLORFGBG=0;15"]
        );
        assert_eq!(theme_env_pairs(None), vec!["-e", "COLORTERM=truecolor"]);
    }

    #[test]
    fn send_raw_terminal_bytes_handles_control_keys_on_live_tmux() {
        let mut rand_bytes = [0u8; 4];
        let _ = getrandom::getrandom(&mut rand_bytes);
        let name = format!("corral-test-raw-{:08x}", u32::from_be_bytes(rand_bytes));
        let socket = corral_core::paths::socket_for_session_name(&name);
        let conf_path = corral_tmux::prepare_keepalive_server(&socket);
        let spawned = corral_tmux::tmux_cmd_for_socket(&socket)
            .arg("-f")
            .arg(&conf_path)
            .args(["new-session", "-d", "-s", &name, "/bin/sh"])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        thread::sleep(Duration::from_millis(120));
        assert!(send_raw_terminal_bytes(&name, b"\x03").is_ok());
        assert!(send_raw_terminal_bytes(&name, b"echo RAW_OK_123\r").is_ok());
        thread::sleep(Duration::from_millis(200));
        let screen = capture_pane_ansi(&name, None).unwrap_or_default();
        let _ = Command::new(tmux_bin())
            .args(["-L", &socket, "kill-session", "-t", &name])
            .status();
        assert!(
            screen.contains("RAW_OK_123"),
            "expected RAW_OK_123 in captured pane, got: {screen}"
        );
    }

    #[test]
    fn paste_raw_terminal_text_works_without_composer_readiness_on_live_tmux() {
        let mut rand_bytes = [0u8; 4];
        let _ = getrandom::getrandom(&mut rand_bytes);
        let name = format!("corral-test-paste-{:08x}", u32::from_be_bytes(rand_bytes));
        let socket = corral_core::paths::socket_for_session_name(&name);
        let conf_path = corral_tmux::prepare_keepalive_server(&socket);
        let spawned = corral_tmux::tmux_cmd_for_socket(&socket)
            .arg("-f")
            .arg(&conf_path)
            .args(["new-session", "-d", "-s", &name, "/bin/sh"])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        thread::sleep(Duration::from_millis(120));
        assert!(paste_raw_terminal_text(&name, "echo PASTE_中文_OK").is_ok());
        assert!(send_raw_terminal_bytes(&name, b"\r").is_ok());
        thread::sleep(Duration::from_millis(200));
        let screen = capture_pane_ansi(&name, None).unwrap_or_default();
        let _ = Command::new(tmux_bin())
            .args(["-L", &socket, "kill-session", "-t", &name])
            .status();
        assert!(
            screen.contains("PASTE_中文_OK"),
            "expected PASTE_中文_OK in captured pane, got: {screen}"
        );
    }

    #[test]
    fn attach_missing_pane_returns_err_without_empty_snapshot() {
        let mgr = TerminalStreamManager::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = mgr.attach(
            [7u8; 16],
            "codex:missing".to_string(),
            "corral-nonexistent-pane-deadbeef".to_string(),
            80,
            24,
            true,
            false,
            None,
            tx,
        );
        assert!(
            res.is_err(),
            "expected Err when tmux pane cannot be captured"
        );
        assert!(
            rx.try_recv().is_err(),
            "must never push a synthetic empty snapshot when capture fails"
        );
    }

    #[tokio::test]
    async fn capture_ordered_snapshot_is_atomic_during_rapid_alt_screen_animation() {
        let mut rand_bytes = [0u8; 4];
        let _ = getrandom::getrandom(&mut rand_bytes);
        let name = format!("corral-test-snap-{:08x}", u32::from_be_bytes(rand_bytes));
        let socket = corral_core::paths::socket_for_session_name(&name);
        let conf_path = corral_tmux::prepare_keepalive_server(&socket);
        // Simulate an actively animating alternate-screen TUI (like Antigravity shimmer).
        let script = r#"python3 -c '
import sys, time
sys.stdout.write("\x1b[?1049h\x1b[2J\x1b[H")
for i in range(120):
    sys.stdout.write(f"\x1b[?2026h\x1b[3;1HFrame {i:03d} shimmer\x1b[K\x1b[10;3H\x1b[?2026l")
    sys.stdout.flush()
    time.sleep(0.015)
time.sleep(2)
'"#;
        let spawned = corral_tmux::tmux_cmd_for_socket(&socket)
            .arg("-f")
            .arg(&conf_path)
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "-x",
                "53",
                "-y",
                "20",
                "/bin/sh",
                "-c",
                script,
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        tokio::time::sleep(Duration::from_millis(180)).await;
        let ctrl = TmuxControlChannel::open(&name).expect("control channel");
        let snap = ctrl.capture_ordered_snapshot(DEFAULT_HISTORY_LINES).await;
        ctrl.close();
        let _ = Command::new(tmux_bin())
            .args(["-L", &socket, "kill-session", "-t", &name])
            .status();

        let (state, data, _barrier) = snap.expect("atomic snapshot during animation");
        assert_eq!(state.cols, 53);
        assert_eq!(state.rows, 20);
        assert!(state.alternate, "expected alternate screen state");
        let text = String::from_utf8_lossy(&data);
        assert!(
            text.contains("Frame ") && text.contains("shimmer"),
            "expected captured alt-screen animation frame, got: {text}"
        );
    }
}
