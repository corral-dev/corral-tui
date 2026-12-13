//! Hosted session identity bindings for Codex, OpenCode, and Pi.
//!
//! Preserves 100% on-disk compatibility with:
//! - `~/.cache/corral/codex-claims/<ident>.json`
//! - `~/.cache/corral/opencode-claims/<ident>.json`
//! - `~/.pi/agent/extensions/corral-session-identity/` & `claims/v1/<instance_id>.json`

use std::collections::HashSet;
use std::fs;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::{cache_dir, home_dir};

pub const CODEX_CLAIM_PATH_ENV: &str = "CORRAL_CODEX_CLAIM_PATH";
pub const OPENCODE_SESSION_ID_ENV: &str = "CORRAL_OPENCODE_SESSION_ID";
pub const OPENCODE_CLAIM_VERSION: u32 = 1;
pub const OPENCODE_CLAIM_TTL_SECS: f64 = 7.0 * 24.0 * 3600.0;

pub const PI_AGENT_DIR_ENV: &str = "PI_CODING_AGENT_DIR";
pub const PI_IDENTITY_DIRNAME: &str = "corral-session-identity";
pub const PI_EXTENSION_ENTRY: &str = "index.ts";
pub const PI_MANIFEST_NAME: &str = "corral-manifest.json";
pub const PI_INSTANCE_ENV: &str = "CORRAL_PI_INSTANCE_ID";
pub const PI_CLAIM_PATH_ENV: &str = "CORRAL_PI_CLAIM_PATH";
pub const PI_SESSION_DIR_ENV: &str = "PI_CODING_AGENT_SESSION_DIR";
pub const PI_CLAIM_TTL_SECS: f64 = 60.0;

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn generate_hex(len_bytes: usize) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mut state = nanos ^ (pid.rotate_left(37)) ^ 0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c834;
    let mut out = String::with_capacity(len_bytes * 2);
    for _ in 0..len_bytes {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let b = ((state >> 56) & 0xff) as u8;
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn sanitize_ident(ident: &str) -> Option<&str> {
    let trimmed = ident.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return None;
    }
    Some(trimmed)
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed creating dir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = path.with_file_name(format!(
        ".{}-{}-{}.tmp",
        path.file_stem().and_then(|s| s.to_str()).unwrap_or("claim"),
        std::process::id(),
        generate_hex(4)
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("failed creating temp file {}", tmp.display()))?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, bytes)?;
    }
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("failed committing {}", path.display())
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Codex identity claims (~/.cache/corral/codex-claims/<ident>.json)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexClaim {
    pub thread_id: String,
    #[serde(default)]
    pub rollout_path: String,
    #[serde(default)]
    pub pid: u32,
}

pub fn codex_claims_dir() -> PathBuf {
    cache_dir().join("codex-claims")
}

pub fn codex_claim_path_for(short_ident: &str) -> Option<PathBuf> {
    let ident = sanitize_ident(short_ident)?;
    Some(codex_claims_dir().join(format!("{ident}.json")))
}

pub fn is_uuid_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn read_codex_claim_from(path: &Path) -> Option<CodexClaim> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 16_384 {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let claim: CodexClaim = serde_json::from_str(&raw).ok()?;
    if !is_uuid_like(&claim.thread_id) {
        return None;
    }
    Some(claim)
}

pub fn read_codex_claim(short_ident: &str) -> Option<CodexClaim> {
    let path = codex_claim_path_for(short_ident)?;
    read_codex_claim_from(&path)
}

pub fn write_codex_claim_to(path: &Path, claim: &CodexClaim) -> Result<()> {
    if !is_uuid_like(&claim.thread_id) {
        bail!("invalid codex thread_id: {}", claim.thread_id);
    }
    let bytes = serde_json::to_vec(claim)?;
    atomic_write_private(path, &bytes)
}

pub fn write_codex_claim(short_ident: &str, claim: &CodexClaim) -> Result<PathBuf> {
    let Some(path) = codex_claim_path_for(short_ident) else {
        bail!("invalid codex short ident: {short_ident}");
    };
    write_codex_claim_to(&path, claim)?;
    Ok(path)
}

