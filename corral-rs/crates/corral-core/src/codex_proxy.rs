//! Transparent local Codex `app-server` Unix-socket bridge for exact hosted-session identity
//! and non-blocking live chat streaming.
//!
//! Port of legacy `corral.codex_proxy`:
//! - Spawns `codex app-server --stdio` (moving `--dangerously-bypass-approvals-and-sandbox`
//!   and `--add-dir` onto `-c` config overrides supported by `app-server`).
//! - Launches `codex --remote unix://<socket> <tui_args...>` (stripping `--no-daemon`,
//!   `--remote`, `--dangerously-bypass-approvals-and-sandbox`, and `--add-dir`).
//! - Forwards JSON-RPC frames unchanged while:
//!   1. Inspecting `thread/start`, `thread/resume`, and `thread/fork` responses to write
//!      verified `CodexClaim` JSON files at `$CORRAL_CODEX_CLAIM_PATH`.
//!   2. Tapping live streaming notifications (`item/agentMessage/delta`, `item/started`,
//!      `item/completed`, `turn/started`, `turn/completed`, `error`) to the daemon's
//!      user-private local Unix socket (`live-stream.sock`) on a non-blocking background thread.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::identity::{
    codex_claims_dir, is_uuid_like, write_codex_claim_to, CodexClaim, CODEX_CLAIM_PATH_ENV,
};
use crate::paths::{cache_dir, home_dir};

const NO_DAEMON_FLAG: &str = "--no-daemon";
const AUTO_APPROVE_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const LIVE_STREAM_SOCKET_ENV: &str = "CORRAL_LIVE_STREAM_SOCKET";
const LIVE_STREAM_SOCKET_NAME: &str = "live-stream.sock";
const LIVE_TAP_QUEUE_CAPACITY: usize = 256;
const LIVE_RETRY_COOLDOWN: Duration = Duration::from_secs(2);

fn is_thread_method(method: &str) -> bool {
    matches!(method, "thread/start" | "thread/resume" | "thread/fork")
}

fn is_live_stream_method(method: &str) -> bool {
    matches!(
        method,
        "item/agentMessage/delta"
            | "item/started"
            | "item/completed"
            | "turn/started"
            | "turn/completed"
            | "error"
    )
}

/// Resolves the user-private Unix socket path for host live chat events.
pub fn live_stream_socket_path() -> PathBuf {
    if let Ok(raw) = std::env::var(LIVE_STREAM_SOCKET_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Some(rest) = trimmed.strip_prefix("~/") {
                return home_dir().join(rest);
            }
            return PathBuf::from(trimmed);
        }
    }
    cache_dir().join(LIVE_STREAM_SOCKET_NAME)
}

/// Best-effort non-blocking Unix-socket publisher for live Codex notifications.
///
/// Runs on a dedicated background writer thread so a missing/closed daemon socket
/// or backpressure can never stall JSON-RPC forwarding to the Codex TUI.
pub struct LiveStreamTap {
    tx: Option<SyncSender<Option<Vec<u8>>>>,
    thread: Option<JoinHandle<()>>,
    disabled_until: Mutex<Option<Instant>>,
    root_thread_id: Mutex<Option<String>>,
}

