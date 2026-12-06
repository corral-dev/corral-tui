//! Background update check, dismissed-for-today state, and upgrade restart request.

use crate::infra::data::cache_dir;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOffer {
    pub latest: String,
    pub channel: String,
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeRestartPlan {
    pub version: String,
    pub channel: String,
}

#[derive(Default, Serialize, Deserialize)]
struct DismissState {
    #[serde(default)]
    dismissed_version: String,
    #[serde(default)]
    dismissed_day: String,
}

pub fn update_state_path() -> PathBuf {
    cache_dir().join("update.json")
}

pub fn parse_version_tuple(raw: &str) -> Vec<u64> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let mut parts = Vec::new();
    for seg in trimmed.split(['.', '-', '+']) {
        let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        if let Ok(n) = digits.parse::<u64>() {
            parts.push(n);
        }
    }
    if parts.is_empty() {
        parts.push(0);
    }
    parts
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    let a = parse_version_tuple(latest);
    let b = parse_version_tuple(current);
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av != bv {
            return av > bv;
        }
    }
    false
}

fn today_key() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

pub fn is_dismissed_today_at(path: &Path, version: &str, day: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(st) = serde_json::from_str::<DismissState>(&raw) else {
        return false;
    };
    !version.is_empty() && st.dismissed_version == version && st.dismissed_day == day
}

pub fn mark_dismissed_at(path: &Path, version: &str, day: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let st = DismissState {
        dismissed_version: version.to_string(),
        dismissed_day: day.to_string(),
    };
    if let Ok(json) = serde_json::to_string(&st) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

pub fn mark_dismissed_today(version: &str) {
    mark_dismissed_at(&update_state_path(), version, &today_key());
}

pub fn detect_install_channel() -> String {
    if let Ok(exe) = std::env::current_exe() {
        let s = exe.to_string_lossy();
        if s.contains("/Cellar/") || s.contains("/homebrew/") || s.contains("linuxbrew") {
            return "brew".to_string();
        }
        if s.contains("/target/debug/") || s.contains("/target/release/") {
            return "dev".to_string();
        }
    }
    "script".to_string()
}

pub fn check_for_update_blocking() -> Option<UpdateOffer> {
    if std::env::var("CORRAL_DISABLE_UPDATE_CHECK")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    {
        return None;
    }
    let channel = detect_install_channel();
    if channel == "dev" {
        return None;
    }
    let current = env!("CARGO_PKG_VERSION");

    // Prefer `corral update --status --json` when available, otherwise query GitHub releases.
    if let Ok(out) = Command::new("corral")
        .args(["update", "--status", "--json"])
        .output()
    {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let data = val.get("data").unwrap_or(&val);
                let latest = data
                    .get("latest_version")
                    .or_else(|| data.get("latest"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .trim_start_matches(['v', 'V'])
                    .to_string();
                let ch = data
                    .get("channel")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&channel)
                    .to_string();
                let available = data
                    .get("update_available")
                    .and_then(|v| v.as_bool())
                    .unwrap_or_else(|| !latest.is_empty() && is_newer_version(&latest, current));
                if available && !latest.is_empty() && ch != "dev" {
                    if is_dismissed_today_at(&update_state_path(), &latest, &today_key()) {
                        return None;
                    }
                    return Some(UpdateOffer {
                        latest,
                        channel: ch,
                        ready: true,
                    });
                }
            }
        }
    }

    // Fallback: bounded 3s GitHub release check via curl.
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "3",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: corral-tui-updater",
            "https://api.github.com/repos/x0c/corral/releases/latest",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let tag = val.get("tag_name").and_then(|v| v.as_str())?;
    let latest = tag.trim().trim_start_matches(['v', 'V']).to_string();
    if latest.is_empty() || !is_newer_version(&latest, current) {
        return None;
    }
    if is_dismissed_today_at(&update_state_path(), &latest, &today_key()) {
        return None;
    }
    Some(UpdateOffer {
        latest,
        channel,
        ready: false,
    })
}

pub fn execute_upgrade_and_restart(plan: &UpgradeRestartPlan) {
    let _ = Command::new("corral").arg("update").status();
    if let Ok(exe) = std::env::current_exe() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let _ = Command::new(exe).args(args).status();
    }
    let _ = &plan.version;
    let _ = &plan.channel;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_cleanly() {
        assert!(is_newer_version("1.0.19", "1.0.18"));
        assert!(is_newer_version("v1.1.0", "1.0.99"));
        assert!(!is_newer_version("1.0.18", "1.0.18"));
        assert!(!is_newer_version("1.0.17", "1.0.18"));
    }

    #[test]
    fn dismiss_state_persists_per_version_and_day() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-update-dismiss-{nanos}.json"));
        assert!(!is_dismissed_today_at(&path, "1.0.19", "2026-12-06"));
        mark_dismissed_at(&path, "1.0.19", "2026-12-06");
        assert!(is_dismissed_today_at(&path, "1.0.19", "2026-12-06"));
        assert!(!is_dismissed_today_at(&path, "1.0.20", "2026-12-06"));
        assert!(!is_dismissed_today_at(&path, "1.0.19", "2026-12-07"));
        let _ = std::fs::remove_file(path);
    }
}