pub fn codex_claim_env_pairs(short_ident: &str) -> Vec<String> {
    let Some(path) = codex_claim_path_for(short_ident) else {
        return Vec::new();
    };
    let _ = fs::create_dir_all(codex_claims_dir());
    vec![
        "-e".to_string(),
        format!("{CODEX_CLAIM_PATH_ENV}={}", path.display()),
    ]
}

// ---------------------------------------------------------------------------
// OpenCode identity claims (~/.cache/corral/opencode-claims/<ident>.json)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeClaim {
    pub v: u32,
    pub ses_id: String,
    pub runtime: String,
    pub ident: String,
    pub cwd: String,
    pub created_at: f64,
}

pub fn opencode_claims_dir() -> PathBuf {
    cache_dir().join("opencode-claims")
}

pub fn opencode_claim_path_for(short_ident: &str) -> Option<PathBuf> {
    let ident = sanitize_ident(short_ident)?;
    Some(opencode_claims_dir().join(format!("{ident}.json")))
}

pub fn is_full_opencode_session_id(ses_id: &str) -> bool {
    let Some(rest) = ses_id.strip_prefix("ses_") else {
        return false;
    };
    rest.len() >= 12 && rest.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn new_opencode_session_id(short_ident: &str) -> String {
    let clean_prefix: String = short_ident
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let suffix = generate_hex(9);
    format!("ses_{clean_prefix}{suffix}")
}

fn opencode_prompt_index(parts: &[String]) -> Option<usize> {
    parts
        .iter()
        .position(|tok| tok == "--prompt" || tok.starts_with("--prompt="))
}

fn opencode_argv_has_session_flag(parts: &[String]) -> bool {
    parts
        .iter()
        .any(|tok| tok == "-s" || tok == "--session" || tok.starts_with("--session="))
}

fn opencode_head_has_subcommand(head: &[String]) -> bool {
    let subcommands: HashSet<&str> = [
        "upgrade",
        "update",
        "uninstall",
        "acp",
        "api",
        "debug",
        "auth",
        "mcp",
        "plugin",
        "models",
        "stats",
        "mini",
        "run",
        "session",
        "service",
        "reload",
        "pair",
        "serve",
        "web",
        "attach",
        "export",
        "import",
        "github",
        "pr",
        "completion",
    ]
    .into_iter()
    .collect();
    let value_flags: HashSet<&str> = [
        "-m",
        "--model",
        "--agent",
        "--port",
        "--hostname",
        "--log-level",
        "-c",
        "--continue",
        "--title",
    ]
    .into_iter()
    .collect();

    let mut skip_next = false;
    for tok in head {
        if skip_next {
            skip_next = false;
            continue;
        }
        if value_flags.contains(tok.as_str()) {
            skip_next = true;
            continue;
        }
        if tok.starts_with("--session=") || tok.starts_with("--prompt=") || tok.starts_with('-') {
            continue;
        }
        if subcommands.contains(tok.as_str()) {
            return true;
        }
    }
    false
}

/// Returns true iff `argv` represents a pre-bindable OpenCode TUI new-session launch.
pub fn should_bind_opencode_plan(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let exe_name = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if exe_name != "opencode" {
        return false;
    }
    let parts = &argv[1..];
    if opencode_argv_has_session_flag(parts) {
        return false;
    }
    let head = match opencode_prompt_index(parts) {
        Some(idx) => &parts[..idx],
        None => parts,
    };
    !opencode_head_has_subcommand(head)
}

pub fn read_opencode_claim_from(path: &Path) -> Option<OpenCodeClaim> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 4096 {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let claim: OpenCodeClaim = serde_json::from_str(&raw).ok()?;
    if claim.v != OPENCODE_CLAIM_VERSION
        || claim.runtime != "opencode"
        || !is_full_opencode_session_id(&claim.ses_id)
    {
        return None;
    }
    Some(claim)
}

pub fn opencode_ses_id_for_ident(short_ident: &str) -> Option<String> {
    let path = opencode_claim_path_for(short_ident)?;
    read_opencode_claim_from(&path).map(|c| c.ses_id)
}

pub fn write_opencode_intent_in(
    dir: &Path,
    short_ident: &str,
    ses_id: &str,
    cwd: &str,
) -> Result<PathBuf> {
    let Some(ident) = sanitize_ident(short_ident) else {
        bail!("invalid opencode ident: {short_ident}");
    };
    if !is_full_opencode_session_id(ses_id) {
        bail!("invalid opencode session id: {ses_id}");
    }
    let path = dir.join(format!("{ident}.json"));
    let claim = OpenCodeClaim {
        v: OPENCODE_CLAIM_VERSION,
        ses_id: ses_id.to_string(),
        runtime: "opencode".to_string(),
        ident: ident.to_string(),
        cwd: cwd.to_string(),
        created_at: now_unix_f64(),
    };
    let bytes = serde_json::to_vec(&claim)?;
    atomic_write_private(&path, &bytes)?;
    let _ = prune_stale_opencode_claims_in(dir, OPENCODE_CLAIM_TTL_SECS);
    Ok(path)
}

pub fn discard_opencode_claim(short_ident: &str) {
    if let Some(path) = opencode_claim_path_for(short_ident) {
        let _ = fs::remove_file(path);
    }
}

pub fn prune_stale_opencode_claims_in(dir: &Path, max_age_secs: f64) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let now = now_unix_f64();
    let mut pruned = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let is_claim = name_str.ends_with(".json")
            || (name_str.starts_with('.') && name_str.ends_with(".tmp"));
        if !is_claim {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(now);
        if now - mtime > max_age_secs && fs::remove_file(&path).is_ok() {
            pruned += 1;
        }
    }
    pruned
}

