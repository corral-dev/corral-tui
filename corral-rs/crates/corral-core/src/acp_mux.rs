//! Shared multiplexed ACP (Agent Client Protocol) JSON-RPC 2.0 client.
//!
//! Keeps ONE persistent warm ACP subprocess per runtime (`agy acp`, `opencode acp`,
//! `claude-agent-acp`, `codex-acp`, etc.) and multiplexes multiple concurrent
//! sessions across different working directories over a single stdin/stdout pipe:
//! - Eliminates repeated cold-start latency (~6–48 ms warm `session/new` /
//!   `session/resume` / `session/set_config_option` / `session/close`)
//! - Supports per-session `session/update` streaming listeners
//! - Dynamically reads advertised `configOptions` (`model` + `thought_level` /
//!   `effort` / `reasoning_effort`) per session
//! - Supports native ACP `image` content blocks (base64 PNG/JPEG/WebP/GIF)
//! - Auto-approves `session/request_permission` requests deterministically
//! - Never pops interactive CLI TUI dialogs (workspace trust, surveys, etc.)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use seshctl_core::{acp_command_for_runtime_with_options, acp_runtime_available, acp_runtime_spec};
use sha2::{Digest, Sha256};

static ACTIVE_ACP_KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn active_acp_key_set() -> &'static Mutex<HashSet<String>> {
    ACTIVE_ACP_KEYS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn active_acp_lease_dir() -> std::path::PathBuf {
    crate::paths::cache_dir().join("acp-active")
}

fn active_acp_lease_path(canonical_key: &str) -> std::path::PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(canonical_key.as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    active_acp_lease_dir().join(format!("{hex}.json"))
}

fn acp_lease_pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// On-disk cross-process lease representing an actively executing ACP turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveAcpLease {
    pub key: String,
    pub pid: u32,
    pub updated_at: f64,
}

pub fn read_live_acp_lease_pid(canonical_key: &str) -> Option<u32> {
    let path = active_acp_lease_path(canonical_key);
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            let _ = fs::remove_file(&path);
            return None;
        }
    };
    let pid = val.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let stored_key = val.get("key").and_then(Value::as_str).unwrap_or("");
    if stored_key != canonical_key || !acp_lease_pid_is_alive(pid) {
        let _ = fs::remove_file(&path);
        return None;
    }
    Some(pid)
}

/// Lists all live cross-process active ACP turn leases under `<cache_dir>/acp-active/`,
/// pruning corrupt or dead-PID entries along the way.
pub fn list_active_acp_leases() -> Vec<ActiveAcpLease> {
    let dir = active_acp_lease_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(lease) = serde_json::from_str::<ActiveAcpLease>(&raw) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        if lease.key.is_empty() || !acp_lease_pid_is_alive(lease.pid) {
            let _ = fs::remove_file(&path);
            continue;
        }
        out.push(lease);
    }
    out.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.pid.cmp(&b.pid)));
    out
}

/// Lists all live cross-process active ACP turn leases owned by `target_pid`.
pub fn list_active_acp_leases_for_pid(target_pid: u32) -> Vec<ActiveAcpLease> {
    if target_pid == 0 {
        return Vec::new();
    }
    list_active_acp_leases()
        .into_iter()
        .filter(|lease| lease.pid == target_pid)
        .collect()
}

