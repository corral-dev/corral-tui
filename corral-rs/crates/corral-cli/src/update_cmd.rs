#[allow(unused_imports)]
use crate::*;

pub(crate) fn find_tui_binary() -> Option<PathBuf> {
    // 1. Check sibling binary next to invoked argv0 (handles symlinks like ~/.local/bin/corral)
    if let Some(arg0) = std::env::args_os().next() {
        let arg0_path = PathBuf::from(arg0);
        if let Some(dir) = arg0_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let sibling = dir.join("corral-tui-rs");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    // 2. Check sibling binary next to current_exe (and canonicalized target)
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("corral-tui-rs");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        if let Ok(canon) = std::fs::canonicalize(&exe) {
            if let Some(dir) = canon.parent() {
                let sibling = dir.join("corral-tui-rs");
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }
    }
    // 3. Search PATH
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("corral-tui-rs");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // 4. Standard user install location
    let home = std::env::var("HOME").ok()?;
    let local_bin = PathBuf::from(&home).join(".local/bin/corral-tui-rs");
    if local_bin.is_file() {
        return Some(local_bin);
    }
    None
}

pub(crate) fn launch_tui(args: &[String]) -> Result<()> {
    corral_core::schedprio::boost_interactive();
    if !args.iter().any(|a| a == "--demo" || a == "--read-only") {
        let _ = corral_core::plugins::ensure_default_plugins_installed();
    }
    let Some(bin) = find_tui_binary() else {
        bail!(
            "corral-tui-rs binary not found next to corral, on PATH, or in ~/.local/bin; reinstall via install.sh or build the workspace (`cargo build --release --workspace`)"
        );
    };
    let status = Command::new(bin).args(args).status()?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

pub(crate) fn detect_install_channel(exe: &std::path::Path) -> (&'static str, bool) {
    if let Ok(override_ch) = std::env::var("CORRAL_CHANNEL") {
        match override_ch.trim().to_ascii_lowercase().as_str() {
            "dev" => return ("dev", true),
            "brew" => return ("brew", false),
            "script" => return ("script", false),
            _ => {}
        }
    }
    let resolved = std::fs::canonicalize(exe)
        .unwrap_or_else(|_| exe.to_path_buf())
        .to_string_lossy()
        .into_owned();
    if resolved.contains("/target/debug/") || resolved.contains("/target/release/") {
        ("dev", true)
    } else if resolved.contains("/Cellar/")
        || resolved.contains("/homebrew/")
        || resolved.contains("/linuxbrew/")
    {
        ("brew", false)
    } else {
        ("script", false)
    }
}

pub(crate) fn build_update_status_payload(exe: &std::path::Path) -> serde_json::Value {
    let (channel, editable_like) = detect_install_channel(exe);
    json!({
        "ok": true,
        "cli": {
            "version": env!("CARGO_PKG_VERSION"),
            "channel": channel,
            "editable_like": editable_like,
            "executable": exe.display().to_string(),
        }
    })
}

pub(crate) fn parse_ver_tuple(text: &str) -> Option<Vec<u32>> {
    let clean = text.trim().trim_start_matches(['v', 'V']);
    let mut nums = Vec::new();
    for seg in clean.split('.') {
        let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        nums.push(digits.parse::<u32>().ok()?);
    }
    (!nums.is_empty()).then_some(nums)
}

pub(crate) fn brew_installed_version() -> Option<Vec<u32>> {
    let out = Command::new("brew")
        .args(["list", "--versions", "x0c/tap/corral"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .skip(1)
        .filter_map(parse_ver_tuple)
        .max()
}

pub(crate) fn run_update_command(
    status: bool,
    target_version: Option<String>,
    no_mac: bool,
    as_json: bool,
    compact: bool,
) -> Result<()> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("corral"));
    let (channel, editable_like) = detect_install_channel(&exe);
    if status {
        let payload = build_update_status_payload(&exe);
        if as_json || compact {
            print_json(&payload, compact);
        } else {
            println!(
                "corral {} (channel: {}, editable_like: {}, executable: {})",
                env!("CARGO_PKG_VERSION"),
                channel,
                editable_like,
                exe.display()
            );
        }
        return Ok(());
    }

    if editable_like {
        let msg = "corral is running from a local dev build; rebuild with `cargo build --release --workspace` instead of auto-updating";
        if as_json || compact {
            print_json(
                &json!({ "ok": false, "message": msg, "channel": channel }),
                compact,
            );
            std::process::exit(1);
        }
        bail!("{msg}");
    }

    let mut env_pairs: Vec<(&str, String)> = Vec::new();
    if no_mac || std::env::var("CORRAL_UPDATE_NO_MAC").as_deref() == Ok("1") {
        env_pairs.push(("CORRAL_UPDATE_NO_MAC", "1".to_string()));
    }

    let out = if channel == "brew" {
        let before_ver = brew_installed_version();
        let run_brew_upgrade = || -> std::io::Result<std::process::Output> {
            let mut cmd = Command::new("brew");
            cmd.env_remove("HOMEBREW_NO_AUTO_UPDATE");
            cmd.args(["upgrade", "x0c/tap/corral"]);
            for (k, v) in &env_pairs {
                cmd.env(k, v);
            }
            cmd.output()
        };
        let mut res = run_brew_upgrade()?;
        if res.status.success() {
            let after_ver = brew_installed_version();
            let target_ver = target_version.as_deref().and_then(parse_ver_tuple);
            let did_not_advance = match (&before_ver, &after_ver, &target_ver) {
                (_, Some(after), Some(tgt)) => after < tgt,
                (Some(before), Some(after), None) => after <= before,
                _ => false,
            };
            if did_not_advance {
                let mut upd = Command::new("brew");
                upd.env_remove("HOMEBREW_NO_AUTO_UPDATE");
                upd.arg("update");
                let _ = upd.output();
                res = run_brew_upgrade()?;
                let final_ver = brew_installed_version();
                let still_behind = match (&before_ver, &final_ver, &target_ver) {
                    (_, Some(after), Some(tgt)) => after < tgt,
                    (Some(before), Some(after), None) => after <= before,
                    _ => false,
                };
                if res.status.success() && still_behind {
                    let msg = "brew upgrade did not advance the installed version; run `brew update && brew upgrade x0c/tap/corral` manually";
                    if as_json || compact {
                        print_json(&json!({ "ok": false, "message": msg }), compact);
                        std::process::exit(1);
                    }
                    bail!("{msg}");
                }
            }
        }
        res
    } else {
        let normalized = target_version
            .as_deref()
            .map(|v| v.trim().trim_start_matches(['v', 'V']).to_string())
            .filter(|v| !v.is_empty());
        let script = if let Some(ref ver) = normalized {
            format!(
                r#"set -euo pipefail; tmp="$(mktemp -t corral-install.XXXXXX)"; trap 'rm -f "$tmp"' EXIT; if curl -fsSL "https://raw.githubusercontent.com/corral-dev/corral-tui/v{ver}/install.sh" -o "$tmp" 2>/dev/null; then CORRAL_VERSION="v{ver}" bash "$tmp"; else CORRAL_VERSION="v{ver}" bash <(curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh); fi"#
            )
        } else {
            "set -euo pipefail; curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh | bash".to_string()
        };
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-c", &script]);
        for (k, v) in &env_pairs {
            cmd.env(k, v);
        }
        cmd.output()?
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let msg = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "update failed".to_string()
        };
        if as_json || compact {
            print_json(&json!({ "ok": false, "message": msg }), compact);
            std::process::exit(1);
        }
        bail!("{msg}");
    }

    if let Some(new_corral) = corral_core::shell_env::which("corral") {
        let _ = Command::new(new_corral)
            .args(["plugin", "sync", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    remote_cli::restart_if_running_via_installed_exe();

    if as_json || compact {
        print_json(
            &json!({
                "ok": true,
                "channel": channel,
                "target_version": target_version,
            }),
            compact,
        );
    } else {
        println!("corral updated successfully via {channel}");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BinaryFingerprint {
    canonical: PathBuf,
    len: u64,
    mtime: Option<std::time::SystemTime>,
}

pub(crate) fn binary_fingerprint(path: &std::path::Path) -> Option<BinaryFingerprint> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    Some(BinaryFingerprint {
        canonical,
        len: meta.len(),
        mtime: meta.modified().ok(),
    })
}

pub(crate) fn probe_binary_version(path: &std::path::Path) -> Option<String> {
    let out = Command::new(path).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for token in text.split_whitespace() {
        let candidate = token.trim_start_matches(['v', 'V']);
        if parse_ver_tuple(candidate).is_some() {
            return Some(candidate.to_string());
        }
    }
    None
}
