//! Runtime-agnostic tmux capture, key injection, input locking, ANSI stripping,
//! and unified screen-settling primitives.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::{
    capture_pane, get_or_open_channel, tmux_cmd_for_socket, tmux_quote, tmux_socket_name, PaneState,
};

use super::PromptJumpResult;

pub const SGR_WHEEL_DOWN: &str = "\x1b[<65;3;3M";

/// Whether a capture needs raw SGR escapes (`capture-pane -e`) or plain text only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureKind {
    Plain,
    Styled,
}

/// One captured viewport frame. `styled` is `Some(...)` only when captured with `CaptureKind::Styled`.
#[derive(Clone, Debug)]
pub struct ScreenFrame {
    pub plain: String,
    pub styled: Option<String>,
}

impl ScreenFrame {
    pub fn from_plain(plain: String) -> Self {
        Self {
            plain,
            styled: None,
        }
    }

    pub fn from_styled(styled: String) -> Self {
        let plain = strip_ansi_sequences(&styled);
        Self {
            plain,
            styled: Some(styled),
        }
    }
}

#[derive(Clone, Copy)]
pub enum CaptureMode {
    Visible,
    VisibleStyled,
    HistoryRaw,
    HistoryJoined,
}

fn socket_cmd(tmux_name: &str) -> std::process::Command {
    let sock = corral_core::paths::socket_for_session_name(tmux_name);
    tmux_cmd_for_socket(&sock)
}

fn pooled_channel(tmux_name: &str) -> Option<std::sync::Arc<crate::ControlChannel>> {
    let sock = corral_core::paths::socket_for_session_name(tmux_name);
    if sock == tmux_socket_name() {
        get_or_open_channel(tmux_name)
    } else {
        None
    }
}

fn acquire_pane_input_lock(tmux_name: &str) -> Option<seshctl_core::terminal::PaneInputLockGuard> {
    if tmux_name.is_empty() || tmux_name == "__demo_live__" {
        return None;
    }
    corral_core::control::bound_asc_backend(tmux_name)
        .acquire_pane_lock(tmux_name)
        .ok()
}

