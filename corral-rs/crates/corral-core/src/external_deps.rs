//! Trusted external dependency probing and automatic recovery for official plugins.
//!
//! Implements §6.1 of `PLUGIN_ARCHITECTURE_DESIGN.md`:
//! - `check_dependency`: local-only probe (no network, no writes). Checks user `PATH`,
//!   standard package-manager bin dirs, and Corral's managed dependency directory
//!   (`~/.config/corral/dependencies/<name>/<cmd>`), verifying both minimum version and
//!   required CLI capabilities.
//! - `ensure_dependency` / `ensure_dependency_force`: thread- and process-locked
//!   automatic install/upgrade from the allowlisted official GitHub Release, with
//!   HTTPS host allowlisting, SHA-256 verification, safe in-memory `.tar.gz` extraction,
//!   pre-activation staging probe, and atomic replacement with rollback.

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

const USER_AGENT: &str = "corral-external-dependencies";
const HTTP_TIMEOUT_SECS: u64 = 15;
const ASSET_TIMEOUT_SECS: u64 = 60;
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_ASSET_BYTES: usize = 80 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 16 * 1024;
const MAX_EXTRACTED_BYTES: usize = 128 * 1024 * 1024;
const MAX_ARCHIVE_MEMBERS: usize = 64;
const MAX_ARCHIVE_UNPACKED: usize = 256 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const LOCK_TIMEOUT: Duration = Duration::from_secs(180);
#[cfg(unix)]
const LOCK_POLL: Duration = Duration::from_millis(100);
const BACKOFF_SECS: &[u64] = &[60, 300, 900, 3600, 21600];
const PROBE_CACHE_LIMIT: usize = 64;

const TRUSTED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
];

#[cfg(not(windows))]
const SYSTEM_BIN_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/home/linuxbrew/.linuxbrew/bin",
];

#[derive(Clone, Copy, Debug)]
struct CapabilitySpec {
    subcommand: &'static str,
    required_flags: &'static [&'static str],
}

#[derive(Clone, Copy, Debug)]
struct DependencySpec {
    name: &'static str,
    command: &'static str,
    repo: &'static str,
    min_version: &'static [u64],
    capabilities: &'static [CapabilitySpec],
    probe_env: &'static [(&'static str, &'static str)],
}

const SUBSWAP_SPEC: DependencySpec = DependencySpec {
    name: "subswap",
    command: "subswap",
    repo: "x0c/subswap",
    // 1.15.1 has no `status`; 1.16.0-1.16.4 reject `status --no-metrics`.
    min_version: &[1, 16, 5],
    capabilities: &[CapabilitySpec {
        subcommand: "status",
        required_flags: &["--json", "--no-metrics"],
    }],
    // Prevent `--version`/`--help` probes from starting any background daemon.
    probe_env: &[("SUBSWAP_NO_DAEMON", "1")],
};

fn spec_for(name: &str) -> Option<&'static DependencySpec> {
    match name {
        "subswap" => Some(&SUBSWAP_SPEC),
        _ => None,
    }
}

/// Returns true if `name` is in Corral's allowlist of recoverable external dependencies.
pub fn is_supported_dependency(name: &str) -> bool {
    spec_for(name).is_some()
}

/// Result of checking or repairing an external dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencyCheck {
    pub name: String,
    pub ok: bool,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    pub issue: Option<String>,
    pub repaired: bool,
}

impl DependencyCheck {
    fn ok(name: &str, path: PathBuf, version: Option<String>, repaired: bool) -> Self {
        Self {
            name: name.to_string(),
            ok: true,
            path: Some(path),
            version,
            issue: None,
            repaired,
        }
    }

    fn err(name: &str, issue: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            ok: false,
            path: None,
            version: None,
            issue: Some(issue.into()),
            repaired: false,
        }
    }
}

#[derive(Clone, Debug)]
struct ProbeOutcome {
    ok: bool,
    version: Option<Vec<u64>>,
    version_text: Option<String>,
    issue: Option<String>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct ProbeCacheKey {
    path: PathBuf,
    size: u64,
    mtime_nanos: u128,
    spec: &'static str,
    min_version: Vec<u64>,
}

fn probe_cache() -> &'static Mutex<HashMap<ProbeCacheKey, ProbeOutcome>> {
    static CACHE: OnceLock<Mutex<HashMap<ProbeCacheKey, ProbeOutcome>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn forget_probe(path: &Path) {
    if let Ok(mut guard) = probe_cache().lock() {
        guard.retain(|k, _| k.path != path);
    }
}

fn dep_thread_lock(name: &str) -> &'static Mutex<()> {
    static LOCKS: OnceLock<Mutex<HashMap<String, &'static Mutex<()>>>> = OnceLock::new();
    let map_mutex = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = map.get(name) {
        return lock;
    }
    let leaked: &'static Mutex<()> = Box::leak(Box::new(Mutex::new(())));
    map.insert(name.to_string(), leaked);
    leaked
}