pub fn bind_opencode_hosted_ident_in(
    dir: &Path,
    argv: &[String],
    cwd: &str,
    ident: &str,
) -> (Vec<String>, Vec<String>) {
    if !should_bind_opencode_plan(argv) {
        return (argv.to_vec(), Vec::new());
    }
    let Some(clean_ident) = sanitize_ident(ident) else {
        return (argv.to_vec(), Vec::new());
    };
    let claim_path = dir.join(format!("{clean_ident}.json"));
    let reused = fs::metadata(&claim_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .filter(|d| (now_unix_f64() - d.as_secs_f64()) <= 300.0)
        .and_then(|_| read_opencode_claim_from(&claim_path))
        .map(|c| c.ses_id);

    let full_id = match reused {
        Some(id) => id,
        None => {
            let id = new_opencode_session_id(clean_ident);
            let _ = write_opencode_intent_in(dir, clean_ident, &id, cwd);
            id
        }
    };

    let mut out = argv.to_vec();
    let insert_at = opencode_prompt_index(&out).unwrap_or(out.len());
    out.splice(insert_at..insert_at, ["-s".to_string(), full_id.clone()]);
    let env_pairs = vec![
        "-e".to_string(),
        format!("{OPENCODE_SESSION_ID_ENV}={full_id}"),
    ];
    (out, env_pairs)
}

// ---------------------------------------------------------------------------
// Pi identity extension & claims (~/.pi/agent/extensions/corral-session-identity)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PiManifest {
    pub owner: String,
    #[serde(rename = "extensionVersion", default)]
    pub extension_version: String,
    #[serde(rename = "claimProtocol", default)]
    pub claim_protocol: u32,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PiClaim {
    #[serde(rename = "instanceId", default)]
    pub instance_id: String,
    #[serde(rename = "sessionId", default)]
    pub session_id: String,
    #[serde(rename = "sessionFile", default)]
    pub session_file: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(rename = "agentPhase", default)]
    pub agent_phase: Option<String>,
    #[serde(rename = "agentPhaseEvent", default)]
    pub agent_phase_event: Option<String>,
    #[serde(rename = "agentPhaseAt", default)]
    pub agent_phase_at: Option<serde_json::Value>,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: Option<serde_json::Value>,
    #[serde(default)]
    pub pid: Option<u32>,
}