/// Marks `canonical_key` (`runtime:id`) as having an actively executing ACP turn
/// both in-process and via a PID-verified cross-process lease file so
/// `corral-daemon`, `corral-remote`, and `corral-tui` all preserve `working`
/// state and refuse conflicting tmux/ACP writers until the turn completes.
pub fn register_active_acp_key(canonical_key: &str) {
    if canonical_key.is_empty() {
        return;
    }
    active_acp_key_set()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(canonical_key.to_string());
    let dir = active_acp_lease_dir();
    if fs::create_dir_all(&dir).is_ok() {
        let path = active_acp_lease_path(canonical_key);
        let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        let payload = json!({
            "key": canonical_key,
            "pid": std::process::id(),
            "updated_at": crate::attention::now_unix_f64(),
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

/// Clears `canonical_key` from the active ACP turn set (and removes the on-disk
/// cross-process lease when owned by this process) once the turn completes,
/// cancels, or releases so daemon reconciliation can immediately advance attention
/// (`working -> unread`) and fire completion notifications.
pub fn unregister_active_acp_key(canonical_key: &str) {
    if canonical_key.is_empty() {
        return;
    }
    active_acp_key_set()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(canonical_key);
    let path = active_acp_lease_path(canonical_key);
    if let Ok(raw) = fs::read_to_string(&path) {
        let owner_pid = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("pid").and_then(Value::as_u64))
            .unwrap_or(0) as u32;
        if owner_pid == 0 || owner_pid == std::process::id() || !acp_lease_pid_is_alive(owner_pid) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Returns true if `canonical_key` currently has an in-flight ACP turn either in
/// this process or in another live Corral process holding a valid PID lease.
pub fn is_active_acp_key(canonical_key: &str) -> bool {
    if canonical_key.is_empty() {
        return false;
    }
    if active_acp_key_set()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(canonical_key)
    {
        return true;
    }
    read_live_acp_lease_pid(canonical_key).is_some()
}

/// Returns true if another live Corral process (different PID) currently holds an
/// active ACP turn lease for `canonical_key`.
pub fn is_active_acp_key_in_other_process(canonical_key: &str) -> bool {
    is_active_acp_key_owned_outside(canonical_key, None)
}

/// Returns true if a live Corral process other than the current process and other
/// than `allowed_owner_pid` (e.g. our connected independent `corral acp-broker`)
/// currently holds an active ACP turn lease for `canonical_key`.
pub fn is_active_acp_key_owned_outside(
    canonical_key: &str,
    allowed_owner_pid: Option<u32>,
) -> bool {
    if canonical_key.is_empty() {
        return false;
    }
    read_live_acp_lease_pid(canonical_key)
        .is_some_and(|pid| pid != std::process::id() && Some(pid) != allowed_owner_pid)
}

/// Runtimes whose Chat mode defaults to multiplexed ACP whenever their ACP
/// binary/adapter is installed on `PATH`:
/// - `antigravity`: native `agy acp` (verified 1.6.4)
/// - `opencode`: native `opencode acp` (verified 2.6.7)
/// - `claude`: `@agentclientprotocol/claude-agent-acp` (verified 0.119.2; falls back to tmux if not installed)
/// - `codex`: `@agentclientprotocol/codex-acp` (verified 2.18.0; falls back to tmux if not installed)
///
/// `cursor` (unauthenticated/no silent resume) and `pi` (`pi-acp` lacks `session/resume`
/// and hangs on config/image/post-load responses) remain excluded until upstream fixes land.
pub const DEFAULT_CHAT_ACP_RUNTIMES: &[&str] = &[];

/// Returns true if `runtime` is allowed to use Chat-mode ACP under the active
/// `CORRAL_CHAT_ACP` policy and has an available, silent-resume-capable ACP binary.
///
/// Policy:
/// - Unset / empty: **default OFF** (uses tmux keepalive PTY so Terminal stays
///   available during active turns and `corral serve` restarts never kill sessions).
/// - `CORRAL_CHAT_ACP=0|false|off|no|none`: disables Chat ACP for all runtimes.
/// - `CORRAL_CHAT_ACP=1|true|on|yes|all`: enables Chat ACP for every silent-resume
///   ACP runtime installed on the host.
/// - `CORRAL_CHAT_ACP=antigravity,opencode,...`: explicit comma-separated allowlist.
pub fn is_eligible_for_chat_acp(runtime: &str) -> bool {
    let rt = runtime.trim().to_ascii_lowercase();
    if rt.is_empty() {
        return false;
    }
    let env_raw = std::env::var("CORRAL_CHAT_ACP").unwrap_or_default();
    let env_val = env_raw.trim().to_ascii_lowercase();
    let allowed = match env_val.as_str() {
        "" => DEFAULT_CHAT_ACP_RUNTIMES.contains(&rt.as_str()),
        "0" | "false" | "off" | "no" | "none" => false,
        "1" | "true" | "on" | "yes" | "all" => true,
        list => list
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .any(|item| item == rt),
    };
    if !allowed {
        return false;
    }
    let Some(spec) = acp_runtime_spec(&rt) else {
        return false;
    };
    if !spec.enabled || !spec.supports_silent_resume {
        return false;
    }
    acp_runtime_available(&rt)
}

/// Returns whether `runtime`'s ACP server accepts a concurrent second
/// `session/prompt` on the same `sessionId` while a turn is already running.
///
/// Empirically verified:
/// - `antigravity`: native mid-turn steering (completes/cancels turn 1 and handles turn 2)
/// - `claude` (`claude-agent-acp`): `promptQueueing: true`, queues/steers natively
/// - `codex` (`codex-acp`): queues & completes both prompts cleanly
/// - `opencode` (`opencode acp`): rejects concurrent prompts with `-32603`, so
///   callers MUST queue follow-up prompts FIFO per session slot until turn 1 finishes.
pub fn supports_concurrent_prompt(runtime: &str) -> bool {
    matches!(
        runtime.trim().to_ascii_lowercase().as_str(),
        "antigravity" | "claude" | "codex"
    )
}

/// Staged attachment waiting to be included in the next ACP `session/prompt`.
#[derive(Debug, Clone)]
pub struct StagedAttachment {
    pub path: String,
    pub is_image: bool,
    pub staged_at: Instant,
}

/// Live streaming event emitted by `AcpMuxClient` for a specific `sessionId`.
#[derive(Debug, Clone)]
pub enum AcpStreamEvent {
    TextChunk(String),
    ToolActivity { title: String, status: String },
}

/// Parsed per-session `configOptions` metadata returned by `session/new`,
/// `session/resume`, or `session/set_config_option`.
#[derive(Debug, Clone, Default)]
pub struct AcpSessionConfigMeta {
    pub model_config_id: Option<String>,
    pub model_options: Vec<String>,
    pub thought_config_id: Option<String>,
    pub thought_options: Vec<String>,
}

/// Result returned from `session/new` or `session/resume`.
#[derive(Debug, Clone)]
pub struct AcpSessionInfo {
    pub session_id: String,
    pub current_model: Option<String>,
    pub config_meta: AcpSessionConfigMeta,
}

pub type AcpEventListener = Arc<dyn Fn(AcpStreamEvent) + Send + Sync>;

type PendingMap = HashMap<u64, mpsc::Sender<Result<Value, Value>>>;

/// Parses ACP `configOptions` and legacy `models` objects into structured
/// `AcpSessionConfigMeta`.
pub fn parse_session_config_meta(result: &Value) -> AcpSessionConfigMeta {
    let mut meta = AcpSessionConfigMeta::default();
    if let Some(opts) = result.get("configOptions").and_then(Value::as_array) {
        for opt in opts {
            let id = opt.get("id").and_then(Value::as_str).unwrap_or("");
            let cat = opt.get("category").and_then(Value::as_str).unwrap_or("");
            let values: Vec<String> = opt
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.get("value")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if cat == "model" || id == "model" {
                meta.model_config_id = Some(id.to_string());
                if !values.is_empty() {
                    meta.model_options = values;
                }
            } else if cat == "thought_level"
                || matches!(id, "thought_level" | "effort" | "reasoning_effort")
            {
                meta.thought_config_id = Some(id.to_string());
                if !values.is_empty() {
                    meta.thought_options = values;
                }
            }
        }
    }
    if meta.model_options.is_empty() {
        if let Some(avail) = result
            .get("models")
            .and_then(|m| m.get("availableModels"))
            .and_then(Value::as_array)
        {
            meta.model_options = avail
                .iter()
                .filter_map(|item| {
                    item.get("modelId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
        }
    }
    meta
}

/// Builds ACP `prompt` content blocks from user text plus any staged images/files.
///
/// Images are encoded as native ACP `{"type": "image", "mimeType": ..., "data": <base64>}`
/// blocks (with fallback to a file-path reference if unreadable or > 16 MiB).
/// Non-image files are referenced cleanly in the prompt text so the agent can read them.
pub fn build_prompt_blocks(text: &str, attachments: Vec<StagedAttachment>) -> Vec<Value> {
    const MAX_INLINE_IMAGE_BYTES: usize = 16 * 1024 * 1024;
    let mut blocks = Vec::new();
    let mut file_refs = Vec::new();

    for att in attachments {
        let path = Path::new(&att.path);
        if att.is_image {
            if let Some(mime) = image_mime_for_path(path) {
                if let Ok(bytes) = fs::read(path) {
                    if !bytes.is_empty() && bytes.len() <= MAX_INLINE_IMAGE_BYTES {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        blocks.push(json!({
                            "type": "image",
                            "mimeType": mime,
                            "data": b64,
                        }));
                        continue;
                    }
                }
            }
        }
        file_refs.push(att.path);
    }

    let trimmed = text.trim();
    let final_text = if file_refs.is_empty() {
        text.to_string()
    } else {
        let refs_block = file_refs
            .iter()
            .map(|p| format!("[Attached file: {p}]"))
            .collect::<Vec<_>>()
            .join("\n");
        if trimmed.is_empty() {
            refs_block
        } else {
            format!("{refs_block}\n\n{text}")
        }
    };

    if !final_text.is_empty() || blocks.is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": final_text,
        }));
    }
    blocks
}

fn image_mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Composes Antigravity ACP `(model_id, base_model, thought_level)` from Corral's
/// `(model, effort)` pair.
///
/// Antigravity ACP (`agy acp 1.6.4`) uses composite model slugs like
/// `gemini-helium-low`, `gemini-4-neon-xhigh`, and `thought_level` values
/// `none|low|medium|high|xhigh|max`.
pub fn compose_antigravity_model_and_effort(
    model: Option<&str>,
    effort: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let raw_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let raw_effort = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (base_model, embedded_effort) = match raw_model.as_deref() {
        Some(m) => split_known_effort_suffix(m),
        None => (None, None),
    };
    let resolved_effort = raw_effort.or(embedded_effort);
    let resolved_slug = match (base_model.as_deref(), resolved_effort.as_deref()) {
        (Some(base), Some(eff)) => {
            let eff_l = eff.to_ascii_lowercase();
            if eff_l == "none" || eff_l == "off" {
                Some(base.to_string())
            } else {
                Some(format!("{base}-{eff_l}"))
            }
        }
        (Some(base), None) => Some(base.to_string()),
        (None, _) => None,
    };
    let acp_thought = resolved_effort
        .as_deref()
        .map(|e| match e.to_ascii_lowercase().as_str() {
            "off" => "none".to_string(),
            other => other.to_string(),
        });
    (resolved_slug, base_model, acp_thought)
}

fn split_known_effort_suffix(model: &str) -> (Option<String>, Option<String>) {
    let lower = model.to_ascii_lowercase();
    for suffix in ["-xhigh", "-high", "-medium", "-low", "-max", "-none"] {
        if lower.ends_with(suffix) && model.len() > suffix.len() {
            let base = model[..model.len() - suffix.len()].to_string();
            let eff = suffix.trim_start_matches('-').to_string();
            return (Some(base), Some(eff));
        }
    }
    (Some(model.to_string()), None)
}

/// Resolves ordered candidate values to try when setting `model` on a non-Antigravity
/// ACP runtime (`opencode`, `claude`, `codex`, etc.).
///
/// For example, Corral's model catalog may pass `claude-opus-5-5`, while
/// `claude-agent-acp` advertises `["default", "opus", "fable", "sonnet", "haiku", ...]`.
/// Trying exact match first (if advertised or raw), then matching advertised family
/// aliases guarantees zero mismatch.
pub fn resolve_model_candidates(
    runtime: &str,
    raw_model: &str,
    advertised: &[String],
) -> Vec<String> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let lower = trimmed.to_ascii_lowercase();

    // 1. Exact case-insensitive match against advertised options comes first.
    if let Some(exact) = advertised
        .iter()
        .find(|opt| opt.eq_ignore_ascii_case(trimmed))
    {
        out.push(exact.clone());
    } else {
        out.push(trimmed.to_string());
    }

    // 2. Claude family alias fallback (e.g. `claude-opus-5-5` -> `opus`, `claude-sonnet-4-6` -> `sonnet`).
    if runtime.eq_ignore_ascii_case("claude") {
        for family in ["opus", "sonnet", "haiku", "fable"] {
            if lower.contains(family) {
                if let Some(matched) = advertised
                    .iter()
                    .find(|opt| opt.eq_ignore_ascii_case(family))
                {
                    if !out.iter().any(|existing| existing == matched) {
                        out.push(matched.clone());
                    }
                }
            }
        }
    }

    // 3. Suffix match (e.g. `provider/model` vs `model`).
    if let Some((_, tail)) = trimmed.rsplit_once('/') {
        if let Some(matched) = advertised.iter().find(|opt| opt.eq_ignore_ascii_case(tail)) {
            if !out.iter().any(|existing| existing == matched) {
                out.push(matched.clone());
            }
        }
    }
    out
}

/// Resolves ordered candidate values to try when setting `thought_level` / `effort` /
/// `reasoning_effort` on a non-Antigravity ACP runtime.
pub fn resolve_effort_candidates(raw_effort: &str, advertised: &[String]) -> Vec<String> {
    let trimmed = raw_effort.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let mut raw_candidates: Vec<&str> = Vec::new();
    match lower.as_str() {
        "off" | "none" => {
            raw_candidates.push("none");
            raw_candidates.push("off");
            raw_candidates.push("default");
            raw_candidates.push("minimal");
            raw_candidates.push("low");
        }
        "xhigh" => {
            raw_candidates.push("xhigh");
            raw_candidates.push("max");
            raw_candidates.push("high");
        }
        "max" => {
            raw_candidates.push("max");
            raw_candidates.push("xhigh");
            raw_candidates.push("high");
        }
        _ => {
            raw_candidates.push(lower.as_str());
        }
    }

    let mut out = Vec::new();
    if !advertised.is_empty() {
        for cand in &raw_candidates {
            if let Some(matched) = advertised.iter().find(|opt| opt.eq_ignore_ascii_case(cand)) {
                if !out.iter().any(|e| e == matched) {
                    out.push(matched.clone());
                }
            }
        }
    }
    if out.is_empty() {
        out.push(if lower == "off" {
            "none".to_string()
        } else {
            lower
        });
    }
    out
}

/// Shared multiplexed ACP JSON-RPC 2.0 client backed by a single child process.
pub struct AcpMuxClient {
    runtime: String,
    argv: Vec<String>,
    stdin: Arc<Mutex<ChildStdin>>,
    child: Mutex<Option<Child>>,
    pending: Arc<Mutex<PendingMap>>,
    listeners: Arc<Mutex<HashMap<String, AcpEventListener>>>,
    session_configs: Mutex<HashMap<String, AcpSessionConfigMeta>>,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    auto_approve: bool,
    supports_resume: AtomicBool,
}

impl AcpMuxClient {
    /// Spawns the ACP subprocess for `runtime`, starts the background JSON-RPC
    /// demultiplexer thread, and runs the `initialize` handshake.
    pub fn spawn_and_init(
        runtime: &str,
        cwd: &str,
        init_timeout: Duration,
    ) -> Result<Arc<Self>, String> {
        let argv = acp_command_for_runtime_with_options(runtime, true).map_err(|e| e.message)?;
        let effective_cwd = if Path::new(cwd).is_dir() {
            cwd.to_string()
        } else {
            crate::paths::home_dir().display().to_string()
        };

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&effective_cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn ACP process `{}`: {e}", argv.join(" ")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "ACP child stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ACP child stdout unavailable".to_string())?;

        let stdin_arc = Arc::new(Mutex::new(stdin));
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let listeners: Arc<Mutex<HashMap<String, AcpEventListener>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let client = Arc::new(Self {
            runtime: runtime.to_string(),
            argv,
            stdin: Arc::clone(&stdin_arc),
            child: Mutex::new(Some(child)),
            pending: Arc::clone(&pending),
            listeners: Arc::clone(&listeners),
            session_configs: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            alive: Arc::clone(&alive),
            auto_approve: true,
            supports_resume: AtomicBool::new(false),
        });

        let auto_approve = client.auto_approve;
        let rt_name = runtime.to_string();
        let _ = thread::Builder::new()
            .name(format!("corral-acp-mux-{rt_name}"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };

                    // 1. Agent -> client JSON-RPC request (both `method` and `id`)
                    if msg.get("method").is_some() && msg.get("id").is_some() {
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        let req_id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let params = msg.get("params").cloned().unwrap_or(Value::Null);
                        let reply =
                            build_agent_request_reply(&req_id, method, &params, auto_approve);
                        let _ = write_json_line(&stdin_arc, &reply);
                        continue;
                    }

                    // 2. Notification (`method` without `id`)
                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        if method == "session/update" {
                            if let Some(params) = msg.get("params") {
                                dispatch_session_update(&listeners, params);
                            }
                        }
                        continue;
                    }

                    // 3. Response to one of our outgoing requests
                    if let Some(resp_id) = msg.get("id").and_then(Value::as_u64) {
                        let tx = pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&resp_id);
                        if let Some(tx) = tx {
                            if let Some(err) = msg.get("error") {
                                let _ = tx.send(Err(err.clone()));
                            } else {
                                let _ =
                                    tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                            }
                        }
                    }
                }
                alive.store(false, Ordering::Release);
                // Fail all still-pending waiters immediately on EOF
                let mut pend = pending.lock().unwrap_or_else(|e| e.into_inner());
                for (_, tx) in pend.drain() {
                    let _ = tx.send(Err(json!({
                        "code": -32000,
                        "message": "ACP process exited unexpectedly"
                    })));
                }
            });

        let init_res = client.call_raw(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "corral",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            init_timeout,
        )?;
        let spec_allows = acp_runtime_spec(runtime).is_none_or(|s| s.supports_silent_resume);
        let cap_allows = init_res
            .get("agentCapabilities")
            .and_then(|c| {
                c.get("sessionCapabilities")
                    .or_else(|| c.get("session_capabilities"))
            })
            .and_then(|s| s.get("resume"))
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
        client
            .supports_resume
            .store(spec_allows && cap_allows, Ordering::Release);

        Ok(client)
    }

    pub fn runtime(&self) -> &str {
        &self.runtime
    }

    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    pub fn child_pid(&self) -> Option<u32> {
        if !self.is_alive() {
            return None;
        }
        self.child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(Child::id)
    }

    pub fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            match child.try_wait() {
                Ok(None) => true,
                _ => {
                    self.alive.store(false, Ordering::Release);
                    false
                }
            }
        } else {
            false
        }
    }

    pub fn register_listener(&self, session_id: &str, listener: AcpEventListener) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), listener);
    }

    pub fn unregister_listener(&self, session_id: &str) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub fn session_config_meta(&self, session_id: &str) -> Option<AcpSessionConfigMeta> {
        self.session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    fn store_session_config_meta(&self, session_id: &str, meta: AcpSessionConfigMeta) {
        self.session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), meta);
    }

    /// Sends a JSON-RPC request and returns a receiver for the response without
    /// blocking the caller. Used for long-running `session/prompt` turns and
    /// native mid-turn steering.
    pub fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, mpsc::Receiver<Result<Value, Value>>), String> {
        if !self.is_alive() {
            return Err("ACP process is not alive".to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = write_json_line(&self.stdin, &req) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    /// Sends a JSON-RPC notification (`method` without `id`), e.g. `session/cancel`.
    pub fn send_notification(&self, method: &str, params: Value) -> Result<(), String> {
        if !self.is_alive() {
            return Err("ACP process is not alive".to_string());
        }
        let note = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_json_line(&self.stdin, &note)
    }

    fn call_raw(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let (id, rx) = self.send_request(method, params)?;
        match rx.recv_timeout(timeout) {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("ACP error");
                Err(format!("{method}: {msg}"))
            }
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(format!("{method} timed out after {}s", timeout.as_secs()))
            }
        }
    }

    /// Creates a brand-new canonical session in `cwd` over the shared warm ACP process.
    pub fn session_new(&self, cwd: &str, timeout: Duration) -> Result<AcpSessionInfo, String> {
        let res = self.call_raw(
            "session/new",
            json!({ "cwd": cwd, "mcpServers": [] }),
            timeout,
        )?;
        let sid = res
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "session/new returned empty sessionId".to_string())?
            .to_string();
        let current_model = extract_current_model(&res);
        let config_meta = parse_session_config_meta(&res);
        self.store_session_config_meta(&sid, config_meta.clone());
        Ok(AcpSessionInfo {
            session_id: sid,
            current_model,
            config_meta,
        })
    }

    /// Resumes an existing session by exact `session_id` (`session/resume`), failing
    /// closed if the runtime does not support silent resume or the session ID is missing.
    pub fn session_resume_exact(
        &self,
        session_id: &str,
        cwd: &str,
        timeout: Duration,
    ) -> Result<AcpSessionInfo, String> {
        if !self.supports_resume.load(Ordering::Acquire) {
            return Err(format!(
                "ACP runtime `{}` does not advertise silent session/resume",
                self.runtime
            ));
        }
        let res = self.call_raw(
            "session/resume",
            json!({
                "sessionId": session_id,
                "cwd": cwd,
                "mcpServers": [],
            }),
            timeout,
        )?;
        let returned = res
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(session_id)
            .to_string();
        if returned != session_id {
            return Err(format!(
                "session/resume returned mismatched sessionId `{returned}` (expected `{session_id}`)"
            ));
        }
        let current_model = extract_current_model(&res);
        let config_meta = parse_session_config_meta(&res);
        self.store_session_config_meta(&returned, config_meta.clone());
        Ok(AcpSessionInfo {
            session_id: returned,
            current_model,
            config_meta,
        })
    }

    /// Applies model and/or reasoning effort live on an open ACP session (~2–30 ms).
    ///
    /// Adapts automatically to each runtime's native config surface:
    /// - `antigravity`: composite slug via `session/set_model` + `thought_level` via `session/set_config_option`
    /// - `opencode` / `claude` / `codex` / others: dynamically discovered `model` and
    ///   `thought_level` (`effort` / `reasoning_effort` / `thought_level`) via
    ///   `session/set_config_option`, falling back to `session/set_model` when needed.
    pub fn session_set_model_and_effort(
        &self,
        session_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.runtime.eq_ignore_ascii_case("antigravity") {
            let (slug, base_model, thought_level) =
                compose_antigravity_model_and_effort(model, effort);
            let mut last_err: Option<String> = None;
            if let Some(m_slug) = slug.as_deref() {
                if let Err(err) = self.call_raw(
                    "session/set_model",
                    json!({ "sessionId": session_id, "modelId": m_slug }),
                    timeout,
                ) {
                    if let Some(base) = base_model.as_deref().filter(|b| *b != m_slug) {
                        if let Err(err2) = self.call_raw(
                            "session/set_model",
                            json!({ "sessionId": session_id, "modelId": base }),
                            timeout,
                        ) {
                            last_err = Some(err2);
                        }
                    } else {
                        last_err = Some(err);
                    }
                }
            }
            if let Some(tl) = thought_level.as_deref() {
                let _ = self.call_raw(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "thought_level",
                        "value": tl,
                    }),
                    timeout,
                );
            }
            return match last_err {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }

        // Generic ACP path (OpenCode, Claude Code, Codex, and future ACP runtimes):
        let mut meta = self.session_config_meta(session_id).unwrap_or_default();
        let mut last_err: Option<String> = None;

        if let Some(raw_m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            let candidates = resolve_model_candidates(&self.runtime, raw_m, &meta.model_options);
            let model_cfg_id = meta.model_config_id.as_deref().unwrap_or("model");
            let mut applied = false;
            for cand in &candidates {
                match self.call_raw(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": model_cfg_id,
                        "value": cand,
                    }),
                    timeout,
                ) {
                    Ok(res) => {
                        let updated = parse_session_config_meta(&res);
                        if updated.model_config_id.is_some() || updated.thought_config_id.is_some()
                        {
                            meta = updated.clone();
                            self.store_session_config_meta(session_id, updated);
                        }
                        applied = true;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                    }
                }
            }
            if !applied {
                for cand in &candidates {
                    match self.call_raw(
                        "session/set_model",
                        json!({ "sessionId": session_id, "modelId": cand }),
                        timeout,
                    ) {
                        Ok(_) => {
                            applied = true;
                            last_err = None;
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e);
                        }
                    }
                }
            }
            if applied {
                last_err = None;
            }
        }

        if let Some(raw_e) = effort.map(str::trim).filter(|s| !s.is_empty()) {
            let candidates = resolve_effort_candidates(raw_e, &meta.thought_options);
            let mut cfg_ids: Vec<&str> = Vec::new();
            if let Some(cid) = meta.thought_config_id.as_deref() {
                cfg_ids.push(cid);
            }
            for fallback in ["thought_level", "effort", "reasoning_effort"] {
                if !cfg_ids.contains(&fallback) {
                    cfg_ids.push(fallback);
                }
            }
            'outer: for cid in cfg_ids {
                for cand in &candidates {
                    if let Ok(res) = self.call_raw(
                        "session/set_config_option",
                        json!({
                            "sessionId": session_id,
                            "configId": cid,
                            "value": cand,
                        }),
                        timeout,
                    ) {
                        let updated = parse_session_config_meta(&res);
                        if updated.model_config_id.is_some() || updated.thought_config_id.is_some()
                        {
                            self.store_session_config_meta(session_id, updated);
                        }
                        break 'outer;
                    }
                }
            }
        }

        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Dispatches `session/prompt` asynchronously on `session_id` and returns a
    /// receiver that yields the final JSON-RPC response once the turn settles.
    pub fn dispatch_prompt(
        &self,
        session_id: &str,
        prompt_blocks: &[Value],
    ) -> Result<mpsc::Receiver<Result<Value, Value>>, String> {
        let (_id, rx) = self.send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_blocks,
            }),
        )?;
        Ok(rx)
    }

    /// Sends deterministic ACP `session/cancel` notification for `session_id`.
    pub fn session_cancel(&self, session_id: &str) {
        let _ = self.send_notification("session/cancel", json!({ "sessionId": session_id }));
    }

    /// Gracefully releases `session_id` via ACP `session/close` (~2–6 ms) and
    /// removes its stream listener and cached config metadata.
    pub fn session_close(&self, session_id: &str, timeout: Duration) {
        self.unregister_listener(session_id);
        self.session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let _ = self.call_raw("session/close", json!({ "sessionId": session_id }), timeout);
    }

    /// Deletes `session_id` via ACP `session/delete` (best-effort) and clears
    /// cached listener/config state.
    pub fn session_delete(&self, session_id: &str, timeout: Duration) -> Result<(), String> {
        self.unregister_listener(session_id);
        self.session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if !self.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        self.call_raw(
            "session/delete",
            json!({ "sessionId": session_id }),
            timeout,
        )?;
        Ok(())
    }

    /// Terminates the underlying ACP subprocess cleanly.
    pub fn shutdown(&self) {
        self.alive.store(false, Ordering::Release);
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for AcpMuxClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn extract_current_model(res: &Value) -> Option<String> {
    if let Some(cur) = res
        .get("models")
        .and_then(|m| m.get("currentModelId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(cur.to_string());
    }
    res.get("configOptions")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter().find_map(|o| {
                let id = o.get("id").and_then(Value::as_str).unwrap_or("");
                let cat = o.get("category").and_then(Value::as_str).unwrap_or("");
                if cat == "model" || id == "model" {
                    o.get("currentValue")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                }
            })
        })
}