pub fn parse_semver_tuple(text: &str) -> Option<Vec<u64>> {
    for token in
        text.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '(' || c == ')')
    {
        let trimmed = token.trim_start_matches('v');
        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) && trimmed.contains('.') {
            let nums: Vec<u64> = trimmed
                .split('.')
                .map(|part| {
                    part.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                })
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse().ok())
                .collect();
            if nums.len() >= 2 {
                return Some(nums);
            }
        }
    }
    None
}

pub fn meets_minimum_version(found: &[u64], min_req: &[u64]) -> bool {
    let max_len = found.len().max(min_req.len());
    for i in 0..max_len {
        let a = *found.get(i).unwrap_or(&0);
        let b = *min_req.get(i).unwrap_or(&0);
        if a != b {
            return a > b;
        }
    }
    true
}

fn format_version(v: &[u64]) -> String {
    v.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

fn effective_min_version(spec: &DependencySpec, requested_min: Option<&str>) -> Vec<u64> {
    let base = spec.min_version.to_vec();
    match requested_min.and_then(parse_semver_tuple) {
        Some(req) if !meets_minimum_version(&base, &req) => req,
        _ => base,
    }
}

fn dependencies_dir_in(config_root: &Path, name: &str) -> PathBuf {
    config_root.join("dependencies").join(name)
}

/// Returns Corral's managed binary path for a dependency (`~/.config/corral/dependencies/<name>/<cmd>`).
pub fn managed_binary_path(name: &str) -> Option<PathBuf> {
    let spec = spec_for(name)?;
    Some(managed_binary_in(&crate::paths::config_dir(), spec))
}

fn managed_binary_in(config_root: &Path, spec: &DependencySpec) -> PathBuf {
    #[cfg(windows)]
    let file_name = format!("{}.exe", spec.command);
    #[cfg(not(windows))]
    let file_name = spec.command.to_string();
    dependencies_dir_in(config_root, spec.name).join(file_name)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn candidate_paths_in(
    config_root: &Path,
    home: &Path,
    path_env: &str,
    spec: &DependencySpec,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::split_paths(path_env).collect();
    dirs.push(home.join(".local/bin"));
    #[cfg(not(windows))]
    for d in SYSTEM_BIN_DIRS {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(home.join(".cargo/bin"));
    dirs.push(dependencies_dir_in(config_root, spec.name));

    #[cfg(windows)]
    let file_name = format!("{}.exe", spec.command);
    #[cfg(not(windows))]
    let file_name = spec.command.to_string();

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(&file_name);
        if !is_executable_file(&cand) {
            continue;
        }
        let key = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
        if seen.insert(key) {
            out.push(cand);
        }
    }
    out
}

fn run_command_with_timeout(
    exe: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Option<(bool, String)> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PATH", crate::shell_env::resolved_path());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                if let Some(mut s) = child.stdout.take() {
                    let _ = s.read_to_end(&mut stdout);
                }
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_end(&mut stderr);
                }
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr)
                );
                return Some((status.success(), text));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(_) => return None,
        }
    }
}

fn probe_binary(path: &Path, spec: &DependencySpec, min_version: &[u64]) -> ProbeOutcome {
    let cache_key = fs::metadata(path).ok().and_then(|meta| {
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some(ProbeCacheKey {
            path: path.to_path_buf(),
            size: meta.len(),
            mtime_nanos: mtime,
            spec: spec.name,
            min_version: min_version.to_vec(),
        })
    });

    if let Some(ref key) = cache_key {
        if let Ok(guard) = probe_cache().lock() {
            if let Some(cached) = guard.get(key) {
                return cached.clone();
            }
        }
    }

    let outcome = probe_binary_uncached(path, spec, min_version);
    if let Some(key) = cache_key {
        if let Ok(mut guard) = probe_cache().lock() {
            if guard.len() >= PROBE_CACHE_LIMIT {
                guard.clear();
            }
            guard.insert(key, outcome.clone());
        }
    }
    outcome
}

fn probe_binary_uncached(path: &Path, spec: &DependencySpec, min_version: &[u64]) -> ProbeOutcome {
    let Some((_ok, ver_text)) =
        run_command_with_timeout(path, &["--version"], spec.probe_env, PROBE_TIMEOUT)
    else {
        return ProbeOutcome {
            ok: false,
            version: None,
            version_text: None,
            issue: Some(format!("{} (failed running --version)", spec.command)),
        };
    };
    let Some(found) = parse_semver_tuple(&ver_text) else {
        return ProbeOutcome {
            ok: false,
            version: None,
            version_text: None,
            issue: Some(format!("{} (unparseable version output)", spec.command)),
        };
    };
    let found_str = format_version(&found);
    if !meets_minimum_version(&found, min_version) {
        return ProbeOutcome {
            ok: false,
            version: Some(found),
            version_text: Some(found_str.clone()),
            issue: Some(format!(
                "{} ({} < {})",
                spec.command,
                found_str,
                format_version(min_version)
            )),
        };
    }

    for cap in spec.capabilities {
        let Some((cap_ok, help_text)) = run_command_with_timeout(
            path,
            &[cap.subcommand, "--help"],
            spec.probe_env,
            PROBE_TIMEOUT,
        ) else {
            return ProbeOutcome {
                ok: false,
                version: Some(found),
                version_text: Some(found_str),
                issue: Some(format!(
                    "{} (failed probing `{} --help`)",
                    spec.command, cap.subcommand
                )),
            };
        };
        let missing_flags: Vec<&str> = cap
            .required_flags
            .iter()
            .copied()
            .filter(|flag| !help_text.contains(flag))
            .collect();
        if !cap_ok || !missing_flags.is_empty() {
            return ProbeOutcome {
                ok: false,
                version: Some(found),
                version_text: Some(found_str),
                issue: Some(format!(
                    "{} (missing capability: {} {})",
                    spec.command,
                    cap.subcommand,
                    cap.required_flags.join(" ")
                )),
            };
        }
    }

    ProbeOutcome {
        ok: true,
        version: Some(found),
        version_text: Some(found_str),
        issue: None,
    }
}

