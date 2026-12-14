//! Persistent host remote state (`remote.json`, `identity.key`, `host.key`,
//! `pairing.json`) stored with `0o600` atomic writes, 100% compatible with
//! `~/.local/state/corral/remote` written by Python Corral.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::crypto::{
    codes_equal, generate_host_key_bytes, generate_private_key_bytes, public_key_bytes,
    routing_id_from_x25519,
};

pub fn remote_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CORRAL_STATE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("remote");
        }
    }
    if let Ok(dir) = std::env::var("CORRAL_CACHE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("remote");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("corral").join("remote");
        }
    }
    corral_core::paths::home_dir()
        .join(".local")
        .join("state")
        .join("corral")
        .join("remote")
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed creating dir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut rand_bytes = [0u8; 6];
    let _ = getrandom::getrandom(&mut rand_bytes);
    let rand_hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = path.with_extension(format!("tmp-{}-{rand_hex}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("failed opening temp {}", tmp.display()))?;
        f.write_all(data)?;
        let _ = f.sync_all();
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, data)?;
    }
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("failed committing {}", path.display())
    })?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pq_public_key: String,
    #[serde(default)]
    pub paired_at: f64,
    #[serde(default)]
    pub last_seen_at: f64,
    #[serde(default)]
    pub push_token: String,
    #[serde(default)]
    pub push_env: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub push_gateway_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub push_grant: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub push_bundle_id: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default = "default_access")]
    pub access: String,
    #[serde(default = "default_true")]
    pub notify_completed: bool,
    #[serde(default = "default_true")]
    pub notify_aborted: bool,
    #[serde(default)]
    pub notify_transient: bool,
    #[serde(default)]
    pub notify_quota_recovered: bool,
}

fn default_access() -> String {
    "full".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteState {
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub host_name: String,
    #[serde(default)]
    pub relay_url: String,
    #[serde(default)]
    pub relay_enabled: bool,
    #[serde(default = "default_true")]
    pub local_enabled: bool,
    #[serde(default)]
    pub local_port: u16,
    #[serde(default = "default_true")]
    pub p2p_enabled: bool,
    #[serde(default)]
    pub p2p_relay_url: String,
    #[serde(default)]
    pub wanted: bool,
    #[serde(default)]
    pub cwd_whitelist: Vec<String>,
    #[serde(default)]
    pub devices: Vec<PairedDevice>,
}

impl Default for RemoteState {
    fn default() -> Self {
        Self {
            host_id: String::new(),
            host_name: String::new(),
            relay_url: String::new(),
            relay_enabled: false,
            local_enabled: true,
            local_port: 0,
            p2p_enabled: true,
            p2p_relay_url: String::new(),
            wanted: false,
            cwd_whitelist: Vec::new(),
            devices: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PairingWindow {
    code: String,
    expires_at: f64,
    #[serde(default = "default_access")]
    mode: String,
}

pub fn load_state_from(dir: &Path) -> RemoteState {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct RemoteSig {
        mtime_ns: u128,
        len: u64,
        ino: u64,
    }

    static STATE_CACHE: OnceLock<Mutex<HashMap<PathBuf, (RemoteSig, RemoteState)>>> =
        OnceLock::new();

    let path = dir.join("remote.json");
    let sig = fs::metadata(&path).ok().map(|m| {
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            m.ino()
        };
        #[cfg(not(unix))]
        let ino = 0;
        RemoteSig {
            mtime_ns,
            len: m.len(),
            ino,
        }
    });

    if let Some(s) = sig {
        let cache = STATE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some((cached_sig, state)) = guard.get(&path) {
                if *cached_sig == s {
                    return state.clone();
                }
            }
        }
    }

    let parsed = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<RemoteState>(&raw).ok())
        .unwrap_or_default();

    if let Some(s) = sig {
        let cache = STATE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 16 && !guard.contains_key(&path) {
                guard.clear();
            }
            guard.insert(path, (s, parsed.clone()));
        }
    }
    parsed
}

pub fn save_state_to(dir: &Path, state: &RemoteState) -> Result<()> {
    let payload = serde_json::to_vec_pretty(state)?;
    atomic_write_bytes(&dir.join("remote.json"), &payload)
}

