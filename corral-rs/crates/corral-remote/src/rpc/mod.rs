//! Modular RPC dispatcher and `hello` capability negotiation for `corral-remote`.

pub mod coco_memory;
pub mod coco_timeline;
pub mod layout;
pub mod planner;
pub mod plugins;
pub mod search;
pub mod session_actions;
pub mod session_list;
pub mod sessions;
pub mod terminal;

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::{Semaphore, SemaphorePermit, TryAcquireError};

use crate::config::{
    add_device_in, consume_pairing_in, decode_pubkey_32, has_open_pairing_window, load_state_from,
    remote_dir, sanitize_display_name, save_state_to, PairedDevice,
};
use crate::plugin_rpc::global_plugin_rpc_manager;
use crate::protocol::{err_response, ok_response};
use crate::status::build_local_hints;
use crate::terminal::find_shell_pane_for_key;
use crate::worker::RpcContext;

pub use layout::layout_wire_payload;
pub use sessions::{build_messages_page, build_sessions_list_payload};

pub(crate) fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

struct HostedSessionsCache {
    fetched_at: Instant,
    sessions: Vec<corral_core::scanner::HostedTmuxSession>,
}

static HOSTED_SESSIONS_CACHE: OnceLock<Mutex<Option<HostedSessionsCache>>> = OnceLock::new();

pub(crate) fn invalidate_hosted_sessions_cache() {
    if let Some(lock) = HOSTED_SESSIONS_CACHE.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
}

pub(crate) fn cached_hosted_tmux_sessions(
    force_refresh: bool,
) -> Vec<corral_core::scanner::HostedTmuxSession> {
    let lock = HOSTED_SESSIONS_CACHE.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        if let Ok(guard) = lock.lock() {
            if let Some(ref c) = *guard {
                if c.fetched_at.elapsed() < std::time::Duration::from_millis(1500) {
                    return c.sessions.clone();
                }
            }
        }
    }
    let fresh = corral_core::scanner::list_hosted_tmux_sessions();
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(HostedSessionsCache {
            fetched_at: Instant::now(),
            sessions: fresh.clone(),
        });
    }
    fresh
}

/// Resolves a provisional session key (e.g. `pi:54113c27`) to its canonical key
/// (e.g. `pi:01a2470f-0de3-7720-9ea6-709500b523ab`) when promoted, or returns `key` unchanged.
pub(crate) fn resolve_canonical_session_key(key: &str) -> String {
    if key.is_empty() || key.starts_with("shell:") {
        return key.to_string();
    }
    let hosted = cached_hosted_tmux_sessions(false);
    let aliases = match corral_core::snapshot::SidebarSnapshot::read_cached_from(
        &corral_core::paths::sidebar_snapshot_path(),
    ) {
        Ok(snap) => corral_core::scanner::resolve_hosted_aliases_with(&snap, &hosted),
        Err(_) => {
            let empty = corral_core::snapshot::SidebarSnapshot {
                version: corral_core::snapshot::SNAPSHOT_SCHEMA_VERSION,
                order: Vec::new(),
                sessions: std::collections::BTreeMap::new(),
            };
            corral_core::scanner::resolve_hosted_aliases_with(&empty, &hosted)
        }
    };
    aliases
        .get(key)
        .cloned()
        .or_else(|| crate::acp_chat::global_acp_chat_manager().resolve_warm_canonical_key(key))
        .unwrap_or_else(|| key.to_string())
}

fn match_hosted_pane(
    sessions: &[corral_core::scanner::HostedTmuxSession],
    rt: &str,
    sid: &str,
    prefix: &str,
) -> Option<String> {
    let sid_alnum: String = sid.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    sessions
        .iter()
        .filter(|h| {
            if h.runtime != rt || h.ident.is_empty() {
                return false;
            }
            let ident_alnum: String = h
                .ident
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            h.ident == sid
                || h.ident == prefix
                || sid.starts_with(&h.ident)
                || h.ident.starts_with(sid)
                || (!sid_alnum.is_empty()
                    && !ident_alnum.is_empty()
                    && (sid_alnum.starts_with(&ident_alnum) || ident_alnum.starts_with(&sid_alnum)))
        })
        .max_by_key(|h| h.ident.len())
        .map(|h| h.tmux_name.clone())
}

pub fn find_hosted_pane_for_key(key: &str) -> Option<String> {
    if key.starts_with("shell:") {
        return find_shell_pane_for_key(key);
    }
    let (rt, sid) = key.split_once(':')?;
    if rt.is_empty() || sid.is_empty() {
        return None;
    }
    let prefix: String = sid.chars().take(8).collect();
    let cached = cached_hosted_tmux_sessions(false);
    if let Some(found) = match_hosted_pane(&cached, rt, sid, &prefix) {
        return Some(found);
    }
    let snap = corral_core::snapshot::SidebarSnapshot::read_cached_from(
        &corral_core::paths::sidebar_snapshot_path(),
    )
    .ok();
    if let Some(found) = corral_core::scanner::find_hosted_pane_via_claims_or_snapshot(
        &cached,
        rt,
        sid,
        snap.as_deref(),
    ) {
        return Some(found);
    }
    // Only refresh on miss if cache is older than 200ms so brand-new panes appear immediately
    // while repeated poll misses don't trigger a tmux fork storm.
    let stale_for_miss = HOSTED_SESSIONS_CACHE
        .get()
        .and_then(|l| l.lock().ok())
        .and_then(|g| {
            g.as_ref()
                .map(|c| c.fetched_at.elapsed() >= std::time::Duration::from_millis(200))
        })
        .unwrap_or(true);
    if stale_for_miss {
        let fresh = cached_hosted_tmux_sessions(true);
        if let Some(found) = match_hosted_pane(&fresh, rt, sid, &prefix) {
            return Some(found);
        }
        return corral_core::scanner::find_hosted_pane_via_claims_or_snapshot(
            &fresh,
            rt,
            sid,
            snap.as_deref(),
        );
    }
    None
}