/// Local-only check for an allowlisted external dependency (no network, no writes).
pub fn check_dependency(name: &str, minimum_version: Option<&str>) -> DependencyCheck {
    let config_root = crate::paths::config_dir();
    let home = crate::paths::home_dir();
    let path_env = crate::shell_env::resolved_path();
    check_dependency_in(&config_root, &home, path_env, name, minimum_version)
}

pub(crate) fn check_dependency_in(
    config_root: &Path,
    home: &Path,
    path_env: &str,
    name: &str,
    minimum_version: Option<&str>,
) -> DependencyCheck {
    let Some(spec) = spec_for(name) else {
        return DependencyCheck::err(name, format!("unsupported external dependency: {name}"));
    };
    let min_ver = effective_min_version(spec, minimum_version);
    let candidates = candidate_paths_in(config_root, home, path_env, spec);
    if candidates.is_empty() {
        return DependencyCheck::err(name, spec.command.to_string());
    }

    let mut best_issue: Option<String> = None;
    for cand in candidates {
        let probe = probe_binary(&cand, spec, &min_ver);
        if probe.ok {
            return DependencyCheck::ok(name, cand, probe.version_text, false);
        }
        if best_issue.is_none() {
            best_issue = probe.issue;
        }
    }
    DependencyCheck::err(
        name,
        best_issue.unwrap_or_else(|| format!("{} (verification failed)", spec.command)),
    )
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RepairState {
    failures: u32,
    last_code: String,
    last_detail: String,
    next_retry_at: u64,
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn repair_state_path(config_root: &Path, name: &str) -> PathBuf {
    dependencies_dir_in(config_root, name).join("repair-state.json")
}

fn read_repair_state(config_root: &Path, name: &str) -> RepairState {
    let p = repair_state_path(config_root, name);
    fs::read_to_string(&p)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn record_repair_failure(config_root: &Path, name: &str, code: &str, detail: &str) {
    let mut state = read_repair_state(config_root, name);
    state.failures = state.failures.saturating_add(1);
    let idx = (state.failures.saturating_sub(1) as usize).min(BACKOFF_SECS.len() - 1);
    state.last_code = code.to_string();
    state.last_detail = detail.to_string();
    state.next_retry_at = now_epoch_secs().saturating_add(BACKOFF_SECS[idx]);
    let p = repair_state_path(config_root, name);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&state) {
        let _ = fs::write(&p, bytes);
    }
}

fn clear_repair_state(config_root: &Path, name: &str) {
    let _ = fs::remove_file(repair_state_path(config_root, name));
}

struct ProcessFileLock {
    #[cfg(unix)]
    file: File,
}

impl ProcessFileLock {
    fn acquire(lock_path: &Path, timeout: Duration) -> Result<Self, String> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("lock_unavailable: cannot create {}: {e}", parent.display())
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| format!("lock_unavailable: cannot open {}: {e}", lock_path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let deadline = Instant::now() + timeout;
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    return Ok(Self { file });
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "repair_locked: another process is repairing (waited {}s)",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(LOCK_POLL);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (file, timeout);
            Ok(Self {})
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessFileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Ensures an allowlisted external dependency is installed and compatible, respecting backoff.
pub fn ensure_dependency(name: &str, minimum_version: Option<&str>) -> DependencyCheck {
    ensure_dependency_inner(name, minimum_version, false)
}

/// Ensures an allowlisted external dependency is installed and compatible, bypassing backoff
/// (used by explicit user-triggered `plugin.doctor(fix: true)` / `corral plugin doctor --fix`).
pub fn ensure_dependency_force(name: &str, minimum_version: Option<&str>) -> DependencyCheck {
    ensure_dependency_inner(name, minimum_version, true)
}

fn ensure_dependency_inner(
    name: &str,
    minimum_version: Option<&str>,
    force: bool,
) -> DependencyCheck {
    let Some(spec) = spec_for(name) else {
        return DependencyCheck::err(name, format!("unsupported external dependency: {name}"));
    };
    let config_root = crate::paths::config_dir();
    let home = crate::paths::home_dir();
    let path_env = crate::shell_env::resolved_path();

    let initial = check_dependency_in(&config_root, &home, path_env, name, minimum_version);
    if initial.ok {
        return initial;
    }

    let _thread_guard = dep_thread_lock(name)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let lock_path = dependencies_dir_in(&config_root, name).join("repair.lock");
    let _proc_lock = match ProcessFileLock::acquire(&lock_path, LOCK_TIMEOUT) {
        Ok(l) => l,
        Err(msg) => return DependencyCheck::err(name, msg),
    };

    // Re-check after acquiring locks: another thread/process may have finished repairing.
    let recheck = check_dependency_in(&config_root, &home, path_env, name, minimum_version);
    if recheck.ok {
        return recheck;
    }

    if !force {
        let state = read_repair_state(&config_root, name);
        let now = now_epoch_secs();
        if state.next_retry_at > now {
            let wait = state.next_retry_at - now;
            return DependencyCheck::err(
                name,
                format!(
                    "repair_backoff: previous attempt failed ({}); next automatic retry in {wait}s",
                    state.last_code
                ),
            );
        }
    }

    let min_ver = effective_min_version(spec, minimum_version);
    match repair_from_github_release(&config_root, &home, path_env, spec, &min_ver) {
        Ok(mut check) => {
            clear_repair_state(&config_root, name);
            check.repaired = true;
            check
        }
        Err((code, detail)) => {
            record_repair_failure(&config_root, name, &code, &detail);
            DependencyCheck::err(name, format!("{code}: {detail}"))
        }
    }
}

fn platform_target_triple(spec: &DependencySpec) -> Result<&'static str, (String, String)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        (os, arch) => Err((
            "unsupported_platform".to_string(),
            format!(
                "{} has no verified prebuilt binary for {os}/{arch}",
                spec.name
            ),
        )),
    }
}