fn decode_hex_32(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&raw[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Decodes a 32-byte X25519 public key from either 64-char hex or base64 (URL-safe or standard).
pub fn decode_pubkey_32(raw: &str) -> Option<[u8; 32]> {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
    use base64::Engine;

    let trimmed = raw.trim();
    if let Some(key) = decode_hex_32(trimmed) {
        return Some(key);
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| URL_SAFE.decode(trimmed))
        .or_else(|_| STANDARD.decode(trimmed))
        .ok()?;
    if decoded.len() != 32 {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&decoded);
    Some(key)
}

/// Decode all valid 32-byte X25519 public keys (64-char hex or base64) from
/// paired devices into an allowlist.
pub fn paired_device_public_keys(state: &RemoteState) -> std::collections::HashSet<[u8; 32]> {
    let mut keys = std::collections::HashSet::new();
    for dev in &state.devices {
        if let Some(key) = decode_pubkey_32(&dev.public_key) {
            keys.insert(key);
        }
    }
    keys
}

pub fn load_or_create_identity_in(dir: &Path) -> Result<[u8; 32]> {
    let path = dir.join("identity.key");
    if let Ok(raw) = fs::read(&path) {
        if raw.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&raw);
            return Ok(key);
        }
    }
    let key = generate_private_key_bytes()?;
    atomic_write_bytes(&path, &key)?;
    Ok(key)
}

pub fn load_or_create_host_key_in(dir: &Path) -> Result<[u8; 32]> {
    let path = dir.join("host.key");
    if let Ok(raw) = fs::read(&path) {
        if raw.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&raw);
            return Ok(key);
        }
    }
    let key = generate_host_key_bytes()?;
    atomic_write_bytes(&path, &key)?;
    Ok(key)
}

pub fn load_or_create_mldsa65_seed_in(dir: &Path) -> Result<[u8; 32]> {
    let path = dir.join("mldsa65.key");
    if let Ok(raw) = fs::read(&path) {
        if raw.len() == 32 {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&raw);
            return Ok(seed);
        }
    }
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed)
        .map_err(|e| anyhow::anyhow!("CSPRNG failed generating ML-DSA-65 seed: {e}"))?;
    atomic_write_bytes(&path, &seed)?;
    Ok(seed)
}

/// Loads or creates the persistent 32-byte Ed25519 secret key (`p2p.key`, 0600)
/// used as the host's `iroh::EndpointId`. Kept separate from `host.key` so
/// relay registration key rotation never invalidates paired P2P identities.
pub fn load_or_create_p2p_key_in(dir: &Path) -> Result<[u8; 32]> {
    let path = dir.join("p2p.key");
    if let Ok(raw) = fs::read(&path) {
        if raw.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&raw);
            return Ok(key);
        }
    }
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key)
        .map_err(|e| anyhow::anyhow!("CSPRNG failed generating P2P Ed25519 key: {e}"))?;
    atomic_write_bytes(&path, &key)?;
    Ok(key)
}

/// Returns the host's `iroh` `EndpointId` (64 lowercase hex) if `p2p.key` exists
/// or can be created in `dir`.
pub fn p2p_endpoint_id_in(dir: &Path) -> Option<String> {
    let key = load_or_create_p2p_key_in(dir).ok()?;
    Some(crate::p2p::endpoint_id_from_secret(&key))
}

/// Read-only lookup of the host's `iroh` `EndpointId` without creating `p2p.key`.
pub fn read_p2p_endpoint_id_in(dir: &Path) -> Option<String> {
    let raw = fs::read(dir.join("p2p.key")).ok()?;
    if raw.len() != 32 {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&raw);
    Some(crate::p2p::endpoint_id_from_secret(&key))
}

