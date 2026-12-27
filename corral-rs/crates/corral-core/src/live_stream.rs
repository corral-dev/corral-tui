//! Host live-stream broker for Option A progressive hybrid chat streaming.
//!
//! Aggregates volatile native live events from:
//! 1. Managed Codex panes (`codex_proxy.rs` tap via user-private `live-stream.sock`);
//! 2. Running OpenCode sessions (lazy read-only HTTP SSE observer on `/api/event`).
//!
//! Raw events are normalized by `seshkit_core::stream_native::NativeEventNormalizer`.
//! First chunks and completions flush immediately for minimal TTFT; subsequent mid-stream
//! tokens coalesce at ~65 ms (~15 Hz) into ephemeral `kind: "stream"` events for opted-in
//! clients without allocating durable `seq > 0` messages or touching `MessageCache`.
//! Oversize drafts (>256 KiB), missing taps, or stopped external servers degrade cleanly
//! to persisted history.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Map, Value};
use seshkit_core::stream_native::{NativeEventKind, NativeEventNormalizer, NativeOutcomeStatus};

pub const FLUSH_INTERVAL: Duration = Duration::from_millis(65);
pub const COMPLETE_GRACE: Duration = Duration::from_secs(5);
pub const IDLE_DRAFT_TIMEOUT: Duration = Duration::from_secs(45);
const SESSION_IDLE_GC: Duration = Duration::from_secs(120);
pub const MAX_DRAFT_BYTES: usize = 256 * 1024;
const MAX_SESSIONS: usize = 32;
const MAX_CONNECTIONS: usize = 64;
const MAX_IPC_LINE_BYTES: usize = 128 * 1024;
pub const MAX_HELD_EVENT_COUNT: usize = 512;
pub const MAX_HELD_EVENT_BYTES: usize = 2 * 1024 * 1024;

pub type EmitCallback = Arc<dyn Fn(&str, Value) + Send + Sync>;
pub type TurnActivityCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type AfterSeqProvider = Arc<dyn Fn(&str) -> u64 + Send + Sync>;
pub type OpenCodeServiceResolver = Arc<dyn Fn() -> Option<(String, Option<String>)> + Send + Sync>;
type IngestCallback = Arc<dyn Fn(&str, &str, &Value) + Send + Sync>;

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn live_stream_socket_path() -> PathBuf {
    crate::codex_proxy::live_stream_socket_path()
}

// ---------------------------------------------------------------------------
// Ordered Snapshot Handoff & Baseline Rebase (control-plane gate)
// ---------------------------------------------------------------------------

/// Stream revisions carried by the `session.watch` response written on the control lane.
#[derive(Debug, Default, Clone)]
pub struct ChannelBaseline {
    pub streams: HashMap<String, (u64, String)>,
    pub written: bool,
}

impl ChannelBaseline {
    pub fn snapshot(&mut self, payload: &Value) {
        self.streams = stream_baseline(payload);
        self.written = true;
    }
}