fn require_trusted_url(url: &str, what: &str) -> Result<String, (String, String)> {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err((
            "untrusted_url".to_string(),
            format!("{what} URL must use https: {trimmed}"),
        ));
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !TRUSTED_DOWNLOAD_HOSTS.contains(&host.as_str()) {
        return Err((
            "untrusted_url".to_string(),
            format!("{what} URL host {host:?} is not in trusted GitHub hosts"),
        ));
    }
    Ok(trimmed.to_string())
}

fn curl_download_bytes(
    url: &str,
    max_bytes: usize,
    timeout_secs: u64,
    accept_json: bool,
) -> Result<Vec<u8>, (String, String)> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-time",
        &timeout_secs.to_string(),
        "--max-filesize",
        &max_bytes.to_string(),
        "-A",
        USER_AGENT,
    ]);
    if accept_json {
        cmd.args(["-H", "Accept: application/vnd.github+json"]);
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let out = cmd.output().map_err(|e| {
        (
            "download_failed".to_string(),
            format!("failed to invoke curl for {url}: {e}"),
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err((
            "download_failed".to_string(),
            format!(
                "curl failed for {url}: {}",
                if stderr.is_empty() {
                    format!("exit {}", out.status)
                } else {
                    stderr
                }
            ),
        ));
    }
    if out.stdout.len() > max_bytes {
        return Err((
            "download_failed".to_string(),
            format!("response from {url} exceeded {max_bytes} bytes"),
        ));
    }
    Ok(out.stdout)
}

#[derive(Debug)]
struct ReleaseAsset {
    version: Vec<u64>,
    version_text: String,
    name: String,
    url: String,
    digest: Option<String>,
    checksum_url: Option<String>,
}

fn parse_sha256_hex(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim().strip_prefix("sha256:").unwrap_or(token.trim());
        if cleaned.len() == 64 && cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(cleaned.to_ascii_lowercase());
        }
    }
    None
}