impl LiveStreamTap {
    pub fn start(socket_path: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Option<Vec<u8>>>(LIVE_TAP_QUEUE_CAPACITY);
        let thread = std::thread::Builder::new()
            .name("codex-live-tap".to_string())
            .spawn(move || {
                let mut sock: Option<UnixStream> = None;
                let mut last_connect_fail: Option<Instant> = None;
                while let Ok(Some(item)) = rx.recv() {
                    if sock.is_none() {
                        let now = Instant::now();
                        if last_connect_fail
                            .is_some_and(|t| now.duration_since(t) < LIVE_RETRY_COOLDOWN)
                        {
                            continue;
                        }
                        let path = socket_path.clone().unwrap_or_else(live_stream_socket_path);
                        if !path.exists() {
                            last_connect_fail = Some(now);
                            continue;
                        }
                        match UnixStream::connect(&path) {
                            Ok(candidate) => {
                                let _ =
                                    candidate.set_write_timeout(Some(Duration::from_millis(500)));
                                sock = Some(candidate);
                            }
                            Err(_) => {
                                last_connect_fail = Some(now);
                                continue;
                            }
                        }
                    }
                    if let Some(ref mut s) = sock {
                        if s.write_all(&item).is_err() {
                            last_connect_fail = Some(Instant::now());
                            sock = None;
                        }
                    }
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            thread,
            disabled_until: Mutex::new(None),
            root_thread_id: Mutex::new(None),
        }
    }

    pub fn set_root_thread_id(&self, thread_id: &str) {
        if !thread_id.is_empty() {
            if let Ok(mut g) = self.root_thread_id.lock() {
                *g = Some(thread_id.to_string());
            }
        }
    }

    pub fn observe_outgoing(&self, message: &Value) {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        if !is_live_stream_method(method) {
            return;
        }
        let thread_id = message
            .pointer("/params/threadId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.root_thread_id.lock().ok().and_then(|g| g.clone()));
        let Some(thread_id) = thread_id else {
            return;
        };
        if let Ok(g) = self.disabled_until.lock() {
            if g.is_some_and(|until| Instant::now() < until) {
                return;
            }
        }
        let envelope = json!({
            "v": 1,
            "runtime": "codex",
            "session_id": thread_id,
            "event": message,
        });
        let Ok(mut payload) = serde_json::to_vec(&envelope) else {
            return;
        };
        payload.push(b'\n');
        if let Some(ref tx) = self.tx {
            if let Err(TrySendError::Full(_)) = tx.try_send(Some(payload)) {
                // Pause briefly rather than dropping partial characters silently.
                if let Ok(mut g) = self.disabled_until.lock() {
                    *g = Some(Instant::now() + LIVE_RETRY_COOLDOWN);
                }
            }
        }
    }

    pub fn close(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(None);
            drop(tx);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveStreamTap {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(None);
            drop(tx);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn abs_path_string(raw: &str) -> String {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_string_lossy().into_owned()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p).to_string_lossy().into_owned()
    } else {
        raw.to_string()
    }
}

/// Separates `codex` invocation argv (`["codex", ...]`) into `(tui_args, server_args)`.
/// Strips `--no-daemon`, `--remote`, `--dangerously-bypass-approvals-and-sandbox`, and
/// `--add-dir` from `tui_args`, translating local launch policy and workspace roots onto
/// `app-server --stdio` `-c` overrides.
pub fn parse_remote_launch_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut tui_args = Vec::new();
    let mut roots = Vec::new();
    let mut auto_approve = false;
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let mut idx = 0;
    while idx < rest.len() {
        let tok = &rest[idx];
        if tok == "--" {
            tui_args.extend_from_slice(&rest[idx..]);
            break;
        }
        if tok == NO_DAEMON_FLAG {
            idx += 1;
            continue;
        }
        if tok == "--remote" {
            idx += 2;
            continue;
        }
        if tok.starts_with("--remote=") {
            idx += 1;
            continue;
        }
        if tok == AUTO_APPROVE_FLAG {
            auto_approve = true;
            idx += 1;
            continue;
        }
        if tok == "--add-dir" {
            if let Some(dir) = rest.get(idx + 1).filter(|s| !s.is_empty()) {
                roots.push(abs_path_string(dir));
            }
            idx += 2;
            continue;
        }
        if let Some(dir) = tok.strip_prefix("--add-dir=") {
            if !dir.is_empty() {
                roots.push(abs_path_string(dir));
            }
            idx += 1;
            continue;
        }
        tui_args.push(tok.clone());
        idx += 1;
    }

    let mut server_args = vec!["app-server".to_string(), "--stdio".to_string()];
    if auto_approve {
        server_args.push("-c".to_string());
        server_args.push("approval_policy=never".to_string());
        server_args.push("-c".to_string());
        server_args.push("sandbox_mode=danger-full-access".to_string());
    }
    if !roots.is_empty() {
        if let Ok(encoded) = serde_json::to_string(&roots) {
            let safe = encoded.replace('\x7f', r"\u007f");
            server_args.push("-c".to_string());
            server_args.push(format!("sandbox_workspace_write.writable_roots={safe}"));
        }
    }
    (tui_args, server_args)
}

/// Wraps a `codex` command argv to run through `<corral_bin> internal codex-proxy -- <argv>`
/// when `CORRAL_CODEX_CLAIM_PATH` is used and `argv` is not already wrapped or `--remote`.
pub fn wrap_codex_proxy_argv(corral_bin: &Path, argv: &[String]) -> Vec<String> {
    if argv.is_empty() {
        return argv.to_vec();
    }
    if argv
        .iter()
        .any(|a| a == "codex-proxy" || a == "--remote" || a.starts_with("--remote="))
    {
        return argv.to_vec();
    }
    let mut out = vec![
        corral_bin.display().to_string(),
        "internal".to_string(),
        "codex-proxy".to_string(),
        "--".to_string(),
    ];
    out.extend_from_slice(argv);
    out
}

fn request_key(msg: &Value) -> Option<String> {
    let id = msg.get("id")?;
    match id {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Validates and writes a `CodexClaim` (`thread_id`, `rollout_path`, `pid`) to `claim_path`.
/// Enforces UUID format, `rollout_path` ending in `<thread_id>.jsonl` under `sessions_root`
/// (default `~/.codex/sessions`), optional `session_meta` header consistency, and parent dir check.
pub fn write_verified_codex_claim(
    claim_path: &Path,
    thread_id: &str,
    rollout_path: &str,
    pid: u32,
    sessions_root_override: Option<&Path>,
    claims_dir_override: Option<&Path>,
) -> bool {
    write_thread_claim(
        claim_path,
        thread_id,
        rollout_path,
        pid,
        sessions_root_override,
        claims_dir_override,
        &Value::Null,
    )
}

fn write_thread_claim(
    claim_path: &Path,
    thread_id: &str,
    rollout_path: &str,
    pid: u32,
    sessions_root_override: Option<&Path>,
    claims_dir_override: Option<&Path>,
    result: &Value,
) -> bool {
    if !is_uuid_like(thread_id) {
        return false;
    }
    let Ok(resolved_rollout) = std::fs::canonicalize(rollout_path).or_else(|_| {
        let p = Path::new(rollout_path);
        if p.is_absolute() {
            Ok(p.to_path_buf())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "relative rollout path",
            ))
        }
    }) else {
        return false;
    };

    let default_sessions_root = home_dir().join(".codex").join("sessions");
    let sessions_root = sessions_root_override.unwrap_or(&default_sessions_root);
    let canonical_sessions_root =
        std::fs::canonicalize(sessions_root).unwrap_or_else(|_| sessions_root.to_path_buf());
    if !resolved_rollout.starts_with(&canonical_sessions_root) {
        return false;
    }
    let expected_suffix = format!("{thread_id}.jsonl");
    if !resolved_rollout
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(&expected_suffix))
    {
        return false;
    }

    if resolved_rollout.is_file() {
        if let Ok(file) = File::open(&resolved_rollout) {
            let mut reader = BufReader::new(file);
            let mut header = String::new();
            if reader.read_line(&mut header).is_ok() && !header.trim().is_empty() {
                if let Ok(first) = serde_json::from_str::<Value>(&header) {
                    let ty = first.get("type").and_then(Value::as_str);
                    let pid_val = first.pointer("/payload/id").and_then(Value::as_str);
                    if ty != Some("session_meta") || pid_val != Some(thread_id) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
    }

    let default_claims_dir = codex_claims_dir();
    let expected_claims_dir = claims_dir_override.unwrap_or(&default_claims_dir);
    let _ = std::fs::create_dir_all(expected_claims_dir);
    if let (Some(parent), Ok(canon_claims)) = (
        claim_path
            .parent()
            .and_then(|p| std::fs::canonicalize(p).ok()),
        std::fs::canonicalize(expected_claims_dir),
    ) {
        if parent != canon_claims {
            return false;
        }
    }
    if std::fs::symlink_metadata(claim_path).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }

    let claim = CodexClaim {
        thread_id: thread_id.to_string(),
        rollout_path: resolved_rollout.to_string_lossy().into_owned(),
        model: result["model"].as_str().map(str::to_owned),
        effort: result["reasoningEffort"].as_str().map(str::to_owned),
        pid,
    };
    if write_codex_claim_to(claim_path, &claim).is_err() {
        return false;
    }
    if claims_dir_override.is_none() && claim.model.is_some() {
        let by_thread = crate::paths::cache_dir()
            .join("codex-models")
            .join(format!("{thread_id}.json"));
        let _ = write_codex_claim_to(&by_thread, &claim);
    }
    true
}

/// Inspects an outgoing `app-server` JSON-RPC line, updates `pending` / `root_thread_id`,
/// writes a `CodexClaim` on `thread/start|resume|fork` responses, and forwards live stream
/// notifications to `tap` if provided.
#[allow(clippy::too_many_arguments)]
pub fn observe_rpc_line_with_tap(
    line: &str,
    pending: &mut HashMap<String, String>,
    root_thread_id: &mut Option<String>,
    claim_path: Option<&Path>,
    pid: u32,
    sessions_root_override: Option<&Path>,
    claims_dir_override: Option<&Path>,
    tap: Option<&LiveStreamTap>,
) -> bool {
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let mut wrote_claim = false;
    if let Some(key) = request_key(&msg) {
        if pending.remove(&key).is_some() {
            if let Some(thread) = msg.pointer("/result/thread").and_then(Value::as_object) {
                if let Some(thread_id) = thread.get("id").and_then(Value::as_str) {
                    *root_thread_id = Some(thread_id.to_string());
                    if let Some(t) = tap {
                        t.set_root_thread_id(thread_id);
                    }
                    if let (Some(path_str), Some(dest)) =
                        (thread.get("path").and_then(Value::as_str), claim_path)
                    {
                        wrote_claim = write_thread_claim(
                            dest,
                            thread_id,
                            path_str,
                            pid,
                            sessions_root_override,
                            claims_dir_override,
                            &msg["result"],
                        );
                    }
                }
            }
        }
    }
    if let Some(t) = tap {
        t.observe_outgoing(&msg);
    }
    wrote_claim
}

/// Inspects an outgoing `app-server` JSON-RPC line and updates `pending` / `root_thread_id`
/// and writes a `CodexClaim` when a `thread/start|resume|fork` response returns `thread.{id, path}`.
pub fn observe_rpc_line(
    line: &str,
    pending: &mut HashMap<String, String>,
    root_thread_id: &mut Option<String>,
    claim_path: Option<&Path>,
    pid: u32,
    sessions_root_override: Option<&Path>,
    claims_dir_override: Option<&Path>,
) -> bool {
    observe_rpc_line_with_tap(
        line,
        pending,
        root_thread_id,
        claim_path,
        pid,
        sessions_root_override,
        claims_dir_override,
        None,
    )
}

/// Records an incoming TUI -> app-server JSON-RPC request if it starts/resumes/forks a thread.
pub fn track_incoming_rpc_line(line: &str, pending: &mut HashMap<String, String>) {
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return;
    };
    if !is_thread_method(method) {
        return;
    }
    if let Some(key) = request_key(&msg) {
        pending.insert(key, method.to_string());
    }
}

// ---------------------------------------------------------------------------
// Minimal RFC 6455 WebSocket-over-Unix-Socket helpers (zero extra dependencies)
// ---------------------------------------------------------------------------

fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, val) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn websocket_accept_key(client_key: &str) -> String {
    let combined = format!("{}{WS_GUID}", client_key.trim());
    base64_encode(&sha1_digest(combined.as_bytes()))
}

fn ws_handshake(reader: &mut BufReader<UnixStream>, writer: &mut UnixStream) -> Result<()> {
    let mut sec_key = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                sec_key = Some(v.trim().to_string());
            }
        }
    }
    let Some(key) = sec_key else {
        bail!("missing Sec-WebSocket-Key");
    };
    let accept = websocket_accept_key(&key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    writer.write_all(resp.as_bytes())?;
    writer.flush()?;
    Ok(())
}

