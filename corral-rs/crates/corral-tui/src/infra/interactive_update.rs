//! In-app update worker. Download and validation remain abortable until the
//! installation gate commits; mutating operations are never retried silently.

use super::updater::{
    apply_staged_dir, clear_update_error, current_release_target, is_newer_version,
    is_version_staged_in, normalize_version, record_update_error, resolve_relaunch_exe,
    stage_update_for_user, staged_version_dir, staging_root_dir, UpgradeRestartPlan,
};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

const PENDING: u8 = 0;
const CANCELLED: u8 = 1;
const COMMITTING: u8 = 2;

#[derive(Clone, Debug, Default)]
pub struct InstallGate(Arc<AtomicU8>);

impl InstallGate {
    pub fn cancel(&self) -> bool {
        self.0
            .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == CANCELLED
    }

    pub fn committing(&self) -> bool {
        self.0.load(Ordering::Acquire) == COMMITTING
    }

    fn begin_install(&self) -> bool {
        self.0
            .compare_exchange(PENDING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Check,
    Download,
    VerifyFiles,
    Install,
    SlowInstall,
    VerifyInstalled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyToRestart {
    pub exe: PathBuf,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateResult {
    Installed(ReadyToRestart),
    Failed(String),
    Cancelled,
}

fn checked_version(text: &str) -> Option<String> {
    let clean = normalize_version(text);
    let parts: Vec<_> = clean.split('.').collect();
    (parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u32>().is_ok()
        }))
    .then_some(clean)
}

fn probe_version(exe: &Path) -> Result<String, String> {
    let mut child = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Cannot read installed binary version: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                return Err("Installed binary could not report its version".into());
            }
            let output = child.wait_with_output().map_err(|e| e.to_string())?;
            return String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .find_map(checked_version)
                .ok_or_else(|| "Installed binary did not return a valid version".into());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Version verification timed out".into());
        }
        thread::sleep(Duration::from_millis(30));
    }
}

fn verify_target(exe: &Path, expected: &str) -> Result<String, String> {
    let observed = probe_version(exe)?;
    if is_newer_version(expected, &observed) {
        Err(format!(
            "TUI is still at v{observed}; expected v{expected} or newer"
        ))
    } else {
        Ok(observed)
    }
}

fn brew_once(on_phase: &mut impl FnMut(UpdatePhase)) -> Result<(), String> {
    // Do not use the normal CLI updater here: it can retry Homebrew, sync other
    // plugins or restart the running host. Keep the old keg available to active sessions.
    let mut command = Command::new("brew");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .args(["upgrade", "--formula", "x0c/tap/corral"])
        .env_remove("HOMEBREW_NO_AUTO_UPDATE")
        .env("HOMEBREW_NO_INSTALL_CLEANUP", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start Homebrew: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(35);
    let mut slow_reported = false;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return if status.success() {
                Ok(())
            } else {
                Err(format!(
                    "Homebrew failed ({status}); run brew upgrade x0c/tap/corral for details"
                ))
            };
        }
        if !slow_reported && Instant::now() >= deadline {
            slow_reported = true;
            on_phase(UpdatePhase::SlowInstall);
        }
        // Terminating Homebrew after it starts replacing files isn't safe.
        thread::sleep(Duration::from_millis(120));
    }
}

pub fn run(
    plan: &UpgradeRestartPlan,
    gate: &InstallGate,
    on_phase: impl FnMut(UpdatePhase),
) -> UpdateResult {
    let result = run_inner(plan, gate, on_phase);
    match result {
        Ok(ready) => {
            clear_update_error();
            UpdateResult::Installed(ready)
        }
        Err(_) if gate.cancelled() => UpdateResult::Cancelled,
        Err(err) => {
            record_update_error(&err);
            UpdateResult::Failed(err)
        }
    }
}