pub(crate) fn load_cached_or_fresh_snapshot(
    limit_per_runtime: usize,
) -> corral_core::snapshot::SidebarSnapshot {
    let snap_path = corral_core::paths::sidebar_snapshot_path();
    if let Ok(snap) = corral_core::snapshot::SidebarSnapshot::read_from(&snap_path) {
        if snap.total_sessions() > 0 {
            return snap;
        }
    }
    let cfg = corral_core::scanner::ScanConfig {
        limit_per_runtime: limit_per_runtime.max(200),
        include_loop_count: false,
        ..Default::default()
    };
    corral_core::scanner::scan_sidebar_snapshot(&cfg)
}

pub(crate) fn project_label_for_cwd(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let home = corral_core::paths::home_dir().display().to_string();
    if trimmed == home {
        return "~".to_string();
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

pub(crate) fn cwd_display_for(cwd: &str) -> String {
    let home = corral_core::paths::home_dir().display().to_string();
    if cwd == home {
        "~".to_string()
    } else if let Some(rest) = cwd.strip_prefix(&home) {
        format!("~{rest}")
    } else {
        cwd.to_string()
    }
}

pub(crate) fn runtime_display_name(rt: &str) -> &'static str {
    match rt {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "antigravity" => "Antigravity",
        _ => "Agent",
    }
}

#[derive(Clone, Debug)]
struct SessionGenState {
    generation: u64,
    count: usize,
    prefix_hash: u64,
}

static SESSION_GEN_MAP: OnceLock<Mutex<HashMap<String, SessionGenState>>> = OnceLock::new();

fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(2_000_000)
        .max(2)
}

fn hash_messages_prefix(messages: &[Value]) -> u64 {
    let mut h = DefaultHasher::new();
    for m in messages.iter().take(3) {
        m.get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut h);
        m.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut h);
        m.get("tools")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0)
            .hash(&mut h);
    }
    h.finish()
}

/// Returns a monotonic per-session history generation (never 1) that bumps
/// whenever a transcript shrinks or its leading messages are rewritten.
pub fn resolve_session_generation(key: &str, messages: &[Value]) -> u64 {
    let count = messages.len();
    let prefix_hash = hash_messages_prefix(messages);
    let map = SESSION_GEN_MAP.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return now_unix_micros();
    };
    let entry = guard
        .entry(key.to_string())
        .or_insert_with(|| SessionGenState {
            generation: now_unix_micros(),
            count,
            prefix_hash,
        });
    let shrunk = count < entry.count;
    let prefix_rewritten = entry.count >= 3 && count >= 3 && prefix_hash != entry.prefix_hash;
    if shrunk || prefix_rewritten {
        entry.generation = entry.generation.saturating_add(1).max(now_unix_micros());
    }
    entry.count = count;
    entry.prefix_hash = prefix_hash;
    entry.generation
}

pub fn dispatch_rpc(msg: &Value, version: &str) -> Value {
    dispatch_rpc_with_context(msg, version, None)
}

pub fn dispatch_rpc_with_context(msg: &Value, version: &str, ctx: Option<&RpcContext>) -> Value {
    dispatch_rpc_with_context_and_delivery(msg, version, ctx, false)
        .unwrap_or_else(|| ok_response(msg.get("id").cloned().unwrap_or(Value::Null), json!({})))
}

/// Dispatches an RPC request, returning `None` when the handler already delivered the
/// response atomically onto the client's control lane (e.g. `session.watch` with chat
/// streaming baseline gating).
/// Bounded in-process ring buffer of recent failed RPCs (sanitized: method,
/// error code, short message, duration, timestamp; never params or payloads).
#[derive(Clone)]
struct RpcErrorSample {
    ts: f64,
    method: String,
    code: String,
    message: String,
    duration_ms: u64,
}

const MAX_RECENT_RPC_ERRORS: usize = 32;

static RECENT_RPC_ERRORS: OnceLock<Mutex<VecDeque<RpcErrorSample>>> = OnceLock::new();

fn record_rpc_error(method: &str, code: &str, message: &str, duration_ms: u64) {
    let buf = RECENT_RPC_ERRORS
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_RECENT_RPC_ERRORS)));
    if let Ok(mut guard) = buf.lock() {
        if guard.len() >= MAX_RECENT_RPC_ERRORS {
            guard.pop_front();
        }
        guard.push_back(RpcErrorSample {
            ts: now_unix_f64(),
            method: method.to_string(),
            code: code.to_string(),
            message: message.chars().take(160).collect(),
            duration_ms,
        });
    }
}

fn snapshot_recent_rpc_errors() -> Vec<Value> {
    let Some(buf) = RECENT_RPC_ERRORS.get() else {
        return Vec::new();
    };
    let Ok(guard) = buf.lock() else {
        return Vec::new();
    };
    guard
        .iter()
        .map(|s| {
            json!({
                "ts": s.ts,
                "method": s.method,
                "code": s.code,
                "message": s.message,
                "duration_ms": s.duration_ms,
            })
        })
        .collect()
}

fn handle_host_diagnose(req_id: Value, version: &str) -> Value {
    let hosted = cached_hosted_tmux_sessions(false);
    let socket = corral_core::paths::socket_for_session_name("corral-probe");
    let (client_ver, server_ver) = corral_tmux::probe_tmux_client_and_server_version(&socket);
    let tmux_ver = client_ver.map(|(maj, min)| vec![maj, min]);
    let tmux_server_ver = server_ver.map(|(maj, min)| vec![maj, min]);
    let keepalive_running = !hosted.is_empty() || server_ver.is_some();
    let tmux_version_mismatch = matches!(
        (client_ver, server_ver),
        (Some(client), Some(server)) if client != server
    );
    let attention_db_exists = corral_core::paths::attention_db_path().is_file();
    let recent_rpc_errors = snapshot_recent_rpc_errors();
    ok_response(
        req_id,
        json!({
            "version": version,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "pid": std::process::id(),
            "tmux_version": tmux_ver,
            "tmux_server_version": tmux_server_ver,
            "tmux_version_mismatch": tmux_version_mismatch,
            "keepalive_running": keepalive_running,
            "hosted_tmux_sessions": hosted.len(),
            "attention_db_exists": attention_db_exists,
            "recent_rpc_errors": recent_rpc_errors,
        }),
    )
}

