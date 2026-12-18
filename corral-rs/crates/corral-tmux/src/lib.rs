//! Shared `tmux -C` control-channel pool, octal unescaper, pane state query, and
//! window resize primitives for Corral (`corral-tui` and `corral-remote`).

pub mod prompt_nav;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

pub use corral_core::paths::KEEPALIVE_SOCKET;

pub const MAX_CHANNELS: usize = 8;
pub const MIN_HOST_WIDTH: u16 = 40;
pub const MIN_HOST_HEIGHT: u16 = 10;

/// Callback invoked with `(tmux_name, bytes)` on each `%output` frame.
pub type OutputCallback = Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>;

/// Live byte stream event emitted by `tmux -C` `%output` / `%extended-output` lines.
#[derive(Clone, Debug)]
pub enum TmuxStreamEvent {
    OutputBytes { tmux_name: String, bytes: Vec<u8> },
}

/// Snapshot of tmux pane cursor, mouse reporting, and scrollback state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneState {
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub mouse_any_flag: bool,
    pub history_size: usize,
    pub cursor_visible: bool,
    pub alternate_on: bool,
    pub pane_width: u16,
    pub pane_height: u16,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            cursor_x: 0,
            cursor_y: 0,
            mouse_any_flag: false,
            history_size: 0,
            cursor_visible: true,
            alternate_on: false,
            pane_width: 0,
            pane_height: 0,
        }
    }
}

/// Metadata for a live Corral-hosted tmux session on the keepalive socket.
#[derive(Clone, Debug)]
pub struct LiveHostEntry {
    pub tmux_name: String,
    pub runtime: String,
    pub ident: String,
    pub cwd: String,
    pub activity_ts: f64,
}

/// Parsed protocol frame from a `tmux -C` control-mode stdout stream.
#[derive(Debug, PartialEq, Eq)]
pub enum ControlLine {
    Begin(String),
    End(String),
    Error(String),
    Output(Vec<u8>),
    Pause(String),
    Exit,
    Data(String),
}

static STREAM_SINK: OnceLock<Mutex<Option<UnboundedSender<TmuxStreamEvent>>>> = OnceLock::new();

/// Registers the process-wide sink that receives live `%output` byte chunks
/// from pooled `ControlChannel` readers.
pub fn register_stream_sink(tx: UnboundedSender<TmuxStreamEvent>) {
    let lock = STREAM_SINK.get_or_init(|| Mutex::new(None));
    *lock.lock().unwrap() = Some(tx);
}

fn emit_stream_bytes(tmux_name: &str, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    if let Some(lock) = STREAM_SINK.get() {
        if let Some(tx) = lock.lock().unwrap().as_ref() {
            let _ = tx.send(TmuxStreamEvent::OutputBytes {
                tmux_name: tmux_name.to_string(),
                bytes,
            });
        }
    }
}

/// Resolves the `tmux`-compatible executable path (`psmux.exe` / `tmux.exe` on Windows).
pub fn tmux_bin() -> &'static str {
    corral_core::paths::resolve_tmux_bin()
}

/// Returns the active Corral tmux socket name (`CORRAL_TMUX_SOCKET` / `SC_TMUX_SOCKET` or default).
pub fn tmux_socket_name() -> String {
    corral_core::paths::corral_env("TMUX_SOCKET").unwrap_or_else(|| KEEPALIVE_SOCKET.to_string())
}

/// Sanitizes the child environment for spawning `tmux` so host-poisoned settings
/// (`LD_LIBRARY_PATH`, `RUNNER_TRACKING_ID`, workspace `TMUX_TMPDIR`, non-UTF-8 `LANG`)
/// never break keepalive servers (port of legacy `corral.keepalive.tmux_env`).
pub fn apply_tmux_env(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("LD_LIBRARY_PATH");
    cmd.env_remove("RUNNER_TRACKING_ID");
    #[cfg(unix)]
    cmd.env("TMUX_TMPDIR", "/tmp");
    cmd.env("PATH", corral_core::shell_env::resolved_path());
    let lang = std::env::var("LANG")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !lang.contains("utf-8") && !lang.contains("utf8") {
        cmd.env("LANG", "C.UTF-8");
        cmd.env("LC_ALL", "C.UTF-8");
    }
    if std::env::var("COLORTERM")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        cmd.env("COLORTERM", "truecolor");
    }
    cmd
}

/// Builds a `tmux -L <socket>` command bound to the active Corral socket.
pub fn tmux_cmd() -> Command {
    let mut cmd = Command::new(tmux_bin());
    cmd.args(["-L", &tmux_socket_name()]);
    apply_tmux_env(&mut cmd);
    cmd
}

/// Builds a `tmux -L <socket>` command bound to an explicit socket name.
pub fn tmux_cmd_for_socket(socket: &str) -> Command {
    let mut cmd = Command::new(tmux_bin());
    cmd.args(["-L", socket]);
    apply_tmux_env(&mut cmd);
    cmd
}