pub fn pi_agent_dir(root: Option<&Path>) -> PathBuf {
    if let Some(r) = root {
        return r.to_path_buf();
    }
    if let Ok(override_dir) = std::env::var(PI_AGENT_DIR_ENV) {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home_dir().join(".pi").join("agent")
}

pub fn pi_extension_dir(root: Option<&Path>) -> PathBuf {
    pi_agent_dir(root)
        .join("extensions")
        .join(PI_IDENTITY_DIRNAME)
}

pub fn pi_claims_dir(root: Option<&Path>) -> PathBuf {
    pi_agent_dir(root)
        .join(PI_IDENTITY_DIRNAME)
        .join("claims")
        .join("v1")
}

pub fn pi_claim_path_for(instance_id: &str, root: Option<&Path>) -> PathBuf {
    pi_claims_dir(root).join(format!("{instance_id}.json"))
}

pub fn new_pi_instance_id() -> String {
    generate_hex(16)
}

pub fn pi_instance_env_pairs(instance_id: &str, root: Option<&Path>) -> Vec<String> {
    vec![
        "-e".to_string(),
        format!("{PI_INSTANCE_ENV}={instance_id}"),
        "-e".to_string(),
        format!(
            "{PI_CLAIM_PATH_ENV}={}",
            pi_claim_path_for(instance_id, root).display()
        ),
        "-e".to_string(),
        format!("{PI_SESSION_DIR_ENV}="),
    ]
}

/// Verifies that Corral's `corral-session-identity` Pi extension is present and
/// owned by Corral without touching unrelated files.
pub fn verify_pi_extension_installed(root: Option<&Path>) -> Result<PiManifest> {
    let ext_dir = pi_extension_dir(root);
    let entry = ext_dir.join(PI_EXTENSION_ENTRY);
    let manifest_path = ext_dir.join(PI_MANIFEST_NAME);
    if !entry.is_file() {
        bail!(
            "Pi session identity extension missing at {}",
            entry.display()
        );
    }
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("missing Pi extension manifest {}", manifest_path.display()))?;
    let manifest: PiManifest = serde_json::from_str(&raw)
        .with_context(|| format!("invalid Pi extension manifest {}", manifest_path.display()))?;
    if manifest.owner != "corral" {
        bail!(
            "Pi extension at {} is not Corral-owned (owner={})",
            ext_dir.display(),
            manifest.owner
        );
    }
    Ok(manifest)
}

pub fn read_pi_claim_from(path: &Path, max_age_secs: f64) -> Option<PiClaim> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 65_536 {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if max_age_secs > 0.0 && (now_unix_f64() - mtime) > max_age_secs {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<PiClaim>(&raw).ok()
}

/// Loads fresh, non-shutdown Pi identity claims from `claims/v1/` (within `PI_CLAIM_TTL_SECS`).
pub fn load_active_pi_claims(root: Option<&Path>) -> Vec<PiClaim> {
    let dir = pi_claims_dir(root);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut claims = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.ends_with(".json") || name_str.starts_with('.') {
            continue;
        }
        let Some(claim) = read_pi_claim_from(&entry.path(), PI_CLAIM_TTL_SECS) else {
            continue;
        };
        if claim.state.as_deref() == Some("shutdown") {
            continue;
        }
        claims.push(claim);
    }
    claims
}

