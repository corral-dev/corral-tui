//! `corral remote` subcommands (`status`, `pair`, `on`/`start`, `off`/`stop`,
//! `devices`, `unpair`, `rename`, `rotate-key`, `allow-project`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Subcommand;
use corral_remote::config::{
    allow_project_in, build_pairing_url_with_p2p, default_host_name, effective_p2p_relay_url,
    ensure_initialized_state, find_device_by_id, is_pid_alive, load_state_from, p2p_endpoint_id_in,
    read_live_pid_in, read_p2p_endpoint_id_in, read_pairing_window_in, remote_dir,
    remove_device_in, rotate_host_key_in, sanitize_display_name, save_state_to, write_pairing_in,
    AllowProjectError,
};
use corral_remote::crypto::{new_pairing_code, public_key_bytes};
use corral_remote::status::build_local_hints;
use serde_json::{json, Value};

use crate::envelope::{ok_envelope, print_json, CliError, EXIT_NOT_FOUND, EXIT_USAGE};

const DEFAULT_LOCAL_PORT: u16 = 8737;
const LAUNCHD_LABEL: &str = "com.x0c.corral.remote";
#[cfg(any(target_os = "macos", test))]
const APP_BUNDLE_IDENTIFIER: &str = "com.caozc.corral";

#[derive(Subcommand)]
pub enum RemoteCommands {
    /// Inspect pure-Rust remote service status, identity & paired devices (read-only)
    Status {
        /// Include the full paired `device_list` array in JSON output
        #[arg(long)]
        devices: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Generate a one-time pairing link and code compatible with Corral Apple clients
    Pair {
        /// Pair with read-only access (view/watch/search only; blocks input and mutations)
        #[arg(long)]
        readonly: bool,
        /// Pairing mode: full or readonly
        #[arg(long, default_value = "full")]
        mode: String,
        /// Code TTL in seconds
        #[arg(long, default_value_t = 600)]
        ttl_secs: u64,
        /// Preview pairing prerequisites without creating identity or minting a code
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Turn on (or restart with --force) the local remote host service
    #[command(visible_alias = "start")]
    On {
        /// Force restart even if the service is already running
        #[arg(long)]
        force: bool,
        /// Relay server URL (wss://... or ws:// with --insecure-relay)
        #[arg(long)]
        relay_url: Option<String>,
        /// Allow plaintext ws:// relay URL
        #[arg(long)]
        insecure_relay: bool,
        /// Disable relay transport (LAN / P2P only)
        #[arg(long)]
        no_relay: bool,
        /// Custom iroh-relay URL(s) for P2P NAT traversal (comma-separated https://..., or 'default' to merge public relays)
        #[arg(long)]
        p2p_relay_url: Option<String>,
        /// Disable built-in iroh P2P NAT traversal
        #[arg(long)]
        no_p2p: bool,
        /// Re-enable built-in iroh P2P NAT traversal
        #[arg(long)]
        p2p: bool,
        /// Override local WebSocket port
        #[arg(long)]
        port: Option<u16>,
        /// Suppress plain-text output
        #[arg(long)]
        quiet: bool,
        /// Preview without modifying state or starting the service
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Turn off the local remote host service and disarm autostart
    #[command(visible_alias = "stop")]
    Off {
        /// Suppress plain-text output
        #[arg(long)]
        quiet: bool,
        /// Preview without modifying state or stopping the service
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// List paired mobile and desktop devices
    Devices {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Revoke a paired device by ID
    Unpair {
        /// Device ID from `corral remote devices`
        device_id: String,
        /// Preview without removing the device
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Set or reset this host's display name
    Rename {
        /// New display name for this host
        name: Option<String>,
        /// Reset display name back to this machine's hostname
        #[arg(long)]
        clear: bool,
        /// Preview without saving changes
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Rotate the Ed25519 relay registration key (`host.key`), keeping `host.key.prev`
    RotateKey {
        /// Preview without rotating keys
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Grant an explicitly chosen local folder for remote session creation
    AllowProject {
        /// Existing local directory path to allow
        path: String,
        /// Expected local host ID (must match local remote state)
        #[arg(long)]
        host_id: String,
        /// Validate and preview without writing remote state
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Sign in to a multi-tenant public relay via GitHub device code flow
    Login {
        #[arg(long)]
        relay_url: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Clear saved relay account credentials
    Logout {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect saved relay account credentials
    Whoami {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

pub fn dispatch_remote(sub: RemoteCommands) -> (Result<(), CliError>, bool, bool) {
    match sub {
        RemoteCommands::Status {
            devices,
            json,
            compact,
        } => (
            cmd_status_with_devices(devices, json, compact),
            json,
            compact,
        ),
        RemoteCommands::Pair {
            readonly,
            mode,
            ttl_secs,
            dry_run,
            json,
            compact,
        } => (
            cmd_pair(readonly, mode, ttl_secs, dry_run, json, compact),
            json,
            compact,
        ),
        RemoteCommands::On {
            force,
            relay_url,
            insecure_relay,
            no_relay,
            p2p_relay_url,
            no_p2p,
            p2p,
            port,
            quiet,
            dry_run,
            json,
            compact,
        } => (
            cmd_on(
                force,
                relay_url,
                insecure_relay,
                no_relay,
                p2p_relay_url,
                no_p2p,
                p2p,
                port,
                quiet,
                dry_run,
                json,
                compact,
            ),
            json,
            compact,
        ),
        RemoteCommands::Off {
            quiet,
            dry_run,
            json,
            compact,
        } => (cmd_off(quiet, dry_run, json, compact), json, compact),
        RemoteCommands::Devices { json, compact } => (cmd_devices(json, compact), json, compact),
        RemoteCommands::Unpair {
            device_id,
            dry_run,
            json,
            compact,
        } => (cmd_unpair(device_id, dry_run, json, compact), json, compact),
        RemoteCommands::Rename {
            name,
            clear,
            dry_run,
            json,
            compact,
        } => (
            cmd_rename(name, clear, dry_run, json, compact),
            json,
            compact,
        ),
        RemoteCommands::RotateKey {
            dry_run,
            json,
            compact,
        } => (cmd_rotate_key(dry_run, json, compact), json, compact),
        RemoteCommands::AllowProject {
            path,
            host_id,
            dry_run,
            json,
            compact,
        } => (
            cmd_allow_project(path, host_id, dry_run, json, compact),
            json,
            compact,
        ),
        RemoteCommands::Login {
            relay_url,
            json,
            compact,
        } => (cmd_login(relay_url, json, compact), json, compact),
        RemoteCommands::Logout { json, compact } => (cmd_logout(json, compact), json, compact),
        RemoteCommands::Whoami { json, compact } => (cmd_whoami(json, compact), json, compact),
    }
}

pub fn is_custom_state_dir() -> bool {
    std::env::var("CORRAL_STATE_DIR")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
        || std::env::var("CORRAL_CACHE_DIR")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
}

fn launchd_plist_path_in(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

fn launchd_plist_path() -> PathBuf {
    launchd_plist_path_in(&corral_core::paths::home_dir())
}

fn autostart_is_installed() -> bool {
    if is_custom_state_dir() {
        return false;
    }
    cfg!(target_os = "macos") && launchd_plist_path().is_file()
}

fn effective_port_for(local_enabled: bool, local_port: u16) -> u16 {
    if !local_enabled {
        return 0;
    }
    if local_port > 0 {
        local_port
    } else {
        DEFAULT_LOCAL_PORT
    }
}

fn read_status_snapshot(dir: &Path) -> Option<Value> {
    let raw = fs::read_to_string(dir.join("remote-status.json")).ok()?;
    serde_json::from_str::<Value>(&raw).ok()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(unix)]
fn send_sigterm(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    // SAFETY: sends SIGTERM to the verified remote service PID.
    unsafe { kill(pid as i32, SIGTERM) == 0 }
}

#[cfg(not(unix))]
fn send_sigterm(_pid: u32) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn current_uid() -> Option<String> {
    let out = Command::new("id").arg("-u").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uid.is_empty() {
        None
    } else {
        Some(uid)
    }
}

fn stop_service(dir: &Path) -> Result<bool, CliError> {
    let pid_before = read_live_pid_in(dir);
    #[cfg(target_os = "macos")]
    if !is_custom_state_dir() && launchd_plist_path().is_file() {
        if let Some(uid) = current_uid() {
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}/{LAUNCHD_LABEL}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let mut stopped_any = pid_before.is_some();
    if let Some(pid) = pid_before {
        if is_pid_alive(pid) {
            let _ = send_sigterm(pid);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && is_pid_alive(pid) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if is_pid_alive(pid) {
                return Err(CliError {
                    exit_code: 1,
                    code: "stop_timeout".into(),
                    message: format!("Remote service (pid {pid}) did not exit after SIGTERM"),
                    hint: None,
                    next_commands: vec!["corral remote status --json".into()],
                });
            }
            stopped_any = true;
        }
    }
    let _ = fs::remove_file(dir.join("remote.pid"));
    Ok(stopped_any)
}

/// Prefer a stable symlink path (e.g. `/opt/homebrew/bin/corral` or `~/.local/bin/corral`)
/// over a versioned Cellar path so launchd plists and self-upgrade checks survive upgrades.
pub fn stable_corral_exe(exe: &Path) -> PathBuf {
    let Ok(target_canon) = fs::canonicalize(exe) else {
        return exe.to_path_buf();
    };
    let home = corral_core::paths::home_dir();
    let candidates = [
        PathBuf::from("/opt/homebrew/bin/corral"),
        PathBuf::from("/usr/local/bin/corral"),
        home.join(".local").join("bin").join("corral"),
    ];
    for candidate in candidates {
        if let Ok(cand_canon) = fs::canonicalize(&candidate) {
            if cand_canon == target_canon {
                return candidate;
            }
        }
    }
    exe.to_path_buf()
}

/// Extracts the actual running daemon version from `remote-status.json`.
/// Never fabricates the CLI's own `CARGO_PKG_VERSION`, so callers can reliably
/// detect legacy/unversioned or outdated daemons that need a restart.
fn extract_running_version(snapshot: Option<&Value>) -> Option<String> {
    snapshot
        .and_then(|s| s.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
struct InstalledCorralApp {
    path: PathBuf,
    team_id: String,
}

#[cfg(any(target_os = "macos", test))]
fn corral_app_candidates(home: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from("/Applications/Corral.app")];
    let user_app = home.join("Applications").join("Corral.app");
    if user_app != candidates[0] {
        candidates.push(user_app);
    }
    candidates
}

#[cfg(any(target_os = "macos", test))]
fn detect_genuine_corral_app_with<F>(home: &Path, mut inspect: F) -> Option<InstalledCorralApp>
where
    F: FnMut(&Path) -> Option<InstalledCorralApp>,
{
    corral_app_candidates(home)
        .into_iter()
        .find_map(|path| inspect(&path))
}

#[cfg(any(target_os = "macos", test))]
fn parse_codesign_developer_id(output: &str) -> Option<String> {
    let mut identifier_ok = false;
    let mut developer_id = false;
    let mut team_id = None;
    for line in output.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Identifier=") {
            identifier_ok = value == APP_BUNDLE_IDENTIFIER;
        } else if line.starts_with("Authority=Developer ID Application:") {
            developer_id = true;
        } else if let Some(value) = line.strip_prefix("TeamIdentifier=") {
            let value = value.trim();
            if !value.is_empty() && value != "not set" {
                team_id = Some(value.to_string());
            }
        }
    }
    if identifier_ok && developer_id {
        team_id.filter(|team| team == "SHZQ3MWP3B")
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn inspect_corral_app(app_path: &Path) -> Option<InstalledCorralApp> {
    let info_plist = app_path.join("Contents").join("Info.plist");
    if !info_plist.is_file() {
        return None;
    }
    let plist = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&info_plist)
        .output()
        .ok()?;
    if !plist.status.success() {
        return None;
    }
    let metadata: Value = serde_json::from_slice(&plist.stdout).ok()?;
    if metadata.get("CFBundleIdentifier").and_then(Value::as_str) != Some(APP_BUNDLE_IDENTIFIER) {
        return None;
    }
    let version = metadata
        .get("CFBundleShortVersionString")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let build = metadata
        .get("CFBundleVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if version.is_empty() || build.is_empty() {
        return None;
    }
    let verify = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(app_path)
        .output()
        .ok()?;
    if !verify.status.success() {
        return None;
    }
    let signature = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(app_path)
        .output()
        .ok()?;
    let signature_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&signature.stdout),
        String::from_utf8_lossy(&signature.stderr)
    );
    let team_id = parse_codesign_developer_id(&signature_text)?;
    Some(InstalledCorralApp {
        path: app_path.to_path_buf(),
        team_id,
    })
}

#[cfg(target_os = "macos")]
fn detect_genuine_corral_app_in(home: &Path) -> Option<InstalledCorralApp> {
    detect_genuine_corral_app_with(home, inspect_corral_app)
}

#[cfg(target_os = "macos")]
fn associated_bundle_identifier_for(home: &Path) -> Option<&'static str> {
    detect_genuine_corral_app_in(home).map(|_| APP_BUNDLE_IDENTIFIER)
}

#[cfg(all(test, not(target_os = "macos")))]
fn associated_bundle_identifier_for(_home: &Path) -> Option<&'static str> {
    None
}

#[cfg(any(target_os = "macos", test))]
fn render_launchd_plist_with_association(
    exe: &Path,
    path_env: &str,
    home: &Path,
    associated_bundle_identifier: Option<&str>,
) -> String {
    let logs_dir = home.join("Library").join("Logs").join("corral");
    let associated_block = associated_bundle_identifier
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            format!(
                "\t<key>AssociatedBundleIdentifiers</key>\n\t<array>\n\t\t<string>{id}</string>\n\t</array>\n"
            )
        })
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
{associated_block}	<key>EnvironmentVariables</key>
	<dict>
		<key>HOME</key>
		<string>{home}</string>
		<key>LANG</key>
		<string>C.UTF-8</string>
		<key>PATH</key>
		<string>{path_env}</string>
	</dict>
	<key>KeepAlive</key>
	<true/>
	<key>Label</key>
	<string>{LAUNCHD_LABEL}</string>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>serve</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>SoftResourceLimits</key>
	<dict>
		<key>NumberOfFiles</key>
		<integer>4096</integer>
	</dict>
	<key>StandardErrorPath</key>
	<string>{err_log}</string>
	<key>StandardOutPath</key>
	<string>{out_log}</string>
	<key>ThrottleInterval</key>
	<integer>5</integer>
	<key>WorkingDirectory</key>
	<string>{home}</string>
</dict>
</plist>
"#,
        associated_block = associated_block,
        home = home.display(),
        path_env = path_env,
        exe = exe.display(),
        err_log = logs_dir.join("remote.err.log").display(),
        out_log = logs_dir.join("remote.out.log").display(),
    )
}

#[cfg(any(target_os = "macos", test))]
fn plist_matches_permission_association(
    xml: &str,
    associated_bundle_identifier: Option<&str>,
) -> bool {
    let has_key = xml.contains("<key>AssociatedBundleIdentifiers</key>");
    match associated_bundle_identifier
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => {
            xml.contains("<key>AssociatedBundleIdentifiers</key>")
                && xml.contains(&format!("<string>{id}</string>"))
        }
        None => !has_key,
    }
}

#[cfg(any(target_os = "macos", test))]
fn sync_launchd_plist_at(
    plist_path: &Path,
    exe: &Path,
    path_env: &str,
    home: &Path,
    associated_bundle_identifier: Option<&str>,
) -> Result<(PathBuf, bool), CliError> {
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent).map_err(|e| CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed creating LaunchAgents directory: {e}"),
            hint: None,
            next_commands: Vec::new(),
        })?;
    }
    let logs_dir = home.join("Library").join("Logs").join("corral");
    let _ = fs::create_dir_all(&logs_dir);
    let xml =
        render_launchd_plist_with_association(exe, path_env, home, associated_bundle_identifier);
    let unchanged = fs::read_to_string(plist_path)
        .ok()
        .is_some_and(|existing| existing == xml);
    if unchanged {
        return Ok((plist_path.to_path_buf(), false));
    }
    fs::write(plist_path, xml).map_err(|e| CliError {
        exit_code: 1,
        code: "io_error".into(),
        message: format!("Failed writing launchd plist: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;
    Ok((plist_path.to_path_buf(), true))
}

#[cfg(target_os = "macos")]
fn sync_launchd_plist(exe: &Path) -> Result<(PathBuf, bool), CliError> {
    let plist_path = launchd_plist_path();
    let home = corral_core::paths::home_dir();
    let stable_exe = stable_corral_exe(exe);
    let path_env = corral_core::shell_env::resolved_path();
    let associated_bundle_identifier = associated_bundle_identifier_for(&home);
    sync_launchd_plist_at(
        &plist_path,
        &stable_exe,
        path_env,
        &home,
        associated_bundle_identifier,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(target_os = "macos", test))]
enum LaunchdAction {
    None,
    ReloadPlist,
    RestartInPlace,
    Bootstrap,
    Kickstart,
}

#[cfg(any(target_os = "macos", test))]
fn plan_launchd_action(
    previous_pid: Option<u32>,
    plist_changed: bool,
    version_stale: bool,
    force: bool,
    job_loaded: bool,
) -> LaunchdAction {
    let need_restart = force || plist_changed || version_stale;
    if previous_pid.is_some() && !need_restart {
        return LaunchdAction::None;
    }
    if plist_changed {
        return LaunchdAction::ReloadPlist;
    }
    if need_restart {
        if job_loaded {
            LaunchdAction::RestartInPlace
        } else {
            LaunchdAction::Bootstrap
        }
    } else if job_loaded {
        LaunchdAction::Kickstart
    } else {
        LaunchdAction::Bootstrap
    }
}

#[cfg(target_os = "macos")]
fn run_launchctl(args: &[&str]) -> bool {
    Command::new("launchctl")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn launchd_job_loaded(uid: &str) -> bool {
    run_launchctl(&["print", &format!("gui/{uid}/{LAUNCHD_LABEL}")])
}

#[cfg(target_os = "macos")]
fn bootstrap_launchd_job(uid: &str, plist: &Path) -> bool {
    let domain = format!("gui/{uid}");
    let plist_arg = plist.to_string_lossy().into_owned();
    let args = ["bootstrap", domain.as_str(), plist_arg.as_str()];
    if run_launchctl(&args) || launchd_job_loaded(uid) {
        return true;
    }
    std::thread::sleep(Duration::from_millis(1500));
    if run_launchctl(&args) || launchd_job_loaded(uid) {
        return true;
    }
    false
}

#[cfg(target_os = "macos")]
fn kickstart_launchd_job(uid: &str, kill_existing: bool) {
    let service = format!("gui/{uid}/{LAUNCHD_LABEL}");
    if kill_existing {
        let _ = run_launchctl(&["kickstart", "-k", service.as_str()]);
    } else {
        let _ = run_launchctl(&["kickstart", service.as_str()]);
    }
}

#[cfg(target_os = "macos")]
fn unload_launchd_job(uid: &str, old_pid: Option<u32>) {
    let service = format!("gui/{uid}/{LAUNCHD_LABEL}");
    let _ = run_launchctl(&["bootout", service.as_str()]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !launchd_job_loaded(uid) && !old_pid.is_some_and(is_pid_alive) {
            return;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    if let Some(pid) = old_pid {
        if is_pid_alive(pid) {
            let _ = send_sigterm(pid);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && is_pid_alive(pid) {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
}

/// Repairs a pre-fix launchd plist (missing or stale `AssociatedBundleIdentifiers`)
/// when `corral serve` starts from an old job definition. Spawns one non-forced
/// `remote on` to rewrite and reload the plist, then becomes a no-op once matched.
pub fn migrate_launchd_plist_permission_association_if_needed() {
    #[cfg(target_os = "macos")]
    {
        if is_custom_state_dir()
            || std::env::var("CORRAL_REMOTE_NO_SPAWN").ok().as_deref() == Some("1")
            || std::env::var("CORRAL_REMOTE_NO_SELF_RESTART")
                .ok()
                .as_deref()
                == Some("1")
        {
            return;
        }
        let plist_path = launchd_plist_path();
        let Ok(existing) = fs::read_to_string(&plist_path) else {
            return;
        };
        let home = corral_core::paths::home_dir();
        let desired = associated_bundle_identifier_for(&home);
        if plist_matches_permission_association(&existing, desired) {
            return;
        }
        let dir = remote_dir();
        if !load_state_from(&dir).wanted {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let stable_exe = stable_corral_exe(&exe);
        let mut cmd = Command::new(stable_exe);
        cmd.args(["remote", "on", "--quiet"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let _ = cmd.spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {}
}

/// Reconciles the local remote service using the newly installed `corral`
/// executable after an in-place CLI upgrade (`corral update`). Uses a non-forced
/// `remote on` so plist migrations and stale versions restart once, while an
/// already-current service is left untouched.
pub fn restart_if_running_via_installed_exe() {
    let dir = remote_dir();
    let state = load_state_from(&dir);
    if !state.wanted || read_live_pid_in(&dir).is_none() {
        return;
    }
    let bin = corral_core::shell_env::which("corral")
        .or_else(|| std::env::current_exe().ok().map(|p| stable_corral_exe(&p)));
    if let Some(exe) = bin {
        let _ = Command::new(exe)
            .args(["remote", "on", "--quiet"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Ensures `corral-rs serve` is running. Returns `(pid, started_or_restarted)`.
fn ensure_service_running(dir: &Path, force: bool) -> Result<(Option<u32>, bool), CliError> {
    let previous_pid = read_live_pid_in(dir);
    let running_version = if previous_pid.is_some() {
        extract_running_version(read_status_snapshot(dir).as_ref())
    } else {
        None
    };
    let version_stale =
        previous_pid.is_some() && running_version.as_deref() != Some(env!("CARGO_PKG_VERSION"));

    if std::env::var("CORRAL_REMOTE_NO_SPAWN").ok().as_deref() == Some("1") {
        return Ok((previous_pid, false));
    }

    let exe = std::env::current_exe().map_err(|e| CliError {
        exit_code: 1,
        code: "unavailable".into(),
        message: format!("Cannot locate corral executable: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;

    #[cfg(target_os = "macos")]
    if !is_custom_state_dir() {
        let (plist, plist_changed) = sync_launchd_plist(&exe)?;
        let need_restart = force || plist_changed || version_stale;
        if previous_pid.is_some() && !need_restart {
            return Ok((previous_pid, false));
        }
        if let Some(uid) = current_uid() {
            let job_loaded = launchd_job_loaded(&uid);
            let action = plan_launchd_action(
                previous_pid,
                plist_changed,
                version_stale,
                force,
                job_loaded,
            );
            match action {
                LaunchdAction::None => {}
                LaunchdAction::ReloadPlist => {
                    // The plist definition changed (e.g. AssociatedBundleIdentifiers migration):
                    // unload the old job, wait for teardown, then bootstrap the new plist once.
                    unload_launchd_job(&uid, previous_pid);
                    let _ = bootstrap_launchd_job(&uid, &plist);
                }
                LaunchdAction::RestartInPlace => {
                    // ProgramArguments are unchanged, so an in-place kickstart keeps launchd's
                    // cached definition and avoids a bootout/bootstrap race or duplicate job.
                    kickstart_launchd_job(&uid, true);
                }
                LaunchdAction::Bootstrap => {
                    let _ = bootstrap_launchd_job(&uid, &plist);
                }
                LaunchdAction::Kickstart => kickstart_launchd_job(&uid, false),
            }

            let start = Instant::now();
            let deadline = start + Duration::from_secs(5);
            let mut retried_start = false;
            while Instant::now() < deadline {
                if let Some(pid) = read_live_pid_in(dir) {
                    if !need_restart || Some(pid) != previous_pid {
                        return Ok((Some(pid), true));
                    }
                }
                if !retried_start
                    && matches!(
                        action,
                        LaunchdAction::ReloadPlist | LaunchdAction::Bootstrap
                    )
                    && start.elapsed() >= Duration::from_secs(2)
                    && launchd_job_loaded(&uid)
                {
                    retried_start = true;
                    kickstart_launchd_job(&uid, false);
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            // Never fall through to a direct spawn while launchd owns the job: that
            // would create two competing remote hosts under the same label.
            if launchd_job_loaded(&uid) {
                return Ok((read_live_pid_in(dir).or(previous_pid), false));
            }
        }
    }

    let need_restart = force || version_stale;
    if previous_pid.is_some() && !need_restart {
        return Ok((previous_pid, false));
    }

    if previous_pid.is_some() && need_restart {
        let _ = stop_service(dir);
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Put child in its own process group so exiting the CLI never kills `serve`.
        cmd.process_group(0);
    }
    let child = cmd.spawn().map_err(|e| CliError {
        exit_code: 1,
        code: "start_failed".into(),
        message: format!("Failed starting remote service: {e}"),
        hint: None,
        next_commands: vec!["corral remote status --json".into()],
    })?;
    let spawned_pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(pid) = read_live_pid_in(dir) {
            if !need_restart || Some(pid) != previous_pid {
                return Ok((Some(pid), true));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok((Some(spawned_pid), true))
}

pub fn cmd_status(as_json: bool, compact: bool) -> Result<(), CliError> {
    cmd_status_with_devices(false, as_json, compact)
}

pub fn cmd_status_with_devices(
    include_devices: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let dir = remote_dir();
    let state = load_state_from(&dir);
    let pid = read_live_pid_in(&dir);
    let running = pid.is_some();
    let snapshot = if running {
        read_status_snapshot(&dir)
    } else {
        None
    };
    let mut effective_port = effective_port_for(state.local_enabled, state.local_port);
    if let Some(snap_port) = snapshot
        .as_ref()
        .and_then(|s| s.get("local_port"))
        .and_then(Value::as_u64)
        .filter(|&p| p > 0 && p <= u16::MAX as u64)
    {
        effective_port = snap_port as u16;
    }
    let mut local_hints: Vec<String> = snapshot
        .as_ref()
        .and_then(|s| s.get("local_hints"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if local_hints.is_empty() && state.local_enabled && effective_port > 0 {
        local_hints = build_local_hints(effective_port);
    }
    let running_version = extract_running_version(snapshot.as_ref());
    let online = snapshot
        .as_ref()
        .and_then(|s| s.get("online"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let recent = snapshot
        .as_ref()
        .and_then(|s| s.get("recent"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let relay_online = snapshot
        .as_ref()
        .and_then(|s| s.get("relay_online"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let p2p_online = snapshot
        .as_ref()
        .and_then(|s| s.get("p2p_online"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let p2p_endpoint_id = snapshot
        .as_ref()
        .and_then(|s| s.get("p2p_endpoint_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| read_p2p_endpoint_id_in(&dir))
        .unwrap_or_default();
    let p2p_relay_url = snapshot
        .as_ref()
        .and_then(|s| s.get("p2p_relay_url"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| effective_p2p_relay_url(&state));
    let push_last_error = snapshot
        .as_ref()
        .and_then(|s| s.get("push_last_error"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let push_seal_errors = snapshot
        .as_ref()
        .and_then(|s| s.get("push_seal_errors"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let pairing_win = read_pairing_window_in(&dir);
    let pairing_open = pairing_win.is_some();
    let pairing_mode = pairing_win.map(|(_, _, m)| m).unwrap_or_default();
    let device_list: Vec<Value> = state
        .devices
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name,
                "access": d.access,
                "paired_at": d.paired_at,
                "last_seen_at": d.last_seen_at,
                "push": !d.push_token.trim().is_empty(),
                "platform": d.platform,
            })
        })
        .collect();
    let mut payload = json!({
        "running": running,
        "wanted": state.wanted,
        "autostart": autostart_is_installed(),
        "pid": pid,
        "version": running_version,
        "host_id": state.host_id,
        "host_name": state.host_name,
        "relay_enabled": state.relay_enabled,
        "relay_url": if state.relay_enabled { state.relay_url.as_str() } else { "" },
        "relay_online": relay_online,
        "p2p_enabled": state.p2p_enabled,
        "p2p_online": state.p2p_enabled && p2p_online,
        "p2p_endpoint_id": if state.p2p_enabled { p2p_endpoint_id.as_str() } else { "" },
        "p2p_relay_url": if state.p2p_enabled { p2p_relay_url.as_str() } else { "" },
        "push_last_error": push_last_error,
        "push_seal_errors": push_seal_errors,
        "local_enabled": state.local_enabled,
        "local_port": effective_port,
        "local_hints": local_hints,
        "paired_devices": state.devices.len(),
        "online": online,
        "recent": recent,
        "pairing_open": pairing_open,
        "pairing_mode": pairing_mode,
        "dependencies_ok": true,
    });
    if include_devices {
        if let Some(m) = payload.as_object_mut() {
            m.insert("device_list".into(), json!(device_list));
        }
    }
    if as_json || compact {
        print_json(&ok_envelope(payload, None), compact);
    } else {
        println!("corral-rs remote status");
        println!(
            "  running        : {}{}",
            running,
            pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
        );
        println!("  wanted         : {}", state.wanted);
        println!(
            "  version        : {}",
            running_version.as_deref().unwrap_or("unknown")
        );
        println!("  remote_dir     : {}", dir.display());
        println!("  host_id        : {}", state.host_id);
        println!("  host_name      : {}", state.host_name);
        println!("  paired_devices : {}", state.devices.len());
        println!(
            "  relay_enabled  : {} (online={})",
            state.relay_enabled, relay_online
        );
        println!(
            "  p2p_enabled    : {} (online={}{})",
            state.p2p_enabled,
            state.p2p_enabled && p2p_online,
            if state.p2p_enabled && !p2p_relay_url.is_empty() {
                format!(", relay={p2p_relay_url}")
            } else {
                String::new()
            }
        );
        if state.p2p_enabled && !p2p_endpoint_id.is_empty() {
            println!("  p2p_endpoint   : {p2p_endpoint_id}");
        }
        println!("  local_port     : {}", effective_port);
        println!(
            "  pairing_open   : {}{}",
            pairing_open,
            if pairing_mode.is_empty() {
                String::new()
            } else {
                format!(" ({pairing_mode})")
            }
        );
    }
    Ok(())
}

pub fn cmd_pair(
    readonly: bool,
    mode_arg: String,
    ttl_secs: u64,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let dir = remote_dir();
    let norm_mode = if readonly || mode_arg.eq_ignore_ascii_case("readonly") {
        "readonly"
    } else if mode_arg.eq_ignore_ascii_case("full") {
        "full"
    } else {
        return Err(CliError::usage(format!(
            "Invalid pairing mode '{mode_arg}'; expected 'full' or 'readonly'"
        )));
    };
    if dry_run {
        let running = read_live_pid_in(&dir).is_some();
        let data = json!({
            "service_running": running,
            "would_start_service": !running,
            "dependencies_ok": true,
            "mode": norm_mode,
            "dry_run": true,
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!(
                "[dry-run] pairing mode={norm_mode}, service_running={running}, would_start_service={}",
                !running
            );
        }
        return Ok(());
    }

    let _ = corral_core::plugins::ensure_default_plugins_installed();
    let (state, id_key, _) = ensure_initialized_state(&dir).map_err(|e| CliError {
        exit_code: 1,
        code: "io_error".into(),
        message: format!("Failed initializing remote identity: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;
    let (service_pid, started) = ensure_service_running(&dir, false)?;
    let code = new_pairing_code().map_err(|e| CliError {
        exit_code: 1,
        code: "crypto_error".into(),
        message: format!("Failed generating pairing code: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;
    write_pairing_in(&dir, &code, ttl_secs as f64, norm_mode).map_err(|e| CliError {
        exit_code: 1,
        code: "io_error".into(),
        message: format!("Failed writing pairing window: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;
    let pub_bytes = public_key_bytes(&id_key);
    let port = effective_port_for(state.local_enabled, state.local_port);
    let hints = if state.local_enabled && port > 0 {
        build_local_hints(port)
    } else {
        Vec::new()
    };
    let p2p_ep = if state.p2p_enabled {
        p2p_endpoint_id_in(&dir)
    } else {
        None
    };
    let p2p_relay_hint = if state.p2p_enabled {
        let configured = effective_p2p_relay_url(&state);
        if !configured.is_empty() && !configured.eq_ignore_ascii_case("disabled") {
            // Use the first explicit HTTPS relay URL as the fast-dial hint in QR.
            configured
                .split(',')
                .map(str::trim)
                .find(|s| s.starts_with("https://") || s.starts_with("http://"))
                .map(str::to_string)
        } else {
            read_status_snapshot(&dir)
                .and_then(|s| {
                    s.get("p2p_relay_url")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .filter(|s| !s.is_empty())
        }
    } else {
        None
    };
    let url = build_pairing_url_with_p2p(
        &state,
        &code,
        &pub_bytes,
        port,
        &hints,
        p2p_ep.as_deref(),
        p2p_relay_hint.as_deref(),
    );
    let payload = json!({
        "url": url,
        "host_id": state.host_id,
        "host_name": state.host_name,
        "code": code,
        "public_key": hex_encode(&pub_bytes),
        "relay_url": if state.relay_enabled { state.relay_url.as_str() } else { "" },
        "p2p_enabled": state.p2p_enabled,
        "p2p_endpoint_id": p2p_ep.as_deref().unwrap_or(""),
        "p2p_relay_url": p2p_relay_hint.as_deref().unwrap_or(""),
        "local_port": port,
        "access": norm_mode,
        "mode": norm_mode,
        "ttl_secs": ttl_secs,
        "service_started": started,
        "service_pid": service_pid,
    });
    if as_json || compact {
        print_json(&ok_envelope(payload, None), compact);
    } else {
        if norm_mode == "readonly" {
            println!("Read-only pairing (view/watch/search only; no input or session changes).");
        } else {
            println!(
                "Warning: Pairing grants full remote control of this machine to the paired device."
            );
        }
        if let Ok(qr) = qrcode::QrCode::new(url.as_bytes()) {
            let rendered = qr
                .render::<qrcode::render::unicode::Dense1x2>()
                .dark_color(qrcode::render::unicode::Dense1x2::Light)
                .light_color(qrcode::render::unicode::Dense1x2::Dark)
                .quiet_zone(true)
                .build();
            println!("{rendered}");
        }
        println!("Pairing URL ({norm_mode}, {ttl_secs}s):");
        println!("  {url}");
        println!("Code: {code}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_on(
    force: bool,
    relay_url: Option<String>,
    insecure_relay: bool,
    no_relay: bool,
    p2p_relay_url: Option<String>,
    no_p2p: bool,
    p2p: bool,
    port: Option<u16>,
    quiet: bool,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    if let Some(ref url) = relay_url {
        let trimmed = url.trim();
        if !(trimmed.starts_with("wss://") || (insecure_relay && trimmed.starts_with("ws://"))) {
            return Err(CliError::usage(
                "Relay URL must use wss:// (or pass --insecure-relay for ws://)",
            ));
        }
    }
    if let Some(ref spec) = p2p_relay_url {
        if let Err(e) = corral_remote::p2p::validate_relay_spec(spec) {
            return Err(CliError::usage(format!("Invalid --p2p-relay-url: {e}")));
        }
    }
    let dir = remote_dir();
    if dry_run {
        let state = load_state_from(&dir);
        let pid = read_live_pid_in(&dir);
        let would = if pid.is_some() && !force {
            "already_running"
        } else if pid.is_some() {
            "restart"
        } else {
            "start"
        };
        let data = json!({
            "enabled": true,
            "wanted": true,
            "running": pid.is_some(),
            "autostart": autostart_is_installed(),
            "pid": pid,
            "changed": false,
            "dry_run": true,
            "would": would,
            "host_name": state.host_name,
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else if !quiet {
            println!("[dry-run] remote on: would={would}");
        }
        return Ok(());
    }

    let _ = corral_core::plugins::ensure_default_plugins_installed();
    let (mut state, _, _) = ensure_initialized_state(&dir).map_err(|e| CliError {
        exit_code: 1,
        code: "io_error".into(),
        message: format!("Failed initializing remote state: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;
    let mut state_changed = false;
    if !state.wanted {
        state.wanted = true;
        state_changed = true;
    }
    if no_relay && state.relay_enabled {
        state.relay_enabled = false;
        state_changed = true;
    }
    if let Some(url) = relay_url {
        let trimmed = url.trim().to_string();
        if state.relay_url != trimmed || !state.relay_enabled {
            state.relay_url = trimmed;
            state.relay_enabled = true;
            state_changed = true;
        }
    }
    if no_p2p && state.p2p_enabled {
        state.p2p_enabled = false;
        state_changed = true;
    } else if p2p && !state.p2p_enabled {
        state.p2p_enabled = true;
        state_changed = true;
    }
    if let Some(spec) = p2p_relay_url {
        let trimmed = spec.trim().to_string();
        if state.p2p_relay_url != trimmed || (!no_p2p && !state.p2p_enabled) {
            state.p2p_relay_url = trimmed;
            if !no_p2p {
                state.p2p_enabled = true;
            }
            state_changed = true;
        }
    }
    if let Some(p) = port {
        if state.local_port != p {
            state.local_port = p;
            state_changed = true;
        }
    }
    if state_changed {
        save_state_to(&dir, &state).map_err(|e| CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed saving remote state: {e}"),
            hint: None,
            next_commands: Vec::new(),
        })?;
    }

    let (pid, started) = ensure_service_running(&dir, force)?;
    let changed = state_changed || started;
    let data = json!({
        "enabled": pid.is_some(),
        "wanted": true,
        "running": pid.is_some(),
        "autostart": autostart_is_installed(),
        "pid": pid,
        "changed": changed,
        "host_name": state.host_name,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else if !quiet {
        match pid {
            Some(p) => println!("Remote service running (pid {p})"),
            None => println!("Remote service enabled"),
        }
    }
    Ok(())
}

pub fn cmd_off(quiet: bool, dry_run: bool, as_json: bool, compact: bool) -> Result<(), CliError> {
    let dir = remote_dir();
    let mut state = load_state_from(&dir);
    let pid = read_live_pid_in(&dir);
    if dry_run {
        let would = if pid.is_some() { "stop" } else { "already_off" };
        let data = json!({
            "enabled": false,
            "wanted": false,
            "running": pid.is_some(),
            "autostart": autostart_is_installed(),
            "pid": pid,
            "changed": false,
            "dry_run": true,
            "would": would,
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else if !quiet {
            println!("[dry-run] remote off: would={would}");
        }
        return Ok(());
    }

    let mut state_changed = false;
    if state.wanted {
        state.wanted = false;
        save_state_to(&dir, &state).map_err(|e| CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed saving remote state: {e}"),
            hint: None,
            next_commands: Vec::new(),
        })?;
        state_changed = true;
    }
    let stopped = stop_service(&dir)?;
    let changed = state_changed || stopped;
    let data = json!({
        "enabled": false,
        "wanted": false,
        "running": false,
        "autostart": autostart_is_installed(),
        "pid": Value::Null,
        "changed": changed,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else if !quiet {
        if stopped {
            println!("Remote service stopped");
        } else {
            println!("Remote service is already stopped");
        }
    }
    Ok(())
}

pub fn cmd_devices(as_json: bool, compact: bool) -> Result<(), CliError> {
    let dir = remote_dir();
    let state = load_state_from(&dir);
    let devices: Vec<Value> = state
        .devices
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name,
                "access": d.access,
                "paired_at": d.paired_at,
                "last_seen_at": d.last_seen_at,
                "push": !d.push_token.trim().is_empty(),
                "platform": d.platform,
            })
        })
        .collect();
    if as_json || compact {
        print_json(&ok_envelope(json!({ "devices": devices }), None), compact);
    } else if devices.is_empty() {
        println!("No paired devices.");
    } else {
        for d in &state.devices {
            println!(
                "  {}  {}  [{}]  push={}",
                d.id,
                d.name,
                d.access,
                if d.push_token.trim().is_empty() {
                    "off"
                } else {
                    "on"
                }
            );
        }
    }
    Ok(())
}

pub fn cmd_unpair(
    device_id: String,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let dir = remote_dir();
    let state = load_state_from(&dir);
    let Some(device) = find_device_by_id(&state, &device_id) else {
        return Err(CliError {
            exit_code: EXIT_NOT_FOUND,
            code: "not_found".into(),
            message: format!("Paired device not found: {device_id}"),
            hint: Some("List paired devices with `corral remote devices --json`".into()),
            next_commands: vec!["corral remote devices --json".into()],
        });
    };
    let dev_name = if device.name.trim().is_empty() {
        device.id.clone()
    } else {
        device.name.clone()
    };
    if dry_run {
        let data = json!({
            "device_id": device_id,
            "device_name": dev_name,
            "removed": false,
            "dry_run": true,
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] would unpair {dev_name} ({device_id})");
        }
        return Ok(());
    }
    let removed = remove_device_in(&dir, &device_id).map_err(|e| CliError {
        exit_code: 1,
        code: "io_error".into(),
        message: format!("Failed removing device: {e}"),
        hint: None,
        next_commands: Vec::new(),
    })?;
    if removed.is_none() {
        return Err(CliError {
            exit_code: EXIT_NOT_FOUND,
            code: "not_found".into(),
            message: format!("Paired device not found: {device_id}"),
            hint: None,
            next_commands: vec!["corral remote devices --json".into()],
        });
    }
    let data = json!({
        "device_id": device_id,
        "device_name": dev_name,
        "removed": true,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Unpaired {dev_name} ({device_id})");
    }
    Ok(())
}

pub fn cmd_rename(
    name: Option<String>,
    clear: bool,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let dir = remote_dir();
    let mut state = load_state_from(&dir);
    let (new_name, cleared) = if clear {
        (default_host_name(), true)
    } else {
        let cleaned = sanitize_display_name(name.as_deref().unwrap_or(""), 80, "");
        (cleaned, false)
    };
    if new_name.is_empty() {
        return Err(CliError::usage(
            "Host name cannot be empty (or pass --clear to reset to hostname)",
        ));
    }
    if dry_run {
        let data = json!({
            "host_name": new_name,
            "cleared": cleared,
            "changed": false,
            "dry_run": true,
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] host_name -> {new_name}");
        }
        return Ok(());
    }
    let changed = state.host_name != new_name;
    if changed {
        state.host_name = new_name.clone();
        save_state_to(&dir, &state).map_err(|e| CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed saving host name: {e}"),
            hint: None,
            next_commands: Vec::new(),
        })?;
    }
    let data = json!({
        "host_name": state.host_name,
        "cleared": cleared,
        "changed": changed,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Host name: {}", state.host_name);
    }
    Ok(())
}

pub fn cmd_rotate_key(dry_run: bool, as_json: bool, compact: bool) -> Result<(), CliError> {
    let dir = remote_dir();
    let state = load_state_from(&dir);
    if dry_run {
        let data = json!({
            "rotated": false,
            "host_id": state.host_id,
            "dry_run": true,
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] would rotate host.key (preserving host.key.prev)");
        }
        return Ok(());
    }
    rotate_host_key_in(&dir).map_err(|e| CliError {
        exit_code: 1,
        code: "io_error".into(),
        message: format!("Failed rotating host key: {e}"),
        hint: None,
        next_commands: vec!["corral remote status --json".into()],
    })?;
    let data = json!({
        "rotated": true,
        "host_id": state.host_id,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Rotated relay registration key (previous key saved to host.key.prev).");
    }
    Ok(())
}

pub fn cmd_allow_project(
    path: String,
    host_id: String,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let dir = remote_dir();
    let outcome = allow_project_in(&dir, &path, &host_id, dry_run).map_err(|err| match err {
        AllowProjectError::HostMismatch => CliError {
            exit_code: EXIT_USAGE,
            code: "host_mismatch".into(),
            message: "Expected host ID does not match this machine's local remote state".into(),
            hint: None,
            next_commands: vec!["corral remote status --json".into()],
        },
        AllowProjectError::InvalidDirectory => CliError {
            exit_code: EXIT_USAGE,
            code: "invalid_directory".into(),
            message: "Directory does not exist or is not accessible".into(),
            hint: None,
            next_commands: Vec::new(),
        },
        AllowProjectError::Io(e) => CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed saving remote state: {e}"),
            hint: None,
            next_commands: Vec::new(),
        },
    })?;
    if as_json || compact {
        print_json(
            &ok_envelope(
                json!({
                    "host_id": outcome.host_id,
                    "path": outcome.path,
                    "changed": outcome.changed,
                    "dry_run": outcome.dry_run,
                }),
                None,
            ),
            compact,
        );
    } else {
        println!("{}", outcome.path);
    }
    Ok(())
}

// ===== Multi-tenant Relay Account (`account.json`) =====

fn account_path() -> PathBuf {
    remote_dir().join("account.json")
}

fn is_public_relay(url: &str) -> bool {
    let cleaned = url.trim().trim_end_matches('/').to_ascii_lowercase();
    if cleaned.is_empty() {
        return false;
    }
    let Some(allow) = corral_core::paths::corral_env("PUBLIC_RELAY_URLS") else {
        return false;
    };
    allow
        .split(',')
        .map(|s| s.trim().trim_end_matches('/').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .any(|u| u == cleaned)
}

fn relay_http_base(relay_url: &str) -> Result<String, CliError> {
    let cleaned = relay_url.trim().trim_end_matches('/');
    if let Some(rest) = cleaned.strip_prefix("wss://") {
        return Ok(format!("https://{rest}"));
    }
    if let Some(rest) = cleaned.strip_prefix("ws://") {
        return Ok(format!("http://{rest}"));
    }
    if cleaned.starts_with("https://") || cleaned.starts_with("http://") {
        return Ok(cleaned.to_string());
    }
    Err(CliError::usage("relay URL is empty or invalid"))
}

fn curl_json_post(url: &str, payload: &Value) -> Result<(u16, Value), CliError> {
    use std::io::Write;
    let body_str = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let mut child = Command::new("curl")
        .args(["-sS", "--max-time", "20", "-w", "\n%{http_code}", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CliError::not_found(format!("curl not available: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        let cfg = format!(
            "url = \"{url}\"\nrequest = \"POST\"\nheader = \"Accept: application/json\"\nheader = \"Content-Type: application/json\"\nheader = \"User-Agent: corral-cli\"\ndata = {}\n",
            serde_json::to_string(&body_str).unwrap()
        );
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| CliError::usage(format!("curl failed: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (body_part, code_part) = stdout.rsplit_once('\n').unwrap_or(("", stdout.trim()));
    let code = code_part.trim().parse::<u16>().unwrap_or(0);
    let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
    Ok((code, parsed))
}

fn save_account_json(account: &Value) -> Result<(), CliError> {
    let path = account_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| CliError::usage(e.to_string()))?;
    }
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(account).map_err(|e| CliError::usage(e.to_string()))?;
    fs::write(&tmp, bytes).map_err(|e| CliError::usage(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &path).map_err(|e| CliError::usage(e.to_string()))?;
    Ok(())
}

pub fn cmd_login(relay_url: Option<String>, as_json: bool, compact: bool) -> Result<(), CliError> {
    let state = load_state_from(&remote_dir());
    let effective_url = relay_url.unwrap_or_else(|| state.relay_url.clone());
    if !is_public_relay(&effective_url) {
        let data = json!({
            "logged_in": false,
            "not_needed": true,
            "relay_url": effective_url,
            "message": "Login is not needed for self-hosted or single-tenant relays.",
        });
        if as_json || compact {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("Login is not needed for self-hosted or single-tenant relays.");
        }
        return Ok(());
    }

    let base = relay_http_base(&effective_url)?;
    let (status, body) = curl_json_post(&format!("{base}/v2/auth/device"), &json!({}))?;
    let Some(device_code) = body.get("device_code").and_then(Value::as_str) else {
        let err_msg = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(CliError::conflict(
            "login_device_failed",
            format!("failed requesting device code: {err_msg}"),
        ));
    };
    let user_code = body.get("user_code").and_then(Value::as_str).unwrap_or("");
    let uri = body
        .get("verification_uri")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{base}/device"));
    let interval = body
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(3);
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(900);

    eprintln!("Visit {uri} and enter code: {user_code}");
    let deadline = Instant::now() + Duration::from_secs(expires_in);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(interval));
        let (st, tbody) = curl_json_post(
            &format!("{base}/v2/auth/token"),
            &json!({
                "device_code": device_code,
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            }),
        )?;
        if let Some(token) = tbody.get("access_token").and_then(Value::as_str) {
            let account = tbody.get("account").cloned().unwrap_or_else(|| json!({}));
            let login = account.get("login").and_then(Value::as_str).unwrap_or("");
            let saved = json!({
                "token": token,
                "account_id": account.get("id").and_then(Value::as_str).unwrap_or(""),
                "login": login,
                "relay_url": effective_url,
            });
            save_account_json(&saved)?;
            let out = json!({
                "logged_in": true,
                "login": login,
                "relay_url": effective_url,
            });
            if as_json || compact {
                print_json(&ok_envelope(out, None), compact);
            } else {
                println!("Signed in as {login}");
            }
            return Ok(());
        }
        let err = tbody.get("error").and_then(Value::as_str).unwrap_or("");
        if err == "authorization_pending" {
            continue;
        }
        if err == "expired_token" {
            return Err(CliError::timeout("device code expired"));
        }
        return Err(CliError::conflict(
            "login_denied",
            format!(
                "authorization failed: {}",
                if err.is_empty() {
                    st.to_string()
                } else {
                    err.to_string()
                }
            ),
        ));
    }
    Err(CliError::timeout("device code expired"))
}

pub fn cmd_logout(as_json: bool, compact: bool) -> Result<(), CliError> {
    let path = account_path();
    let had_account = path.is_file();
    if had_account {
        let _ = fs::remove_file(&path);
    }
    let data = json!({
        "logged_out": true,
        "had_account": had_account,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Logged out.");
    }
    Ok(())
}

pub fn cmd_whoami(as_json: bool, compact: bool) -> Result<(), CliError> {
    let path = account_path();
    let raw = fs::read_to_string(&path).ok();
    let val: Value = raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    let logged_in = val
        .get("token")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty());
    let data = json!({
        "logged_in": logged_in,
        "account_id": val.get("account_id").cloned().unwrap_or(Value::Null),
        "login": val.get("login").cloned().unwrap_or(Value::Null),
        "relay_url": val.get("relay_url").cloned().unwrap_or(Value::Null),
        "account_path": path,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else if logged_in {
        println!(
            "{} ({})",
            data["login"].as_str().unwrap_or(""),
            data["relay_url"].as_str().unwrap_or("")
        );
    } else {
        println!("Not signed in.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_running_version_never_fabricates_cli_version() {
        assert_eq!(extract_running_version(None), None);
        assert_eq!(extract_running_version(Some(&json!({}))), None);
        assert_eq!(
            extract_running_version(Some(&json!({"version": "  "}))),
            None
        );
        assert_eq!(
            extract_running_version(Some(&json!({"version": "1.0.18"}))),
            Some("1.0.18".to_string())
        );
    }

    fn temp_test_dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "corral-launchd-test-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn render_launchd_plist_embeds_exe_path_and_app_association() {
        let xml = render_launchd_plist_with_association(
            Path::new("/opt/homebrew/bin/corral"),
            "/opt/homebrew/bin:/usr/bin:/bin",
            Path::new("/tmp/corral-test-home"),
            Some(APP_BUNDLE_IDENTIFIER),
        );
        assert!(xml.contains("<key>AssociatedBundleIdentifiers</key>\n\t<array>\n\t\t<string>com.caozc.corral</string>\n\t</array>"));
        assert!(xml.contains("<string>/opt/homebrew/bin/corral</string>"));
        assert!(xml.contains("<string>/opt/homebrew/bin:/usr/bin:/bin</string>"));
        assert!(xml.contains("<string>serve</string>"));
        assert!(xml.contains("<key>ProcessType</key>\n\t<string>Interactive</string>"));
        assert!(xml.contains("<key>SoftResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>4096</integer>"));
    }

    #[test]
    fn render_launchd_plist_omits_association_for_cli_only_install() {
        let xml = render_launchd_plist_with_association(
            Path::new("/Users/example/.local/bin/corral"),
            "/usr/bin:/bin",
            Path::new("/Users/example"),
            None,
        );
        assert!(!xml.contains("AssociatedBundleIdentifiers"));
        assert!(xml.contains("<string>com.x0c.corral.remote</string>"));
        assert!(xml.contains("<string>/Users/example/.local/bin/corral</string>"));
    }

    #[test]
    fn sync_launchd_plist_migrates_old_plist_once_and_is_idempotent() {
        let dir = temp_test_dir("upgrade");
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let plist_path = launchd_plist_path_in(&home);
        let exe = Path::new("/Users/example/.local/bin/corral");
        let path_env = "/usr/bin:/bin";
        let old_xml = render_launchd_plist_with_association(exe, path_env, &home, None);
        fs::create_dir_all(plist_path.parent().unwrap()).unwrap();
        fs::write(&plist_path, &old_xml).unwrap();

        let (path, changed) = sync_launchd_plist_at(
            &plist_path,
            exe,
            path_env,
            &home,
            Some(APP_BUNDLE_IDENTIFIER),
        )
        .unwrap();
        assert_eq!(path, plist_path);
        assert!(changed);
        let migrated = fs::read_to_string(&plist_path).unwrap();
        assert!(migrated.contains("<key>AssociatedBundleIdentifiers</key>"));
        assert!(migrated.contains("<string>com.caozc.corral</string>"));
        assert_eq!(
            plan_launchd_action(Some(42), changed, false, false, true),
            LaunchdAction::ReloadPlist
        );

        let (_, changed_again) = sync_launchd_plist_at(
            &plist_path,
            exe,
            path_env,
            &home,
            Some(APP_BUNDLE_IDENTIFIER),
        )
        .unwrap();
        assert!(!changed_again);
        assert_eq!(fs::read_to_string(&plist_path).unwrap(), migrated);
        assert_eq!(
            plan_launchd_action(Some(42), changed_again, false, false, true),
            LaunchdAction::None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_launchd_plist_preserves_cli_only_plist_without_restart() {
        let dir = temp_test_dir("standalone");
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let plist_path = launchd_plist_path_in(&home);
        let exe = Path::new("/Users/example/.local/bin/corral");
        let path_env = "/usr/bin:/bin";
        let old_xml = render_launchd_plist_with_association(exe, path_env, &home, None);
        fs::create_dir_all(plist_path.parent().unwrap()).unwrap();
        fs::write(&plist_path, &old_xml).unwrap();

        let (_, changed) = sync_launchd_plist_at(&plist_path, exe, path_env, &home, None).unwrap();
        assert!(!changed);
        assert_eq!(fs::read_to_string(&plist_path).unwrap(), old_xml);
        assert!(!fs::read_to_string(&plist_path)
            .unwrap()
            .contains("AssociatedBundleIdentifiers"));
        assert_eq!(
            plan_launchd_action(Some(7), changed, false, false, true),
            LaunchdAction::None
        );

        // If the app was removed later, the stale association is removed exactly once.
        let associated = render_launchd_plist_with_association(
            exe,
            path_env,
            &home,
            Some(APP_BUNDLE_IDENTIFIER),
        );
        fs::write(&plist_path, &associated).unwrap();
        let (_, changed) = sync_launchd_plist_at(&plist_path, exe, path_env, &home, None).unwrap();
        assert!(changed);
        assert!(!fs::read_to_string(&plist_path)
            .unwrap()
            .contains("AssociatedBundleIdentifiers"));
        let (_, changed_again) =
            sync_launchd_plist_at(&plist_path, exe, path_env, &home, None).unwrap();
        assert!(!changed_again);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launchd_plan_avoids_duplicate_jobs_and_unnecessary_restarts() {
        assert_eq!(
            plan_launchd_action(None, false, false, false, false),
            LaunchdAction::Bootstrap
        );
        assert_eq!(
            plan_launchd_action(None, false, false, false, true),
            LaunchdAction::Kickstart
        );
        assert_eq!(
            plan_launchd_action(Some(1), false, false, false, true),
            LaunchdAction::None
        );
        assert_eq!(
            plan_launchd_action(Some(1), false, false, true, true),
            LaunchdAction::RestartInPlace
        );
        assert_eq!(
            plan_launchd_action(Some(1), true, false, false, true),
            LaunchdAction::ReloadPlist
        );
        assert_eq!(
            plan_launchd_action(None, true, false, false, false),
            LaunchdAction::ReloadPlist
        );
    }

    #[test]
    fn permission_association_drift_is_detected() {
        let dir = temp_test_dir("assoc-check");
        let home = dir.join("home");
        let old =
            render_launchd_plist_with_association(Path::new("/bin/corral"), "/bin", &home, None);
        let app = render_launchd_plist_with_association(
            Path::new("/bin/corral"),
            "/bin",
            &home,
            Some(APP_BUNDLE_IDENTIFIER),
        );
        assert!(plist_matches_permission_association(&old, None));
        assert!(!plist_matches_permission_association(
            &old,
            Some(APP_BUNDLE_IDENTIFIER)
        ));
        assert!(plist_matches_permission_association(
            &app,
            Some(APP_BUNDLE_IDENTIFIER)
        ));
        assert!(!plist_matches_permission_association(&app, None));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn genuine_app_detection_requires_developer_id_bundle_and_team() {
        let dir = temp_test_dir("app-detect");
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let user_app = home.join("Applications").join("Corral.app");
        fs::create_dir_all(&user_app).unwrap();
        let detected = detect_genuine_corral_app_with(&home, |path| {
            (path == user_app).then(|| InstalledCorralApp {
                path: path.to_path_buf(),
                team_id: "TEAM".to_string(),
            })
        });
        assert_eq!(detected.unwrap().path, user_app);
        assert!(detect_genuine_corral_app_with(&home, |_| None).is_none());
        assert!(parse_codesign_developer_id(
            "Identifier=com.caozc.corral\nAuthority=Developer ID Application: Example\nTeamIdentifier=SHZQ3MWP3B"
        )
        .is_some());
        assert!(parse_codesign_developer_id(
            "Identifier=com.caozc.corral\nAuthority=Developer ID Application: Example\nTeamIdentifier=OTHERTEAM"
        )
        .is_none());
        assert!(parse_codesign_developer_id(
            "Identifier=com.caozc.corral\nSignature=adhoc\nTeamIdentifier=not set"
        )
        .is_none());
        assert!(parse_codesign_developer_id(
            "Identifier=com.example.fake\nAuthority=Developer ID Application: Example\nTeamIdentifier=TEAM"
        )
        .is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn detects_installed_genuine_corral_app_when_present() {
        if !Path::new("/Applications/Corral.app").is_dir() {
            return;
        }
        let home = corral_core::paths::home_dir();
        assert!(detect_genuine_corral_app_in(&home).is_some());
        assert_eq!(
            associated_bundle_identifier_for(&home),
            Some(APP_BUNDLE_IDENTIFIER)
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_has_no_launchd_autostart_or_app_association() {
        let dir = temp_test_dir("non-mac");
        assert!(!autostart_is_installed());
        assert_eq!(associated_bundle_identifier_for(&dir), None);
        migrate_launchd_plist_permission_association_if_needed();
        assert!(!dir
            .join("Library/LaunchAgents/com.x0c.corral.remote.plist")
            .exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