/// Maps `active_streams` in a `session.watch` response payload to `(rev, text)` per `stream_id`.
pub fn stream_baseline(payload: &Value) -> HashMap<String, (u64, String)> {
    let mut baseline = HashMap::new();
    let Some(streams) = payload.get("active_streams").and_then(Value::as_array) else {
        return baseline;
    };
    for item in streams {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(sid) = obj
            .get("stream_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let rev = obj.get("rev").and_then(Value::as_u64).unwrap_or(0);
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        baseline.insert(sid.to_string(), (rev, text));
    }
    baseline
}

/// One pushed event queued behind an in-flight `session.watch` baseline gate.
#[derive(Debug, Clone)]
pub struct HeldFrame {
    pub message: Value,
    pub stream_id: String,
    pub op: String,
    pub rev: u64,
    pub chunks: Vec<(u64, String)>,
}

impl HeldFrame {
    pub fn from_message(message: Value) -> Self {
        let mut frame = Self {
            stream_id: String::new(),
            op: String::new(),
            rev: 0,
            chunks: Vec::new(),
            message,
        };
        let Some(payload) = frame.message.get("d").and_then(Value::as_object) else {
            return frame;
        };
        if payload.get("kind").and_then(Value::as_str) != Some("stream") {
            return frame;
        }
        let Some(sid) = payload
            .get("stream_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return frame;
        };
        let rev = payload.get("rev").and_then(Value::as_u64).unwrap_or(0);
        let op = payload
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        frame.stream_id = sid.to_string();
        frame.op = op.clone();
        frame.rev = rev;
        if op == "delta" {
            let delta = payload
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            frame.chunks.push((rev, delta));
        }
        frame
    }

    fn merged_delta(&self, chunks: &[(u64, String)]) -> Value {
        let mut msg = self.message.clone();
        let mut d = msg
            .get("d")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut joined = String::new();
        for (_, chunk) in chunks {
            joined.push_str(chunk);
        }
        d.insert("kind".to_string(), json!("stream"));
        d.insert("op".to_string(), json!("delta"));
        d.insert("first_rev".to_string(), json!(chunks[0].0));
        d.insert("rev".to_string(), json!(chunks[chunks.len() - 1].0));
        d.insert("delta".to_string(), json!(joined));
        if let Some(obj) = msg.as_object_mut() {
            obj.insert("d".to_string(), Value::Object(d));
        }
        msg
    }
}

/// Bounded queue of held events while a `session.watch` snapshot is built and enqueued.
#[derive(Debug, Default, Clone)]
pub struct HeldEventQueue {
    pub frames: Vec<HeldFrame>,
    pub event_count: usize,
    pub payload_bytes: usize,
    pub overflowed: bool,
}

impl HeldEventQueue {
    pub fn append(&mut self, message: Value) {
        if self.overflowed {
            return;
        }
        let size = serde_json::to_vec(&message).map(|b| b.len()).unwrap_or(0);
        if self.event_count >= MAX_HELD_EVENT_COUNT
            || self.payload_bytes.saturating_add(size) > MAX_HELD_EVENT_BYTES
        {
            self.frames.clear();
            self.event_count = 0;
            self.payload_bytes = 0;
            self.overflowed = true;
            return;
        }
        self.event_count += 1;
        self.payload_bytes += size;
        hold_event(&mut self.frames, message);
    }

    /// Consumes this queue against `baseline` and returns the ordered wire frames to emit.
    pub fn flush(self, channel: &str, baseline: &ChannelBaseline) -> Vec<Value> {
        if self.overflowed {
            return vec![json!({
                "t": "evt",
                "c": channel,
                "d": { "resync": true }
            })];
        }
        let held = if !baseline.written {
            // No baseline reached the client: deliver durable frames only.
            self.frames
                .into_iter()
                .filter(|f| f.stream_id.is_empty())
                .collect()
        } else {
            self.frames
        };
        rebase_held_frames(held, &baseline.streams)
            .into_iter()
            .map(|f| f.message)
            .collect()
    }
}

/// Queues one event behind a channel baseline, coalescing adjacent stream frames for the same `stream_id`.
pub fn hold_event(frames: &mut Vec<HeldFrame>, message: Value) {
    let frame = HeldFrame::from_message(message);
    if frame.stream_id.is_empty() {
        frames.push(frame);
        return;
    }
    if frame.op == "clear" {
        frames.retain(|item| item.stream_id != frame.stream_id);
        frames.push(frame);
        return;
    }
    let can_merge = frames
        .last()
        .is_some_and(|prev| prev.stream_id == frame.stream_id && prev.op != "clear");
    if !can_merge {
        frames.push(frame);
        return;
    }
    let previous = frames.last_mut().unwrap();
    if frame.op == "replace" {
        previous.message = frame.message;
        previous.op = "replace".to_string();
        previous.rev = frame.rev;
        previous.chunks.clear();
        return;
    }
    if frame.op != "delta" {
        frames.push(frame);
        return;
    }
    let chunk = frame
        .message
        .get("d")
        .and_then(|d| d.get("delta"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if previous.op == "delta" {
        if frame.rev == 0 || frame.rev != previous.rev.saturating_add(1) {
            frames.push(frame);
            return;
        }
        previous.message = frame.message;
        previous.rev = frame.rev;
        previous.chunks.push((frame.rev, chunk));
        return;
    }
    // Delta on a queued replace: append to the full text if contiguous.
    if frame.rev == 0 || frame.rev != previous.rev.saturating_add(1) {
        frames.push(frame);
        return;
    }
    let prev_text = previous
        .message
        .get("d")
        .and_then(|d| d.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut merged_d = frame
        .message
        .get("d")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged_d.insert("kind".to_string(), json!("stream"));
    merged_d.insert("op".to_string(), json!("replace"));
    merged_d.insert("rev".to_string(), json!(frame.rev));
    merged_d.insert("text".to_string(), json!(format!("{prev_text}{chunk}")));
    merged_d.remove("delta");
    let mut next_msg = frame.message;
    if let Some(obj) = next_msg.as_object_mut() {
        obj.insert("d".to_string(), Value::Object(merged_d));
    }
    previous.message = next_msg;
    previous.rev = frame.rev;
    previous.op = "replace".to_string();
}

/// Resolves queued frames against the `active_streams` revisions actually written in `session.watch`.
pub fn rebase_held_frames(
    frames: Vec<HeldFrame>,
    baseline: &HashMap<String, (u64, String)>,
) -> Vec<HeldFrame> {
    let mut output = Vec::with_capacity(frames.len());
    for mut frame in frames {
        if frame.stream_id.is_empty() {
            output.push(frame);
            continue;
        }
        let known = baseline.get(&frame.stream_id);
        if frame.op == "clear" {
            if known.is_none() {
                output.push(frame);
            } else {
                let mut resync_msg = frame.message.clone();
                if let Some(obj) = resync_msg.as_object_mut() {
                    obj.insert("d".to_string(), json!({ "resync": true }));
                }
                output.push(HeldFrame::from_message(resync_msg));
            }
            continue;
        }
        if frame.op != "replace" && frame.op != "delta" {
            output.push(frame);
            continue;
        }
        if frame.op == "replace" {
            if known.is_some_and(|(base_rev, _)| frame.rev <= *base_rev) {
                continue;
            }
            output.push(frame);
            continue;
        }
        let surviving: Vec<(u64, String)> = match known {
            Some((base_rev, _)) => frame
                .chunks
                .iter()
                .filter(|(r, _)| *r > *base_rev)
                .cloned()
                .collect(),
            None => frame.chunks.clone(),
        };
        if known.is_some() && surviving.is_empty() {
            continue;
        }
        if !surviving.is_empty() {
            frame.message = frame.merged_delta(&surviving);
            frame.chunks = surviving;
        }
        output.push(frame);
    }
    output
}

// ---------------------------------------------------------------------------
// OpenCode Lazy Read-Only HTTP SSE Observer (zero extra dependencies)
// ---------------------------------------------------------------------------

fn opencode_state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            if let Some(rest) = trimmed.strip_prefix("~/") {
                return crate::paths::home_dir().join(rest).join("opencode");
            }
            return PathBuf::from(trimmed).join("opencode");
        }
    }
    crate::paths::home_dir()
        .join(".local")
        .join("state")
        .join("opencode")
}

/// Discovers a running local OpenCode v2 server URL and password without ever starting one.
pub fn resolve_opencode_service() -> Option<(String, Option<String>)> {
    let env_url = std::env::var("CORRAL_OPENCODE_SERVER_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("OPENCODE_SERVER_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let env_password = std::env::var("OPENCODE_PASSWORD")
        .ok()
        .or_else(|| std::env::var("OPENCODE_SERVER_PASSWORD").ok());
    if let Some(url) = env_url {
        return Some((url.trim().trim_end_matches('/').to_string(), env_password));
    }
    let service_file = opencode_state_dir().join("service.json");
    let raw = fs::read_to_string(service_file).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let obj = data.as_object()?;
    let url = obj
        .get("url")
        .and_then(Value::as_str)?
        .trim()
        .trim_end_matches('/')
        .to_string();
    if url.is_empty() {
        return None;
    }
    if let Some(pid) = obj.get("pid").and_then(Value::as_u64) {
        if pid > 0 && !is_pid_alive(pid as u32) {
            return None;
        }
    }
    let password = env_password.or_else(|| {
        obj.get("password")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    });
    Some((url, password))
}

fn opencode_event_session_id(payload: &Map<String, Value>) -> Option<String> {
    let direct = |m: &Map<String, Value>| -> Option<String> {
        m.get("sessionID")
            .or_else(|| m.get("session_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    if let Some(sid) = direct(payload) {
        return Some(sid);
    }
    for key in ["data", "properties", "payload"] {
        if let Some(nested) = payload.get(key).and_then(Value::as_object) {
            if let Some(sid) = direct(nested) {
                return Some(sid);
            }
            for inner_key in ["part", "info", "data", "properties"] {
                if let Some(inner) = nested.get(inner_key).and_then(Value::as_object) {
                    if let Some(sid) = direct(inner) {
                        return Some(sid);
                    }
                }
            }
        }
    }
    None
}

fn parse_http_url(base_url: &str) -> Option<(String, u16, String)> {
    let rest = base_url.strip_prefix("http://")?;
    let (host_port, base_path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{}", p.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let (host, port) = if let Some(stripped) = host_port.strip_prefix('[') {
        let (h, tail) = stripped.split_once(']')?;
        let p = tail
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(80);
        (h.to_string(), p)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        (h.to_string(), p.parse::<u16>().ok()?)
    } else {
        (host_port.to_string(), 80)
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port, base_path))
}

struct ChunkedBodyReader<R> {
    inner: R,
    remaining: usize,
    eof: bool,
}

impl<R: BufRead> ChunkedBodyReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            eof: false,
        }
    }
}

impl<R: BufRead> Read for ChunkedBodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.eof {
            return Ok(0);
        }
        while self.remaining == 0 {
            let mut size_line = String::new();
            let n = self.inner.read_line(&mut size_line)?;
            if n == 0 {
                self.eof = true;
                return Ok(0);
            }
            let trimmed = size_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let hex = trimmed.split(';').next().unwrap_or("").trim();
            let chunk_size = usize::from_str_radix(hex, 16).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid chunk size")
            })?;
            if chunk_size == 0 {
                // Consume trailing headers until blank line.
                let mut trailer = String::new();
                loop {
                    trailer.clear();
                    let tn = self.inner.read_line(&mut trailer)?;
                    if tn == 0 || trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                }
                self.eof = true;
                return Ok(0);
            }
            self.remaining = chunk_size;
        }
        let to_read = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..to_read])?;
        if n == 0 {
            self.eof = true;
            return Ok(0);
        }
        self.remaining -= n;
        if self.remaining == 0 {
            // Consume chunk terminating CRLF.
            let mut crlf = [0u8; 2];
            let _ = self.inner.read_exact(&mut crlf);
        }
        Ok(n)
    }
}

struct OpenCodeSseState {
    watched: HashSet<String>,
    stop: bool,
    thread_running: bool,
    active_stream: Option<TcpStream>,
}