/// Generates an RFC 4122 UUIDv4 whose leading 8 hex chars match `short_ident` when it is
/// already 8 hex chars, so both `--session-id <uuid>` argv liveness and `corral-claude-<ident>`
/// prefix matching bind deterministically without a separate claim file.
pub fn new_claude_session_uuid(short_ident: &str) -> String {
    let hex_prefix: String = short_ident
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    let p1 = if hex_prefix.len() == 8 {
        hex_prefix
    } else {
        generate_hex(4)
    };
    let tail = generate_hex(12); // 24 hex chars
    let p2 = &tail[0..4];
    let p3 = format!("4{}", &tail[5..8]); // UUIDv4 version nibble
    let variant_nibble = match tail.as_bytes()[8] {
        b'0'..=b'3' | b'8' | b'c' | b'C' => '8',
        b'4'..=b'7' | b'9' | b'd' | b'D' => '9',
        b'a' | b'A' | b'e' | b'E' => 'a',
        _ => 'b',
    };
    let p4 = format!("{variant_nibble}{}", &tail[9..12]);
    let p5 = &tail[12..24];
    format!("{p1}-{p2}-{p3}-{p4}-{p5}")
}

/// Returns true iff `argv` represents a fresh interactive Claude Code launch that can
/// safely receive `--session-id <uuid>` for deterministic hosted identity binding.
pub fn should_bind_claude_plan(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let exe_name = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if !matches!(exe_name, "claude" | "claude.exe") {
        return false;
    }
    let parts = &argv[1..];
    let forbidden_flags = [
        "--resume",
        "-r",
        "--continue",
        "-c",
        "--session-id",
        "--from-pr",
        "-p",
        "--print",
        "-h",
        "--help",
        "-v",
        "--version",
    ];
    let subcommands = [
        "mcp",
        "config",
        "doctor",
        "update",
        "install",
        "login",
        "logout",
        "setup-token",
        "plugin",
        "plugins",
    ];
    for tok in parts {
        if forbidden_flags.contains(&tok.as_str())
            || tok.starts_with("--resume=")
            || tok.starts_with("--session-id=")
            || tok.starts_with("--from-pr=")
            || tok.starts_with("--print=")
        {
            return false;
        }
    }
    if let Some(first_arg) = parts.first() {
        if subcommands.contains(&first_arg.as_str()) {
            return false;
        }
    }
    true
}

pub fn bind_claude_hosted_ident(argv: &[String], ident: &str) -> Vec<String> {
    if !should_bind_claude_plan(argv) {
        return argv.to_vec();
    }
    let uuid = new_claude_session_uuid(ident);
    let mut out = Vec::with_capacity(argv.len() + 2);
    out.push(argv[0].clone());
    out.push("--session-id".to_string());
    out.push(uuid);
    out.extend_from_slice(&argv[1..]);
    out
}

pub fn bind_pi_hosted_ident(argv: &[String], ident: &str) -> Vec<String> {
    let Some(first) = argv.first() else {
        return argv.to_vec();
    };
    let exe_name = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if exe_name != "pi" || sanitize_ident(ident).is_none() {
        return argv.to_vec();
    }
    let blocking = [
        "--session",
        "--continue",
        "-c",
        "--resume",
        "-r",
        "--no-session",
        "--session-id",
    ];
    if argv[1..].iter().any(|tok| {
        blocking.contains(&tok.as_str())
            || tok.starts_with("--session=")
            || tok.starts_with("--session-id=")
    }) {
        return argv.to_vec();
    }
    let insert_at = if argv.len() > 1 && matches!(argv[1].as_str(), "--approve" | "-a") {
        2
    } else {
        1
    };
    let mut out = Vec::with_capacity(argv.len() + 2);
    out.extend_from_slice(&argv[..insert_at]);
    out.push("--session-id".to_string());
    out.push(ident.to_string());
    out.extend_from_slice(&argv[insert_at..]);
    out
}

/// Computes hosted session identity bindings `(updated_argv, tmux_env_args)` for
/// creating or resuming a hosted tmux session across runtimes.
const PI_EXTENSION_SOURCE: &str = include_str!("corral-session-identity.ts");
const PI_EXTENSION_VERSION: &str = "1.4.2";
const PI_CLAIM_PROTOCOL: u32 = 1;

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn is_corral_owned_manifest_raw(raw: &str) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    val.get("owner").and_then(|v| v.as_str()) == Some("corral")
        || val.get("managed_by").and_then(|v| v.as_str()) == Some("corral")
}