/// Resolves the effective P2P relay override spec: explicit `state.p2p_relay_url`
/// wins over `CORRAL_P2P_RELAY_URL` environment variable; empty means upstream n0 default.
pub fn effective_p2p_relay_url(state: &RemoteState) -> String {
    let configured = state.p2p_relay_url.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    std::env::var("CORRAL_P2P_RELAY_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

pub fn resolve_pinned_device_pq_pubkey(
    dir: &Path,
    device_pubkey: &[u8; 32],
    static_pinned: &std::collections::HashMap<[u8; 32], Vec<u8>>,
) -> Option<Vec<u8>> {
    if let Some(pk) = static_pinned.get(device_pubkey) {
        return Some(pk.clone());
    }
    let state = load_state_from(dir);
    let dev = find_device_by_pubkey_bytes(&state, device_pubkey)?;
    if dev.pq_public_key.trim().is_empty() {
        return None;
    }
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(dev.pq_public_key.trim())
        .ok()
}

pub fn ensure_initialized_state(dir: &Path) -> Result<(RemoteState, [u8; 32], [u8; 32])> {
    let identity = load_or_create_identity_in(dir)?;
    let host_key = load_or_create_host_key_in(dir)?;
    let derived_id = routing_id_from_x25519(&public_key_bytes(&identity));
    let mut state = load_state_from(dir);
    let mut changed = false;
    if state.host_id != derived_id {
        state.host_id = derived_id;
        changed = true;
    }
    if state.host_name.trim().is_empty() {
        state.host_name = "corral-host".to_string();
        changed = true;
    }
    if changed {
        save_state_to(dir, &state)?;
    }
    Ok((state, identity, host_key))
}

pub fn write_pairing_in(dir: &Path, code: &str, ttl_secs: f64, mode: &str) -> Result<()> {
    let norm_mode = if mode == "readonly" {
        "readonly"
    } else {
        "full"
    };
    let win = PairingWindow {
        code: code.to_string(),
        expires_at: now_unix_f64() + ttl_secs,
        mode: norm_mode.to_string(),
    };
    let bytes = serde_json::to_vec(&win)?;
    atomic_write_bytes(&dir.join("pairing.json"), &bytes)
}

/// Consumes a one-time pairing code. Returns `Ok(mode)` on match, or `Err("expired"|"wrong")`.
pub fn consume_pairing_in(
    dir: &Path,
    submitted: &str,
) -> std::result::Result<String, &'static str> {
    let path = dir.join("pairing.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Err("expired");
    };
    let Ok(win) = serde_json::from_str::<PairingWindow>(&raw) else {
        let _ = fs::remove_file(&path);
        return Err("expired");
    };
    if win.code.is_empty() || win.expires_at <= now_unix_f64() {
        let _ = fs::remove_file(&path);
        return Err("expired");
    }
    if !codes_equal(submitted, &win.code) {
        return Err("wrong");
    }
    let _ = fs::remove_file(&path);
    Ok(if win.mode == "readonly" {
        "readonly".to_string()
    } else {
        "full".to_string()
    })
}

pub fn add_device_in(dir: &Path, device: PairedDevice) -> Result<RemoteState> {
    let mut state = load_state_from(dir);
    let target_bytes = decode_pubkey_32(&device.public_key);
    state.devices.retain(|d| {
        if d.public_key == device.public_key {
            return false;
        }
        if let (Some(tb), Some(db)) = (target_bytes, decode_pubkey_32(&d.public_key)) {
            return tb != db;
        }
        true
    });
    state.devices.push(device);
    save_state_to(dir, &state)?;
    Ok(state)
}

pub fn find_device_by_pubkey<'a>(
    state: &'a RemoteState,
    public_key_hex: &str,
) -> Option<&'a PairedDevice> {
    if let Some(target) = decode_pubkey_32(public_key_hex) {
        if let Some(dev) = find_device_by_pubkey_bytes(state, &target) {
            return Some(dev);
        }
    }
    state
        .devices
        .iter()
        .find(|d| d.public_key.eq_ignore_ascii_case(public_key_hex))
}

/// Finds a paired device matching the raw 32-byte X25519 public key regardless
/// of whether `remote.json` stores the key in hex or base64 format.
pub fn find_device_by_pubkey_bytes<'a>(
    state: &'a RemoteState,
    pubkey: &[u8; 32],
) -> Option<&'a PairedDevice> {
    state
        .devices
        .iter()
        .find(|d| decode_pubkey_32(&d.public_key).as_ref() == Some(pubkey))
}

pub fn find_device_by_id<'a>(state: &'a RemoteState, device_id: &str) -> Option<&'a PairedDevice> {
    let wanted = device_id.trim();
    if wanted.is_empty() {
        return None;
    }
    state.devices.iter().find(|d| d.id == wanted)
}