fn select_release_asset(
    spec: &DependencySpec,
    release: &Value,
    target_triple: &str,
) -> Result<ReleaseAsset, (String, String)> {
    if release.get("draft").and_then(Value::as_bool) == Some(true)
        || release.get("prerelease").and_then(Value::as_bool) == Some(true)
    {
        return Err((
            "release_lookup_failed".to_string(),
            format!("latest {} release is a draft or prerelease", spec.repo),
        ));
    }
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let Some(version) = parse_semver_tuple(tag) else {
        return Err((
            "release_lookup_failed".to_string(),
            format!("latest {} release has unparseable tag: {tag:?}", spec.repo),
        ));
    };
    let version_text = format_version(&version);
    let expected_a = format!("{}-{tag}-{target_triple}.tar.gz", spec.command);
    let expected_b = format!("{}-v{version_text}-{target_triple}.tar.gz", spec.command);

    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            (
                "asset_missing".to_string(),
                format!("release {tag} has no assets list"),
            )
        })?;

    let asset = assets
        .iter()
        .find(|item| {
            item.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n == expected_a || n == expected_b)
        })
        .ok_or_else(|| {
            (
                "asset_missing".to_string(),
                format!("release {tag} has no prebuilt artifact for {target_triple} (expected {expected_a})"),
            )
        })?;

    let name = asset
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let url = require_trusted_url(
        asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        &format!("asset {name}"),
    )?;
    let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0) as usize;
    if size == 0 || size > MAX_ASSET_BYTES {
        return Err((
            "asset_missing".to_string(),
            format!("asset {name} has unusable size ({size} bytes)"),
        ));
    }

    let digest = asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(parse_sha256_hex);

    let checksum_url = if digest.is_none() {
        let companion_name = format!("{name}.sha256");
        assets
            .iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(companion_name.as_str()))
            .and_then(|item| item.get("browser_download_url").and_then(Value::as_str))
            .map(|u| require_trusted_url(u, &format!("asset {companion_name}")))
            .transpose()?
    } else {
        None
    };

    Ok(ReleaseAsset {
        version,
        version_text,
        name,
        url,
        digest,
        checksum_url,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn parse_tar_octal(field: &[u8]) -> Result<usize, (String, String)> {
    let s = std::str::from_utf8(field)
        .map_err(|_| {
            (
                "extract_failed".to_string(),
                "invalid tar octal header".to_string(),
            )
        })?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(s, 8).map_err(|_| {
        (
            "extract_failed".to_string(),
            format!("invalid tar size: {s:?}"),
        )
    })
}

fn parse_tar_cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// Safely extracts exactly one regular executable matching `command` from a `.tar.gz` payload.
fn extract_binary_from_targz(command: &str, payload: &[u8]) -> Result<Vec<u8>, (String, String)> {
    let mut decoder = GzDecoder::new(payload);
    let mut tar_bytes = Vec::new();
    decoder
        .by_ref()
        .take((MAX_ARCHIVE_UNPACKED + 1) as u64)
        .read_to_end(&mut tar_bytes)
        .map_err(|e| {
            (
                "extract_failed".to_string(),
                format!("published artifact is not a readable .tar.gz: {e}"),
            )
        })?;
    if tar_bytes.len() > MAX_ARCHIVE_UNPACKED {
        return Err((
            "extract_failed".to_string(),
            "archive expands beyond allowed size limit".to_string(),
        ));
    }

    let mut offset = 0usize;
    let mut members = 0usize;
    let mut unpacked_files = 0usize;
    let mut matched: Option<Vec<u8>> = None;
    let mut next_long_name: Option<String> = None;

    while offset + 512 <= tar_bytes.len() {
        let header = &tar_bytes[offset..offset + 512];
        offset += 512;
        if header.iter().all(|&b| b == 0) {
            break;
        }
        members += 1;
        if members > MAX_ARCHIVE_MEMBERS {
            return Err((
                "extract_failed".to_string(),
                format!("archive has more than {MAX_ARCHIVE_MEMBERS} entries"),
            ));
        }

        let size = parse_tar_octal(&header[124..136])?;
        let typeflag = header[156];
        let raw_name = parse_tar_cstr(&header[0..100]);
        let prefix = parse_tar_cstr(&header[345..500]);
        let name = if let Some(long_name) = next_long_name.take() {
            long_name
        } else if !prefix.is_empty() {
            format!("{prefix}/{raw_name}")
        } else {
            raw_name
        };

        let padded_size = size.div_ceil(512) * 512;
        if offset + padded_size > tar_bytes.len() {
            return Err((
                "extract_failed".to_string(),
                format!("archive entry {name:?} is truncated"),
            ));
        }
        let data = &tar_bytes[offset..offset + size];
        offset += padded_size;

        // GNU LongLink ('L') or PAX extended headers ('x'/'g')
        if typeflag == b'L' {
            next_long_name = Some(parse_tar_cstr(data));
            continue;
        }
        if typeflag == b'x' || typeflag == b'g' {
            continue;
        }

        let p = Path::new(&name);
        if p.is_absolute()
            || p.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err((
                "extract_failed".to_string(),
                format!("archive entry escapes extraction root: {name:?}"),
            ));
        }

        match typeflag {
            b'5' => continue, // directory
            b'0' | 0 => {
                unpacked_files = unpacked_files.saturating_add(size);
                if unpacked_files > MAX_ARCHIVE_UNPACKED {
                    return Err((
                        "extract_failed".to_string(),
                        "archive expands beyond allowed size limit".to_string(),
                    ));
                }
                if p.file_name().and_then(|n| n.to_str()) == Some(command) {
                    if size == 0 || size > MAX_EXTRACTED_BYTES {
                        return Err((
                            "extract_failed".to_string(),
                            format!("archive binary {name:?} has unusable size ({size} bytes)"),
                        ));
                    }
                    if matched.is_some() {
                        return Err((
                            "extract_failed".to_string(),
                            format!("archive contains multiple {command} binaries"),
                        ));
                    }
                    matched = Some(data.to_vec());
                }
            }
            _ => {
                return Err((
                    "extract_failed".to_string(),
                    format!("archive contains unsupported entry type for {name:?}"),
                ));
            }
        }
    }

    matched.ok_or_else(|| {
        (
            "extract_failed".to_string(),
            format!("archive does not contain a {command} binary"),
        )
    })
}

fn is_user_owned_local_bin(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return false;
        }
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(pmeta) = fs::metadata(parent) else {
            return false;
        };
        if !pmeta.is_dir() || pmeta.uid() != uid {
            return false;
        }
        let c_parent = std::ffi::CString::new(parent.to_string_lossy().as_bytes()).ok();
        c_parent.is_some_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn install_target(config_root: &Path, home: &Path, spec: &DependencySpec) -> PathBuf {
    let user_bin = home.join(".local/bin").join(spec.command);
    if is_user_owned_local_bin(&user_bin) {
        user_bin
    } else {
        managed_binary_in(config_root, spec)
    }
}

fn highest_known_version(
    config_root: &Path,
    home: &Path,
    path_env: &str,
    spec: &DependencySpec,
    min_ver: &[u64],
) -> Option<(Vec<u64>, String)> {
    let mut best: Option<(Vec<u64>, String)> = None;
    for cand in candidate_paths_in(config_root, home, path_env, spec) {
        let probe = probe_binary(&cand, spec, min_ver);
        if let (Some(ver), Some(ver_text)) = (probe.version, probe.version_text) {
            let is_newer = best
                .as_ref()
                .is_none_or(|(b, _)| !meets_minimum_version(b, &ver));
            if is_newer {
                best = Some((ver, ver_text));
            }
        }
    }
    best
}

fn activate_binary(
    staged: &Path,
    target: &Path,
    spec: &DependencySpec,
    min_ver: &[u64],
) -> Result<(), (String, String)> {
    let backup = if target.exists() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let b = target.with_file_name(format!(
            ".{}.backup.{}.{}",
            spec.command,
            std::process::id(),
            nonce
        ));
        fs::copy(target, &b).map_err(|e| {
            (
                "install_failed".to_string(),
                format!("cannot back up {}: {e}", target.display()),
            )
        })?;
        Some(b)
    } else {
        None
    };

    if let Err(e) = fs::rename(staged, target) {
        if let Some(ref b) = backup {
            let _ = fs::remove_file(b);
        }
        return Err((
            "install_failed".to_string(),
            format!("cannot activate {}: {e}", target.display()),
        ));
    }

    forget_probe(target);
    let post_probe = probe_binary(target, spec, min_ver);
    if !post_probe.ok {
        if let Some(ref b) = backup {
            let _ = fs::rename(b, target);
            forget_probe(target);
        } else {
            let _ = fs::remove_file(target);
        }
        return Err((
            "verify_failed".to_string(),
            format!(
                "activated {} failed post-activation verification ({}); rolled back",
                target.display(),
                post_probe
                    .issue
                    .unwrap_or_else(|| "unknown error".to_string())
            ),
        ));
    }

    if let Some(b) = backup {
        let _ = fs::remove_file(b);
    }
    Ok(())
}