pub fn dispatch_rpc_with_context_and_delivery(
    msg: &Value,
    version: &str,
    ctx: Option<&RpcContext>,
    wants_deflate: bool,
) -> Option<Value> {
    let req_id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("m").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("p").cloned().unwrap_or_else(|| json!({}));
    let started = Instant::now();
    let is_high_freq = matches!(
        method,
        "sessions.list" | "terminal.resync" | "terminal.input"
    );
    if !is_high_freq {
        eprintln!("[corral-rpc] -> m={method}");
    }
    let resp = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch_rpc_inner(req_id.clone(), method, &params, version, ctx, wants_deflate)
    })) {
        Ok(r) => r,
        Err(payload) => {
            let panic_msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unexpected panic");
            eprintln!("[corral-rpc] PANIC in m={method}: {panic_msg}");
            Some(err_response(
                req_id,
                "internal_error",
                "internal server error",
            ))
        }
    };
    let ms = started.elapsed().as_millis();
    if let Some(ref r) = resp {
        let ok = r.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let code = r
                .get("e")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let err_msg = r
                .get("e")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            eprintln!("[corral-rpc] m={method} ok=false code={code} msg={err_msg} ({ms}ms)");
            record_rpc_error(method, code, err_msg, ms as u64);
        } else if !is_high_freq {
            eprintln!("[corral-rpc] m={method} ok=true ({ms}ms)");
        }
    } else if !is_high_freq {
        eprintln!("[corral-rpc] m={method} ok=true (control-lane) ({ms}ms)");
    }
    resp
}

/// Records an explicit writable client terminal theme (`background`/`foreground`)
/// on the channel, hub, and process fallback, and returns the best known OSC 11/10
/// theme report for spawning or resuming panes. Readonly channels never vote or
/// inherit write-side theme state.
pub(crate) fn remember_client_theme(ctx: Option<&RpcContext>, params: &Value) -> Option<Vec<u8>> {
    if ctx.is_some_and(|c| c.readonly) {
        return None;
    }
    let explicit = params
        .get("background")
        .and_then(Value::as_str)
        .and_then(|bg| {
            let fg = params
                .get("foreground")
                .and_then(Value::as_str)
                .unwrap_or("");
            crate::terminal::theme_report(bg, fg)
        });
    if let Some(ref report) = explicit {
        if let Some(c) = ctx {
            c.hub.note_terminal_theme(&c.channel_id, report.clone());
        } else {
            crate::push::set_global_last_terminal_theme(report.clone());
        }
        return Some(report.clone());
    }
    if let Some(c) = ctx {
        c.hub.terminal_theme_for(&c.channel_id)
    } else {
        crate::push::global_last_terminal_theme()
    }
}