/// Idempotently installs the bundled `corral-session-identity` Pi extension
/// into `<root>/extensions/corral-session-identity/` (or `$PI_CODING_AGENT_DIR` / `~/.pi/agent`).
/// Refuses to overwrite a non-Corral directory so unrelated user extensions are never clobbered.
pub fn ensure_pi_extension_installed_in(root: Option<&Path>) -> Result<PathBuf> {
    let ext_dir = pi_extension_dir(root);
    let entry_path = ext_dir.join(PI_EXTENSION_ENTRY);
    let manifest_path = ext_dir.join(PI_MANIFEST_NAME);
    let content_sha = sha256_hex(PI_EXTENSION_SOURCE.as_bytes());

    if manifest_path.is_file() {
        let raw_manifest = fs::read_to_string(&manifest_path).unwrap_or_default();
        if !is_corral_owned_manifest_raw(&raw_manifest) {
            bail!(
                "Pi extension directory {} is not owned by Corral (refusing to overwrite)",
                ext_dir.display()
            );
        }
    } else if ext_dir.exists() {
        // Only adopt if directory is empty or holds solely interrupted-install artifacts
        // matching our bundled source.
        let mut unexpected = false;
        if let Ok(entries) = fs::read_dir(&ext_dir) {
            for e in entries.flatten() {
                let fname = e.file_name();
                let name = fname.to_string_lossy();
                if name == PI_EXTENSION_ENTRY {
                    let existing = fs::read(&entry_path).unwrap_or_default();
                    if existing != PI_EXTENSION_SOURCE.as_bytes() {
                        unexpected = true;
                        break;
                    }
                } else if !name.starts_with('.') {
                    unexpected = true;
                    break;
                }
            }
        }
        if unexpected {
            bail!(
                "Pi extension directory {} exists without a Corral manifest (refusing to overwrite)",
                ext_dir.display()
            );
        }
    }

    let expected_manifest = serde_json::to_string_pretty(&PiManifest {
        owner: "corral".to_string(),
        extension_version: PI_EXTENSION_VERSION.to_string(),
        claim_protocol: PI_CLAIM_PROTOCOL,
        sha256: content_sha.clone(),
    })?;

    let already_current = entry_path.is_file()
        && manifest_path.is_file()
        && fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|m| serde_json::from_str::<PiManifest>(&m).ok())
            .is_some_and(|m| {
                m.owner == "corral"
                    && m.claim_protocol == PI_CLAIM_PROTOCOL
                    && m.sha256 == content_sha
                    && m.extension_version == PI_EXTENSION_VERSION
            })
        && fs::read(&entry_path)
            .ok()
            .is_some_and(|src| src == PI_EXTENSION_SOURCE.as_bytes());

    if !already_current {
        fs::create_dir_all(&ext_dir)?;
        atomic_write_private(&entry_path, PI_EXTENSION_SOURCE.as_bytes())?;
        atomic_write_private(&manifest_path, expected_manifest.as_bytes())?;
    }
    Ok(ext_dir)
}

/// Idempotently installs the bundled `corral-session-identity` Pi extension
/// into `~/.pi/agent/extensions/corral-session-identity/` (or `$PI_CODING_AGENT_DIR`).
pub fn ensure_pi_extension_installed() -> Result<PathBuf> {
    ensure_pi_extension_installed_in(None)
}