fn repair_from_github_release(
    config_root: &Path,
    home: &Path,
    path_env: &str,
    spec: &DependencySpec,
    min_ver: &[u64],
) -> Result<DependencyCheck, (String, String)> {
    let target_triple = platform_target_triple(spec)?;
    let release_url = format!("https://api.github.com/repos/{}/releases/latest", spec.repo);
    let meta_bytes =
        curl_download_bytes(&release_url, MAX_METADATA_BYTES, HTTP_TIMEOUT_SECS, true)?;
    let release: Value = serde_json::from_slice(&meta_bytes).map_err(|e| {
        (
            "release_lookup_failed".to_string(),
            format!("invalid GitHub release JSON for {}: {e}", spec.repo),
        )
    })?;
    let asset = select_release_asset(spec, &release, target_triple)?;

    if !meets_minimum_version(&asset.version, min_ver) {
        return Err((
            "source_version_unsupported".to_string(),
            format!(
                "latest official release {} is older than required {}",
                asset.version_text,
                format_version(min_ver)
            ),
        ));
    }

    let existing = highest_known_version(config_root, home, path_env, spec, min_ver);
    if let Some((ref cur_ver, ref cur_text)) = existing {
        if !meets_minimum_version(&asset.version, cur_ver) {
            return Err((
                "downgrade_refused".to_string(),
                format!(
                    "installed {} {cur_text} is newer than latest release {}; refusing to downgrade",
                    spec.name, asset.version_text
                ),
            ));
        }
    }

    let expected_sha = if let Some(d) = asset.digest {
        d
    } else if let Some(ref c_url) = asset.checksum_url {
        let c_bytes = curl_download_bytes(c_url, MAX_CHECKSUM_BYTES, HTTP_TIMEOUT_SECS, false)?;
        let c_text = String::from_utf8_lossy(&c_bytes);
        parse_sha256_hex(&c_text).ok_or_else(|| {
            (
                "checksum_missing".to_string(),
                format!(
                    "official checksum file for {} had no valid sha256",
                    asset.name
                ),
            )
        })?
    } else {
        return Err((
            "checksum_missing".to_string(),
            format!("release asset {} has no official sha256 digest", asset.name),
        ));
    };

    let payload = curl_download_bytes(&asset.url, MAX_ASSET_BYTES, ASSET_TIMEOUT_SECS, false)?;
    let actual_sha = sha256_hex(&payload);
    if actual_sha != expected_sha {
        return Err((
            "checksum_mismatch".to_string(),
            format!(
                "{}: expected sha256 {expected_sha}, got {actual_sha}",
                asset.name
            ),
        ));
    }

    let binary_bytes = extract_binary_from_targz(spec.command, &payload)?;
    let target = install_target(config_root, home, spec);
    let parent = target.parent().ok_or_else(|| {
        (
            "install_failed".to_string(),
            format!("target {} has no parent directory", target.display()),
        )
    })?;
    fs::create_dir_all(parent).map_err(|e| {
        (
            "install_failed".to_string(),
            format!("cannot create {}: {e}", parent.display()),
        )
    })?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage_dir = parent.join(format!(
        ".{}-stage-{}-{}",
        spec.name,
        std::process::id(),
        nonce
    ));
    fs::create_dir_all(&stage_dir).map_err(|e| {
        (
            "install_failed".to_string(),
            format!("cannot create staging dir {}: {e}", stage_dir.display()),
        )
    })?;

    let staged = stage_dir.join(spec.command);
    let stage_result = (|| -> Result<(), (String, String)> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .map_err(|e| {
                (
                    "extract_failed".to_string(),
                    format!("cannot create staged binary {}: {e}", staged.display()),
                )
            })?;
        f.write_all(&binary_bytes)
            .and_then(|_| f.sync_all())
            .map_err(|e| {
                (
                    "extract_failed".to_string(),
                    format!("cannot write staged binary {}: {e}", staged.display()),
                )
            })?;
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).map_err(|e| {
                (
                    "extract_failed".to_string(),
                    format!("cannot chmod staged binary {}: {e}", staged.display()),
                )
            })?;
        }

        let staged_probe = probe_binary(&staged, spec, min_ver);
        if !staged_probe.ok {
            return Err((
                "verify_failed".to_string(),
                format!(
                    "staged {} {} failed verification: {}",
                    spec.name,
                    asset.version_text,
                    staged_probe.issue.unwrap_or_else(|| "unknown".to_string())
                ),
            ));
        }
        if staged_probe.version.as_deref() != Some(asset.version.as_slice()) {
            return Err((
                "verify_failed".to_string(),
                format!(
                    "staged binary reports {}; release advertises {}",
                    staged_probe
                        .version_text
                        .unwrap_or_else(|| "no version".to_string()),
                    asset.version_text
                ),
            ));
        }
        activate_binary(&staged, &target, spec, min_ver)
    })();

    let _ = fs::remove_dir_all(&stage_dir);
    stage_result?;

    let min_str = format_version(min_ver);
    let final_check = check_dependency_in(config_root, home, path_env, spec.name, Some(&min_str));
    if !final_check.ok {
        return Err((
            "verify_failed".to_string(),
            format!(
                "{} did not pass post-activation check: {}",
                target.display(),
                final_check
                    .issue
                    .unwrap_or_else(|| "unknown failure".to_string())
            ),
        ));
    }
    Ok(final_check)
}