struct OpenCodeSseObserver {
    ingest: IngestCallback,
    resolve_service: OpenCodeServiceResolver,
    state: Arc<(Mutex<OpenCodeSseState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl OpenCodeSseObserver {
    fn new(ingest: IngestCallback, resolve_service: OpenCodeServiceResolver) -> Arc<Self> {
        Arc::new(Self {
            ingest,
            resolve_service,
            state: Arc::new((
                Mutex::new(OpenCodeSseState {
                    watched: HashSet::new(),
                    stop: false,
                    thread_running: false,
                    active_stream: None,
                }),
                Condvar::new(),
            )),
            thread: Mutex::new(None),
        })
    }

    fn set_watched(self: &Arc<Self>, session_ids: HashSet<String>) {
        let cleaned: HashSet<String> = session_ids
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        let (lock, cvar) = &*self.state;
        let need_spawn = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.watched == cleaned {
                return;
            }
            st.watched = cleaned;
            if st.watched.is_empty() {
                if let Some(stream) = st.active_stream.take() {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
            let spawn = !st.watched.is_empty() && !st.stop && !st.thread_running;
            if spawn {
                st.thread_running = true;
            }
            cvar.notify_all();
            spawn
        };
        if need_spawn {
            let obs = Arc::clone(self);
            if let Ok(handle) = std::thread::Builder::new()
                .name("corral-opencode-sse".to_string())
                .spawn(move || obs.run_loop())
            {
                if let Ok(mut th) = self.thread.lock() {
                    *th = Some(handle);
                }
            } else {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.thread_running = false;
            }
        }
    }

    fn stop(&self) {
        let (lock, cvar) = &*self.state;
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.watched.clear();
            if let Some(stream) = st.active_stream.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            cvar.notify_all();
        }
        if let Ok(mut th) = self.thread.lock() {
            if let Some(handle) = th.take() {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }

    fn has_watched(&self) -> bool {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        !st.stop && !st.watched.is_empty()
    }

    fn is_watched(&self, sid: &str) -> bool {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        !st.stop && st.watched.contains(sid)
    }

    fn wait_or_wake(&self, dur: Duration) {
        let (lock, cvar) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop || st.watched.is_empty() {
            return;
        }
        let _ = cvar.wait_timeout(st, dur);
    }

    fn run_loop(&self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            {
                let (lock, _) = &*self.state;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if st.stop || st.watched.is_empty() {
                    st.thread_running = false;
                    return;
                }
            }
            let Some((url, password)) = (self.resolve_service)() else {
                self.wait_or_wake(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(10));
                continue;
            };
            let ok = self.consume_once(&url, password.as_deref());
            if !self.has_watched() {
                continue;
            }
            if ok {
                backoff = Duration::from_secs(1);
                self.wait_or_wake(Duration::from_millis(500));
            } else {
                self.wait_or_wake(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }

    fn consume_once(&self, base_url: &str, password: Option<&str>) -> bool {
        let Some((host, port, base_path)) = parse_http_url(base_url) else {
            return false;
        };
        let Ok(mut addrs) = (host.as_str(), port).to_socket_addrs() else {
            return false;
        };
        let Some(addr) = addrs.next() else {
            return false;
        };
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let path = format!("{base_path}/api/event");
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: text/event-stream\r\nConnection: close\r\n"
        );
        if let Some(pw) = password.filter(|s| !s.is_empty()) {
            let token = BASE64_STD.encode(format!("opencode:{pw}"));
            req.push_str(&format!("Authorization: Basic {token}\r\n"));
        }
        req.push_str("\r\n");
        if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
            return false;
        }

        let clone_for_cancel = stream.try_clone().ok();
        {
            let (lock, _) = &*self.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop || st.watched.is_empty() {
                let _ = stream.shutdown(Shutdown::Both);
                return true;
            }
            st.active_stream = clone_for_cancel;
        }

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        let status_ok = reader
            .read_line(&mut status_line)
            .ok()
            .is_some_and(|n| n > 0 && status_line.contains(" 200 "));
        if !status_ok {
            self.clear_active_stream();
            return false;
        }
        let mut is_chunked = false;
        let mut is_sse = false;
        loop {
            let mut hdr = String::new();
            match reader.read_line(&mut hdr) {
                Ok(0) => {
                    self.clear_active_stream();
                    return false;
                }
                Ok(_) => {
                    if hdr == "\r\n" || hdr == "\n" {
                        break;
                    }
                    if let Some((k, v)) = hdr.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("transfer-encoding")
                            && v.to_ascii_lowercase().contains("chunked")
                        {
                            is_chunked = true;
                        }
                        if k.trim().eq_ignore_ascii_case("content-type")
                            && v.to_ascii_lowercase().contains("text/event-stream")
                        {
                            is_sse = true;
                        }
                    }
                }
                Err(_) => {
                    self.clear_active_stream();
                    return false;
                }
            }
        }
        if !is_sse {
            self.clear_active_stream();
            return false;
        }

        let received_any = if is_chunked {
            let mut body_reader = BufReader::new(ChunkedBodyReader::new(reader));
            self.read_sse_lines(&mut body_reader)
        } else {
            self.read_sse_lines(&mut reader)
        };
        self.clear_active_stream();
        received_any
    }

    fn clear_active_stream(&self) {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stream) = st.active_stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn read_sse_lines<R: BufRead>(&self, reader: &mut R) -> bool {
        let mut data_lines: Vec<String> = Vec::new();
        let mut received_any = false;
        let mut raw_line = String::new();
        while self.has_watched() {
            raw_line.clear();
            match reader.read_line(&mut raw_line) {
                Ok(0) => break,
                Ok(_) => {
                    received_any = true;
                    let line = raw_line.trim_end_matches(['\r', '\n']);
                    if line.is_empty() {
                        if !data_lines.is_empty() {
                            self.handle_sse_data(&data_lines.join("\n"));
                            data_lines.clear();
                        }
                        continue;
                    }
                    if line.starts_with(':') {
                        continue;
                    }
                    if let Some(rest) = line.strip_prefix("data:") {
                        data_lines.push(rest.trim_start_matches(' ').to_string());
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // Idle timeout: loop condition re-checks watched set.
                    continue;
                }
                Err(_) => break,
            }
        }
        if !data_lines.is_empty() && self.has_watched() {
            self.handle_sse_data(&data_lines.join("\n"));
        }
        received_any
    }

    fn handle_sse_data(&self, raw_json: &str) {
        let Ok(payload) = serde_json::from_str::<Value>(raw_json) else {
            return;
        };
        let Some(obj) = payload.as_object() else {
            return;
        };
        if let Some(sid) = opencode_event_session_id(obj) {
            if self.is_watched(&sid) {
                (self.ingest)("opencode", &sid, &payload);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// LiveStreamBroker
// ---------------------------------------------------------------------------

struct DraftState {
    stream_id: String,
    after_seq: u64,
    timestamp: f64,
    text: String,
    sent_text: String,
    rev: u64,
    complete: bool,
    dirty: bool,
    overflowed: bool,
    updated_at: Instant,
    completed_at: Option<Instant>,
}

struct SessionStream {
    normalizer: Option<NativeEventNormalizer>,
    drafts: HashMap<String, DraftState>,
    draft_order: Vec<String>,
    pending_clears: VecDeque<String>,
    last_activity: Instant,
}

struct BrokerState {
    sessions: HashMap<String, SessionStream>,
    session_order: VecDeque<String>,
    started: bool,
    stop: bool,
    flush_running: bool,
    bound_socket_path: Option<PathBuf>,
}

pub struct LiveStreamBrokerConfig {
    pub emit_event: EmitCallback,
    pub on_turn_activity: Option<TurnActivityCallback>,
    pub after_seq_provider: Option<AfterSeqProvider>,
    pub opencode_resolver: Option<OpenCodeServiceResolver>,
    pub socket_path: Option<PathBuf>,
    pub enable_socket: bool,
    pub enable_opencode_sse: bool,
    pub flush_interval: Duration,
    pub complete_grace: Duration,
    pub idle_draft: Duration,
    pub max_draft_bytes: usize,
}

/// Aggregates, coalesces, and reconciles volatile agent output streams.
pub struct LiveStreamBroker {
    emit_event: EmitCallback,
    on_turn_activity: Option<TurnActivityCallback>,
    after_seq_provider: Option<AfterSeqProvider>,
    socket_path_override: Option<PathBuf>,
    enable_socket: bool,
    flush_interval: Duration,
    complete_grace: Duration,
    idle_draft: Duration,
    max_draft_bytes: usize,

    inner: Arc<(Mutex<BrokerState>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    flush_thread: Mutex<Option<JoinHandle<()>>>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    opencode: Mutex<Option<Arc<OpenCodeSseObserver>>>,
    opencode_resolver: Option<OpenCodeServiceResolver>,
    enable_opencode_sse: bool,
}

impl LiveStreamBroker {
    pub fn new(cfg: LiveStreamBrokerConfig) -> Arc<Self> {
        let broker = Arc::new(Self {
            emit_event: cfg.emit_event,
            on_turn_activity: cfg.on_turn_activity,
            after_seq_provider: cfg.after_seq_provider,
            socket_path_override: cfg.socket_path,
            enable_socket: cfg.enable_socket,
            flush_interval: cfg.flush_interval.max(Duration::from_millis(10)),
            complete_grace: cfg.complete_grace.max(Duration::from_millis(200)),
            idle_draft: cfg.idle_draft.max(Duration::from_secs(1)),
            max_draft_bytes: cfg.max_draft_bytes.max(1024),
            inner: Arc::new((
                Mutex::new(BrokerState {
                    sessions: HashMap::new(),
                    session_order: VecDeque::new(),
                    started: false,
                    stop: false,
                    flush_running: false,
                    bound_socket_path: None,
                }),
                Condvar::new(),
            )),
            stop_flag: Arc::new(AtomicBool::new(false)),
            active_conns: Arc::new(AtomicUsize::new(0)),
            flush_thread: Mutex::new(None),
            accept_thread: Mutex::new(None),
            opencode: Mutex::new(None),
            opencode_resolver: cfg.opencode_resolver,
            enable_opencode_sse: cfg.enable_opencode_sse,
        });
        if broker.enable_opencode_sse {
            let weak = Arc::downgrade(&broker);
            let resolver = broker
                .opencode_resolver
                .clone()
                .unwrap_or_else(|| Arc::new(resolve_opencode_service));
            let obs = OpenCodeSseObserver::new(
                Arc::new(move |rt, sid, payload| {
                    if let Some(b) = weak.upgrade() {
                        b.ingest(rt, sid, payload);
                    }
                }),
                resolver,
            );
            if let Ok(mut guard) = broker.opencode.lock() {
                *guard = Some(obs);
            }
        }
        broker
    }

    pub fn socket_path(&self) -> Option<PathBuf> {
        let (lock, _) = &*self.inner;
        lock.lock().ok().and_then(|g| g.bound_socket_path.clone())
    }

    pub fn start(self: &Arc<Self>) {
        let should_spawn_flush = {
            let (lock, _) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.started {
                return;
            }
            st.stop = false;
            st.started = true;
            self.stop_flag.store(false, Ordering::Release);
            let need_flush = !st.sessions.is_empty() && !st.flush_running;
            if need_flush {
                st.flush_running = true;
            }
            need_flush
        };
        if should_spawn_flush {
            self.spawn_flush_thread();
        }
        if self.enable_socket {
            self.start_socket();
        }
    }

    fn spawn_flush_thread(self: &Arc<Self>) {
        let broker = Arc::clone(self);
        if let Ok(handle) = std::thread::Builder::new()
            .name("corral-live-flush".to_string())
            .spawn(move || broker.flush_loop())
        {
            if let Ok(mut guard) = self.flush_thread.lock() {
                *guard = Some(handle);
            }
        } else {
            let (lock, _) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.flush_running = false;
        }
    }

    pub fn stop(&self) {
        if let Ok(guard) = self.opencode.lock() {
            if let Some(ref obs) = *guard {
                obs.stop();
            }
        }
        self.stop_flag.store(true, Ordering::Release);
        let bound_path = {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.started = false;
            let p = st.bound_socket_path.take();
            cvar.notify_all();
            p
        };
        if let Some(ref path) = bound_path {
            // Poke listener so accept unblocks promptly.
            let _ = UnixStream::connect(path);
            let _ = fs::remove_file(path);
        }
        if let Ok(mut guard) = self.flush_thread.lock() {
            if let Some(h) = guard.take() {
                if h.thread().id() != std::thread::current().id() {
                    let _ = h.join();
                }
            }
        }
        if let Ok(mut guard) = self.accept_thread.lock() {
            if let Some(h) = guard.take() {
                if h.thread().id() != std::thread::current().id() {
                    let _ = h.join();
                }
            }
        }
    }

    fn start_socket(self: &Arc<Self>) {
        let path = self
            .socket_path_override
            .clone()
            .unwrap_or_else(live_stream_socket_path);
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        if path.exists() || fs::symlink_metadata(&path).is_ok() {
            let _ = fs::remove_file(&path);
        }
        let Ok(listener) = UnixListener::bind(&path) else {
            return;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        let _ = listener.set_nonblocking(true);

        {
            let (lock, _) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                drop(listener);
                let _ = fs::remove_file(&path);
                return;
            }
            st.bound_socket_path = Some(path);
        }

        let broker = Arc::clone(self);
        if let Ok(handle) = std::thread::Builder::new()
            .name("corral-live-accept".to_string())
            .spawn(move || broker.accept_loop(listener))
        {
            if let Ok(mut guard) = self.accept_thread.lock() {
                *guard = Some(handle);
            }
        }
    }

    fn accept_loop(self: &Arc<Self>, listener: UnixListener) {
        while !self.stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((conn, _)) => {
                    if self.stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let prev = self.active_conns.fetch_add(1, Ordering::AcqRel);
                    if prev >= MAX_CONNECTIONS {
                        self.active_conns.fetch_sub(1, Ordering::AcqRel);
                        drop(conn);
                        continue;
                    }
                    let broker = Arc::clone(self);
                    let spawn_res = std::thread::Builder::new()
                        .name("corral-live-ipc".to_string())
                        .spawn(move || {
                            broker.read_ipc_connection(conn);
                            broker.active_conns.fetch_sub(1, Ordering::AcqRel);
                        });
                    if spawn_res.is_err() {
                        self.active_conns.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }

    fn read_ipc_connection(&self, mut conn: UnixStream) {
        let _ = conn.set_nonblocking(false);
        let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut tmp = [0u8; 16384];
        while !self.stop_flag.load(Ordering::Acquire) {
            match conn.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    loop {
                        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                            let line = buf[..nl].to_vec();
                            buf.drain(..=nl);
                            if !line.is_empty() && line.len() <= MAX_IPC_LINE_BYTES {
                                self.handle_ipc_line(&line);
                            }
                        } else {
                            if buf.len() > MAX_IPC_LINE_BYTES {
                                buf.clear();
                            }
                            break;
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    fn handle_ipc_line(&self, raw_line: &[u8]) {
        let Ok(envelope) = serde_json::from_slice::<Value>(raw_line) else {
            return;
        };
        let Some(obj) = envelope.as_object() else {
            return;
        };
        if let Some(v) = obj.get("v") {
            if !v.is_null() && v.as_u64() != Some(1) {
                return;
            }
        }
        let runtime = obj
            .get("runtime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let session_id = obj
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let Some(event) = obj.get("event").filter(|e| e.is_object()) else {
            return;
        };
        let protocol = obj
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if session_id.is_empty() {
            return;
        }
        // Accept Codex native app-server tap frames and universal ACP v1 frames from
        // SeshCtl/Corral for any active runtime; legacy non-ACP Pi socket frames remain ignored.
        let allowed = if protocol == "acp" {
            matches!(
                runtime.as_str(),
                "claude" | "codex" | "opencode" | "cursor" | "pi" | "antigravity"
            )
        } else {
            runtime == "codex"
        };
        if !allowed {
            return;
        }
        self.ingest(&runtime, session_id, event);
    }

    /// Feeds one in-process ACP `agent_message_chunk` directly into the broker.
    pub fn ingest_acp_chunk(&self, runtime: &str, session_id: &str, turn_id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let event = json!({
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "turnId": turn_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text }
                }
            }
        });
        self.ingest(runtime, session_id, &event);
    }

    /// Marks an in-process ACP turn complete (or failed) so open drafts flush and reconcile.
    pub fn ingest_acp_complete(
        &self,
        runtime: &str,
        session_id: &str,
        turn_id: &str,
        stop_reason: &str,
        error: Option<&str>,
    ) {
        let event = if let Some(message) = error {
            json!({
                "method": "acp/error",
                "params": {
                    "sessionId": session_id,
                    "turnId": turn_id,
                    "message": message,
                }
            })
        } else {
            json!({
                "method": "acp/turn_completed",
                "params": {
                    "sessionId": session_id,
                    "turnId": turn_id,
                    "stopReason": stop_reason,
                }
            })
        };
        self.ingest(runtime, session_id, &event);
    }

    pub fn set_watched_opencode(&self, session_ids: HashSet<String>) {
        if let Ok(guard) = self.opencode.lock() {
            if let Some(ref obs) = *guard {
                obs.set_watched(session_ids);
            }
        }
    }

    /// Feeds a direct incremental text delta for a Corral-native virtual session
    /// (such as `coco:main`) without requiring a SeshKit runtime normalizer.
    pub fn ingest_direct_chunk(&self, canonical_key: &str, stream_id: &str, delta_text: &str) {
        let key = canonical_key.trim();
        let sid = stream_id.trim();
        if key.is_empty() || sid.is_empty() || delta_text.is_empty() {
            return;
        }
        let now = Instant::now();
        let wall_now = now_unix_f64();
        let immediate_emits: Vec<Value>;
        let mut need_flush_thread = false;

        {
            let (lock, _cvar) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !st.sessions.contains_key(key) {
                st.sessions.insert(
                    key.to_string(),
                    SessionStream {
                        normalizer: None,
                        drafts: HashMap::new(),
                        draft_order: Vec::new(),
                        pending_clears: VecDeque::new(),
                        last_activity: now,
                    },
                );
                st.session_order.push_back(key.to_string());
                while st.sessions.len() > MAX_SESSIONS {
                    if let Some(oldest) = st.session_order.pop_front() {
                        st.sessions.remove(&oldest);
                    } else {
                        break;
                    }
                }
            } else {
                st.session_order.retain(|k| k != key);
                st.session_order.push_back(key.to_string());
            }

            let Some(session_state) = st.sessions.get_mut(key) else {
                return;
            };
            session_state.last_activity = now;

            if !session_state.drafts.contains_key(sid) {
                let after_seq = self
                    .after_seq_provider
                    .as_ref()
                    .map(|f| f(key))
                    .unwrap_or(0);
                session_state.draft_order.push(sid.to_string());
                session_state.drafts.insert(
                    sid.to_string(),
                    DraftState {
                        stream_id: sid.to_string(),
                        after_seq,
                        timestamp: wall_now,
                        text: String::new(),
                        sent_text: String::new(),
                        rev: 0,
                        complete: false,
                        dirty: false,
                        overflowed: false,
                        updated_at: now,
                        completed_at: None,
                    },
                );
            }
            if let Some(draft) = session_state.drafts.get_mut(sid) {
                if !draft.overflowed {
                    if draft.text.len() + delta_text.len() > self.max_draft_bytes {
                        draft.overflowed = true;
                        draft.dirty = false;
                        draft.complete = true;
                        draft.completed_at = Some(now);
                        if draft.rev > 0 {
                            session_state
                                .pending_clears
                                .push_back(draft.stream_id.clone());
                        }
                    } else {
                        draft.text.push_str(delta_text);
                        draft.dirty = true;
                        draft.updated_at = now;
                    }
                }
            }

            immediate_emits = collect_emits(session_state, true);
            let has_dirty = session_state.drafts.values().any(|d| d.dirty)
                || !session_state.pending_clears.is_empty();
            let has_drafts = !session_state.drafts.is_empty();
            if (has_dirty || has_drafts) && st.started && !st.stop && !st.flush_running {
                st.flush_running = true;
                need_flush_thread = true;
            }
        }

        if need_flush_thread {
            self.spawn_flush_thread_from_ref();
        }
        for payload in immediate_emits {
            (self.emit_event)(key, payload);
        }
    }

    /// Completes a direct stream draft so clients reconcile it smoothly with the
    /// persisted assistant message.
    pub fn ingest_direct_complete(&self, canonical_key: &str, stream_id: &str) {
        let key = canonical_key.trim();
        let sid = stream_id.trim();
        if key.is_empty() || sid.is_empty() {
            return;
        }
        let now = Instant::now();
        let immediate_emits: Vec<Value>;
        let mut need_flush_thread = false;

        {
            let (lock, _cvar) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session_state) = st.sessions.get_mut(key) else {
                return;
            };
            session_state.last_activity = now;
            if let Some(draft) = session_state.drafts.get_mut(sid) {
                if !draft.overflowed && !draft.complete {
                    draft.complete = true;
                    draft.completed_at = Some(now);
                    draft.dirty = true;
                    draft.updated_at = now;
                }
            }
            immediate_emits = collect_emits(session_state, true);
            let has_dirty = session_state.drafts.values().any(|d| d.dirty)
                || !session_state.pending_clears.is_empty();
            let has_drafts = !session_state.drafts.is_empty();
            if (has_dirty || has_drafts) && st.started && !st.stop && !st.flush_running {
                st.flush_running = true;
                need_flush_thread = true;
            }
        }

        if need_flush_thread {
            self.spawn_flush_thread_from_ref();
        }
        for payload in immediate_emits {
            (self.emit_event)(key, payload);
        }
        if let Some(ref cb) = self.on_turn_activity {
            cb(key);
        }
    }

    /// Feeds one native live event for `runtime:session_id`.
    pub fn ingest(&self, runtime: &str, session_id: &str, raw_event: &Value) {
        let rt = runtime.trim().to_ascii_lowercase();
        let sid = session_id.trim();
        if rt.is_empty() || sid.is_empty() || !raw_event.is_object() {
            return;
        }
        let canonical_key = format!("{rt}:{sid}");
        let now = Instant::now();
        let wall_now = now_unix_f64();
        let immediate_emits: Vec<Value>;
        let mut turn_activity = false;
        let mut need_flush_thread = false;

        {
            let (lock, _cvar) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !st.sessions.contains_key(&canonical_key) {
                let Ok(normalizer) = NativeEventNormalizer::new(&rt, sid) else {
                    return;
                };
                st.sessions.insert(
                    canonical_key.clone(),
                    SessionStream {
                        normalizer: Some(normalizer),
                        drafts: HashMap::new(),
                        draft_order: Vec::new(),
                        pending_clears: VecDeque::new(),
                        last_activity: now,
                    },
                );
                st.session_order.push_back(canonical_key.clone());
                while st.sessions.len() > MAX_SESSIONS {
                    if let Some(oldest) = st.session_order.pop_front() {
                        st.sessions.remove(&oldest);
                    } else {
                        break;
                    }
                }
            } else {
                st.session_order.retain(|k| k != &canonical_key);
                st.session_order.push_back(canonical_key.clone());
            }

            let Some(session_state) = st.sessions.get_mut(&canonical_key) else {
                return;
            };
            session_state.last_activity = now;

            let Some(ref mut normalizer) = session_state.normalizer else {
                return;
            };
            let Ok(updates) = normalizer.normalize(raw_event) else {
                return;
            };

            let mut has_lifecycle = false;
            for update in updates {
                let Some(event) = update.event else {
                    continue;
                };
                if event.kind == NativeEventKind::Lifecycle {
                    has_lifecycle = true;
                    continue;
                }
                if event.kind != NativeEventKind::AssistantMessage {
                    continue;
                }
                let text = event.text.unwrap_or_default();
                if !session_state.drafts.contains_key(&update.key) {
                    if text.trim().is_empty() {
                        if update.complete == Some(true) {
                            has_lifecycle = true;
                        }
                        continue;
                    }
                    let after_seq = self
                        .after_seq_provider
                        .as_ref()
                        .map(|f| f(&canonical_key))
                        .unwrap_or(0);
                    session_state.draft_order.push(update.key.clone());
                    session_state.drafts.insert(
                        update.key.clone(),
                        DraftState {
                            stream_id: update.key.clone(),
                            after_seq,
                            timestamp: wall_now,
                            text: String::new(),
                            sent_text: String::new(),
                            rev: 0,
                            complete: false,
                            dirty: false,
                            overflowed: false,
                            updated_at: now,
                            completed_at: None,
                        },
                    );
                }
                let Some(draft) = session_state.drafts.get_mut(&update.key) else {
                    continue;
                };
                if draft.overflowed {
                    continue;
                }
                if text.len() > self.max_draft_bytes {
                    draft.overflowed = true;
                    draft.dirty = false;
                    draft.complete = true;
                    draft.completed_at = Some(now);
                    if draft.rev > 0 {
                        session_state
                            .pending_clears
                            .push_back(draft.stream_id.clone());
                    }
                    continue;
                }
                if text != draft.text {
                    draft.text = text;
                    draft.dirty = true;
                    draft.updated_at = now;
                }
                if update.complete == Some(true) && !draft.complete {
                    draft.complete = true;
                    draft.completed_at = Some(now);
                    draft.dirty = true;
                    draft.updated_at = now;
                    turn_activity = true;
                }
            }

            if has_lifecycle
                && session_state.normalizer.as_ref().is_some_and(|n| {
                    matches!(
                        n.outcome.status,
                        NativeOutcomeStatus::Done | NativeOutcomeStatus::Aborted
                    )
                })
            {
                turn_activity = true;
                for draft in session_state.drafts.values_mut() {
                    if !draft.overflowed && !draft.complete {
                        draft.complete = true;
                        draft.completed_at = Some(now);
                        draft.dirty = true;
                        draft.updated_at = now;
                    }
                }
            }

            immediate_emits = collect_emits(session_state, true);
            let has_dirty = session_state.drafts.values().any(|d| d.dirty)
                || !session_state.pending_clears.is_empty();
            let has_drafts = !session_state.drafts.is_empty();
            if (has_dirty || has_drafts) && st.started && !st.stop && !st.flush_running {
                st.flush_running = true;
                need_flush_thread = true;
            }
        }

        if need_flush_thread {
            // Note: we can't call self.spawn_flush_thread without Arc<Self>, so we spawn
            // using Arc clones of the broker's shared handles.
            self.spawn_flush_thread_from_ref();
        }

        for payload in immediate_emits {
            (self.emit_event)(&canonical_key, payload);
        }
        if turn_activity {
            if let Some(ref cb) = self.on_turn_activity {
                cb(&canonical_key);
            }
        }
    }

    fn spawn_flush_thread_from_ref(&self) {
        let inner = Arc::clone(&self.inner);
        let emit_event = Arc::clone(&self.emit_event);
        let flush_interval = self.flush_interval;
        let complete_grace = self.complete_grace;
        let idle_draft = self.idle_draft;
        if let Ok(handle) = std::thread::Builder::new()
            .name("corral-live-flush".to_string())
            .spawn(move || {
                flush_loop_body(
                    inner,
                    emit_event,
                    flush_interval,
                    complete_grace,
                    idle_draft,
                );
            })
        {
            if let Ok(mut guard) = self.flush_thread.lock() {
                *guard = Some(handle);
            }
        } else {
            let (lock, _) = &*self.inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.flush_running = false;
        }
    }

    fn flush_loop(&self) {
        flush_loop_body(
            Arc::clone(&self.inner),
            Arc::clone(&self.emit_event),
            self.flush_interval,
            self.complete_grace,
            self.idle_draft,
        );
    }

    /// Returns currently active non-empty drafts at their last published revision for
    /// mid-turn `session.watch` snapshots. Never consumes unflushed text.
    pub fn active_streams(&self, canonical_key: &str) -> Vec<Value> {
        let (lock, _) = &*self.inner;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session_state) = st.sessions.get(canonical_key) else {
            return Vec::new();
        };
        let mut snapshots = Vec::new();
        for sid in &session_state.draft_order {
            let Some(draft) = session_state.drafts.get(sid) else {
                continue;
            };
            if draft.overflowed || draft.rev == 0 || draft.sent_text.trim().is_empty() {
                continue;
            }
            snapshots.push(json!({
                "stream_id": draft.stream_id,
                "rev": draft.rev,
                "role": "assistant",
                "text": draft.sent_text,
                "after_seq": draft.after_seq,
                "complete": draft.complete,
                "timestamp": draft.timestamp,
            }));
        }
        snapshots
    }

    /// Drops ephemeral drafts superseded by newly arrived durable `RichMessage`s.
    pub fn reconcile_official(&self, canonical_key: &str, new_messages: &[Value]) -> Vec<String> {
        let assistant_msgs: Vec<(u64, String)> = new_messages
            .iter()
            .filter_map(|m| {
                let role = m.get("role").and_then(Value::as_str)?;
                if !role.eq_ignore_ascii_case("assistant") {
                    return None;
                }
                let seq = m.get("seq").and_then(Value::as_u64).unwrap_or(0);
                if seq == 0 {
                    return None;
                }
                let text = m
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                Some((seq, text))
            })
            .collect();
        if assistant_msgs.is_empty() {
            return Vec::new();
        }
        let max_seq = assistant_msgs.iter().map(|(s, _)| *s).max().unwrap_or(0);
        let (lock, _) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session_state) = st.sessions.get_mut(canonical_key) else {
            return Vec::new();
        };
        let mut cleared = Vec::new();
        let keys: Vec<String> = session_state.draft_order.clone();
        for sid in keys {
            let remove = if let Some(draft) = session_state.drafts.get(&sid) {
                let draft_text = draft.text.trim();
                let text_match = !draft_text.is_empty()
                    && assistant_msgs.iter().any(|(seq, official)| {
                        if official.is_empty() {
                            return false;
                        }
                        if !(*seq > draft.after_seq || draft.after_seq == 0) {
                            return false;
                        }
                        official == draft_text
                            || official.starts_with(draft_text)
                            || (draft_text.len() >= 16 && official.contains(draft_text))
                    });
                let complete_match = draft.complete && max_seq > draft.after_seq;
                text_match || complete_match
            } else {
                false
            };
            if remove {
                if let Some(draft) = session_state.drafts.remove(&sid) {
                    session_state.draft_order.retain(|k| k != &sid);
                    if draft.rev > 0 && !draft.overflowed {
                        cleared.push(sid);
                    }
                }
            }
        }
        cleared
    }

    /// Clears all ephemeral drafts for a reset/stopped session.
    pub fn clear_session(&self, canonical_key: &str) -> Vec<String> {
        let (lock, _) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.session_order.retain(|k| k != canonical_key);
        let Some(session_state) = st.sessions.remove(canonical_key) else {
            return Vec::new();
        };
        session_state
            .draft_order
            .into_iter()
            .filter_map(|sid| {
                let d = session_state.drafts.get(&sid)?;
                (d.rev > 0 && !d.overflowed).then_some(sid)
            })
            .collect()
    }
}

fn collect_emits(state: &mut SessionStream, only_immediate: bool) -> Vec<Value> {
    let mut emits = Vec::new();
    while let Some(sid) = state.pending_clears.pop_front() {
        state.drafts.remove(&sid);
        state.draft_order.retain(|k| k != &sid);
        emits.push(json!({ "op": "clear", "stream_id": sid }));
    }
    let keys = state.draft_order.clone();
    for sid in keys {
        let Some(draft) = state.drafts.get_mut(&sid) else {
            continue;
        };
        if draft.overflowed || !draft.dirty {
            continue;
        }
        let is_immediate = draft.rev == 0 || draft.complete;
        if only_immediate && !is_immediate {
            continue;
        }
        draft.dirty = false;
        draft.rev += 1;
        let payload = if draft.rev == 1 || !draft.text.starts_with(&draft.sent_text) {
            json!({
                "op": "replace",
                "stream_id": draft.stream_id,
                "rev": draft.rev,
                "role": "assistant",
                "text": draft.text,
                "after_seq": draft.after_seq,
                "complete": draft.complete,
                "timestamp": draft.timestamp,
            })
        } else {
            let delta = &draft.text[draft.sent_text.len()..];
            json!({
                "op": "delta",
                "stream_id": draft.stream_id,
                "rev": draft.rev,
                "delta": delta,
                "after_seq": draft.after_seq,
                "complete": draft.complete,
                "timestamp": draft.timestamp,
            })
        };
        draft.sent_text = draft.text.clone();
        emits.push(payload);
    }
    emits
}

fn flush_loop_body(
    inner: Arc<(Mutex<BrokerState>, Condvar)>,
    emit_event: EmitCallback,
    flush_interval: Duration,
    complete_grace: Duration,
    idle_draft: Duration,
) {
    loop {
        let mut pending_out: Vec<(String, Value)> = Vec::new();
        {
            let (lock, cvar) = &*inner;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                st.flush_running = false;
                return;
            }
            let deadline = Instant::now() + flush_interval;
            while !st.stop {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (guard, timeout_res) = cvar
                    .wait_timeout(st, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if timeout_res.timed_out() {
                    break;
                }
            }
            if st.stop {
                st.flush_running = false;
                return;
            }
            let now = Instant::now();
            let keys: Vec<String> = st.session_order.iter().cloned().collect();
            for key in keys {
                let mut remove_session = false;
                if let Some(session_state) = st.sessions.get_mut(&key) {
                    for payload in collect_emits(session_state, false) {
                        pending_out.push((key.clone(), payload));
                    }
                    let dkeys = session_state.draft_order.clone();
                    for sid in dkeys {
                        let expired = session_state.drafts.get(&sid).is_some_and(|draft| {
                            let expired_complete = draft
                                .completed_at
                                .is_some_and(|t| now.duration_since(t) >= complete_grace);
                            let expired_idle = draft.completed_at.is_none()
                                && now.duration_since(draft.updated_at) >= idle_draft;
                            expired_complete || expired_idle
                        });
                        if expired {
                            if let Some(draft) = session_state.drafts.remove(&sid) {
                                session_state.draft_order.retain(|k| k != &sid);
                                if draft.rev > 0 && !draft.overflowed {
                                    pending_out.push((
                                        key.clone(),
                                        json!({ "op": "clear", "stream_id": sid }),
                                    ));
                                }
                            }
                        }
                    }
                    if session_state.drafts.is_empty()
                        && session_state.pending_clears.is_empty()
                        && now.duration_since(session_state.last_activity) > SESSION_IDLE_GC
                    {
                        remove_session = true;
                    }
                }
                if remove_session {
                    st.sessions.remove(&key);
                    st.session_order.retain(|k| k != &key);
                }
            }
        }
        for (key, payload) in pending_out {
            (emit_event)(&key, payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn temp_sock_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-ls-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn broker_flushes_first_chunk_immediately_coalesces_deltas_and_reconciles() {
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let turn_wakes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let wakes_cb = Arc::clone(&turn_wakes);

        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |k, p| {
                events_cb.lock().unwrap().push((k.to_string(), p));
            }),
            on_turn_activity: Some(Arc::new(move |k| {
                wakes_cb.lock().unwrap().push(k.to_string());
            })),
            after_seq_provider: Some(Arc::new(|_| 10)),
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: Duration::from_millis(30),
            complete_grace: Duration::from_secs(5),
            idle_draft: Duration::from_secs(45),
            max_draft_bytes: MAX_DRAFT_BYTES,
        });
        broker.start();

        // First chunk flushes immediately as op=replace rev=1.
        broker.ingest(
            "codex",
            "t1",
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "t1", "itemId": "m1", "delta": "Hello " }
            }),
        );
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "codex:t1");
            assert_eq!(ev[0].1["op"], "replace");
            assert_eq!(ev[0].1["rev"], 1);
            assert_eq!(ev[0].1["text"], "Hello ");
            assert_eq!(ev[0].1["after_seq"], 10);
        }

        // Snapshot reflects published sent_text (rev 1) even before subsequent deltas flush.
        broker.ingest(
            "codex",
            "t1",
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "t1", "itemId": "m1", "delta": "world" }
            }),
        );
        broker.ingest(
            "codex",
            "t1",
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "t1", "itemId": "m1", "delta": "!" }
            }),
        );
        let snap = broker.active_streams("codex:t1");
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0]["rev"], 1);
        assert_eq!(snap[0]["text"], "Hello ");

        // Wait for coalescing tick -> single delta "world!" at rev 2.
        std::thread::sleep(Duration::from_millis(80));
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 2);
            assert_eq!(ev[1].1["op"], "delta");
            assert_eq!(ev[1].1["rev"], 2);
            assert_eq!(ev[1].1["delta"], "world!");
        }

        // Item completion flushes immediately and wakes turn activity.
        broker.ingest(
            "codex",
            "t1",
            &json!({
                "method": "item/completed",
                "params": { "threadId": "t1", "item": { "id": "m1", "type": "agentMessage", "text": "Hello world!" } }
            }),
        );
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 3);
            assert_eq!(ev[2].1["complete"], true);
            assert_eq!(turn_wakes.lock().unwrap().as_slice(), &["codex:t1"]);
        }

        // Reconcile drops superseded draft cleanly.
        let cleared = broker.reconcile_official(
            "codex:t1",
            &[json!({ "seq": 11, "role": "assistant", "text": "Hello world!" })],
        );
        assert_eq!(cleared, vec!["m1"]);
        assert!(broker.active_streams("codex:t1").is_empty());

        broker.stop();
    }

    #[test]
    fn broker_unix_socket_accepts_codex_and_ignores_legacy_pi() {
        let dir = temp_sock_dir("uds");
        let sock_path = dir.join("live-stream.sock");
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);

        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |k, p| {
                events_cb.lock().unwrap().push((k.to_string(), p));
            }),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: Some(sock_path.clone()),
            enable_socket: true,
            enable_opencode_sse: false,
            flush_interval: FLUSH_INTERVAL,
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: MAX_DRAFT_BYTES,
        });
        broker.start();
        assert_eq!(broker.socket_path().as_deref(), Some(sock_path.as_path()));

        let mut client = UnixStream::connect(&sock_path).unwrap();
        let pi_line = json!({
            "v": 1,
            "runtime": "pi",
            "session_id": "pi-1",
            "event": { "type": "message_start", "message": { "id": "m", "role": "assistant", "content": "hi" } }
        })
        .to_string();
        let codex_line = json!({
            "v": 1,
            "runtime": "codex",
            "session_id": "c-1",
            "event": { "method": "item/agentMessage/delta", "params": { "threadId": "c-1", "itemId": "i-1", "delta": "from-uds" } }
        })
        .to_string();
        writeln!(client, "{pi_line}").unwrap();
        writeln!(client, "{codex_line}").unwrap();
        client.flush().unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !events.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let ev = events.lock().unwrap().clone();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "codex:c-1");
        assert_eq!(ev[0].1["text"], "from-uds");

        broker.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_sse_observer_reads_chunked_stream_and_filters_watched_sessions() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_thread = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf);
            let req_text = String::from_utf8_lossy(&req_buf);
            assert!(req_text.contains("GET /api/event HTTP/1.1"));
            assert!(req_text.contains("Authorization: Basic "));
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            sock.write_all(hdr.as_bytes()).unwrap();
            let body1 = "data: {\"id\":\"e1\",\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_other\",\"assistantMessageID\":\"m0\",\"ordinal\":0,\"delta\":\"nope\"}}\n\n";
            let body2 = "data: {\"id\":\"e2\",\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_live\",\"assistantMessageID\":\"m1\",\"ordinal\":0,\"delta\":\"live-sse\"}}\n\n";
            for body in [body1, body2] {
                write!(sock, "{:x}\r\n{body}\r\n", body.len()).unwrap();
                sock.flush().unwrap();
            }
            sock.write_all(b"0\r\n\r\n").unwrap();
            sock.flush().unwrap();
        });

        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let url = format!("http://127.0.0.1:{port}");
        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |k, p| {
                events_cb.lock().unwrap().push((k.to_string(), p));
            }),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: Some(Arc::new(move || {
                Some((url.clone(), Some("secret".to_string())))
            })),
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: true,
            flush_interval: FLUSH_INTERVAL,
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: MAX_DRAFT_BYTES,
        });
        broker.start();
        broker.set_watched_opencode(HashSet::from(["ses_live".to_string()]));

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !events.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let ev = events.lock().unwrap().clone();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "opencode:ses_live");
        assert_eq!(ev[0].1["text"], "live-sse");

        broker.set_watched_opencode(HashSet::new());
        broker.stop();
        let _ = server_thread.join();
    }

    #[test]
    fn held_queue_rebases_deltas_against_snapshot_and_resyncs_ambiguous_clear() {
        let mut q = HeldEventQueue::default();
        // Deltas rev 2, 3, 4 arrive while snapshot (at rev 2) is being built.
        for (rev, chunk) in [(2, "bb"), (3, "cc"), (4, "dd")] {
            q.append(json!({
                "t": "evt",
                "c": "session:codex:t1",
                "d": { "kind": "stream", "op": "delta", "stream_id": "s1", "rev": rev, "delta": chunk }
            }));
        }
        // Ambiguous clear for stream s2 which is still present in snapshot.
        q.append(json!({
            "t": "evt",
            "c": "session:codex:t1",
            "d": { "kind": "stream", "op": "clear", "stream_id": "s2" }
        }));
        // Clear for stream s3 absent from snapshot passes through.
        q.append(json!({
            "t": "evt",
            "c": "session:codex:t1",
            "d": { "kind": "stream", "op": "clear", "stream_id": "s3" }
        }));

        let mut baseline = ChannelBaseline::default();
        baseline.snapshot(&json!({
            "active_streams": [
                { "stream_id": "s1", "rev": 2, "text": "aabb" },
                { "stream_id": "s2", "rev": 1, "text": "xyz" }
            ]
        }));

        let out = q.flush("session:codex:t1", &baseline);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["d"]["op"], "delta");
        assert_eq!(out[0]["d"]["first_rev"], 3);
        assert_eq!(out[0]["d"]["rev"], 4);
        assert_eq!(out[0]["d"]["delta"], "ccdd");
        assert_eq!(out[1]["d"]["resync"], true);
        assert_eq!(out[2]["d"]["op"], "clear");
        assert_eq!(out[2]["d"]["stream_id"], "s3");
    }

    #[test]
    fn held_queue_overflow_emits_single_resync_marker() {
        let mut q = HeldEventQueue::default();
        for i in 0..=MAX_HELD_EVENT_COUNT {
            q.append(json!({
                "t": "evt",
                "c": "session:codex:t1",
                "d": { "kind": "stream", "op": "delta", "stream_id": "s1", "rev": i + 1, "delta": "x" }
            }));
        }
        assert!(q.overflowed);
        let mut baseline = ChannelBaseline::default();
        baseline.snapshot(&json!({ "active_streams": [] }));
        let out = q.flush("session:codex:t1", &baseline);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["d"]["resync"], true);
    }

    #[test]
    fn draft_overflow_emits_clear_and_stops_streaming() {
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |k, p| {
                events_cb.lock().unwrap().push((k.to_string(), p));
            }),
            on_turn_activity: None,
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: Duration::from_millis(20),
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: 1024,
        });
        broker.start();

        broker.ingest(
            "codex",
            "t1",
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "t1", "itemId": "m1", "delta": "start" }
            }),
        );
        let huge = "a".repeat(2048);
        broker.ingest(
            "codex",
            "t1",
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "t1", "itemId": "m1", "delta": huge }
            }),
        );
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].1["op"], "replace");
        assert_eq!(ev[1].1["op"], "clear");
        assert_eq!(ev[1].1["stream_id"], "m1");
        assert!(broker.active_streams("codex:t1").is_empty());

        broker.stop();
    }

    #[test]
    fn acp_socket_envelopes_and_inprocess_helpers_stream_for_any_active_runtime() {
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let activity: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let activity_cb = Arc::clone(&activity);
        let sock_path =
            std::env::temp_dir().join(format!("corral-acp-live-test-{}.sock", std::process::id()));
        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |k, p| {
                events_cb.lock().unwrap().push((k.to_string(), p));
            }),
            on_turn_activity: Some(Arc::new(move |k| {
                activity_cb.lock().unwrap().push(k.to_string());
            })),
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: Some(sock_path.clone()),
            enable_socket: true,
            enable_opencode_sse: false,
            flush_interval: Duration::from_millis(20),
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: MAX_DRAFT_BYTES,
        });
        broker.start();

        // Wait briefly for socket bind.
        let mut conn = None;
        for _ in 0..40 {
            if let Ok(s) = UnixStream::connect(&sock_path) {
                conn = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut conn = conn.expect("connect to live-stream socket");
        let chunk_env = json!({
            "v": 1,
            "protocol": "acp",
            "runtime": "antigravity",
            "session_id": "ag-1",
            "event": {
                "method": "session/update",
                "params": {
                    "sessionId": "ag-1",
                    "turnId": "t1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Hello " }
                    }
                }
            }
        });
        let done_env = json!({
            "v": 1,
            "protocol": "acp",
            "runtime": "antigravity",
            "session_id": "ag-1",
            "event": {
                "method": "acp/turn_completed",
                "params": {
                    "sessionId": "ag-1",
                    "turnId": "t1",
                    "stopReason": "end_turn"
                }
            }
        });
        // Legacy non-ACP Pi frame must still be ignored.
        let legacy_pi = json!({
            "v": 1,
            "runtime": "pi",
            "session_id": "p1",
            "event": { "type": "message_update" }
        });
        writeln!(conn, "{}", legacy_pi).unwrap();
        writeln!(conn, "{}", chunk_env).unwrap();
        conn.flush().unwrap();
        let first_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < first_deadline {
            if !events.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        broker.ingest_acp_chunk("antigravity", "ag-1", "t1", "ACP!");
        std::thread::sleep(Duration::from_millis(40));
        writeln!(conn, "{}", done_env).unwrap();
        conn.flush().unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !activity.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        let ev = events.lock().unwrap();
        assert!(
            ev.iter().all(|(k, _)| k == "antigravity:ag-1"),
            "unexpected keys: {ev:?}"
        );
        assert!(ev
            .iter()
            .any(|(_, p)| p["op"] == "replace" && p["text"] == "Hello "));
        assert!(ev.iter().any(|(_, p)| p["complete"] == true));
        assert!(activity
            .lock()
            .unwrap()
            .iter()
            .any(|k| k == "antigravity:ag-1"));

        broker.stop();
        let _ = fs::remove_file(&sock_path);
    }

    #[test]
    fn direct_stream_supports_coco_main_without_seshkit_normalizer() {
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let activity: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = Arc::clone(&events);
        let act_cb = Arc::clone(&activity);
        let broker = LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(move |key, payload| {
                ev_cb.lock().unwrap().push((key.to_string(), payload));
            }),
            on_turn_activity: Some(Arc::new(move |key| {
                act_cb.lock().unwrap().push(key.to_string());
            })),
            after_seq_provider: None,
            opencode_resolver: None,
            socket_path: None,
            enable_socket: false,
            enable_opencode_sse: false,
            flush_interval: Duration::from_millis(15),
            complete_grace: Duration::from_millis(200),
            idle_draft: Duration::from_secs(5),
            max_draft_bytes: 8192,
        });
        broker.start();
        broker.ingest_direct_chunk("coco:main", "coco-turn-1", "你好 ");
        broker.ingest_direct_chunk("coco:main", "coco-turn-1", "Max！");
        broker.ingest_direct_complete("coco:main", "coco-turn-1");

        let ev = events.lock().unwrap();
        assert!(ev
            .iter()
            .any(|(k, p)| k == "coco:main" && p["op"] == "replace" && p["text"] == "你好 "));
        assert!(ev
            .iter()
            .any(|(k, p)| k == "coco:main" && p["complete"] == true));
        assert!(activity.lock().unwrap().iter().any(|k| k == "coco:main"));
        let active = broker.active_streams("coco:main");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0]["text"], "你好 Max！");

        let cleared = broker.reconcile_official(
            "coco:main",
            &[json!({ "seq": 5, "role": "assistant", "text": "你好 Max！" })],
        );
        assert_eq!(cleared, vec!["coco-turn-1"]);
        broker.stop();
    }
}