fn run_inner(
    plan: &UpgradeRestartPlan,
    gate: &InstallGate,
    mut phase: impl FnMut(UpdatePhase),
) -> Result<ReadyToRestart, String> {
    let expected = checked_version(&plan.version)
        .ok_or_else(|| "The update feed returned an invalid version".to_string())?;
    if !matches!(plan.channel.as_str(), "brew" | "script") {
        return Err("This local/source build must be rebuilt manually".into());
    }
    let original =
        std::env::current_exe().map_err(|e| format!("Cannot locate running TUI: {e}"))?;
    let root = staging_root_dir();
    std::fs::create_dir_all(&root).map_err(|e| format!("Cannot create update cache: {e}"))?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("interactive.lock"))
        .map_err(|e| format!("Cannot lock the install directory: {e}"))?;
    lock.try_lock()
        .map_err(|_| "Another Corral is updating; wait for it to finish, then retry".to_string())?;

    phase(UpdatePhase::Check);
    let existing = resolve_relaunch_exe(plan, &original);
    if let Ok(version) = verify_target(&existing, &expected) {
        return Ok(ReadyToRestart {
            exe: existing,
            version,
        });
    }
    if gate.cancelled() {
        return Err("cancelled".into());
    }
    if plan.channel == "script" {
        let target =
            current_release_target().ok_or("This platform has no automatic update bundle")?;
        let cached = staged_version_dir(&root, &expected);
        let cache_ok = is_version_staged_in(&root, &expected, target)
            && super::updater::validate_staged_binaries(&cached, target).is_ok();
        let staged = if cache_ok {
            cached
        } else {
            if cached.exists() {
                // Only the validated version's own cache directory, never the
                // user's installed files or another worker's partial download.
                std::fs::remove_dir_all(&cached)
                    .map_err(|e| format!("Cannot clear invalid update cache: {e}"))?;
            }
            phase(UpdatePhase::Download);
            stage_update_for_user(
                &expected,
                || gate.cancelled(),
                || phase(UpdatePhase::VerifyFiles),
            )?
        };
        phase(UpdatePhase::VerifyFiles);
        let preflight = (|| {
            super::updater::validate_staged_binaries(&staged, target)?;
            let candidate = super::updater::find_staged_tui(&staged, target)
                .ok_or("Update package is missing its TUI binary")?;
            let candidate_version = probe_version(&candidate)?;
            if candidate_version != expected {
                return Err(format!(
                    "Update bundle contains v{candidate_version}, expected v{expected}"
                ));
            }
            if let Some(cli) = super::updater::find_staged_cli(&staged, target) {
                let cli_version = probe_version(&cli)?;
                if cli_version != expected {
                    return Err(format!(
                        "Update bundle contains CLI v{cli_version}, expected v{expected}"
                    ));
                }
            }
            Ok(())
        })();
        if let Err(error) = preflight {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(error);
        }
        if !gate.begin_install() {
            return Err("cancelled".into());
        }
        phase(UpdatePhase::Install);
        apply_staged_dir(&staged, &original)?;
        phase(UpdatePhase::VerifyInstalled);
        let version = verify_target(&original, &expected)?;
        // Keep the checksummed package until this exact installed version was verified.
        let _ = std::fs::remove_dir_all(staged);
        return Ok(ReadyToRestart {
            exe: original,
            version,
        });
    }

    if !gate.begin_install() {
        return Err("cancelled".into());
    }
    phase(UpdatePhase::Install);
    brew_once(&mut phase)?;
    phase(UpdatePhase::VerifyInstalled);
    let exe = resolve_relaunch_exe(plan, &original);
    let version = verify_target(&exe, &expected)
        .map_err(|e| format!("{e}; run brew update then retry this update"))?;
    Ok(ReadyToRestart { exe, version })
}

/// The direct-launch argv was a one-shot request already consumed at startup.
pub fn restart_args(mut original: Vec<String>, active_pane: Option<&str>) -> Vec<String> {
    if let Some(index) = original.iter().position(|s| s == "--direct-launch") {
        let end = (index + 1..(index + 3).min(original.len()))
            .take_while(|&i| !original[i].starts_with("--"))
            .last()
            .map_or(index + 1, |last| last + 1);
        original.drain(index..end);
        if !original.iter().any(|s| s == "--tmux") {
            if let Some(pane) = active_pane.filter(|p| !p.starts_with("__")) {
                original.extend(["--tmux".into(), pane.into()]);
            }
        }
    }
    original
}

/// Terminal ownership has already been restored by main. No installs or
/// network requests are performed here; even a local exec failure stays visible.
pub fn restart(ready: &ReadyToRestart, args: &[String]) -> Result<(), String> {
    verify_target(&ready.exe, &ready.version)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = Command::new(&ready.exe).args(args).exec();
        Err(format!(
            "Cannot reopen Corral: {error}; open a new terminal and run corral tui"
        ))
    }
    #[cfg(not(unix))]
    Command::new(&ready.exe)
        .args(args)
        .status()
        .map_err(|e| format!("Cannot reopen Corral: {e}; open a new terminal and run corral tui"))
        .and_then(|s| {
            if s.success() {
                Ok(())
            } else {
                Err(format!("Corral exited after reopening ({s})"))
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_commit_exclude_each_other() {
        let a = InstallGate::default();
        assert!(a.cancel());
        assert!(!a.begin_install());
        let b = InstallGate::default();
        assert!(b.begin_install());
        assert!(!b.cancel());
        assert!(b.committing());
    }

    #[test]
    fn restart_does_not_repeat_original_direct_launch() {
        let original = vec![
            "--theme".into(),
            "dark".into(),
            "--direct-launch".into(),
            "pi".into(),
            "/tmp/project".into(),
        ];
        assert_eq!(
            restart_args(original, Some("corral-pi-existing")),
            ["--theme", "dark", "--tmux", "corral-pi-existing"]
        );
        let ordinary = vec![
            "--theme".into(),
            "light".into(),
            "--focus".into(),
            "session".into(),
        ];
        assert_eq!(restart_args(ordinary.clone(), Some("ignored")), ordinary);
    }

    #[test]
    fn rejects_non_versions_and_directory_shapes() {
        assert_eq!(checked_version("v1.2.3").as_deref(), Some("1.2.3"));
        assert!(checked_version("1.2.3/foo").is_none());
        assert!(checked_version("../9.9.9").is_none());
    }
}