/// Removes a paired device by ID from `remote.json`. Returns `Ok(Some(removed))` if found.
pub fn remove_device_in(dir: &Path, device_id: &str) -> Result<Option<PairedDevice>> {
    let mut state = load_state_from(dir);
    let wanted = device_id.trim();
    let Some(pos) = state.devices.iter().position(|d| d.id == wanted) else {
        return Ok(None);
    };
    let removed = state.devices.remove(pos);
    save_state_to(dir, &state)?;
    Ok(Some(removed))
}

/// Reads an active (non-expired) pairing window from `pairing.json` without consuming it.
/// Returns `(code, expires_at, mode)`.
pub fn read_pairing_window_in(dir: &Path) -> Option<(String, f64, String)> {
    let path = dir.join("pairing.json");
    let raw = fs::read_to_string(&path).ok()?;
    let win = serde_json::from_str::<PairingWindow>(&raw).ok()?;
    if win.code.is_empty() || win.expires_at <= now_unix_f64() {
        return None;
    }
    let mode = if win.mode == "readonly" {
        "readonly".to_string()
    } else {
        "full".to_string()
    };
    Some((win.code, win.expires_at, mode))
}

pub fn has_open_pairing_window(dir: &Path) -> bool {
    read_pairing_window_in(dir).is_some()
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// Builds the Apple-compatible `corral://pair?v=2&n=...&k=...&c=...[&r=...][&l=...][&p=...][&pr=...]` URL.
pub fn build_pairing_url(
    state: &RemoteState,
    code: &str,
    public_key: &[u8; 32],
    local_port: u16,
    local_hints: &[String],
) -> String {
    build_pairing_url_with_p2p(state, code, public_key, local_port, local_hints, None, None)
}

/// Builds the Apple-compatible v2 pairing URL with optional `iroh` P2P endpoint ID (`p=`)
/// and home relay hint (`pr=`). Legacy v2 parsers ignore unknown parameters.
pub fn build_pairing_url_with_p2p(
    state: &RemoteState,
    code: &str,
    public_key: &[u8; 32],
    local_port: u16,
    local_hints: &[String],
    p2p_endpoint_id: Option<&str>,
    p2p_relay_hint: Option<&str>,
) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let mut pairs: Vec<(&str, String)> = vec![
        ("v", "2".to_string()),
        ("n", state.host_name.clone()),
        ("k", URL_SAFE_NO_PAD.encode(public_key)),
        ("c", code.to_string()),
    ];
    if state.relay_enabled && !state.relay_url.trim().is_empty() {
        pairs.push(("r", state.relay_url.trim().to_string()));
    }
    if state.local_enabled && local_port > 0 && !local_hints.is_empty() {
        pairs.push(("l", local_hints.join(",")));
    }
    if state.p2p_enabled {
        if let Some(ep) = p2p_endpoint_id.map(str::trim).filter(|s| !s.is_empty()) {
            pairs.push(("p", ep.to_string()));
            if let Some(pr) = p2p_relay_hint.map(str::trim).filter(|s| !s.is_empty()) {
                pairs.push(("pr", pr.to_string()));
            }
        }
    }
    let query = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={}", percent_encode_query(&v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("corral://pair?{query}")
}

/// Rotates the Ed25519 relay registration key (`host.key`), preserving the
/// previous key in `host.key.prev` (0600) so the relay can verify ownership continuity.
pub fn rotate_host_key_in(dir: &Path) -> Result<[u8; 32]> {
    let current_path = dir.join("host.key");
    if let Ok(prev) = fs::read(&current_path) {
        if prev.len() == 32 {
            atomic_write_bytes(&dir.join("host.key.prev"), &prev)?;
        }
    }
    let next = generate_host_key_bytes()?;
    atomic_write_bytes(&current_path, &next)?;
    Ok(next)
}

#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: `kill(pid, 0)` only checks process existence/permission without sending a signal.
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM => alive
}

#[cfg(not(unix))]
pub fn is_pid_alive(_pid: u32) -> bool {
    false
}