/// Builds `CORRAL_DEPENDENCY_<NAME>` / `CORRAL_DEPENDENCY_<NAME>_ERROR` env vars
/// for a plugin's declared external dependencies so plugin entrypoints run the exact
/// verified binary (even when a stale system binary shadows `PATH`).
pub fn dependency_env_vars(
    deps: &[crate::plugins::ExternalDep],
    ensure: bool,
) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for dep in deps {
        if !is_supported_dependency(&dep.name) {
            continue;
        }
        let check = if ensure {
            ensure_dependency(&dep.name, dep.minimum_version.as_deref())
        } else {
            check_dependency(&dep.name, dep.minimum_version.as_deref())
        };
        let key_base = format!(
            "CORRAL_DEPENDENCY_{}",
            dep.name.to_ascii_uppercase().replace('-', "_")
        );
        if check.ok {
            if let Some(p) = check.path {
                vars.push((key_base, p.to_string_lossy().into_owned()));
            }
        } else if let Some(issue) = check.issue {
            vars.push((format!("{key_base}_ERROR"), issue));
        }
    }
    vars
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn make_tar_gz(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(name, typeflag, data) in entries {
            let mut hdr = [0u8; 512];
            let nb = name.as_bytes();
            hdr[..nb.len()].copy_from_slice(nb);
            hdr[100..108].copy_from_slice(b"0000755\0");
            hdr[108..116].copy_from_slice(b"0000000\0");
            hdr[116..124].copy_from_slice(b"0000000\0");
            let size_oct = format!("{:011o}\0", data.len());
            hdr[124..136].copy_from_slice(size_oct.as_bytes());
            hdr[136..148].copy_from_slice(b"00000000000\0");
            hdr[148..156].copy_from_slice(b"        ");
            hdr[156] = typeflag;
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[263..265].copy_from_slice(b"00");
            let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
            let chk_oct = format!("{:06o}\0 ", chksum);
            hdr[148..156].copy_from_slice(chk_oct.as_bytes());
            tar.extend_from_slice(&hdr);
            tar.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar.extend(std::iter::repeat_n(0u8, 512 - rem));
            }
        }
        tar.extend(std::iter::repeat_n(0u8, 1024));
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        enc.finish().unwrap()
    }

    #[cfg(unix)]
    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn extract_targz_accepts_single_binary_and_rejects_traversal_and_symlinks() {
        let good = make_tar_gz(&[("subswap-v1.17.4/subswap", b'0', b"#!/bin/sh\necho ok\n")]);
        let extracted = extract_binary_from_targz("subswap", &good).unwrap();
        assert_eq!(extracted, b"#!/bin/sh\necho ok\n");

        let traversal = make_tar_gz(&[("../subswap", b'0', b"bad")]);
        assert!(extract_binary_from_targz("subswap", &traversal).is_err());

        let symlink = make_tar_gz(&[("subswap", b'2', b"")]);
        assert!(extract_binary_from_targz("subswap", &symlink).is_err());
    }

    #[test]
    fn trusted_url_and_release_asset_selection() {
        assert!(require_trusted_url(
            "https://github.com/x0c/subswap/releases/download/v1.17.4/a.tar.gz",
            "test"
        )
        .is_ok());
        assert!(require_trusted_url("http://github.com/x0c/subswap/a.tar.gz", "test").is_err());
        assert!(require_trusted_url("https://evil.example.com/a.tar.gz", "test").is_err());

        let release = serde_json::json!({
            "tag_name": "v1.17.4",
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": "subswap-v1.17.4-aarch64-apple-darwin.tar.gz",
                "browser_download_url": "https://github.com/x0c/subswap/releases/download/v1.17.4/subswap-v1.17.4-aarch64-apple-darwin.tar.gz",
                "size": 1024,
                "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            }]
        });
        let asset = select_release_asset(&SUBSWAP_SPEC, &release, "aarch64-apple-darwin").unwrap();
        assert_eq!(asset.version, vec![1, 17, 4]);
        assert_eq!(
            asset.digest.as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_dependency_prefers_healthy_managed_binary_over_shadowed_stale_path() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-extdep-shadow-{nonce}"));
        let stale_bin_dir = root.join("stale-path");
        let config_root = root.join("config");
        let home = root.join("home");

        write_exec_script(
            &stale_bin_dir.join("subswap"),
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'subswap 1.13.0'; exit 0; fi\nexit 1\n",
        );

        let before = check_dependency_in(
            &config_root,
            &home,
            stale_bin_dir.to_str().unwrap(),
            "subswap",
            Some("1.16.5"),
        );
        assert!(!before.ok);
        assert!(before
            .issue
            .as_deref()
            .unwrap_or("")
            .contains("1.13.0 < 1.16.5"));

        // Install a compatible binary into Corral's managed dependency dir while the stale
        // binary remains first on PATH (simulating an unmodifiable Homebrew/system install).
        let managed = managed_binary_in(&config_root, &SUBSWAP_SPEC);
        write_exec_script(
            &managed,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'subswap 1.17.4'; exit 0; fi\nif [ \"$1\" = \"status\" ] && [ \"$2\" = \"--help\" ]; then echo 'Usage: subswap status --json --no-metrics'; exit 0; fi\nexit 0\n",
        );

        let after = check_dependency_in(
            &config_root,
            &home,
            stale_bin_dir.to_str().unwrap(),
            "subswap",
            Some("1.16.5"),
        );
        assert!(after.ok);
        assert_eq!(after.path.as_deref(), Some(managed.as_path()));
        assert_eq!(after.version.as_deref(), Some("1.17.4"));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn activate_binary_rolls_back_when_post_activation_probe_fails() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-extdep-rollback-{nonce}"));
        let target = root.join("subswap");
        let bad_staged = root.join("subswap.staged");

        write_exec_script(&target, "#!/bin/sh\necho 'subswap 1.13.0'\n");
        write_exec_script(&bad_staged, "#!/bin/sh\necho 'subswap 1.16.0'\nexit 0\n");

        let res = activate_binary(&bad_staged, &target, &SUBSWAP_SPEC, &[1, 16, 5]);
        assert!(res.is_err());
        let restored = fs::read_to_string(&target).unwrap();
        assert!(restored.contains("1.13.0"));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn check_dependency_rejects_binary_missing_required_capability() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-extdep-cap-{nonce}"));
        let bin_dir = root.join("bin");
        let config_root = root.join("config");
        let home = root.join("home");

        write_exec_script(
            &bin_dir.join("subswap"),
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'subswap 1.16.5'; exit 0; fi\nif [ \"$1\" = \"status\" ] && [ \"$2\" = \"--help\" ]; then echo 'Usage: subswap status --json'; exit 0; fi\nexit 0\n",
        );

        let check = check_dependency_in(
            &config_root,
            &home,
            bin_dir.to_str().unwrap(),
            "subswap",
            Some("1.16.5"),
        );
        assert!(!check.ok);
        assert!(check
            .issue
            .as_deref()
            .unwrap_or("")
            .contains("missing capability"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repair_state_backoff_and_clear_roundtrip() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-extdep-backoff-{nonce}"));
        record_repair_failure(&root, "subswap", "download_failed", "offline");
        let st1 = read_repair_state(&root, "subswap");
        assert_eq!(st1.failures, 1);
        assert_eq!(st1.last_code, "download_failed");
        assert!(st1.next_retry_at > now_epoch_secs());

        record_repair_failure(&root, "subswap", "download_failed", "still offline");
        let st2 = read_repair_state(&root, "subswap");
        assert_eq!(st2.failures, 2);
        assert!(st2.next_retry_at >= st1.next_retry_at);

        clear_repair_state(&root, "subswap");
        let st3 = read_repair_state(&root, "subswap");
        assert_eq!(st3.failures, 0);
        assert_eq!(st3.next_retry_at, 0);

        let _ = fs::remove_dir_all(&root);
    }
}