/// Quotes a string argument for a `tmux -C` control-mode command line.
pub fn tmux_quote(s: &str) -> String {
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

/// Unescapes raw `tmux -C` `%output` / `%extended-output` byte payloads.
/// Operating directly on `&[u8]` preserves multi-byte UTF-8 sequences split across
/// consecutive `%output` frames without `U+FFFD` corruption.
pub fn unescape_tmux_octal_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Unescapes `tmux -C` `%output` / `%extended-output` 3-digit octal sequences (`\033` -> `0x1b`).
pub fn unescape_tmux_octal(input: &str) -> Vec<u8> {
    unescape_tmux_octal_bytes(input.as_bytes())
}

/// Parses a single line emitted by `tmux -C` stdout into a typed `ControlLine`.
pub fn parse_control_line(line: &str) -> ControlLine {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if let Some(rest) = trimmed.strip_prefix("%begin ") {
        let mut parts = rest.split_whitespace();
        let ts = parts.next().unwrap_or("");
        let num = parts.next().unwrap_or("");
        return ControlLine::Begin(format!("{ts} {num}"));
    }
    if let Some(rest) = trimmed.strip_prefix("%end ") {
        let mut parts = rest.split_whitespace();
        let ts = parts.next().unwrap_or("");
        let num = parts.next().unwrap_or("");
        return ControlLine::End(format!("{ts} {num}"));
    }
    if let Some(rest) = trimmed.strip_prefix("%error ") {
        let mut parts = rest.split_whitespace();
        let ts = parts.next().unwrap_or("");
        let num = parts.next().unwrap_or("");
        return ControlLine::Error(format!("{ts} {num}"));
    }
    if let Some(rest) = trimmed.strip_prefix("%output ") {
        if let Some((_, payload)) = rest.split_once(' ') {
            return ControlLine::Output(unescape_tmux_octal(payload));
        }
        return ControlLine::Output(Vec::new());
    }
    if let Some(rest) = trimmed.strip_prefix("%extended-output ") {
        if let Some((_, payload)) = rest.split_once(" : ") {
            return ControlLine::Output(unescape_tmux_octal(payload));
        }
        return ControlLine::Output(Vec::new());
    }
    if let Some(rest) = trimmed.strip_prefix("%pause ") {
        return ControlLine::Pause(rest.trim().to_string());
    }
    if trimmed == "%exit" || trimmed.starts_with("%exit ") {
        return ControlLine::Exit;
    }
    ControlLine::Data(trimmed.to_string())
}

struct PendingReq {
    tx: Option<Sender<Result<String, String>>>,
}

/// Persistent `tmux -C attach-session` control channel supporting request/response
/// commands, fire-and-forget commands, and live `%output` streaming.
pub struct ControlChannel {
    stdin: Mutex<Option<ChildStdin>>,
    pending: Arc<Mutex<VecDeque<PendingReq>>>,
    alive: Arc<AtomicBool>,
    stream_active: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

impl ControlChannel {
    /// Opens a control channel attached to `session_name` on the default Corral socket,
    /// forwarding `%output` frames to the global `STREAM_SINK`.
    pub fn open(session_name: &str) -> Option<Arc<Self>> {
        let socket = corral_core::paths::socket_for_session_name(session_name);
        Self::open_on_socket_with_stream(&socket, session_name, None, true)
    }

    /// Opens a control channel with global stream emission initially muted until installed
    /// as the active channel in `ChannelPool` (prevents duplicate `%output` during races).
    fn open_for_pool(session_name: &str) -> Option<Arc<Self>> {
        let socket = corral_core::paths::socket_for_session_name(session_name);
        Self::open_on_socket_with_stream(&socket, session_name, None, false)
    }

    /// Opens a control channel on an explicit `socket` with an optional dedicated
    /// `on_output` callback (when `None`, falls back to the global `STREAM_SINK`).
    pub fn open_on_socket(
        socket: &str,
        session_name: &str,
        on_output: Option<OutputCallback>,
    ) -> Option<Arc<Self>> {
        Self::open_on_socket_with_stream(socket, session_name, on_output, true)
    }

    fn open_on_socket_with_stream(
        socket: &str,
        session_name: &str,
        on_output: Option<OutputCallback>,
        initial_stream_active: bool,
    ) -> Option<Arc<Self>> {
        let _ = ensure_truecolor_on_socket(socket);
        let mut child = tmux_cmd_for_socket(socket)
            .args(["-C", "attach-session", "-t", session_name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let pending: Arc<Mutex<VecDeque<PendingReq>>> = Arc::new(Mutex::new(VecDeque::new()));
        let (init_tx, init_rx) = mpsc::channel();
        pending
            .lock()
            .unwrap()
            .push_back(PendingReq { tx: Some(init_tx) });

        // psmux on Windows does not emit an unsolicited initial %begin/%end block on
        // `-C attach-session`, so send a lightweight probe command to complete handshake immediately.
        #[cfg(windows)]
        {
            if writeln!(stdin, "display-message -p ok").is_err() || stdin.flush().is_err() {
                let _ = child.kill();
                return None;
            }
        }

        let alive = Arc::new(AtomicBool::new(true));
        let stream_active = Arc::new(AtomicBool::new(initial_stream_active));
        let chan = Arc::new(Self {
            stdin: Mutex::new(Some(stdin)),
            pending: pending.clone(),
            alive,
            stream_active,
            child: Mutex::new(Some(child)),
        });

        let chan_reader = chan.clone();
        let sname = session_name.to_string();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut raw_line: Vec<u8> = Vec::with_capacity(512);
            let mut active_guard: Option<String> = None;
            let mut resp_lines: Vec<String> = Vec::new();

            loop {
                raw_line.clear();
                match reader.read_until(b'\n', &mut raw_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let mut end = raw_line.len();
                while end > 0 && (raw_line[end - 1] == b'\n' || raw_line[end - 1] == b'\r') {
                    end -= 1;
                }
                let trimmed_bytes = &raw_line[..end];

                // Inside a `%begin ... %end` command response block (e.g. `capture-pane`),
                // ONLY `%end <guard>` or `%error <guard>` terminates the block. Literal pane
                // contents starting with `%output ` or `%exit` must stay inside `resp_lines`
                // and must never hijack stream emission or tear down the channel.
                if let Some(ref cur_guard) = active_guard {
                    let line = String::from_utf8_lossy(trimmed_bytes);
                    match parse_control_line(&line) {
                        ControlLine::End(guard) if guard == *cur_guard => {
                            active_guard = None;
                            let payload = std::mem::take(&mut resp_lines).join("\n");
                            if let Some(req) = pending.lock().unwrap().pop_front() {
                                if let Some(tx) = req.tx {
                                    let _ = tx.send(Ok(payload));
                                }
                            }
                        }
                        ControlLine::Error(guard) if guard == *cur_guard => {
                            active_guard = None;
                            let payload = std::mem::take(&mut resp_lines).join("\n");
                            if let Some(req) = pending.lock().unwrap().pop_front() {
                                if let Some(tx) = req.tx {
                                    let _ = tx.send(Err(payload));
                                }
                            }
                        }
                        _ => {
                            resp_lines.push(line.into_owned());
                        }
                    }
                    continue;
                }

                if let Some(rest) = trimmed_bytes.strip_prefix(b"%output ") {
                    if let Some(sp) = rest.iter().position(|&b| b == b' ') {
                        let bytes = unescape_tmux_octal_bytes(&rest[sp + 1..]);
                        if !bytes.is_empty() {
                            if let Some(ref cb) = on_output {
                                cb(&sname, bytes);
                            } else if chan_reader.stream_active.load(Ordering::Acquire)
                                && chan_reader.is_alive()
                            {
                                emit_stream_bytes(&sname, bytes);
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed_bytes.strip_prefix(b"%extended-output ") {
                    if let Some(pos) = rest.windows(3).position(|w| w == b" : ") {
                        let bytes = unescape_tmux_octal_bytes(&rest[pos + 3..]);
                        if !bytes.is_empty() {
                            if let Some(ref cb) = on_output {
                                cb(&sname, bytes);
                            } else if chan_reader.stream_active.load(Ordering::Acquire)
                                && chan_reader.is_alive()
                            {
                                emit_stream_bytes(&sname, bytes);
                            }
                        }
                    }
                    continue;
                }

                let line = String::from_utf8_lossy(trimmed_bytes);
                match parse_control_line(&line) {
                    ControlLine::Begin(guard) => {
                        active_guard = Some(guard);
                        resp_lines.clear();
                    }
                    ControlLine::Output(bytes) => {
                        if let Some(ref cb) = on_output {
                            cb(&sname, bytes);
                        } else if chan_reader.stream_active.load(Ordering::Acquire)
                            && chan_reader.is_alive()
                        {
                            emit_stream_bytes(&sname, bytes);
                        }
                    }
                    ControlLine::Pause(pane_id) => {
                        let _ =
                            chan_reader.command(&format!("refresh-client -A {pane_id}:continue"));
                    }
                    ControlLine::Exit => break,
                    _ => {}
                }
            }
            chan_reader.mark_dead();
        });

        match init_rx.recv_timeout(Duration::from_millis(800)) {
            Ok(Ok(_)) => Some(chan),
            _ => {
                chan.close_async();
                None
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn set_stream_active(&self, active: bool) {
        self.stream_active.store(active, Ordering::SeqCst);
    }

    pub fn request(&self, cmd: &str, timeout: Duration) -> Result<String, String> {
        if !self.is_alive() {
            return Err("channel dead".to_string());
        }
        let (tx, rx) = mpsc::channel();
        {
            let mut stdin_guard = self.stdin.lock().unwrap();
            let Some(stdin) = stdin_guard.as_mut() else {
                return Err("stdin closed".to_string());
            };
            self.pending
                .lock()
                .unwrap()
                .push_back(PendingReq { tx: Some(tx) });
            if writeln!(stdin, "{cmd}").is_err() || stdin.flush().is_err() {
                drop(stdin_guard);
                self.close_async();
                return Err("write failed".to_string());
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => {
                self.close_async();
                Err("timeout".to_string())
            }
        }
    }

    pub fn command(&self, cmd: &str) -> bool {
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
            .push_back(PendingReq { tx: None });
        if writeln!(stdin, "{cmd}").is_err() || stdin.flush().is_err() {
            drop(stdin_guard);
            self.close_async();
            return false;
        }
        true
    }

    fn mark_dead(&self) {
        self.stream_active.store(false, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        let mut q = self.pending.lock().unwrap();
        while let Some(req) = q.pop_front() {
            if let Some(tx) = req.tx {
                let _ = tx.send(Err("channel closed".to_string()));
            }
        }
    }

    pub fn close_async(&self) {
        self.mark_dead();
        let stdin = self.stdin.lock().unwrap().take();
        let child = self.child.lock().unwrap().take();
        thread::spawn(move || {
            drop(stdin);
            if let Some(mut c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
        });
    }
}

struct PoolEntry {
    channel: Arc<ControlChannel>,
    last_used: Instant,
}

struct ChannelPool {
    entries: HashMap<String, PoolEntry>,
    opening: HashSet<String>,
}

fn pool() -> &'static (Mutex<ChannelPool>, Condvar) {
    static POOL: OnceLock<(Mutex<ChannelPool>, Condvar)> = OnceLock::new();
    POOL.get_or_init(|| {
        (
            Mutex::new(ChannelPool {
                entries: HashMap::new(),
                opening: HashSet::new(),
            }),
            Condvar::new(),
        )
    })
}

struct OpeningGuard<'a> {
    session_name: &'a str,
    completed: bool,
}

impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let (lock, cv) = pool();
            let mut p = lock.lock().unwrap();
            p.opening.remove(self.session_name);
            cv.notify_all();
        }
    }
}

/// Returns a live pooled `ControlChannel` for `session_name`, single-flighting concurrent
/// opens so at most one `tmux -C` control client attaches per session, and LRU-evicting
/// cleanly when `MAX_CHANNELS` is reached.
pub fn get_or_open_channel(session_name: &str) -> Option<Arc<ControlChannel>> {
    let (lock, cv) = pool();
    {
        let mut p = lock.lock().unwrap();
        loop {
            if let Some(entry) = p.entries.get_mut(session_name) {
                if entry.channel.is_alive() {
                    entry.last_used = Instant::now();
                    return Some(entry.channel.clone());
                }
                if let Some(dead) = p.entries.remove(session_name) {
                    dead.channel.close_async();
                }
            }
            if p.opening.contains(session_name) {
                p = cv.wait(p).unwrap();
                continue;
            }
            p.opening.insert(session_name.to_string());
            break;
        }
    }

    let mut guard = OpeningGuard {
        session_name,
        completed: false,
    };
    let opened = ControlChannel::open_for_pool(session_name);

    let mut p = lock.lock().unwrap();
    p.opening.remove(session_name);
    guard.completed = true;

    let result = if let Some(ch) = opened {
        if let Some(existing) = p.entries.get_mut(session_name) {
            if existing.channel.is_alive() {
                ch.close_async();
                existing.last_used = Instant::now();
                Some(existing.channel.clone())
            } else {
                if let Some(dead) = p.entries.remove(session_name) {
                    dead.channel.close_async();
                }
                ch.set_stream_active(true);
                p.entries.insert(
                    session_name.to_string(),
                    PoolEntry {
                        channel: ch.clone(),
                        last_used: Instant::now(),
                    },
                );
                Some(ch)
            }
        } else {
            if p.entries.len() >= MAX_CHANNELS {
                if let Some(oldest_key) = p
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
                {
                    if let Some(evicted) = p.entries.remove(&oldest_key) {
                        evicted.channel.close_async();
                    }
                }
            }
            ch.set_stream_active(true);
            if let Some(replaced) = p.entries.insert(
                session_name.to_string(),
                PoolEntry {
                    channel: ch.clone(),
                    last_used: Instant::now(),
                },
            ) {
                replaced.channel.close_async();
            }
            Some(ch)
        }
    } else {
        None
    };

    cv.notify_all();
    result
}

/// Closes and removes a single pooled `ControlChannel` for `session_name`, if present.
pub fn close_channel(session_name: &str) {
    let (lock, cv) = pool();
    if let Some(entry) = lock.lock().unwrap().entries.remove(session_name) {
        entry.channel.close_async();
    }
    cv.notify_all();
}

/// Closes and drains all pooled `ControlChannel` instances.
pub fn close_all_channels() {
    let (lock, cv) = pool();
    let mut p = lock.lock().unwrap();
    for (_, entry) in p.entries.drain() {
        entry.channel.close_async();
    }
    cv.notify_all();
}

/// Parses a hosted tmux session name (`corral-<rt>-<ident>` or legacy `sc-<rt>-<ident>`).
pub fn parse_hosted_session_name(name: &str) -> Option<(String, String)> {
    corral_core::scanner::parse_hosted_session_name(name)
}

/// Lists all live Corral-hosted tmux sessions on the active keepalive socket.
pub fn list_hosted_sessions() -> HashMap<String, LiveHostEntry> {
    let mut out_map = HashMap::new();
    let output = match tmux_cmd()
        .args([
            "list-sessions",
            "-F",
            "#{session_name}\t#{session_activity}\t#{pane_current_path}",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return out_map,
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let mut parts = line.splitn(3, '\t');
        let name = parts.next().unwrap_or("").trim();
        let activity = parts
            .next()
            .unwrap_or("0")
            .trim()
            .parse::<f64>()
            .unwrap_or(0.0);
        let cwd = parts.next().unwrap_or("").trim().to_string();
        if let Some((runtime, ident)) = parse_hosted_session_name(name) {
            let key = format!("{runtime}:{ident}");
            out_map.insert(
                key,
                LiveHostEntry {
                    tmux_name: name.to_string(),
                    runtime,
                    ident,
                    cwd,
                    activity_ts: activity,
                },
            );
        }
    }
    out_map
}

/// Parses a `display-message` tab-separated pane state line.
pub fn parse_pane_state_line(text: &str) -> Option<PaneState> {
    let parts: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('\t').collect();
    if parts.len() < 4 {
        return None;
    }
    Some(PaneState {
        cursor_x: parts[0].parse().unwrap_or(0),
        cursor_y: parts[1].parse().unwrap_or(0),
        mouse_any_flag: parts[2] == "1",
        history_size: parts[3].parse().unwrap_or(0),
        cursor_visible: parts.get(4).is_none_or(|v| *v != "0"),
        alternate_on: parts.get(5).is_some_and(|v| *v == "1"),
        pane_width: parts.get(6).and_then(|v| v.parse().ok()).unwrap_or(0),
        pane_height: parts.get(7).and_then(|v| v.parse().ok()).unwrap_or(0),
    })
}

/// Normalizes `psmux 3.4.0` pane-state quirks on Windows:
/// - `#{cursor_flag}` may stay `0` even when the cursor is visible (upstream #810).
/// - `#{mouse_any_flag}` stays `0` even for fullscreen alternate-screen TUIs (Pi/Claude/OpenCode)
///   that actively handle SGR 1006 mouse wheel & click events.
#[cfg_attr(not(windows), allow(dead_code))]
fn apply_windows_psmux_state_compat(state: &mut PaneState) {
    state.cursor_visible = true;
    if state.alternate_on && !state.mouse_any_flag {
        state.mouse_any_flag = true;
    }
}

/// Queries cursor, mouse flag, scrollback size, cursor visibility, and alternate-screen state via an existing `ControlChannel`.
pub fn query_pane_state_via(ch: &ControlChannel, tmux_name: &str) -> Option<PaneState> {
    let cmd = format!(
        "display-message -t {} -p \"#{{cursor_x}}\t#{{cursor_y}}\t#{{mouse_any_flag}}\t#{{history_size}}\t#{{cursor_flag}}\t#{{alternate_on}}\t#{{pane_width}}\t#{{pane_height}}\"",
        tmux_quote(tmux_name)
    );
    let out = ch.request(&cmd, Duration::from_millis(400)).ok()?;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut state = parse_pane_state_line(&out)?;
    #[cfg(windows)]
    apply_windows_psmux_state_compat(&mut state);
    Some(state)
}

/// Queries cursor, mouse flag, scrollback size, cursor visibility, and alternate-screen state via a one-shot `tmux display-message`.
pub fn query_pane_state_external(tmux_name: &str) -> Option<PaneState> {
    let fmt = "#{cursor_x}\t#{cursor_y}\t#{mouse_any_flag}\t#{history_size}\t#{cursor_flag}\t#{alternate_on}\t#{pane_width}\t#{pane_height}";
    let out = tmux_cmd()
        .args(["display-message", "-t", tmux_name, "-p", fmt])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut state = parse_pane_state_line(&String::from_utf8_lossy(&out.stdout))?;
    #[cfg(windows)]
    apply_windows_psmux_state_compat(&mut state);
    Some(state)
}

/// Queries pane state using a pooled control channel, falling back to one-shot tmux.
pub fn query_pane_state(tmux_name: &str) -> Option<PaneState> {
    if let Some(ch) = get_or_open_channel(tmux_name) {
        if let Some(state) = query_pane_state_via(&ch, tmux_name) {
            return Some(state);
        }
    }
    query_pane_state_external(tmux_name)
}

/// Captures initial screen snapshot + pane state (used on initial attach, resize, or scrollback).
pub fn capture_pane(
    tmux_name: &str,
    history_offset: usize,
    pane_height: u16,
) -> Option<(String, PaneState)> {
    // On Windows (psmux 3.4.0), pass `-N` so trailing styled space cells—specifically
    // reverse-video software cursors (`\x1b[0;7m \x1b[0m`) drawn by Pi/Claude/Codex—are
    // preserved instead of trimmed away.
    let preserve_trailing = if cfg!(windows) { " -N" } else { "" };
    if let Some(ch) = get_or_open_channel(tmux_name) {
        let cap_cmd = if history_offset > 0 {
            let start = -(history_offset as isize);
            let end = start + (pane_height.saturating_sub(1) as isize);
            format!(
                "capture-pane -t {} -p -e{preserve_trailing} -S {start} -E {end}",
                tmux_quote(tmux_name)
            )
        } else {
            format!(
                "capture-pane -t {} -p -e{preserve_trailing}",
                tmux_quote(tmux_name)
            )
        };
        if let Ok(screen) = ch.request(&cap_cmd, Duration::from_millis(600)) {
            let state = query_pane_state_via(&ch, tmux_name).unwrap_or_default();
            return Some((screen, state));
        }
    }

    let mut args = vec!["capture-pane", "-t", tmux_name, "-p", "-e"];
    if cfg!(windows) {
        args.push("-N");
    }
    let start_str;
    let end_str;
    if history_offset > 0 {
        let start = -(history_offset as isize);
        let end = start + (pane_height.saturating_sub(1) as isize);
        start_str = start.to_string();
        end_str = end.to_string();
        args.push("-S");
        args.push(&start_str);
        args.push("-E");
        args.push(&end_str);
    }
    let cap = tmux_cmd().args(&args).output().ok()?;
    if !cap.status.success() {
        return None;
    }
    let screen = String::from_utf8_lossy(&cap.stdout).into_owned();
    let state = query_pane_state_external(tmux_name).unwrap_or_default();
    Some((screen, state))
}

fn ensure_manual_window_size() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let _ = tmux_cmd()
            .args(["set-option", "-g", "window-size", "manual"])
            .output();
    });
}

/// Resizes a hosted tmux window via pooled control channel (or CLI fallback) without
/// blocking on viewer-lease SQLite writes.
pub fn resize_pane_window(tmux_name: &str, width: u16, height: u16) -> bool {
    if width < MIN_HOST_WIDTH || height < MIN_HOST_HEIGHT {
        return false;
    }
    ensure_manual_window_size();
    let resized_via_chan = if let Some(ch) = get_or_open_channel(tmux_name) {
        ch.command(&format!(
            "resize-window -t {} -x {width} -y {height}",
            tmux_quote(tmux_name)
        ))
    } else {
        false
    };
    if !resized_via_chan {
        return tmux_cmd()
            .args([
                "resize-window",
                "-t",
                tmux_name,
                "-x",
                &width.to_string(),
                "-y",
                &height.to_string(),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    }
    true
}

fn terminfo_exists(name: &str) -> bool {
    #[cfg(windows)]
    {
        let _ = name;
        true
    }
    #[cfg(not(windows))]
    Command::new("infocmp")
        .args(["-x", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn resolve_default_terminal() -> &'static str {
    static TERM: OnceLock<&'static str> = OnceLock::new();
    TERM.get_or_init(|| {
        for name in [
            "xterm-256color",
            "tmux-256color",
            "screen-256color",
            "screen",
        ] {
            if terminfo_exists(name) {
                return name;
            }
        }
        "screen"
    })
}

pub fn parse_tmux_version(raw: &str) -> Option<(u32, u32)> {
    let tok = raw.trim().strip_prefix("tmux")?.trim();
    let num_part: String = tok
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let (maj_s, min_s) = num_part.split_once('.')?;
    let maj = maj_s.parse::<u32>().ok()?;
    let min = min_s.parse::<u32>().ok()?;
    Some((maj, min))
}

pub fn tmux_version_supports_csi_u() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let Ok(out) = Command::new(tmux_bin()).arg("-V").output() else {
            return false;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        parse_tmux_version(&text).is_some_and(|v| v >= (3, 5))
    })
}

pub fn render_keepalive_tmux_conf(default_terminal: &str, csi_u: bool) -> String {
    let mut out = format!(
        "set -g status off\n\
set -g mouse on\n\
set -s default-terminal \"{default_terminal}\"\n\
set -sg escape-time 0\n\
set -g history-limit 10000\n\
set -s extended-keys on\n"
    );
    if csi_u {
        out.push_str("set -s extended-keys-format csi-u\n");
    }
    out.push_str(
        "set -sa terminal-overrides \",*256col*:Tc\"\n\
set -sa terminal-features \",*:RGB\"\n\
set -g set-clipboard on\n\
set-environment -g COLORTERM truecolor\n\
bind-key -n C-\\ detach-client\n",
    );
    out
}

/// Non-destructively heals `default-terminal`, `COLORTERM`, `terminal-overrides`,
/// and `terminal-features` on a live tmux server.
///
/// Safe to call when no server is running: caches per socket only after tmux accepts
/// the server option, so a later cold start or launchd bootstrap still gets healed.
/// Existing pane processes retain their startup environment; newly spawned or
/// restarted panes immediately inherit 24-bit TrueColor capabilities.
pub fn ensure_truecolor_on_socket(socket: &str) -> bool {
    if socket.trim().is_empty() {
        return false;
    }
    static HEALED_SOCKETS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let set = HEALED_SOCKETS.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(guard) = set.lock() {
        if guard.contains(socket) {
            return true;
        }
    }

    let term = resolve_default_terminal();
    let ok = tmux_cmd_for_socket(socket)
        .args(["set-option", "-s", "default-terminal", term])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return false;
    }

    let _ = tmux_cmd_for_socket(socket)
        .args(["set-environment", "-g", "COLORTERM", "truecolor"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    for (opt, entry, needle) in [
        ("terminal-overrides", ",*256col*:Tc", "*256col*:Tc"),
        ("terminal-features", ",*:RGB", "*:RGB"),
    ] {
        let existing = tmux_cmd_for_socket(socket)
            .args(["show-options", "-s", opt])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if !existing.contains(needle) {
            let _ = tmux_cmd_for_socket(socket)
                .args(["set-option", "-sa", opt, entry])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    if let Ok(mut guard) = set.lock() {
        guard.insert(socket.to_string());
    }
    true
}

/// Non-destructively heals 24-bit TrueColor options on the socket owning `session_name`.
pub fn ensure_truecolor_for_session(session_name: &str) -> bool {
    if session_name.trim().is_empty() {
        return false;
    }
    let socket = corral_core::paths::socket_for_session_name(session_name);
    ensure_truecolor_on_socket(&socket)
}

/// Ensures `keepalive.tmux.conf` is up to date, starts the macOS launchd keepalive
/// server when applicable, heals TrueColor options on any already-running server,
/// and returns the config path so callers can still pass `-f <conf>` to `new-session`.
pub fn prepare_keepalive_server(socket: &str) -> std::path::PathBuf {
    let conf_path = ensure_keepalive_tmux_conf();
    let _ = ensure_keepalive_server(Some(socket));
    let _ = ensure_truecolor_on_socket(socket);
    conf_path
}

/// Generates `~/.cache/corral/keepalive.tmux.conf` so cold keepalive tmux servers
/// never inherit slow user `~/.tmux.conf` defaults (e.g. 500ms escape-time).
pub fn ensure_keepalive_tmux_conf() -> std::path::PathBuf {
    let conf_path = corral_core::paths::keepalive_tmux_conf_path();
    let content =
        render_keepalive_tmux_conf(resolve_default_terminal(), tmux_version_supports_csi_u());
    let needs_write = std::fs::read_to_string(&conf_path)
        .ok()
        .is_none_or(|existing| existing != content);
    if needs_write {
        if let Some(parent) = conf_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&conf_path, content);
    }
    conf_path
}

const KEEPALIVE_LAUNCHD_PREFIX: &str = "com.x0c.corral.keepalive";

pub fn keepalive_launchd_label(socket: &str) -> String {
    format!("{KEEPALIVE_LAUNCHD_PREFIX}.{socket}")
}

#[cfg(unix)]
fn keepalive_unix_socket_path(socket: &str) -> std::path::PathBuf {
    let uid = corral_core::paths::effective_uid();
    std::path::PathBuf::from("/tmp")
        .join(format!("tmux-{uid}"))
        .join(socket)
}

#[cfg(unix)]
fn keepalive_server_connectable(socket: &str) -> bool {
    std::os::unix::net::UnixStream::connect(keepalive_unix_socket_path(socket)).is_ok()
}

#[cfg(not(unix))]
fn keepalive_server_connectable(_socket: &str) -> bool {
    false
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Renders a macOS `launchd` plist for `tmux -D` with `ProcessType=Interactive` so
/// keepalive servers started from `corral serve` / background jobs are never throttled.
pub fn render_keepalive_launchd_plist(
    socket: &str,
    config_path: &Path,
    tmux_path: &str,
    cache_dir: &Path,
) -> String {
    let label = keepalive_launchd_label(socket);
    let log_path = cache_dir.join("keepalive-server.log");
    let resolved_path = corral_core::shell_env::resolved_path();
    let home = corral_core::paths::home_dir();
    let user = std::env::var("USER").unwrap_or_default();
    let shell = corral_core::shell_env::user_login_shell();
    let lang = std::env::var("LANG")
        .ok()
        .filter(|l| {
            let low = l.to_ascii_lowercase();
            low.contains("utf-8") || low.contains("utf8")
        })
        .unwrap_or_else(|| "C.UTF-8".to_string());

    let mut env_xml = String::new();
    for (k, v) in [
        ("PATH", resolved_path),
        ("HOME", &home.display().to_string()),
        ("LANG", &lang),
        ("LC_ALL", &lang),
        ("TMUX_TMPDIR", "/tmp"),
        ("USER", &user),
        ("SHELL", &shell),
        ("COLORTERM", "truecolor"),
    ] {
        if !v.is_empty() {
            env_xml.push_str(&format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(k),
                xml_escape(v)
            ));
        }
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{tmux}</string>
        <string>-D</string>
        <string>-L</string>
        <string>{socket}</string>
        <string>-f</string>
        <string>{conf}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
{env_xml}    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>WorkingDirectory</key>
    <string>{workdir}</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>16384</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>65536</integer>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = xml_escape(&label),
        tmux = xml_escape(tmux_path),
        socket = xml_escape(socket),
        conf = xml_escape(&config_path.display().to_string()),
        env_xml = env_xml,
        workdir = xml_escape(&cache_dir.display().to_string()),
        log = xml_escape(&log_path.display().to_string()),
    )
}

/// Major/minor `tmux` version pair (e.g. `(3, 8)`).
pub type TmuxVersion = (u32, u32);

/// Probes `(client_version, server_version)` for the given Corral tmux socket.
pub fn probe_tmux_client_and_server_version(
    socket: &str,
) -> (Option<TmuxVersion>, Option<TmuxVersion>) {
    let client_ver = Command::new(tmux_bin())
        .arg("-V")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_tmux_version(&String::from_utf8_lossy(&o.stdout)));
    let server_ver = tmux_cmd_for_socket(socket)
        .args(["display-message", "-p", "#{version}"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_tmux_version(&String::from_utf8_lossy(&o.stdout)));
    (client_ver, server_ver)
}

/// Automatically recycles an idle keepalive tmux server when the installed `tmux`
/// binary version differs from the running server (e.g. after `brew upgrade tmux`),
/// preventing cross-version control-mode / capture-pane breakage without ever
/// disrupting active hosted agent sessions.
///
/// Returns `true` if a stale idle server was recycled and restarted.
pub fn heal_keepalive_server_version_skew(socket_override: Option<&str>) -> bool {
    let socket = socket_override
        .map(str::to_string)
        .unwrap_or_else(tmux_socket_name);
    if socket != KEEPALIVE_SOCKET
        || std::env::var("CORRAL_ISOLATE_MANAGED_HOSTS").as_deref() == Ok("1")
    {
        return false;
    }
    let (Some(client_ver), Some(server_ver)) = probe_tmux_client_and_server_version(&socket) else {
        return false;
    };
    if client_ver == server_ver {
        return false;
    }
    // Never interrupt running agent sessions: only recycle when zero sessions remain.
    let sessions_out = tmux_cmd_for_socket(&socket)
        .args(["list-sessions", "-F", "#{session_name}"])
        .output();
    let has_sessions = match sessions_out {
        Ok(out) if out.status.success() => out
            .stdout
            .split(|&b| b == b'\n')
            .any(|line| !line.iter().all(u8::is_ascii_whitespace)),
        // If `list-sessions` returned non-zero because no sessions exist, it's safe to recycle.
        Ok(_) => false,
        Err(_) => return false,
    };
    if has_sessions {
        return false;
    }
    eprintln!(
        "[corral-tmux] recycling idle keepalive server on {socket} after tmux upgrade ({}.{} -> {}.{})",
        server_ver.0, server_ver.1, client_ver.0, client_ver.1
    );
    let _ = tmux_cmd_for_socket(&socket)
        .arg("kill-server")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && keepalive_server_connectable(&socket) {
        thread::sleep(Duration::from_millis(50));
    }
    ensure_keepalive_server(Some(&socket))
}

/// Ensures the Corral keepalive tmux server is running (starting it via macOS `launchd`
/// `ProcessType=Interactive` when applicable, or returning `false` on fallback/already-running).
/// Never fails or blocks hosting.
pub fn ensure_keepalive_server(socket_override: Option<&str>) -> bool {
    #[allow(unused_variables)]
    let socket = socket_override
        .map(str::to_string)
        .unwrap_or_else(tmux_socket_name);
    let conf_path = ensure_keepalive_tmux_conf();

    #[cfg(target_os = "macos")]
    {
        if socket != KEEPALIVE_SOCKET
            || std::env::var("CORRAL_ISOLATE_MANAGED_HOSTS").as_deref() == Ok("1")
            || corral_core::paths::corral_env_disabled("KEEPALIVE_LAUNCHD")
        {
            return false;
        }
        if keepalive_server_connectable(&socket) {
            return heal_keepalive_server_version_skew(Some(&socket));
        }
        let Some(launchctl) = corral_core::shell_env::which("launchctl") else {
            return false;
        };
        let cache = corral_core::paths::cache_dir();
        let launchd_dir = cache.join("launchd");
        if std::fs::create_dir_all(&launchd_dir).is_err() {
            return false;
        }
        let label = keepalive_launchd_label(&socket);
        let plist_path = launchd_dir.join(format!("{label}.plist"));
        let plist_xml = render_keepalive_launchd_plist(&socket, &conf_path, tmux_bin(), &cache);
        let tmp = plist_path.with_extension("plist.tmp");
        if std::fs::write(&tmp, plist_xml).is_err() || std::fs::rename(&tmp, &plist_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        let uid = corral_core::paths::effective_uid();
        let domain = format!("gui/{uid}");
        let target = format!("{domain}/{label}");
        let _ = Command::new(&launchctl)
            .args(["bootout", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let bootstrapped = Command::new(&launchctl)
            .args(["bootstrap", &domain, &plist_path.display().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !bootstrapped {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if keepalive_server_connectable(&socket) {
                let _ = tmux_cmd_for_socket(&socket)
                    .args([
                        "set-environment",
                        "-g",
                        "PATH",
                        corral_core::shell_env::resolved_path(),
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = ensure_truecolor_on_socket(&socket);
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = conf_path;
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape_tmux_octal_decodes_esc_crlf_and_backslash() {
        let out = unescape_tmux_octal(r"\033[32mhi\015\012\\");
        assert_eq!(out, b"\x1b[32mhi\r\n\\\\");
        assert_eq!(unescape_tmux_octal(r"\134"), b"\\");
    }

    #[test]
    fn keepalive_conf_and_launchd_plist_include_required_settings() {
        assert_eq!(parse_tmux_version("tmux 3.5a"), Some((3, 5)));
        assert_eq!(parse_tmux_version("tmux 3.4"), Some((3, 4)));
        let conf35 = render_keepalive_tmux_conf("xterm-256color", true);
        assert!(conf35.contains("set -s default-terminal \"xterm-256color\""));
        assert!(conf35.contains("set -s extended-keys on"));
        assert!(conf35.contains("set -s extended-keys-format csi-u"));
        assert!(conf35.contains("set -sa terminal-overrides \",*256col*:Tc\""));
        assert!(conf35.contains("set -sa terminal-features \",*:RGB\""));
        assert!(conf35.contains("set-environment -g COLORTERM truecolor"));
        assert!(conf35.contains("bind-key -n C-\\ detach-client"));
        let conf34 = render_keepalive_tmux_conf("xterm-256color", false);
        assert!(!conf34.contains("extended-keys-format"));

        let plist = render_keepalive_launchd_plist(
            "corral-keepalive",
            Path::new("/tmp/keepalive.tmux.conf"),
            "/opt/homebrew/bin/tmux",
            Path::new("/tmp"),
        );
        assert!(plist.contains("<string>com.x0c.corral.keepalive.corral-keepalive</string>"));
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("<string>-D</string>"));
    }

    #[test]
    fn unescape_tmux_octal_bytes_preserves_split_utf8_across_chunks() {
        let part1: &[u8] = &[b'\\', b'0', b'3', b'3', b'[', b'0', b'm', 0xe2];
        let part2: &[u8] = &[0x94, 0x80, 0xe4, 0xbd];
        let part3: &[u8] = &[0xa0, b'\\', b'0', b'1', b'2'];
        let mut combined = Vec::new();
        combined.extend_from_slice(&unescape_tmux_octal_bytes(part1));
        combined.extend_from_slice(&unescape_tmux_octal_bytes(part2));
        combined.extend_from_slice(&unescape_tmux_octal_bytes(part3));
        assert_eq!(combined, "\x1b[0m─你\n".as_bytes());
    }

    #[test]
    fn parse_control_line_handles_protocol_frames() {
        assert_eq!(
            parse_control_line("%begin 1700000 42 1\n"),
            ControlLine::Begin("1700000 42".into())
        );
        assert_eq!(
            parse_control_line("%end 1700000 42 1\r\n"),
            ControlLine::End("1700000 42".into())
        );
        assert_eq!(
            parse_control_line("%error 1700000 42 1\n"),
            ControlLine::Error("1700000 42".into())
        );
        assert_eq!(
            parse_control_line(r"%output %1 \033[31merr\033[0m"),
            ControlLine::Output(b"\x1b[31merr\x1b[0m".to_vec())
        );
        assert_eq!(
            parse_control_line(r"%extended-output %1 5 : \033[32mok"),
            ControlLine::Output(b"\x1b[32mok".to_vec())
        );
        assert_eq!(
            parse_control_line("%pause %7\n"),
            ControlLine::Pause("%7".into())
        );
        assert_eq!(parse_control_line("%exit"), ControlLine::Exit);
        assert_eq!(
            parse_control_line("hello world\n"),
            ControlLine::Data("hello world".into())
        );
    }

    #[test]
    fn parse_pane_state_line_extracts_fields() {
        let st = parse_pane_state_line("12\t5\t1\t420\n").unwrap();
        assert_eq!(
            st,
            PaneState {
                cursor_x: 12,
                cursor_y: 5,
                mouse_any_flag: true,
                history_size: 420,
                cursor_visible: true,
                alternate_on: false,
                pane_width: 0,
                pane_height: 0,
            }
        );
        let sized = parse_pane_state_line("3\t4\t0\t10\t1\t1\t79\t55\r\n").unwrap();
        assert_eq!((sized.pane_width, sized.pane_height), (79, 55));
        let hidden = parse_pane_state_line("4\t9\t0\t12\t0\t1\r\n").unwrap();
        assert!(!hidden.cursor_visible);
        assert!(!hidden.mouse_any_flag);
        assert!(hidden.alternate_on);
        assert_eq!(hidden.cursor_x, 4);

        let mut win_state = hidden.clone();
        apply_windows_psmux_state_compat(&mut win_state);
        assert!(win_state.cursor_visible);
        assert!(win_state.mouse_any_flag);

        let mut win_normal = parse_pane_state_line("4\t9\t0\t120\t0\t0\n").unwrap();
        apply_windows_psmux_state_compat(&mut win_normal);
        assert!(win_normal.cursor_visible);
        assert!(!win_normal.mouse_any_flag);

        assert!(parse_pane_state_line("incomplete").is_none());
    }

    #[test]
    fn tmux_quote_escapes_special_chars() {
        assert_eq!(tmux_quote(r#"a"b\c$d"#), r#""a\"b\\c\$d""#);
    }

    #[test]
    fn control_channel_preserves_leading_blank_lines_in_capture_pane() {
        let sock = format!("corral-test-blank-{}", std::process::id());
        let sess = "blanktest";
        let spawned = tmux_cmd_for_socket(&sock)
            .args([
                "new-session",
                "-d",
                "-s",
                sess,
                "-x",
                "40",
                "-y",
                "8",
                "sh -c \"printf '\\033[H\\033[2J\\nRowOne\\n\\nRowThree'; sleep 2\"",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        thread::sleep(Duration::from_millis(250));
        let ch = ControlChannel::open_on_socket(&sock, sess, None).expect("open control channel");
        let cap = ch
            .request(
                &format!("capture-pane -t {} -p -e", tmux_quote(sess)),
                Duration::from_millis(600),
            )
            .expect("capture-pane response");
        ch.close_async();
        let _ = tmux_cmd_for_socket(&sock).args(["kill-server"]).status();
        let lines: Vec<&str> = cap.split('\n').collect();
        assert_eq!(lines.first().copied(), Some(""), "row 0 must remain blank");
        assert_eq!(lines.get(1).copied(), Some("RowOne"));
        assert_eq!(lines.get(2).copied(), Some(""));
        assert_eq!(lines.get(3).copied(), Some("RowThree"));
    }

    #[test]
    fn control_channel_preserves_literal_percent_lines_inside_capture() {
        let sock = format!("corral-test-pct-{}", std::process::id());
        let sess = "pcttest";
        let spawned = tmux_cmd_for_socket(&sock)
            .args([
                "new-session",
                "-d",
                "-s",
                sess,
                "-x",
                "60",
                "-y",
                "8",
                "sh -c \"printf '\\033[H\\033[2J%%output %%0 fake\\n%%exit\\nAfterExit'; sleep 2\"",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        thread::sleep(Duration::from_millis(250));
        let ch = ControlChannel::open_on_socket(&sock, sess, None).expect("open control channel");
        let cap = ch
            .request(
                &format!("capture-pane -t {} -p -e", tmux_quote(sess)),
                Duration::from_millis(600),
            )
            .expect("capture-pane response");
        assert!(
            ch.is_alive(),
            "literal %exit inside capture-pane must not close control channel"
        );
        ch.close_async();
        let _ = tmux_cmd_for_socket(&sock).args(["kill-server"]).status();
        assert!(cap.contains("%output %0 fake"));
        assert!(cap.contains("%exit"));
        assert!(cap.contains("AfterExit"));
    }

    #[test]
    fn concurrent_get_or_open_channel_spawns_single_tmux_client() {
        let sock = format!("corral-test-singleflight-{}", std::process::id());
        let sess = "corral-test-sf1";
        let spawned = tmux_cmd_for_socket(&sock)
            .args([
                "new-session",
                "-d",
                "-s",
                sess,
                "-x",
                "40",
                "-y",
                "8",
                "sleep 3",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        let prev_sock = std::env::var("CORRAL_TMUX_SOCKET").ok();
        // SAFETY: isolated single-test env override restored before returning.
        unsafe {
            std::env::set_var("CORRAL_TMUX_SOCKET", &sock);
        }
        close_channel(sess);

        let barrier = Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                get_or_open_channel(sess)
            }));
        }
        let channels: Vec<Arc<ControlChannel>> = handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect();
        assert_eq!(
            channels.len(),
            6,
            "all concurrent callers should get a channel"
        );
        for ch in &channels[1..] {
            assert!(
                Arc::ptr_eq(&channels[0], ch),
                "concurrent get_or_open_channel must single-flight to one ControlChannel"
            );
        }
        let clients_out = tmux_cmd_for_socket(&sock)
            .args(["list-clients", "-F", "#{client_session}"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let attached_count = clients_out.lines().filter(|l| l.trim() == sess).count();
        assert_eq!(
            attached_count, 1,
            "expected exactly 1 tmux -C client attached, got {attached_count}: {clients_out}"
        );

        close_channel(sess);
        let _ = tmux_cmd_for_socket(&sock).args(["kill-server"]).status();
        unsafe {
            match prev_sock {
                Some(v) => std::env::set_var("CORRAL_TMUX_SOCKET", v),
                None => std::env::remove_var("CORRAL_TMUX_SOCKET"),
            }
        }
    }

    #[test]
    fn ensure_truecolor_on_socket_heals_bare_server() {
        let sock = format!("corral-test-tc-{}", std::process::id());
        let sess1 = "bare-initial";
        let sess2 = "healed-followup";
        // Simulate a bare server started without keepalive.tmux.conf (defaulting to tmux-256color).
        let spawned = Command::new(tmux_bin())
            .args([
                "-f",
                "/dev/null",
                "-L",
                &sock,
                "new-session",
                "-d",
                "-s",
                sess1,
                "sleep 5",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !spawned {
            return;
        }
        assert!(ensure_truecolor_on_socket(&sock));

        let opts = tmux_cmd_for_socket(&sock)
            .args(["show-options", "-s"])
            .output()
            .expect("show-options -s");
        let opts_text = String::from_utf8_lossy(&opts.stdout);
        assert!(
            opts_text.contains(&format!("default-terminal {}", resolve_default_terminal())),
            "expected healed default-terminal, got: {opts_text}"
        );
        assert!(
            opts_text.contains("*256col*:Tc"),
            "expected healed terminal-overrides Tc, got: {opts_text}"
        );
        assert!(
            opts_text.contains("*:RGB"),
            "expected healed terminal-features RGB, got: {opts_text}"
        );

        let env_out = tmux_cmd_for_socket(&sock)
            .args(["show-environment", "-g", "COLORTERM"])
            .output()
            .expect("show-environment -g COLORTERM");
        assert!(
            String::from_utf8_lossy(&env_out.stdout).contains("COLORTERM=truecolor"),
            "expected global COLORTERM=truecolor"
        );

        // Verify a newly spawned session inherits the healed TERM + COLORTERM.
        let ok2 = tmux_cmd_for_socket(&sock)
            .args([
                "new-session",
                "-d",
                "-s",
                sess2,
                "sh -c 'printf \"TERM=%s COLORTERM=%s\\n\" \"$TERM\" \"$COLORTERM\"; sleep 5'",
            ])
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok2);
        thread::sleep(Duration::from_millis(200));
        let cap = tmux_cmd_for_socket(&sock)
            .args(["capture-pane", "-p", "-t", sess2])
            .output()
            .expect("capture-pane");
        let cap_text = String::from_utf8_lossy(&cap.stdout);
        let _ = tmux_cmd_for_socket(&sock).args(["kill-server"]).status();
        assert!(
            cap_text.contains(&format!(
                "TERM={} COLORTERM=truecolor",
                resolve_default_terminal()
            )),
            "expected follow-up pane to inherit healed TERM & COLORTERM, got: {cap_text}"
        );
    }
}