fn resolve_corral_exe_for_proxy() -> Option<PathBuf> {
    if std::env::var("CORRAL_DISABLE_CODEX_PROXY")
        .ok()
        .is_some_and(|v| v.trim() == "1")
    {
        return None;
    }
    if let Ok(exe) = std::env::current_exe() {
        let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "corral" || name == "corral.exe" {
            return Some(exe);
        }
        if name == "corral-tui" || name == "corral-tui.exe" {
            let sibling_name = if cfg!(windows) {
                "corral.exe"
            } else {
                "corral"
            };
            let sibling = exe.with_file_name(sibling_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    #[cfg(not(test))]
    {
        if let Some(found) = crate::shell_env::which("corral") {
            return Some(found);
        }
    }
    None
}

fn is_interactive_codex_argv(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let bin = Path::new(first)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(first);
    if bin != "codex" && bin != "codex.exe" {
        return false;
    }
    // Skip non-TUI subcommands that do not speak `--remote` app-server WebSocket.
    if let Some(sub) = argv.get(1).map(String::as_str) {
        if matches!(
            sub,
            "exec"
                | "app-server"
                | "login"
                | "logout"
                | "mcp"
                | "mcp-server"
                | "completion"
                | "sandbox"
                | "debug"
                | "apply"
                | "cloud"
                | "features"
                | "help"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
        ) {
            return false;
        }
    }
    true
}

pub fn hosted_identity_bindings(
    runtime: &str,
    argv: &[String],
    cwd: &str,
    ident: &str,
) -> (Vec<String>, Vec<String>) {
    match runtime {
        "claude" => (bind_claude_hosted_ident(argv, ident), Vec::new()),
        "codex" => {
            let env_pairs = codex_claim_env_pairs(ident);
            let wrapped = if is_interactive_codex_argv(argv) {
                if let Some(corral_bin) = resolve_corral_exe_for_proxy() {
                    crate::codex_proxy::wrap_codex_proxy_argv(&corral_bin, argv)
                } else {
                    argv.to_vec()
                }
            } else {
                argv.to_vec()
            };
            (wrapped, env_pairs)
        }
        "opencode" => bind_opencode_hosted_ident_in(&opencode_claims_dir(), argv, cwd, ident),
        "pi" => {
            let _ = ensure_pi_extension_installed();
            let instance_id = if sanitize_ident(ident).is_some() {
                ident.to_string()
            } else {
                new_pi_instance_id()
            };
            (
                bind_pi_hosted_ident(argv, &instance_id),
                pi_instance_env_pairs(&instance_id, None),
            )
        }
        _ => (argv.to_vec(), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("corral-identity-{tag}-{nanos}"))
    }

    #[test]
    fn codex_claim_roundtrip_and_uuid_validation() {
        let dir = temp_dir("codex");
        let path = dir.join("abcd1234.json");
        let claim = CodexClaim {
            thread_id: "01a1ca1b-38d4-7303-96a3-09fca336f68d".into(),
            rollout_path: "/tmp/rollout.jsonl".into(),
            pid: 12345,
        };
        write_codex_claim_to(&path, &claim).unwrap();
        let loaded = read_codex_claim_from(&path).unwrap();
        assert_eq!(loaded, claim);

        let bad = CodexClaim {
            thread_id: "not-a-uuid".into(),
            rollout_path: String::new(),
            pid: 1,
        };
        assert!(write_codex_claim_to(&path, &bad).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_bind_inserts_session_before_prompt_and_reuses_fresh_claim() {
        let dir = temp_dir("opencode");
        let argv = vec![
            "opencode".to_string(),
            "--auto".to_string(),
            "--prompt".to_string(),
            "please inspect -s ses_other123456".to_string(),
        ];
        assert!(should_bind_opencode_plan(&argv));

        let (bound1, env1) = bind_opencode_hosted_ident_in(&dir, &argv, "/tmp/proj", "deadbeef");
        assert_eq!(bound1[0], "opencode");
        assert_eq!(bound1[1], "--auto");
        assert_eq!(bound1[2], "-s");
        assert!(is_full_opencode_session_id(&bound1[3]));
        assert_eq!(bound1[4], "--prompt");
        assert_eq!(env1.len(), 2);
        assert!(env1[1].starts_with("CORRAL_OPENCODE_SESSION_ID=ses_deadbeef"));

        // Second bind with same ident reuses the fresh claim
        let (bound2, _) = bind_opencode_hosted_ident_in(&dir, &argv, "/tmp/proj", "deadbeef");
        assert_eq!(bound2[3], bound1[3]);

        // Subcommands and already-bound argv are not rewritten
        let sub_argv = vec!["opencode".into(), "run".into(), "hello".into()];
        assert!(!should_bind_opencode_plan(&sub_argv));
        let resumed_argv = vec!["opencode".into(), "-s".into(), "ses_1234567890ab".into()];
        assert!(!should_bind_opencode_plan(&resumed_argv));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn claude_bind_injects_prefixed_uuidv4_only_for_fresh_interactive_launch() {
        let fresh = vec![
            "claude".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ];
        let (bound, env) = hosted_identity_bindings("claude", &fresh, "/tmp", "ab12cd34");
        assert!(env.is_empty());
        assert_eq!(bound[0], "claude");
        assert_eq!(bound[1], "--session-id");
        assert!(is_uuid_like(&bound[2]));
        assert!(bound[2].starts_with("ab12cd34-"));
        assert_eq!(bound[3], "--dangerously-skip-permissions");

        let resumed = vec!["claude".into(), "--resume".into(), "existing".into()];
        assert_eq!(bind_claude_hosted_ident(&resumed, "ab12cd34"), resumed);

        let print_mode = vec!["claude".into(), "-p".into(), "hello".into()];
        assert_eq!(
            bind_claude_hosted_ident(&print_mode, "ab12cd34"),
            print_mode
        );
    }

    #[test]
    fn pi_extension_verify_and_env_pairs() {
        let root = temp_dir("pi");
        let ext_dir = pi_extension_dir(Some(&root));
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join(PI_EXTENSION_ENTRY), "// extension").unwrap();
        fs::write(
            ext_dir.join(PI_MANIFEST_NAME),
            r#"{"owner":"corral","extensionVersion":"1.4.2","claimProtocol":1,"sha256":"abc"}"#,
        )
        .unwrap();

        let manifest = verify_pi_extension_installed(Some(&root)).unwrap();
        assert_eq!(manifest.owner, "corral");
        assert_eq!(manifest.extension_version, "1.4.2");

        // Auto-install into a fresh root produces a manifest accepted by verify_pi_extension_installed
        let auto_root = temp_dir("pi-auto");
        let installed_dir = ensure_pi_extension_installed_in(Some(&auto_root)).unwrap();
        let verified = verify_pi_extension_installed(Some(&auto_root)).unwrap();
        assert_eq!(verified.owner, "corral");
        assert_eq!(verified.claim_protocol, 1);
        assert_eq!(verified.extension_version, PI_EXTENSION_VERSION);
        assert!(installed_dir.join(PI_EXTENSION_ENTRY).is_file());
        // Second call is idempotent
        ensure_pi_extension_installed_in(Some(&auto_root)).unwrap();

        // Non-Corral existing extension directory must NOT be overwritten
        let foreign_root = temp_dir("pi-foreign");
        let foreign_dir = pi_extension_dir(Some(&foreign_root));
        fs::create_dir_all(&foreign_dir).unwrap();
        fs::write(foreign_dir.join("index.ts"), "// user custom").unwrap();
        assert!(ensure_pi_extension_installed_in(Some(&foreign_root)).is_err());

        let _ = fs::remove_dir_all(auto_root);
        let _ = fs::remove_dir_all(foreign_root);

        let pairs = pi_instance_env_pairs("inst-1", Some(&root));
        assert!(pairs.iter().any(|p| p == "CORRAL_PI_INSTANCE_ID=inst-1"));
        assert!(pairs.iter().any(|p| p == "PI_CODING_AGENT_SESSION_DIR="));

        let fresh_pi = vec!["pi".to_string(), "--approve".to_string()];
        assert_eq!(
            bind_pi_hosted_ident(&fresh_pi, "deadbeef"),
            vec!["pi", "--approve", "--session-id", "deadbeef"]
        );
        let resumed_pi = vec![
            "pi".to_string(),
            "--approve".to_string(),
            "--session".to_string(),
            "/tmp/s.jsonl".to_string(),
        ];
        assert_eq!(bind_pi_hosted_ident(&resumed_pi, "deadbeef"), resumed_pi);

        let _ = fs::remove_dir_all(root);
    }
}
