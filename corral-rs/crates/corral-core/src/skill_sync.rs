//! External skill synchronization adapter for Corral plugins (port of `corral.skill_sync`).
//!
//! Delegates plugin skill distribution across runtimes to:
//! 1. `agentsync skill` (standalone Go binary, covers 26+ runtimes)
//! 2. `skills` binary (or opt-in `CORRAL_SKILL_SYNC_BACKEND=npx-skills`)
//! 3. Graceful skip with an install hint when no backend is installed.

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paths::corral_env;
use crate::shell_env;

pub const OWNER_PREFIX: &str = "corral-plugin:";
pub const ENV_BACKEND_SUFFIX: &str = "SKILL_SYNC_BACKEND";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillSyncResult {
    pub backend: String,
    pub action: String,
    pub status: String,
    pub skills: Vec<String>,
    pub actions: Vec<Value>,
    pub conflicts: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn owner_for_plugin(plugin_name: &str) -> String {
    format!("{OWNER_PREFIX}{plugin_name}")
}

/// Returns valid skill folder names under `skills_dir`.
pub fn discover_skill_names(skills_dir: Option<&Path>) -> Vec<String> {
    let Some(root) = skills_dir else {
        return Vec::new();
    };
    if !root.is_dir() {
        return Vec::new();
    }
    if root.join("SKILL.md").is_file() {
        return root
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default();
    }
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut dirs: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && !p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with('.'))
            })
            .collect();
        dirs.sort();
        for dir in dirs {
            if dir.join("SKILL.md").is_file() {
                if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

fn agentsync_supports_skill(exe: &Path) -> bool {
    Command::new(exe)
        .args(["skill", "--help"])
        .env("PATH", shell_env::resolved_path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Selects the configured or available external skill sync backend: `(name, base_argv)`.
pub fn resolve_backend() -> (String, Vec<String>) {
    let pref = corral_env(ENV_BACKEND_SUFFIX)
        .unwrap_or_else(|| "auto".to_string())
        .trim()
        .to_ascii_lowercase();
    let pref = match pref.as_str() {
        "auto" | "agentsync" | "skills" | "npx-skills" | "none" => pref.as_str(),
        _ => "auto",
    };

    if pref == "none" {
        return ("none".to_string(), Vec::new());
    }
    if matches!(pref, "auto" | "agentsync") {
        if let Some(exe) = shell_env::which("agentsync") {
            if agentsync_supports_skill(&exe) {
                return ("agentsync".to_string(), vec![exe.display().to_string()]);
            }
        }
        if pref == "agentsync" {
            return ("none".to_string(), Vec::new());
        }
    }
    if matches!(pref, "auto" | "skills") {
        if let Some(exe) = shell_env::which("skills") {
            return ("skills".to_string(), vec![exe.display().to_string()]);
        }
        if pref == "skills" {
            return ("none".to_string(), Vec::new());
        }
    }
    if pref == "npx-skills" {
        if let Some(npx) = shell_env::which("npx") {
            return (
                "npx-skills".to_string(),
                vec![
                    npx.display().to_string(),
                    "--yes".to_string(),
                    "skills".to_string(),
                ],
            );
        }
        return ("none".to_string(), Vec::new());
    }
    ("none".to_string(), Vec::new())
}

fn missing_backend_result(action: &str, names: Vec<String>) -> SkillSyncResult {
    SkillSyncResult {
        backend: "none".to_string(),
        action: action.to_string(),
        status: "skipped".to_string(),
        skills: names,
        actions: Vec::new(),
        conflicts: Vec::new(),
        hint: Some(
            "Install agentsync (brew install --cask x0c/tap/agentsync) to auto-sync plugin skills across coding-agent runtimes."
                .to_string(),
        ),
        error: None,
    }
}

fn run_agentsync(cmd: &[String], action: &str, names: Vec<String>) -> SkillSyncResult {
    let out = Command::new(&cmd[0])
        .args(&cmd[1..])
        .env("PATH", shell_env::resolved_path())
        .output();
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            return SkillSyncResult {
                backend: "agentsync".to_string(),
                action: action.to_string(),
                status: "error".to_string(),
                skills: names,
                actions: Vec::new(),
                conflicts: Vec::new(),
                hint: None,
                error: Some(e.to_string()),
            };
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Ok(payload) = serde_json::from_str::<Value>(stdout.trim()) {
        let conflicts = payload
            .get("conflicts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let ok = payload
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(out.status.success());
        let status = if ok {
            "applied"
        } else if !conflicts.is_empty() {
            "conflict"
        } else {
            "error"
        };
        let actions = payload
            .get("actions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return SkillSyncResult {
            backend: "agentsync".to_string(),
            action: action.to_string(),
            status: status.to_string(),
            skills: names,
            actions,
            conflicts,
            hint: None,
            error: (!ok)
                .then(|| String::from_utf8_lossy(&out.stderr).trim().to_string())
                .filter(|s| !s.is_empty()),
        };
    }
    SkillSyncResult {
        backend: "agentsync".to_string(),
        action: action.to_string(),
        status: if out.status.success() {
            "applied".to_string()
        } else {
            "error".to_string()
        },
        skills: names,
        actions: Vec::new(),
        conflicts: Vec::new(),
        hint: None,
        error: (!out.status.success())
            .then(|| String::from_utf8_lossy(&out.stderr).trim().to_string())
            .filter(|s| !s.is_empty()),
    }
}

pub fn sync_plugin_skills(
    plugin_name: &str,
    skills_dir: Option<&Path>,
    dry_run: bool,
) -> SkillSyncResult {
    let names = discover_skill_names(skills_dir);
    if names.is_empty() {
        return SkillSyncResult {
            backend: "none".to_string(),
            action: "install".to_string(),
            status: "no_skills".to_string(),
            skills: names,
            actions: Vec::new(),
            conflicts: Vec::new(),
            hint: None,
            error: None,
        };
    }
    let (backend, base_cmd) = resolve_backend();
    if backend == "none" {
        return missing_backend_result("install", names);
    }
    let resolved_dir = skills_dir.unwrap();
    if backend == "agentsync" {
        let mut cmd = base_cmd;
        cmd.extend([
            "skill".to_string(),
            "install".to_string(),
            resolved_dir.display().to_string(),
            "--owner".to_string(),
            owner_for_plugin(plugin_name),
            "--json".to_string(),
        ]);
        if dry_run {
            cmd.push("--check".to_string());
        }
        let mut res = run_agentsync(&cmd, "install", names);
        if dry_run && res.status == "applied" {
            res.status = "planned".to_string();
        }
        return res;
    }

    if dry_run {
        return SkillSyncResult {
            backend,
            action: "install".to_string(),
            status: "planned".to_string(),
            skills: names,
            actions: Vec::new(),
            conflicts: Vec::new(),
            hint: None,
            error: None,
        };
    }
    let mut cmd = Command::new(&base_cmd[0]);
    cmd.args(&base_cmd[1..])
        .args([
            "add",
            &resolved_dir.display().to_string(),
            "--global",
            "--all",
            "--yes",
        ])
        .env("PATH", shell_env::resolved_path());
    match cmd.output() {
        Ok(o) if o.status.success() => SkillSyncResult {
            backend,
            action: "install".to_string(),
            status: "applied".to_string(),
            actions: names
                .iter()
                .map(|n| json!({"skill": n, "action": "add", "state": "applied"}))
                .collect(),
            skills: names,
            conflicts: Vec::new(),
            hint: None,
            error: None,
        },
        Ok(o) => SkillSyncResult {
            backend,
            action: "install".to_string(),
            status: "error".to_string(),
            skills: names,
            actions: Vec::new(),
            conflicts: Vec::new(),
            hint: None,
            error: Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        },
        Err(e) => SkillSyncResult {
            backend,
            action: "install".to_string(),
            status: "error".to_string(),
            skills: names,
            actions: Vec::new(),
            conflicts: Vec::new(),
            hint: None,
            error: Some(e.to_string()),
        },
    }
}

pub fn unsync_plugin_skills(
    plugin_name: &str,
    skills_dir: Option<&Path>,
    dry_run: bool,
) -> SkillSyncResult {
    let names = discover_skill_names(skills_dir);
    let (backend, base_cmd) = resolve_backend();
    if backend == "none" {
        return missing_backend_result("remove", names);
    }
    if backend == "agentsync" {
        let mut cmd = base_cmd;
        cmd.extend([
            "skill".to_string(),
            "remove".to_string(),
            "--owner".to_string(),
            owner_for_plugin(plugin_name),
            "--json".to_string(),
        ]);
        if dry_run {
            cmd.push("--check".to_string());
        }
        let mut res = run_agentsync(&cmd, "remove", names);
        if dry_run && res.status == "applied" {
            res.status = "planned".to_string();
        }
        return res;
    }
    if names.is_empty() {
        return SkillSyncResult {
            backend,
            action: "remove".to_string(),
            status: "no_skills".to_string(),
            skills: names,
            actions: Vec::new(),
            conflicts: Vec::new(),
            hint: None,
            error: None,
        };
    }
    if dry_run {
        return SkillSyncResult {
            backend,
            action: "remove".to_string(),
            status: "planned".to_string(),
            skills: names,
            actions: Vec::new(),
            conflicts: Vec::new(),
            hint: None,
            error: None,
        };
    }
    let mut actions = Vec::new();
    for name in &names {
        let ok = Command::new(&base_cmd[0])
            .args(&base_cmd[1..])
            .args(["remove", name, "--global", "--yes"])
            .env("PATH", shell_env::resolved_path())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let err_msg = format!("failed removing skill {name}");
            return SkillSyncResult {
                backend,
                action: "remove".to_string(),
                status: "error".to_string(),
                skills: names,
                actions,
                conflicts: Vec::new(),
                hint: None,
                error: Some(err_msg),
            };
        }
        actions.push(json!({"skill": name, "action": "remove", "state": "removed"}));
    }
    SkillSyncResult {
        backend,
        action: "remove".to_string(),
        status: "applied".to_string(),
        skills: names,
        actions,
        conflicts: Vec::new(),
        hint: None,
        error: None,
    }
}

pub fn plugin_skills_status(plugin_name: &str, skills_dir: Option<&Path>) -> SkillSyncResult {
    let names = discover_skill_names(skills_dir);
    let (backend, base_cmd) = resolve_backend();
    if backend == "none" {
        return missing_backend_result("status", names);
    }
    if backend == "agentsync" {
        let mut cmd = base_cmd;
        cmd.extend([
            "skill".to_string(),
            "status".to_string(),
            "--owner".to_string(),
            owner_for_plugin(plugin_name),
            "--json".to_string(),
        ]);
        let mut res = run_agentsync(&cmd, "status", names);
        if res.status == "applied" {
            res.status = "current".to_string();
        }
        return res;
    }
    SkillSyncResult {
        backend,
        action: "status".to_string(),
        status: "unmanaged".to_string(),
        skills: names,
        actions: Vec::new(),
        conflicts: Vec::new(),
        hint: None,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_skill_names_finds_valid_subdirs() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-skill-sync-{nanos}"));
        std::fs::create_dir_all(dir.join("corral-workflow")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::create_dir_all(dir.join("not-a-skill")).unwrap();
        std::fs::write(dir.join("corral-workflow/SKILL.md"), "# wf").unwrap();
        std::fs::write(dir.join(".hidden/SKILL.md"), "# hidden").unwrap();

        assert_eq!(
            discover_skill_names(Some(&dir)),
            vec!["corral-workflow".to_string()]
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