fn write_json_line(stdin: &Arc<Mutex<ChildStdin>>, payload: &Value) -> Result<(), String> {
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    let serialized =
        serde_json::to_string(payload).map_err(|e| format!("JSON encode error: {e}"))?;
    guard
        .write_all(serialized.as_bytes())
        .and_then(|_| guard.write_all(b"\n"))
        .and_then(|_| guard.flush())
        .map_err(|e| format!("ACP write error: {e}"))
}

fn build_agent_request_reply(
    id: &Value,
    method: &str,
    params: &Value,
    auto_approve: bool,
) -> Value {
    if method == "session/request_permission" {
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if auto_approve {
            let chosen = options
                .iter()
                .find(|o| {
                    o.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|k| k.contains("allow"))
                })
                .or_else(|| options.first())
                .and_then(|o| o.get("optionId").and_then(Value::as_str))
                .unwrap_or("allow_once");
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "outcome": {
                        "outcome": "selected",
                        "optionId": chosen,
                    }
                }
            });
        }
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "cancelled",
                }
            }
        });
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32601,
            "message": format!("unsupported client method: {method}"),
        }
    })
}

fn dispatch_session_update(
    listeners: &Arc<Mutex<HashMap<String, AcpEventListener>>>,
    params: &Value,
) {
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if sid.is_empty() {
        return;
    }
    let listener = {
        let guard = listeners.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(sid).cloned()
    };
    let Some(listener) = listener else {
        return;
    };
    let Some(update) = params.get("update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            if let Some(text) = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
            {
                if !text.is_empty() {
                    listener(AcpStreamEvent::TextChunk(text.to_string()));
                }
            }
        }
        "tool_call" | "tool_call_update" => {
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !title.is_empty() || !status.is_empty() {
                listener(AcpStreamEvent::ToolActivity { title, status });
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_antigravity_model_and_effort_handles_plain_and_embedded() {
        assert_eq!(
            compose_antigravity_model_and_effort(Some("gemini-4-neon"), Some("high")),
            (
                Some("gemini-4-neon-high".into()),
                Some("gemini-4-neon".into()),
                Some("high".into()),
            )
        );
        assert_eq!(
            compose_antigravity_model_and_effort(Some("gemini-helium-low"), None),
            (
                Some("gemini-helium-low".into()),
                Some("gemini-helium".into()),
                Some("low".into()),
            )
        );
        assert_eq!(
            compose_antigravity_model_and_effort(Some("gemini-4-neon-xhigh"), Some("medium")),
            (
                Some("gemini-4-neon-medium".into()),
                Some("gemini-4-neon".into()),
                Some("medium".into()),
            )
        );
        assert_eq!(
            compose_antigravity_model_and_effort(Some("gemini-helium"), Some("off")),
            (
                Some("gemini-helium".into()),
                Some("gemini-helium".into()),
                Some("none".into()),
            )
        );
    }

    #[test]
    fn parse_config_meta_detects_opencode_claude_and_codex_ids() {
        let codex_res = json!({
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "gpt-6.2-sol",
                    "options": [{"value": "gpt-6.3-astra"}, {"value": "gpt-6.2-sol"}]
                },
                {
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "currentValue": "xhigh",
                    "options": [{"value": "low"}, {"value": "medium"}, {"value": "high"}, {"value": "xhigh"}]
                }
            ]
        });
        let meta = parse_session_config_meta(&codex_res);
        assert_eq!(meta.model_config_id.as_deref(), Some("model"));
        assert_eq!(meta.thought_config_id.as_deref(), Some("reasoning_effort"));
        assert_eq!(meta.model_options, vec!["gpt-6.3-astra", "gpt-6.2-sol"]);
        assert_eq!(
            extract_current_model(&codex_res).as_deref(),
            Some("gpt-6.2-sol")
        );

        let claude_opts = vec![
            "default".into(),
            "opus".into(),
            "fable".into(),
            "sonnet".into(),
            "haiku".into(),
        ];
        assert_eq!(
            resolve_model_candidates("claude", "claude-opus-5-5", &claude_opts),
            vec!["claude-opus-5-5", "opus"]
        );
        assert_eq!(
            resolve_model_candidates("codex", "gpt-6.3-astra", &meta.model_options),
            vec!["gpt-6.3-astra"]
        );
        assert_eq!(
            resolve_effort_candidates("off", &["default".into(), "low".into(), "high".into()]),
            vec!["default", "low"]
        );
    }

    #[test]
    fn concurrent_prompt_policy_matches_verified_runtime_capabilities() {
        assert!(supports_concurrent_prompt("antigravity"));
        assert!(supports_concurrent_prompt("claude"));
        assert!(supports_concurrent_prompt("codex"));
        assert!(!supports_concurrent_prompt("opencode"));
    }

    #[test]
    fn build_prompt_blocks_encodes_png_images_and_keeps_file_references() {
        let dir = std::env::temp_dir().join(format!("corral-acp-mux-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let img = dir.join("sample.png");
        let txt = dir.join("notes.txt");
        fs::write(&img, b"\x89PNG\r\n\x1a\n1234").unwrap();
        fs::write(&txt, b"hello").unwrap();

        let blocks = build_prompt_blocks(
            "Inspect these",
            vec![
                StagedAttachment {
                    path: img.display().to_string(),
                    is_image: true,
                    staged_at: Instant::now(),
                },
                StagedAttachment {
                    path: txt.display().to_string(),
                    is_image: false,
                    staged_at: Instant::now(),
                },
            ],
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["mimeType"], "image/png");
        assert_eq!(blocks[1]["type"], "text");
        assert!(blocks[1]["text"].as_str().unwrap().contains("notes.txt"));
        assert!(blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains("Inspect these"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_process_active_acp_lease_visible_across_processes_and_prunes_dead_pids() {
        let dir =
            std::env::temp_dir().join(format!("corral-acp-lease-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let prev_cache = std::env::var("CORRAL_CACHE_DIR").ok();
        std::env::set_var("CORRAL_CACHE_DIR", &dir);

        let key = "antigravity:lease-regression-test-001";
        register_active_acp_key(key);
        assert!(is_active_acp_key(key));

        // Simulate a separate process (e.g. corral-daemon or corral-tui) whose in-process
        // ACTIVE_ACP_KEYS set does not contain `key`: the on-disk PID-verified lease must
        // still report active.
        active_acp_key_set()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        assert!(
            is_active_acp_key(key),
            "separate process must observe live PID lease on disk"
        );

        // Overwrite lease with a guaranteed-dead PID: `is_active_acp_key` must return false
        // and prune the stale file automatically.
        let lease_path = active_acp_lease_path(key);
        fs::write(
            &lease_path,
            serde_json::to_vec(&json!({
                "key": key,
                "pid": 999_999_u32,
                "updated_at": 1.0,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            !is_active_acp_key(key),
            "dead PID lease must be ignored and pruned"
        );
        assert!(!lease_path.exists(), "stale lease file should be unlinked");

        // Re-register and verify listing + PID filtering + allowed_owner_pid checks.
        register_active_acp_key(key);
        assert!(lease_path.exists());
        let all = list_active_acp_leases();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].key, key);
        assert_eq!(all[0].pid, std::process::id());
        assert_eq!(list_active_acp_leases_for_pid(std::process::id()).len(), 1);
        assert!(list_active_acp_leases_for_pid(std::process::id() + 1).is_empty());
        assert!(!is_active_acp_key_owned_outside(key, None));
        assert!(!is_active_acp_key_owned_outside(
            key,
            Some(std::process::id())
        ));
        // Simulate a lease owned by PID 1 (always alive on Unix) to verify allowed_owner_pid.
        fs::write(
            &lease_path,
            serde_json::to_vec(&json!({
                "key": key,
                "pid": 1_u32,
                "updated_at": 1.0,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(is_active_acp_key_owned_outside(key, None));
        assert!(!is_active_acp_key_owned_outside(key, Some(1)));
        assert!(is_active_acp_key_owned_outside(key, Some(2)));
        let _ = fs::remove_file(&lease_path);
        active_acp_key_set()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        assert!(!is_active_acp_key(key));

        match prev_cache {
            Some(v) => std::env::set_var("CORRAL_CACHE_DIR", v),
            None => std::env::remove_var("CORRAL_CACHE_DIR"),
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