enum WsFrame {
    Text(String),
    Ping(Vec<u8>),
    Close,
    Other,
}

fn ws_read_single_frame<R: Read>(r: &mut R) -> Result<Option<(bool, u8, Vec<u8>)>> {
    let mut hdr = [0u8; 2];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let fin = (hdr[0] & 0x80) != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7f) as u64;
    if len == 126 {
        let mut ext = [0u8; 2];
        r.read_exact(&mut ext)?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext);
    }
    if len > 64 * 1024 * 1024 {
        bail!("websocket frame too large: {len}");
    }
    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload)?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok(Some((fin, opcode, payload)))
}

fn ws_read_frame<R: Read>(r: &mut R) -> Result<Option<WsFrame>> {
    let mut text_buf: Option<Vec<u8>> = None;
    loop {
        let Some((fin, opcode, payload)) = ws_read_single_frame(r)? else {
            return Ok(None);
        };
        match opcode {
            0x8 => return Ok(Some(WsFrame::Close)),
            0x9 => return Ok(Some(WsFrame::Ping(payload))),
            0xA => {
                if text_buf.is_none() {
                    return Ok(Some(WsFrame::Other));
                }
            }
            0x1 => {
                if fin {
                    return Ok(Some(WsFrame::Text(
                        String::from_utf8_lossy(&payload).into_owned(),
                    )));
                }
                text_buf = Some(payload);
            }
            0x0 => {
                if let Some(ref mut buf) = text_buf {
                    if buf.len().saturating_add(payload.len()) > 64 * 1024 * 1024 {
                        bail!("fragmented websocket message too large");
                    }
                    buf.extend_from_slice(&payload);
                    if fin {
                        let done = text_buf.take().unwrap_or_default();
                        return Ok(Some(WsFrame::Text(
                            String::from_utf8_lossy(&done).into_owned(),
                        )));
                    }
                } else if fin {
                    return Ok(Some(WsFrame::Other));
                }
            }
            _ => {
                if text_buf.is_none() {
                    return Ok(Some(WsFrame::Other));
                }
            }
        }
    }
}