/// Reads `remote.pid` and returns `Some(pid)` only when the process is still alive.
pub fn read_live_pid_in(dir: &Path) -> Option<u32> {
    let raw = fs::read_to_string(dir.join("remote.pid")).ok()?;
    let pid: u32 = raw.trim().parse().ok()?;
    if is_pid_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

pub fn sanitize_display_name(raw: &str, max_len: usize, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = collapsed.chars().take(max_len).collect();
    let trimmed = clipped.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn default_host_name() -> String {
    if let Ok(out) = std::process::Command::new("hostname").arg("-s").output() {
        if out.status.success() {
            let name = String::from_utf8_lossy(&out.stdout);
            let sanitized = sanitize_display_name(&name, 80, "");
            if !sanitized.is_empty() {
                return sanitized;
            }
        }
    }
    "corral-host".to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceAccessState {
    Paired { readonly: bool },
    PairingAllowed,
    Rejected,
}

/// Evaluates whether a device X25519 static public key is authorized on this host.
/// When `remote.json` in `dir` matches the running host identity, disk state is
/// authoritative so pairing and `unpair` take effect live without restarting.
/// Otherwise (e.g., ephemeral-key unit tests), falls back to `static_allowed_keys`.
pub fn resolve_live_device_access(
    dir: &Path,
    host_private: &[u8; 32],
    device_pubkey: &[u8; 32],
    static_allowed_keys: &std::collections::HashSet<[u8; 32]>,
    allow_pairing_window: bool,
) -> DeviceAccessState {
    let expected_host_id = routing_id_from_x25519(&public_key_bytes(host_private));
    let state = load_state_from(dir);
    if !state.host_id.is_empty() && state.host_id == expected_host_id {
        if let Some(dev) = find_device_by_pubkey_bytes(&state, device_pubkey) {
            return DeviceAccessState::Paired {
                readonly: dev.access == "readonly",
            };
        }
        if allow_pairing_window && has_open_pairing_window(dir) {
            return DeviceAccessState::PairingAllowed;
        }
        return DeviceAccessState::Rejected;
    }
    if static_allowed_keys.contains(device_pubkey) {
        DeviceAccessState::Paired { readonly: false }
    } else {
        DeviceAccessState::Rejected
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowProjectOutcome {
    pub host_id: String,
    pub path: String,
    pub changed: bool,
    pub dry_run: bool,
}

#[derive(Debug)]
pub enum AllowProjectError {
    HostMismatch,
    InvalidDirectory,
    Io(anyhow::Error),
}

/// Resolves an explicit local directory choice without creating anything.
/// Requires an existing, readable, and traversable directory.
pub fn resolve_accessible_directory(raw: &str) -> std::result::Result<PathBuf, AllowProjectError> {
    if raw.trim().is_empty() {
        return Err(AllowProjectError::InvalidDirectory);
    }
    let expanded = if raw == "~" {
        corral_core::paths::home_dir()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        corral_core::paths::home_dir().join(rest)
    } else {
        PathBuf::from(raw)
    };
    let resolved = fs::canonicalize(&expanded).map_err(|_| AllowProjectError::InvalidDirectory)?;
    let is_dir = fs::metadata(&resolved).map(|m| m.is_dir()).unwrap_or(false);
    if !is_dir {
        return Err(AllowProjectError::InvalidDirectory);
    }
    // Check both read (R_OK) and search/traverse (X_OK) permissions on the directory.
    if fs::read_dir(&resolved).is_err() || fs::metadata(resolved.join(".")).is_err() {
        return Err(AllowProjectError::InvalidDirectory);
    }
    Ok(resolved)
}

/// Locally grants an explicitly chosen desktop directory into `cwd_whitelist`.
/// Reads existing state without generating identity/config; mismatches and
/// invalid directories never write to disk.
pub fn allow_project_in(
    dir: &Path,
    raw_path: &str,
    expected_host_id: &str,
    dry_run: bool,
) -> std::result::Result<AllowProjectOutcome, AllowProjectError> {
    let mut state = load_state_from(dir);
    let expected = expected_host_id.trim();
    if state.host_id.is_empty() || expected.is_empty() || state.host_id != expected {
        return Err(AllowProjectError::HostMismatch);
    }
    let resolved = resolve_accessible_directory(raw_path)?;
    let path_str = resolved.to_string_lossy().into_owned();
    let already_allowed = state.cwd_whitelist.iter().any(|entry| entry == &path_str);
    let changed = !already_allowed && !dry_run;
    if changed {
        state.cwd_whitelist.push(path_str.clone());
        save_state_to(dir, &state).map_err(AllowProjectError::Io)?;
    }
    Ok(AllowProjectOutcome {
        host_id: state.host_id,
        path: path_str,
        changed,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_state_keys_and_one_time_pairing_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-remote-cfg-{nanos}"));

        let (state, id_key, host_key) = ensure_initialized_state(&dir).unwrap();
        assert_eq!(state.host_id.len(), 26);
        assert_eq!(load_or_create_identity_in(&dir).unwrap(), id_key);
        assert_eq!(load_or_create_host_key_in(&dir).unwrap(), host_key);

        write_pairing_in(&dir, "ABCD-2345", 120.0, "readonly").unwrap();
        assert_eq!(consume_pairing_in(&dir, "WRONG"), Err("wrong"));
        assert_eq!(
            consume_pairing_in(&dir, "abcd 2345"),
            Ok("readonly".to_string())
        );
        // One-time code is consumed
        assert_eq!(consume_pairing_in(&dir, "abcd 2345"), Err("expired"));

        let dev = PairedDevice {
            id: "dev-1".into(),
            name: "iPhone".into(),
            public_key: "aa".repeat(32),
            pq_public_key: String::new(),
            paired_at: 100.0,
            last_seen_at: 100.0,
            push_token: String::new(),
            push_env: String::new(),
            push_gateway_url: String::new(),
            push_grant: String::new(),
            push_bundle_id: String::new(),
            platform: "ios".into(),
            access: "readonly".into(),
            notify_completed: true,
            notify_aborted: true,
            notify_transient: false,
            notify_quota_recovered: false,
        };
        let updated = add_device_in(&dir, dev).unwrap();
        assert!(find_device_by_pubkey(&updated, &"AA".repeat(32)).is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn allow_project_validates_host_directory_dry_run_and_idempotency() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-allow-proj-{nanos}"));
        let state_dir = root.join("state");
        let project_dir = root.join("AlphaForge");
        let regular_file = root.join("not-a-dir.txt");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(&regular_file, b"hello").unwrap();
        let canonical_project = fs::canonicalize(&project_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        // Uninitialized state dir: host mismatch must NOT create state files.
        assert!(matches!(
            allow_project_in(&state_dir, &canonical_project, "h1", false),
            Err(AllowProjectError::HostMismatch)
        ));
        assert!(!state_dir.exists());

        // Seed state with host_id = "h1".
        let seeded = RemoteState {
            host_id: "h1".into(),
            host_name: "dev".into(),
            ..Default::default()
        };
        save_state_to(&state_dir, &seeded).unwrap();

        // Host mismatch writes nothing.
        assert!(matches!(
            allow_project_in(&state_dir, &canonical_project, "other", false),
            Err(AllowProjectError::HostMismatch)
        ));
        assert!(load_state_from(&state_dir).cwd_whitelist.is_empty());

        // Missing path and regular file both fail without writing.
        assert!(matches!(
            allow_project_in(
                &state_dir,
                root.join("missing").to_str().unwrap(),
                "h1",
                false
            ),
            Err(AllowProjectError::InvalidDirectory)
        ));
        assert!(matches!(
            allow_project_in(&state_dir, regular_file.to_str().unwrap(), "h1", false),
            Err(AllowProjectError::InvalidDirectory)
        ));
        assert!(load_state_from(&state_dir).cwd_whitelist.is_empty());

        // Dry-run validates and returns shape without persisting.
        let rehearsal = allow_project_in(&state_dir, &canonical_project, "h1", true).unwrap();
        assert_eq!(
            rehearsal,
            AllowProjectOutcome {
                host_id: "h1".into(),
                path: canonical_project.clone(),
                changed: false,
                dry_run: true,
            }
        );
        assert!(load_state_from(&state_dir).cwd_whitelist.is_empty());

        // Real grant persists idempotently.
        let granted = allow_project_in(&state_dir, &canonical_project, "h1", false).unwrap();
        assert_eq!(
            granted,
            AllowProjectOutcome {
                host_id: "h1".into(),
                path: canonical_project.clone(),
                changed: true,
                dry_run: false,
            }
        );
        assert_eq!(
            load_state_from(&state_dir).cwd_whitelist,
            vec![canonical_project.clone()]
        );

        let repeated = allow_project_in(&state_dir, &canonical_project, "h1", false).unwrap();
        assert_eq!(
            repeated,
            AllowProjectOutcome {
                host_id: "h1".into(),
                path: canonical_project.clone(),
                changed: false,
                dry_run: false,
            }
        );
        assert_eq!(
            load_state_from(&state_dir).cwd_whitelist,
            vec![canonical_project]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pubkey_matching_live_access_pairing_url_and_rotate_key() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-live-access-{nanos}"));
        let (state, id_key, host_key) = ensure_initialized_state(&dir).unwrap();
        let dev_pk = [0x42u8; 32];
        let dev_hex = "42".repeat(32);
        let dev_b64 = URL_SAFE_NO_PAD.encode(dev_pk);
        assert_eq!(decode_pubkey_32(&dev_hex), Some(dev_pk));
        assert_eq!(decode_pubkey_32(&dev_b64), Some(dev_pk));

        let empty_static = std::collections::HashSet::new();
        // Unknown device with no pairing window -> Rejected.
        assert_eq!(
            resolve_live_device_access(&dir, &id_key, &dev_pk, &empty_static, true),
            DeviceAccessState::Rejected
        );

        // Open pairing window allows unknown device for pairing handshake only.
        write_pairing_in(&dir, "TEST-9876", 120.0, "readonly").unwrap();
        assert!(has_open_pairing_window(&dir));
        assert_eq!(
            resolve_live_device_access(&dir, &id_key, &dev_pk, &empty_static, true),
            DeviceAccessState::PairingAllowed
        );
        assert_eq!(
            resolve_live_device_access(&dir, &id_key, &dev_pk, &empty_static, false),
            DeviceAccessState::Rejected
        );

        // Pairing a legacy hex-encoded readonly device resolves live as Paired { readonly: true }.
        let dev = PairedDevice {
            id: "dev-ro".into(),
            name: "iPad RO".into(),
            public_key: dev_hex,
            pq_public_key: String::new(),
            paired_at: 100.0,
            last_seen_at: 100.0,
            push_token: String::new(),
            push_env: String::new(),
            push_gateway_url: String::new(),
            push_grant: String::new(),
            push_bundle_id: String::new(),
            platform: "ios".into(),
            access: "readonly".into(),
            notify_completed: true,
            notify_aborted: true,
            notify_transient: false,
            notify_quota_recovered: false,
        };
        let saved = add_device_in(&dir, dev).unwrap();
        assert!(find_device_by_pubkey_bytes(&saved, &dev_pk).is_some());
        assert_eq!(
            resolve_live_device_access(&dir, &id_key, &dev_pk, &empty_static, false),
            DeviceAccessState::Paired { readonly: true }
        );

        // Live unpair immediately rejects the device.
        let removed = remove_device_in(&dir, "dev-ro").unwrap();
        assert!(removed.is_some());
        assert_eq!(
            resolve_live_device_access(&dir, &id_key, &dev_pk, &empty_static, false),
            DeviceAccessState::Rejected
        );

        // Pairing URL encodes v=2, n, k, c, r, l cleanly.
        let mut url_state = state;
        url_state.host_name = "My Mac".into();
        url_state.relay_enabled = true;
        url_state.relay_url = "wss://relay.example.com".into();
        url_state.local_enabled = true;
        let url = build_pairing_url(
            &url_state,
            "ABCD-2345",
            &public_key_bytes(&id_key),
            8737,
            &["127.0.0.1:8737".into(), "192.168.1.10:8737".into()],
        );
        assert!(url.starts_with("corral://pair?v=2&n=My%20Mac&k="));
        assert!(url.contains("&c=ABCD-2345"));
        assert!(url.contains("&r=wss%3A%2F%2Frelay.example.com"));
        assert!(url.contains("&l=127.0.0.1%3A8737%2C192.168.1.10%3A8737"));

        // Key rotation preserves previous key in host.key.prev and writes a new host.key.
        let next_key = rotate_host_key_in(&dir).unwrap();
        assert_ne!(next_key, host_key);
        assert_eq!(fs::read(dir.join("host.key.prev")).unwrap(), host_key);
        assert_eq!(fs::read(dir.join("host.key")).unwrap(), next_key);

        let _ = fs::remove_dir_all(&dir);
    }
}