/// Queries live `(alternate_on, history_size, pane_width, pane_height)` for a hosted pane.
pub fn query_pane_nav_info(tmux_name: &str) -> Option<(bool, usize, u16, u16)> {
    let fmt = "#{alternate_on}\t#{history_size}\t#{pane_width}\t#{pane_height}";
    let raw = if let Some(ch) = pooled_channel(tmux_name) {
        ch.request(
            &format!("display-message -t {} -p \"{fmt}\"", tmux_quote(tmux_name)),
            Duration::from_millis(400),
        )
        .ok()
    } else {
        None
    }
    .or_else(|| {
        let out = socket_cmd(tmux_name)
            .args(["display-message", "-t", tmux_name, "-p", fmt])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    let mut parts = raw.trim().split('\t');
    let alt = parts.next()? == "1";
    let hist = parts.next()?.parse().ok()?;
    let width = parts.next()?.parse().ok()?;
    let height = parts.next()?.parse().ok()?;
    Some((alt, hist, width, height))
}

/// Convenience helper returning just the current live pane height.
pub fn query_pane_height(tmux_name: &str) -> Option<u16> {
    query_pane_nav_info(tmux_name).map(|(_, _, _, h)| h)
}

/// Bound handle for driving a single hosted tmux pane during prompt navigation.
#[derive(Clone, Copy)]
pub struct PaneSession<'a> {
    pub tmux_name: &'a str,
    pub pane_height: u16,
}

impl<'a> PaneSession<'a> {
    pub fn new(tmux_name: &'a str, pane_height: u16) -> Self {
        Self {
            tmux_name,
            pane_height,
        }
    }

    pub fn capture_raw(&self, mode: CaptureMode) -> Option<String> {
        let cmd = match mode {
            CaptureMode::Visible => format!("capture-pane -t {} -p", tmux_quote(self.tmux_name)),
            CaptureMode::VisibleStyled => {
                format!("capture-pane -t {} -p -e", tmux_quote(self.tmux_name))
            }
            CaptureMode::HistoryRaw => {
                format!("capture-pane -t {} -p -S -", tmux_quote(self.tmux_name))
            }
            CaptureMode::HistoryJoined => {
                format!("capture-pane -t {} -p -J -S -", tmux_quote(self.tmux_name))
            }
        };
        if let Some(ch) = pooled_channel(self.tmux_name) {
            if let Ok(s) = ch.request(&cmd, Duration::from_millis(600)) {
                return Some(s);
            }
        }
        let mut args = vec!["capture-pane", "-t", self.tmux_name, "-p"];
        match mode {
            CaptureMode::Visible => {}
            CaptureMode::VisibleStyled => args.push("-e"),
            CaptureMode::HistoryRaw => {
                args.push("-S");
                args.push("-");
            }
            CaptureMode::HistoryJoined => {
                args.push("-J");
                args.push("-S");
                args.push("-");
            }
        }
        let out = socket_cmd(self.tmux_name).args(&args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn capture_frame(&self, kind: CaptureKind) -> Option<ScreenFrame> {
        match kind {
            CaptureKind::Plain => self
                .capture_raw(CaptureMode::Visible)
                .map(ScreenFrame::from_plain),
            CaptureKind::Styled => self
                .capture_raw(CaptureMode::VisibleStyled)
                .map(ScreenFrame::from_styled),
        }
    }

    pub fn capture_final(&self, history_offset: usize) -> PromptJumpResult {
        match capture_pane(self.tmux_name, history_offset, self.pane_height) {
            Some((raw_ansi, state)) => PromptJumpResult::Found {
                history_offset,
                raw_ansi,
                state,
            },
            None => PromptJumpResult::Failed("capture_failed".into()),
        }
    }

    pub fn capture_pane_raw(&self, history_offset: usize) -> Option<(String, PaneState)> {
        capture_pane(self.tmux_name, history_offset, self.pane_height)
    }

    pub fn send_key(&self, key_name: &str) {
        let _lock = acquire_pane_input_lock(self.tmux_name);
        if let Some(ch) = pooled_channel(self.tmux_name) {
            if ch.command(&format!(
                "send-keys -t {} {key_name}",
                tmux_quote(self.tmux_name)
            )) {
                return;
            }
        }
        let _ = socket_cmd(self.tmux_name)
            .args(["send-keys", "-t", self.tmux_name, key_name])
            .output();
    }

    pub fn send_key_burst(&self, key_name: &str, count: usize) {
        if count == 0 {
            return;
        }
        let _lock = acquire_pane_input_lock(self.tmux_name);
        let repeated = vec![key_name; count].join(" ");
        if let Some(ch) = pooled_channel(self.tmux_name) {
            if ch.command(&format!(
                "send-keys -t {} {repeated}",
                tmux_quote(self.tmux_name)
            )) {
                return;
            }
        }
        let mut args = vec!["send-keys", "-t", self.tmux_name];
        for _ in 0..count {
            args.push(key_name);
        }
        let _ = socket_cmd(self.tmux_name).args(&args).output();
    }

    pub fn send_bytes(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let _lock = acquire_pane_input_lock(self.tmux_name);
        if let Some(ch) = pooled_channel(self.tmux_name) {
            let target = tmux_quote(self.tmux_name);
            let mut ok = true;
            for chunk in text.as_bytes().chunks(256) {
                let mut cmd = String::with_capacity(20 + target.len() + chunk.len() * 3);
                let _ = write!(cmd, "send-keys -t {target} -H");
                for b in chunk {
                    let _ = write!(cmd, " {b:02x}");
                }
                if !ch.command(&cmd) {
                    ok = false;
                    break;
                }
            }
            if ok {
                return;
            }
        }
        for chunk in text.as_bytes().chunks(256) {
            let mut args: Vec<String> = vec![
                "send-keys".into(),
                "-t".into(),
                self.tmux_name.into(),
                "-H".into(),
            ];
            for b in chunk {
                args.push(format!("{b:02x}"));
            }
            let _ = socket_cmd(self.tmux_name).args(&args).output();
        }
    }

    pub fn send_bytes_burst(&self, seq: &str, count: usize) {
        if count == 0 || seq.is_empty() {
            return;
        }
        self.send_bytes(&seq.repeat(count));
    }

    /// Polls until `pred(&frame.plain)` holds or `timeout` / `cancel` fires.
    pub fn wait_until<F>(
        &self,
        kind: CaptureKind,
        timeout: Duration,
        cancel: &AtomicBool,
        pred: F,
    ) -> Result<ScreenFrame, PromptJumpResult>
    where
        F: Fn(&str) -> bool,
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cancel.load(Ordering::Relaxed) {
                return Err(PromptJumpResult::Failed("cancelled".into()));
            }
            if let Some(frame) = self.capture_frame(kind) {
                if pred(&frame.plain) {
                    return Ok(frame);
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        Err(PromptJumpResult::Failed("screen_timeout".into()))
    }

    /// Unified screen-settle primitive for both plain and styled captures.
    ///
    /// When `before_view` is `Some`, waits up to `change_wait` for `view_fn(&frame.plain)` to
    /// diverge; then waits until `view_fn` stays unchanged for `quiet_window` (capped at 1.2s).
    pub fn wait_settled<F>(
        &self,
        kind: CaptureKind,
        before_view: Option<&str>,
        change_wait: Duration,
        quiet_window: Duration,
        cancel: &AtomicBool,
        view_fn: F,
    ) -> Result<ScreenFrame, PromptJumpResult>
    where
        F: Fn(&str) -> String,
    {
        let mut frame = if let Some(prev) = before_view {
            match self.wait_until(kind, change_wait, cancel, |plain| view_fn(plain) != prev) {
                Ok(f) => f,
                Err(PromptJumpResult::Failed(r)) if r == "cancelled" => {
                    return Err(PromptJumpResult::Failed(r));
                }
                Err(_) => {
                    return self
                        .capture_frame(kind)
                        .ok_or_else(|| PromptJumpResult::Failed("capture_failed".into()));
                }
            }
        } else {
            self.capture_frame(kind)
                .ok_or_else(|| PromptJumpResult::Failed("capture_failed".into()))?
        };

        let mut last_view = view_fn(&frame.plain);
        let mut quiet_since = Instant::now();
        let max_deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < max_deadline {
            if cancel.load(Ordering::Relaxed) {
                return Err(PromptJumpResult::Failed("cancelled".into()));
            }
            if quiet_since.elapsed() >= quiet_window {
                return Ok(frame);
            }
            thread::sleep(Duration::from_millis(2));
            if let Some(cur) = self.capture_frame(kind) {
                let cur_view = view_fn(&cur.plain);
                if cur_view != last_view {
                    frame = cur;
                    last_view = cur_view;
                    quiet_since = Instant::now();
                }
            }
        }
        Ok(frame)
    }
}

/// Returns `true` when `line` is a horizontal box-drawing divider (`─{10,}`).
pub fn is_horizontal_divider(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 10 && t.chars().all(|c| c == '─')
}

/// Strips ANSI CSI/OSC/DCS escape sequences, leaving plain visible text.
pub fn strip_ansi_sequences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            } else if i + 1 < bytes.len()
                && matches!(bytes[i + 1], b']' | b'P' | b'X' | b'^' | b'_')
            {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            } else {
                i += 2.min(bytes.len() - i);
                continue;
            }
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Strips trailing Unicode `…` or ASCII `...` truncation suffixes from pinned headers.
pub fn strip_ellipsis_suffix(s: &str) -> &str {
    s.trim_end_matches('…')
        .strip_suffix("...")
        .unwrap_or_else(|| s.trim_end_matches('…'))
}

/// Removes all Unicode whitespace characters from `s`.
pub fn compact_no_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Cuts a plain screen above the bottom-most composer bordered by two `─` dividers.
/// When `require_prompt_marker` is `true`, prefers the divider pair enclosing a `>` / `❯` row
/// so extra status/swarm dividers below the composer do not shift the cut.
pub fn cut_above_bordered_composer(
    plain_lines: &[&str],
    require_prompt_marker: bool,
) -> Option<usize> {
    let seps: Vec<usize> = plain_lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| is_horizontal_divider(l).then_some(i))
        .collect();
    if require_prompt_marker {
        let composer_top = seps.windows(2).rev().find_map(|pair| {
            let (top, bot) = (pair[0], pair[1]);
            let has_input = plain_lines[top + 1..bot].iter().any(|l| {
                let t = l.trim_start();
                t.starts_with('>') || t.starts_with('❯')
            });
            has_input.then_some(top)
        });
        if composer_top.is_some() {
            return composer_top;
        }
    }
    (seps.len() >= 2).then(|| seps[seps.len() - 2])
}