fn ws_write_frame<W: Write>(w: &mut W, opcode: u8, payload: &[u8]) -> Result<()> {
    let mut hdr = Vec::with_capacity(10);
    hdr.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        hdr.push(len as u8);
    } else if len <= u16::MAX as usize {
        hdr.push(126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    w.write_all(&hdr)?;
    w.write_all(payload)?;
    w.flush()?;
    Ok(())
}

/// Runs the Codex app-server Unix-socket bridge (`codex ...`), writing verified
/// `CodexClaim` JSON at `$CORRAL_CODEX_CLAIM_PATH`, tapping live streaming notifications
/// to `live-stream.sock`, and returning the TUI exit code.
pub fn run_codex_proxy(args: &[String]) -> Result<i32> {
    if args.is_empty() {
        bail!("Codex launch command is missing");
    }
    let codex = crate::shell_env::which(&args[0])
        .with_context(|| format!("Codex executable '{}' is unavailable", args[0]))?;
    let (tui_args, server_args) = parse_remote_launch_args(args);
    let tap = Arc::new(LiveStreamTap::start(None));

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = std::env::temp_dir().join(format!("corral-codex-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700));
    }
    let sock_path = tmp_dir.join("rpc.sock");

    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = CleanupDir(tmp_dir);

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed binding {}", sock_path.display()))?;

    let mut upstream = Command::new(&codex)
        .args(&server_args)
        .env("PATH", crate::shell_env::resolved_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed spawning {} app-server", codex.display()))?;

    let upstream_stdin = upstream.stdin.take().context("upstream stdin missing")?;
    let upstream_stdout = upstream.stdout.take().context("upstream stdout missing")?;

    let mut tui_cmd = Command::new(&codex);
    tui_cmd
        .arg("--remote")
        .arg(format!("unix://{}", sock_path.display()))
        .args(&tui_args)
        .env("PATH", crate::shell_env::resolved_path());
    let mut tui: Child = tui_cmd
        .spawn()
        .with_context(|| format!("failed spawning {} --remote", codex.display()))?;

    let (stream, _) = listener.accept().context("codex TUI failed connecting")?;
    let mut write_sock = stream.try_clone()?;
    let mut ws_reader = BufReader::new(stream);
    ws_handshake(&mut ws_reader, &mut write_sock)?;

    let pending: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let writer_stream = Arc::new(Mutex::new(write_sock));
    let claim_path = std::env::var(CODEX_CLAIM_PATH_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let pid = std::process::id();

    let pending_out = Arc::clone(&pending);
    let ws_out = Arc::clone(&writer_stream);
    let tap_out = Arc::clone(&tap);
    let out_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(upstream_stdout);
        let mut root_tid = None;
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            {
                let mut map = pending_out.lock().unwrap_or_else(|e| e.into_inner());
                observe_rpc_line_with_tap(
                    trimmed,
                    &mut map,
                    &mut root_tid,
                    claim_path.as_deref(),
                    pid,
                    None,
                    None,
                    Some(&tap_out),
                );
            }
            if let Ok(mut ws) = ws_out.lock() {
                if ws_write_frame(&mut *ws, 0x1, trimmed.as_bytes()).is_err() {
                    break;
                }
            }
            line.clear();
        }
    });

    let mut up_in = upstream_stdin;
    while let Ok(Some(frame)) = ws_read_frame(&mut ws_reader) {
        match frame {
            WsFrame::Text(text) => {
                {
                    let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
                    track_incoming_rpc_line(&text, &mut map);
                }
                if writeln!(up_in, "{text}").is_err() || up_in.flush().is_err() {
                    break;
                }
            }
            WsFrame::Ping(data) => {
                if let Ok(mut ws) = writer_stream.lock() {
                    let _ = ws_write_frame(&mut *ws, 0xA, &data);
                }
            }
            WsFrame::Close => break,
            WsFrame::Other => {}
        }
    }
    drop(up_in);

    let status = tui.wait()?;
    let _ = upstream.kill();
    let _ = upstream.wait();
    let _ = out_thread.join();
    if let Ok(owned) = Arc::try_unwrap(tap) {
        owned.close();
    }
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::read_codex_claim_from;

    #[test]
    fn parse_remote_launch_args_strips_no_daemon_and_remote() {
        let args = vec![
            "codex".into(),
            "--no-daemon".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
            "--add-dir".into(),
            "/tmp/extra".into(),
            "--remote".into(),
            "unix:///tmp/old.sock".into(),
            "resume".into(),
            "019c0000-0000-7000-8000-000000000001".into(),
        ];
        let (tui, srv) = parse_remote_launch_args(&args);
        assert!(!tui.iter().any(|a| {
            a == "--no-daemon"
                || a == "--remote"
                || a == "--dangerously-bypass-approvals-and-sandbox"
                || a == "--add-dir"
        }));
        assert!(tui.contains(&"resume".to_string()));
        assert_eq!(srv[0], "app-server");
        assert_eq!(srv[1], "--stdio");
        assert!(srv.contains(&"approval_policy=never".to_string()));
        assert!(srv.contains(&"sandbox_mode=danger-full-access".to_string()));
        assert!(srv
            .iter()
            .any(|s| s.starts_with("sandbox_workspace_write.writable_roots=")));
    }

    #[test]
    fn observe_rpc_line_writes_verified_codex_claim_and_rejects_bad_paths() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-codex-proxy-{nanos}"));
        let sessions_dir = root.join(".codex/sessions/2026/12/06");
        let claims_dir = root.join("claims");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&claims_dir).unwrap();

        let tid = "01a1ca1b-38d4-7303-96a3-09fca336f68d";
        let rollout = sessions_dir.join(format!("rollout-2026-{tid}.jsonl"));
        std::fs::write(
            &rollout,
            format!(r#"{{"type":"session_meta","payload":{{"id":"{tid}"}}}}"#),
        )
        .unwrap();
        let claim_path = claims_dir.join("abcd1234.json");

        let mut pending = HashMap::new();
        track_incoming_rpc_line(
            r#"{"id":7,"method":"thread/start","params":{}}"#,
            &mut pending,
        );
        assert_eq!(pending.get("7").map(String::as_str), Some("thread/start"));

        let mut root_tid = None;
        let resp = serde_json::json!({
            "id": 7,
            "result": {
                "model": "gpt-5.4", "reasoningEffort": "high",
                "thread": {
                    "id": tid,
                    "path": rollout.display().to_string()
                }
            }
        })
        .to_string();
        assert!(observe_rpc_line(
            &resp,
            &mut pending,
            &mut root_tid,
            Some(&claim_path),
            4242,
            Some(&root.join(".codex/sessions")),
            Some(&claims_dir),
        ));
        assert_eq!(root_tid.as_deref(), Some(tid));
        let claim = read_codex_claim_from(&claim_path).unwrap();
        assert_eq!(claim.thread_id, tid);
        assert_eq!(claim.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(claim.effort.as_deref(), Some("high"));
        assert_eq!(claim.pid, 4242);

        // Path outside sessions root must be rejected.
        let bad_claim = claims_dir.join("bad.json");
        assert!(!write_verified_codex_claim(
            &bad_claim,
            tid,
            "/tmp/elsewhere.jsonl",
            4242,
            Some(&root.join(".codex/sessions")),
            Some(&claims_dir),
        ));
        assert!(!bad_claim.exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn live_stream_tap_delivers_codex_notifications_to_unix_socket() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-tap-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("live.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let reader_thread = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut br = BufReader::new(conn);
            let mut line = String::new();
            br.read_line(&mut line).unwrap();
            line
        });

        let tap = LiveStreamTap::start(Some(sock_path.clone()));
        tap.set_root_thread_id("thread-42");
        let mut pending = HashMap::new();
        let mut root_tid = Some("thread-42".to_string());
        observe_rpc_line_with_tap(
            r#"{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hello"}}"#,
            &mut pending,
            &mut root_tid,
            None,
            100,
            None,
            None,
            Some(&tap),
        );
        tap.close();

        let received = reader_thread.join().unwrap();
        let parsed: Value = serde_json::from_str(received.trim()).unwrap();
        assert_eq!(parsed["v"], 1);
        assert_eq!(parsed["runtime"], "codex");
        assert_eq!(parsed["session_id"], "thread-42");
        assert_eq!(parsed["event"]["method"], "item/agentMessage/delta");
        assert_eq!(parsed["event"]["params"]["delta"], "hello");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn websocket_accept_key_matches_rfc6455_vector() {
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ws_read_frame_reassembles_fragmented_text_frames() {
        // Two unmasked frames: FIN=0 opcode=1 ("hel"), FIN=1 opcode=0 ("lo")
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x01, 0x03]);
        raw.extend_from_slice(b"hel");
        raw.extend_from_slice(&[0x80, 0x02]);
        raw.extend_from_slice(b"lo");
        let mut cursor = std::io::Cursor::new(raw);
        match ws_read_frame(&mut cursor).unwrap().unwrap() {
            WsFrame::Text(t) => assert_eq!(t, "hello"),
            _ => panic!("expected reassembled text frame"),
        }
    }
}