fn handle_hello(req_id: Value, params: &Value, version: &str, ctx: Option<&RpcContext>) -> Value {
    if let (Some(c), Some(name)) = (ctx, params.get("name").and_then(Value::as_str)) {
        if let Some(ref tracker) = c.status_tracker {
            tracker.update_channel_name(&c.channel_id, name);
        }
    }
    let is_data_plane = params.get("plane").and_then(Value::as_str) == Some("data");
    if !is_data_plane && ctx.is_none_or(|c| c.paired && !c.readonly) {
        let _ = remember_client_theme(ctx, params);
    }
    if !is_data_plane {
        if let Some(c) = ctx {
            if c.paired {
                let want_stream = params
                    .get("want_chat_streaming")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                c.hub.set_chat_streaming(&c.channel_id, want_stream);
            }
        }
    }
    let dir = remote_dir();
    let mut state = load_state_from(&dir);
    let host_pq_public_key = crate::config::load_or_create_mldsa65_seed_in(&dir)
        .ok()
        .and_then(|seed| crate::pq_crypto::MlDsa65Identity::from_seed(&seed).ok())
        .map(|id| {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(id.public_key_bytes())
        })
        .unwrap_or_default();

    // Auto-pin device ML-DSA-65 public key over the authenticated E2EE channel on first upgrade.
    // Fail-closed: never silently overwrite an already-pinned device PQ key.
    if !is_data_plane && ctx.is_some_and(|c| c.paired && !c.readonly) {
        if let (Some(dev_pk), Some(pq_b64)) = (
            ctx.and_then(|c| c.device_pubkey),
            params
                .get("pq_public_key")
                .and_then(Value::as_str)
                .map(str::trim),
        ) {
            if !pq_b64.is_empty() {
                use base64::Engine;
                if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(pq_b64) {
                    if decoded.len() == crate::pq_crypto::MLDSA65_PUBLIC_KEY_LEN {
                        if let Some(dev) = state.devices.iter_mut().find(|d| {
                            crate::config::decode_pubkey_32(&d.public_key).as_ref() == Some(&dev_pk)
                        }) {
                            if dev.pq_public_key.is_empty() {
                                dev.pq_public_key = pq_b64.to_string();
                                let _ = crate::config::save_state_to(&dir, &state);
                            }
                        }
                    }
                }
            }
        }
    }
    let pairing_open = has_open_pairing_window(&dir);
    let is_paired = ctx.map(|c| c.paired).unwrap_or(true);
    let runtimes = if is_paired {
        corral_core::control::installed_runtime_descriptors()
    } else {
        Vec::new()
    };
    let port = if state.local_port > 0 {
        state.local_port
    } else {
        8737
    };
    let local_hints = if state.local_enabled {
        build_local_hints(port)
    } else {
        Vec::new()
    };

    let plugin_mgr = global_plugin_rpc_manager();
    let plugins_caps = plugin_mgr.capabilities_plugins();
    let has_quotas = plugin_mgr.has_quotas_plugin();
    let access = if !is_paired {
        ""
    } else if ctx.is_some_and(|c| c.readonly) {
        "readonly"
    } else {
        "full"
    };

    let mut features = vec![
        "desktop_layout",
        "terminal_stream",
        "terminal_prompt",
        "terminal_prompt_direct",
        "terminal_latest",
        "user_prompts",
        "tool_detail",
        "composer_completions",
        "media_image",
        "media_file",
        "input_file",
        "project_shell",
        "session_restart",
        "session_export",
        "session_interrupt",
        "completion_notify",
        "transient_notify",
        "quota_recovery_notify",
        "command_receipts",
        "session_create_receipts",
        "chat_streaming",
        "session_model_switch",
        "custom_runtimes",
        "plugin_management",
        "pq_v3",
        "p2p_iroh",
        "stateless_http_push",
    ];
    if has_quotas {
        features.push("quotas");
    }

    let capabilities = json!({
        "compression": ["deflate"],
        "message_page_limit": 50,
        "message_page_limit_max": 200,
        "desktop_layout": true,
        "terminal_stream": true,
        "terminal_prompt": true,
        "terminal_prompt_direct": true,
        "terminal_latest": true,
        "user_prompts": true,
        "tool_detail": true,
        "composer_completions": true,
        "media_image": true,
        "media_file": true,
        "input_file": true,
        "project_shell": true,
        "session_restart": true,
        "session_export": true,
        "session_interrupt": true,
        "completion_notify": true,
        "transient_notify": true,
        "quota_recovery_notify": true,
        "command_receipts": true,
        "session_create_receipts": true,
        "chat_streaming": true,
        "quotas": has_quotas,
        "coco_enabled": corral_core::coco_frontoffice::coco_enabled(),
        "plugin_management": true,
        "session_model_switch": true,
        "custom_runtimes": true,
        "pq_v3": true,
        "p2p_iroh": state.p2p_enabled,
        "stateless_http_push": true,
        "planes": ["control", "data"],
        "plugins": plugins_caps,
        "features": features,
    });

    let p2p_endpoint_id = if state.p2p_enabled {
        crate::config::p2p_endpoint_id_in(&dir).unwrap_or_default()
    } else {
        String::new()
    };
    let p2p_relay_url = if state.p2p_enabled {
        let configured = crate::config::effective_p2p_relay_url(&state);
        if !configured.is_empty() && !configured.eq_ignore_ascii_case("disabled") {
            configured
        } else {
            // Fall back to the live home relay URL recorded by the running gateway in remote-status.json
            std::fs::read_to_string(dir.join("remote-status.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| {
                    v.get("p2p_relay_url")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default()
        }
    } else {
        String::new()
    };

    let mut payload = json!({
        "protocol": 2,
        "implementation": "rust",
        "host_id": state.host_id,
        "host_name": state.host_name,
        "version": version,
        "corral_version": version,
        "host_run_id": format!("rust-{}", std::process::id()),
        "paired": is_paired,
        "access": access,
        "pairing_open": pairing_open,
        "relay_url": state.relay_url,
        "relay_enabled": state.relay_enabled,
        "local_enabled": state.local_enabled,
        "local_hints": local_hints,
        "p2p_enabled": state.p2p_enabled,
        "p2p_endpoint_id": p2p_endpoint_id,
        "p2p_relay_url": p2p_relay_url,
        "runtimes": runtimes,
        "host_pq_public_key": host_pq_public_key,
        "capabilities": capabilities,
    });
    if is_paired
        && params.get("plane").and_then(Value::as_str) != Some("data")
        && params.get("want_data_plane").and_then(Value::as_bool) == Some(true)
    {
        if let Some(pk) = ctx.and_then(|c| c.device_pubkey) {
            if let Some(tok) = issue_data_bind_token(pk, ctx.map(|c| c.channel_id)) {
                payload["data_bind"] = json!(tok);
            }
        }
    }
    ok_response(req_id, payload)
}

#[derive(Clone)]
struct DataBindEntry {
    device_pubkey: [u8; 32],
    control_channel_id: Option<crate::protocol::ChannelId>,
    issued_at: Instant,
}

static DATA_BIND_TOKENS: OnceLock<Mutex<HashMap<String, DataBindEntry>>> = OnceLock::new();

pub(crate) fn issue_data_bind_token(
    device_pubkey: [u8; 32],
    control_channel_id: Option<crate::protocol::ChannelId>,
) -> Option<String> {
    let mut raw = [0u8; 24];
    getrandom::getrandom(&mut raw).ok()?;
    let token = URL_SAFE_NO_PAD.encode(raw);
    let map = DATA_BIND_TOKENS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        let now = Instant::now();
        guard.retain(|_, v| now.duration_since(v.issued_at).as_secs() < 120);
        guard.insert(
            token.clone(),
            DataBindEntry {
                device_pubkey,
                control_channel_id,
                issued_at: now,
            },
        );
    }
    Some(token)
}

pub(crate) fn consume_data_bind_token_with_control(
    token: &str,
    device_pubkey: [u8; 32],
) -> Option<Option<crate::protocol::ChannelId>> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    let map = DATA_BIND_TOKENS.get()?;
    let mut guard = map.lock().ok()?;
    let now = Instant::now();
    guard.retain(|_, v| now.duration_since(v.issued_at).as_secs() < 120);
    if let Some(entry) = guard.get(trimmed) {
        if entry.device_pubkey == device_pubkey {
            let ctrl = entry.control_channel_id;
            guard.remove(trimmed);
            return Some(ctrl);
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn consume_data_bind_token(token: &str, device_pubkey: [u8; 32]) -> bool {
    consume_data_bind_token_with_control(token, device_pubkey).is_some()
}

/// Methods a read-only paired device is allowed to call (view/watch/search/export only).
pub fn is_readonly_rpc_method(method: &str) -> bool {
    matches!(
        method,
        "hello"
            | "pair"
            | "sessions.list"
            | "sessions.live"
            | "sessions.watch"
            | "sessions.unwatch"
            | "session.get"
            | "session.messages"
            | "session.toolDetail"
            | "session.prompts"
            | "session.userPrompts"
            | "session.locate_message"
            | "session.locateMessage"
            | "session.skills"
            | "session.files"
            | "session.models"
            | "session.watch"
            | "session.unwatch"
            | "session.markRead"
            | "session.export"
            | "screen.unwatch"
            | "projects.list"
            | "runtimes.list"
            | "custom_runtimes.list"
            | "runtime.models"
            | "runs.list"
            | "shell.list"
            | "search"
            | "search.fulltext"
            | "layout.watch"
            | "layout.unwatch"
            | "terminal.attach"
            | "terminal.resize"
            | "terminal.resync"
            | "terminal.detach"
            | "terminal.peek"
            | "terminal.prompt"
            | "terminal.latest"
            | "push.register"
            | "quotas.snapshot"
            | "quotas.watch"
            | "quotas.unwatch"
            | "plugin.list"
            | "plugin.watch"
            | "plugin.unwatch"
            | "plugin.doctor"
            | "coco.memory.list"
            | "coco.memory.search"
            | "coco.memory.audit"
            | "coco.jobs.list"
            | "coco.jobs.get"
            | "coco.thread.status"
            | "coco.thread.events"
            | "coco.thread.recall"
            | "coco.matters.list"
            | "coco.mutes.list"
            | "planner.list"
            | "planner.get"
            | "planner.models"
            | "host.diagnose"
            | "command.status"
    ) || crate::plugin_rpc::is_readonly_plugin_method(method)
}

fn handle_pair(req_id: Value, params: &Value, ctx: Option<&RpcContext>) -> Value {
    let Some(code) = params
        .get("code")
        .or_else(|| params.get("pairing_code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return err_response(req_id, "usage_error", "missing required param: code");
    };
    let Some(dev_pk) = ctx.and_then(|c| c.device_pubkey) else {
        return err_response(req_id, "unauthorized", "missing authenticated device key");
    };
    let dir = remote_dir();
    let mode = match consume_pairing_in(&dir, code) {
        Ok(m) => m,
        Err("wrong") => return err_response(req_id, "pairing_wrong", "invalid pairing code"),
        Err(_) => {
            return err_response(
                req_id,
                "pairing_expired",
                "pairing code expired; run `corral remote pair` again",
            )
        }
    };
    let pk_b64 = URL_SAFE_NO_PAD.encode(dev_pk);
    let dev_id: String = pk_b64.chars().take(12).collect();
    let raw_name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let dev_name = sanitize_display_name(raw_name, 80, &format!("Device {dev_id}"));
    let platform = params
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("apple")
        .to_string();
    let now = now_unix_f64();
    let device = PairedDevice {
        id: dev_id.clone(),
        name: dev_name.clone(),
        public_key: pk_b64,
        pq_public_key: params
            .get("pq_public_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        paired_at: now,
        last_seen_at: now,
        push_token: String::new(),
        push_env: String::new(),
        push_gateway_url: String::new(),
        push_grant: String::new(),
        push_bundle_id: String::new(),
        platform,
        access: mode.clone(),
        notify_completed: true,
        notify_aborted: true,
        notify_transient: false,
        notify_quota_recovered: false,
    };
    match add_device_in(&dir, device) {
        Ok(state) => {
            if let Some(c) = ctx {
                if let Some(ref tracker) = c.status_tracker {
                    tracker.update_channel_name(&c.channel_id, &dev_name);
                }
            }
            ok_response(
                req_id,
                json!({
                    "paired": true,
                    "host_id": state.host_id,
                    "host_name": state.host_name,
                    "device_id": dev_id,
                    "access": mode,
                }),
            )
        }
        Err(e) => err_response(
            req_id,
            "unavailable",
            &format!("failed saving paired device: {e}"),
        ),
    }
}

static HISTORY_RPC_SLOTS: Semaphore = Semaphore::const_new(12);
static MEDIA_RPC_SLOTS: Semaphore = Semaphore::const_new(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcConcurrencyPool {
    History,
    Media,
}

fn rpc_concurrency_pool(method: &str) -> Option<RpcConcurrencyPool> {
    match method {
        "session.get"
        | "session.messages"
        | "session.userPrompts"
        | "session.prompts"
        | "session.toolDetail"
        | "session.locate_message"
        | "session.locateMessage"
        | "session.export" => Some(RpcConcurrencyPool::History),
        "media.image" | "media.file" => Some(RpcConcurrencyPool::Media),
        _ => None,
    }
}

fn try_rpc_concurrency_slot<'a>(
    history_slots: &'a Semaphore,
    media_slots: &'a Semaphore,
    method: &str,
) -> Result<Option<SemaphorePermit<'a>>, (RpcConcurrencyPool, TryAcquireError)> {
    match rpc_concurrency_pool(method) {
        Some(RpcConcurrencyPool::History) => history_slots
            .try_acquire()
            .map(Some)
            .map_err(|err| (RpcConcurrencyPool::History, err)),
        Some(RpcConcurrencyPool::Media) => media_slots
            .try_acquire()
            .map(Some)
            .map_err(|err| (RpcConcurrencyPool::Media, err)),
        None => Ok(None),
    }
}

fn dispatch_rpc_inner(
    req_id: Value,
    method: &str,
    params: &Value,
    version: &str,
    ctx: Option<&RpcContext>,
    wants_deflate: bool,
) -> Option<Value> {
    if ctx.is_some_and(|c| !c.paired) && method != "hello" && method != "pair" {
        return Some(err_response(req_id, "unauthorized", "device is not paired"));
    }
    if ctx.is_some_and(|c| c.readonly) && !is_readonly_rpc_method(method) {
        return Some(err_response(
            req_id,
            "unauthorized",
            "read-only device cannot perform write actions",
        ));
    }
    if let Some(c) = ctx {
        if !crate::ratelimit::check_rpc_rate_limit(method, params, c) {
            return Some(err_response(
                req_id,
                "rate_limited",
                "too many requests; please wait and retry",
            ));
        }
    }

    // LAN and relay dispatch into isolated concurrency budgets. Never wait or
    // park a worker behind a burst of cold histories; keep media previews,
    // live watches, input, and receipt handlers free.
    let _rpc_slot = match try_rpc_concurrency_slot(&HISTORY_RPC_SLOTS, &MEDIA_RPC_SLOTS, method) {
        Ok(permit) => permit,
        Err((RpcConcurrencyPool::History, _)) => {
            return Some(err_response(
                req_id,
                "rate_limited",
                "History is busy; please retry shortly.",
            ));
        }
        Err((RpcConcurrencyPool::Media, _)) => {
            return Some(err_response(
                req_id,
                "rate_limited",
                "Media is busy; please retry shortly.",
            ));
        }
    };

    match method {
        "hello" => return Some(handle_hello(req_id, params, version, ctx)),
        "pair" => return Some(handle_pair(req_id, params, ctx)),
        "host.diagnose" => return Some(handle_host_diagnose(req_id, version)),
        "screen.unwatch" => return Some(ok_response(req_id, json!({ "ok": true }))),
        "command.status" => {
            let cid = params
                .get("command_id")
                .or_else(|| params.get("client_request_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if cid.trim().is_empty() {
                return Some(err_response(
                    req_id,
                    "usage_error",
                    "missing required param: command_id",
                ));
            }
            return Some(ok_response(
                req_id,
                crate::command_receipts::global_receipts().status(cid),
            ));
        }
        "push.register" => {
            let token = params
                .get("token")
                .or_else(|| params.get("push_token"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let push_env = params
                .get("env")
                .or_else(|| params.get("push_env"))
                .and_then(Value::as_str)
                .unwrap_or("production")
                .trim();
            let platform = params
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("apple")
                .trim();
            let notify_completed = params.get("notify_completed").and_then(Value::as_bool);
            let notify_aborted = params.get("notify_aborted").and_then(Value::as_bool);
            let notify_transient = params.get("notify_transient").and_then(Value::as_bool);
            let notify_quota_recovered = params
                .get("notify_quota_recovered")
                .and_then(Value::as_bool);
            let push_gateway_url_param = params
                .get("push_gateway_url")
                .and_then(Value::as_str)
                .map(str::trim);
            let push_grant_param = params
                .get("push_grant")
                .and_then(Value::as_str)
                .map(str::trim);
            let bundle_id_param = params
                .get("bundle_id")
                .and_then(Value::as_str)
                .map(str::trim);
            let mut http_push_active = false;
            if let Some(pk) = ctx.and_then(|c| c.device_pubkey) {
                let dir = remote_dir();
                let mut state = load_state_from(&dir);
                let mut matched = false;
                for dev in &mut state.devices {
                    if decode_pubkey_32(&dev.public_key) == Some(pk) {
                        dev.push_token = token.to_string();
                        dev.push_env = push_env.to_string();
                        dev.platform = platform.to_string();
                        if let Some(raw_url) = push_gateway_url_param {
                            if raw_url.is_empty() {
                                dev.push_gateway_url.clear();
                            } else if let Some(valid) =
                                crate::http_push::validate_push_gateway_url(raw_url)
                            {
                                dev.push_gateway_url = valid;
                            }
                        }
                        if let Some(grant) = push_grant_param {
                            dev.push_grant = grant.to_string();
                        }
                        if let Some(bid) = bundle_id_param {
                            dev.push_bundle_id = bid.to_string();
                        }
                        if let Some(v) = notify_completed {
                            dev.notify_completed = v;
                        }
                        if let Some(v) = notify_aborted {
                            dev.notify_aborted = v;
                        }
                        if let Some(v) = notify_transient {
                            dev.notify_transient = v;
                        }
                        if let Some(v) = notify_quota_recovered {
                            dev.notify_quota_recovered = v;
                        }
                        dev.last_seen_at = now_unix_f64();
                        http_push_active =
                            !dev.push_gateway_url.is_empty() && !dev.push_grant.is_empty();
                        matched = true;
                    }
                }
                if matched {
                    let _ = save_state_to(&dir, &state);
                }
            }
            return Some(ok_response(
                req_id,
                json!({
                    "ok": true,
                    "registered": !token.is_empty(),
                    "http_push": http_push_active,
                }),
            ));
        }
        _ => {}
    }

    if sessions::handles_sessions_method(method) {
        return sessions::handle_sessions_rpc_with_delivery(
            req_id,
            method,
            params,
            ctx,
            wants_deflate,
        );
    }
    if session_actions::handles_session_action_method(method) {
        return Some(session_actions::handle_session_action_rpc(
            req_id, method, params, ctx,
        ));
    }
    if terminal::handles_terminal_method(method) {
        return Some(terminal::handle_terminal_rpc(req_id, method, params, ctx));
    }
    if layout::handles_layout_method(method) {
        return Some(layout::handle_layout_rpc(req_id, method, params, ctx));
    }
    if coco_memory::handles_coco_memory_method(method) {
        return Some(coco_memory::handle_coco_memory_rpc(
            req_id, method, params, ctx,
        ));
    }
    if coco_timeline::handles_coco_timeline_method(method) {
        return Some(coco_timeline::handle_coco_timeline_rpc(
            req_id, method, params, ctx,
        ));
    }
    if planner::handles_planner_method(method) {
        return Some(planner::handle_planner_rpc(req_id, method, params, ctx));
    }
    if let Some(resp) = search::handle_search_rpc(req_id.clone(), method, params, ctx) {
        return Some(resp);
    }
    if let Some(resp) = plugins::handle_plugin_management_rpc(req_id.clone(), method, params, ctx) {
        return Some(resp);
    }
    if let Some(resp) = plugins::handle_plugin_namespace_rpc(req_id.clone(), method, params, ctx) {
        return Some(resp);
    }

    Some(err_response(
        req_id,
        "not_found",
        &format!("unknown method: {method}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::SubscriptionHub;

    #[test]
    fn history_burst_rejects_excess_reads_without_starving_media_watch_or_control() {
        let history = Semaphore::new(12);
        let media = Semaphore::new(8);
        let admitted_history: Vec<_> = (0..12)
            .map(|idx| {
                let method = match idx % 4 {
                    0 => "session.messages",
                    1 => "session.userPrompts",
                    2 => "session.toolDetail",
                    _ => "session.get",
                };
                try_rpc_concurrency_slot(&history, &media, method)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        // 13th history read rejects cleanly while pool is saturated.
        for method in ["session.get", "session.messages", "session.userPrompts"] {
            assert!(
                try_rpc_concurrency_slot(&history, &media, method).is_err(),
                "{method}"
            );
        }
        // Media pool stays completely isolated from saturated history reads.
        let admitted_media: Vec<_> = (0..8)
            .map(|idx| {
                let method = if idx % 2 == 0 {
                    "media.image"
                } else {
                    "media.file"
                };
                try_rpc_concurrency_slot(&history, &media, method)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        assert!(try_rpc_concurrency_slot(&history, &media, "media.image").is_err());
        assert!(try_rpc_concurrency_slot(&history, &media, "media.file").is_err());

        // Control and live watch paths bypass both history and media caps.
        for method in [
            "sessions.watch",
            "sessions.unwatch",
            "session.watch",
            "session.unwatch",
            "screen.watch",
            "screen.unwatch",
            "layout.watch",
            "layout.unwatch",
            "quotas.watch",
            "quotas.unwatch",
            "plugin.watch",
            "plugin.unwatch",
            "smartlist.watch",
            "smartlist.unwatch",
            "planner.watch",
            "planner.unwatch",
            "input.text",
            "terminal.input",
            "command.status",
        ] {
            assert!(
                try_rpc_concurrency_slot(&history, &media, method)
                    .unwrap()
                    .is_none(),
                "durable watch/control method must stay exempt from concurrency throttle pools: {method}"
            );
        }
        drop(admitted_history);
        drop(admitted_media);
        assert!(
            try_rpc_concurrency_slot(&history, &media, "session.messages")
                .unwrap()
                .is_some()
        );
        assert!(try_rpc_concurrency_slot(&history, &media, "media.image")
            .unwrap()
            .is_some());
    }

    fn test_ctx(paired: bool, readonly: bool, device_pubkey: Option<[u8; 32]>) -> RpcContext {
        RpcContext {
            channel_id: [1u8; 16],
            hub: SubscriptionHub::new(),
            status_tracker: None,
            device_pubkey,
            paired,
            readonly,
        }
    }

    #[test]
    fn unpaired_and_readonly_gates_enforce_method_boundaries() {
        let unpaired = test_ctx(false, false, Some([0x11u8; 32]));
        let blocked = dispatch_rpc_with_context(
            &json!({ "id": 1, "m": "sessions.list", "p": {} }),
            "1.0.18",
            Some(&unpaired),
        );
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["e"]["code"], "unauthorized");

        let hello_unpaired = dispatch_rpc_with_context(
            &json!({ "id": 2, "m": "hello", "p": {} }),
            "1.0.18",
            Some(&unpaired),
        );
        assert_eq!(hello_unpaired["ok"], true);
        assert_eq!(hello_unpaired["d"]["paired"], false);
        assert_eq!(hello_unpaired["d"]["access"], "");
        assert_eq!(hello_unpaired["d"]["runtimes"], json!([]));

        let ro = test_ctx(true, true, Some([0x22u8; 32]));
        let hello_ro = dispatch_rpc_with_context(
            &json!({ "id": 3, "m": "hello", "p": {} }),
            "1.0.18",
            Some(&ro),
        );
        assert_eq!(hello_ro["ok"], true);
        assert_eq!(hello_ro["d"]["paired"], true);
        assert_eq!(hello_ro["d"]["access"], "readonly");

        for write_method in [
            "input.text",
            "input.keys",
            "terminal.input",
            "session.new",
            "session.stop",
            "session.delete",
            "layout.pin",
            "shell.open",
        ] {
            let denied = dispatch_rpc_with_context(
                &json!({ "id": 4, "m": write_method, "p": {} }),
                "1.0.18",
                Some(&ro),
            );
            assert_eq!(
                denied["ok"], false,
                "readonly device must be blocked from {write_method}"
            );
            assert_eq!(denied["e"]["code"], "unauthorized");
        }
    }

    #[test]
    fn sliding_window_limiter_enforces_quota() {
        let limiter = crate::ratelimit::SlidingWindowLimiter::new(3, 60);
        assert!(limiter.allow_request("dev-a"));
        assert!(limiter.allow_request("dev-a"));
        assert!(limiter.allow_request("dev-a"));
        assert!(!limiter.allow_request("dev-a"));
        // Separate key gets its own independent bucket.
        assert!(limiter.allow_request("dev-b"));
    }

    #[test]
    fn hello_advertises_all_implemented_capabilities_and_data_bind() {
        let ctx = test_ctx(true, false, Some([0x44u8; 32]));
        let resp = dispatch_rpc_with_context(
            &json!({ "id": 10, "m": "hello", "p": { "want_data_plane": true } }),
            "1.0.18",
            Some(&ctx),
        );
        assert_eq!(resp["ok"], true);
        let d = &resp["d"];
        assert_eq!(d["corral_version"], "1.0.18");
        assert_eq!(d["version"], "1.0.18");
        assert!(!d["host_run_id"].as_str().unwrap_or("").is_empty());
        assert!(d["data_bind"].as_str().is_some_and(|s| !s.is_empty()));
        let caps = &d["capabilities"];
        for key in [
            "project_shell",
            "session_restart",
            "session_export",
            "session_interrupt",
            "completion_notify",
            "transient_notify",
            "command_receipts",
            "session_create_receipts",
            "chat_streaming",
            "session_model_switch",
            "custom_runtimes",
            "terminal_prompt",
            "terminal_prompt_direct",
            "terminal_latest",
        ] {
            assert_eq!(caps[key], true, "missing capability {key}");
        }
        assert_eq!(caps["planes"], json!(["control", "data"]));
        assert!(caps["coco_enabled"].is_boolean());
        let settings_resp = dispatch_rpc_with_context(
            &json!({ "id": 12, "m": "coco.settings.get", "p": {} }),
            "1.0.18",
            Some(&ctx),
        );
        assert_eq!(settings_resp["ok"], true);
        assert!(settings_resp["d"]["enabled"].is_boolean());
        let bad_set = dispatch_rpc_with_context(
            &json!({ "id": 13, "m": "coco.settings.set", "p": {} }),
            "1.0.18",
            Some(&ctx),
        );
        assert_eq!(bad_set["ok"], false);
        let tok = d["data_bind"].as_str().unwrap();
        assert!(consume_data_bind_token(tok, [0x44u8; 32]));
        assert!(!consume_data_bind_token(tok, [0x44u8; 32]));
    }

    #[test]
    fn hello_remembers_client_theme_and_ignores_readonly() {
        let ctx = test_ctx(true, false, Some([0x55u8; 32]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.hub.register_channel(ctx.channel_id, tx);

        let resp = dispatch_rpc_with_context(
            &json!({
                "id": 11,
                "m": "hello",
                "p": { "background": "#15171b", "foreground": "#e1e4e8" }
            }),
            "1.0.19",
            Some(&ctx),
        );
        assert_eq!(resp["ok"], true);

        let remembered = remember_client_theme(Some(&ctx), &json!({}))
            .expect("hello must remember writable client theme");
        assert_eq!(
            String::from_utf8_lossy(&remembered),
            "\x1b]11;rgb:1515/1717/1b1b\x07\x1b]10;rgb:e1e1/e4e4/e8e8\x07"
        );
        assert_eq!(
            crate::terminal::theme_env_pairs(Some(&remembered)),
            vec!["-e", "COLORTERM=truecolor", "-e", "COLORFGBG=15;0"]
        );

        let ro_ctx = test_ctx(true, true, Some([0x66u8; 32]));
        assert!(remember_client_theme(
            Some(&ro_ctx),
            &json!({ "background": "#fafbfb", "foreground": "#222926" })
        )
        .is_none());
    }

    #[test]
    fn delete_tombstones_mark_and_release() {
        use crate::rpc::session_list::{
            is_session_tombstoned, mark_deleted_tombstones, release_deleted_tombstones,
        };
        let k = "codex:tombstone-unit-test-1234";
        let sk = "codex:tombston";
        assert!(!is_session_tombstoned(k, sk));
        mark_deleted_tombstones(&[k]);
        assert!(is_session_tombstoned(k, sk));
        release_deleted_tombstones(&[k]);
        assert!(!is_session_tombstoned(k, sk));
    }

    #[test]
    fn command_status_rpc_tracks_unseen_and_delivered() {
        let cid = format!("rpc-test-cmd-{}", std::process::id());
        let unseen = dispatch_rpc(
            &json!({ "id": 2, "m": "command.status", "p": { "command_id": cid } }),
            "1.0.18",
        );
        assert_eq!(unseen["ok"], true);
        assert_eq!(unseen["d"]["status"], "unseen");
        crate::command_receipts::global_receipts()
            .complete(&cid, &json!({ "ok": true, "status": "delivered" }));
        let done = dispatch_rpc(
            &json!({ "id": 3, "m": "command.status", "p": { "command_id": cid } }),
            "1.0.18",
        );
        assert_eq!(done["ok"], true);
        assert_eq!(done["d"]["status"], "delivered");
    }

    #[test]
    fn hello_advertises_pq_v3_and_host_mldsa65_public_key() {
        use base64::Engine;
        let res = dispatch_rpc(
            &json!({ "id": "pq-hello", "m": "hello", "p": {} }),
            "1.0.21-test",
        );
        assert_eq!(res["ok"], true);
        let d = &res["d"];
        assert_eq!(d["capabilities"]["pq_v3"], true);
        let features = d["capabilities"]["features"].as_array().unwrap();
        assert!(features.iter().any(|v| v.as_str() == Some("pq_v3")));
        let b64 = d["host_pq_public_key"].as_str().unwrap_or("");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid base64 host_pq_public_key");
        assert_eq!(decoded.len(), crate::pq_crypto::MLDSA65_PUBLIC_KEY_LEN);
    }

    #[test]
    fn host_diagnose_reports_version_and_recent_rpc_errors() {
        assert!(is_readonly_rpc_method("host.diagnose"));
        // Trigger a known failed RPC so the ring buffer captures it.
        let fail = dispatch_rpc(
            &json!({ "id": "diag-fail", "m": "session.markRead", "p": {} }),
            "1.0.32-test",
        );
        assert_eq!(fail["ok"], false);
        let res = dispatch_rpc(
            &json!({ "id": "diag-ok", "m": "host.diagnose", "p": {} }),
            "1.0.32-test",
        );
        assert_eq!(res["ok"], true);
        let d = &res["d"];
        assert_eq!(d["version"], "1.0.32-test");
        let errs = d["recent_rpc_errors"]
            .as_array()
            .expect("recent_rpc_errors array");
        assert!(errs
            .iter()
            .any(|e| { e["method"] == "session.markRead" && e["code"] == "usage_error" }));
    }
}
