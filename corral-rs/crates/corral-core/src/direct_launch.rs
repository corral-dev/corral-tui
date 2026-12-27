//! Direct-launch subcommands (`corral claude|codex|opencode|cursor|pi|agy`).
//!
//! Strictly enforces the 6 active runtimes allowlist (never exposes dormant `kimi`),
//! builds launch plans via `seshctl-core`, and attaches hosted session identity bindings
//! (`codex_identity`, `opencode_identity`, `pi_identity`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::custom_runtimes::{plan_runtime_create, resolve_runtime_target};
use crate::identity::hosted_identity_bindings;
use crate::paths::KEEPALIVE_SOCKET;

/// User-facing direct-launch subcommand names (strictly 6 active runtimes).
pub const DIRECT_LAUNCH_SUBCOMMANDS: &[&str] =
    &["claude", "codex", "opencode", "cursor", "pi", "agy"];

/// Maps a direct-launch subcommand alias to its canonical runtime ID.
/// Returns `None` for unknown or dormant runtimes (such as `kimi`).
pub fn canonical_direct_runtime(alias: &str) -> Option<&'static str> {
    match alias.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        "cursor" | "cursor-agent" => Some("cursor"),
        "pi" => Some("pi"),
        "agy" | "antigravity" => Some("antigravity"),
        _ => None,
    }
}

pub fn direct_launch_help_text(alias: &str) -> Option<String> {
    direct_launch_help_text_with_config(alias, None)
}

pub fn direct_launch_help_text_with_config(
    alias: &str,
    config_path: Option<&Path>,
) -> Option<String> {
    if let Some(canonical) = canonical_direct_runtime(alias) {
        let display = match canonical {
            "claude" => "Claude Code",
            "codex" => "Codex",
            "opencode" => "OpenCode",
            "cursor" => "Cursor",
            "pi" => "Pi",
            "antigravity" => "Antigravity",
            _ => canonical,
        };
        return Some(format!(
            "Launch a {display} session directly via Corral.\n\n\
Usage: corral {alias} [OPTIONS] [--] [ARGS...]\n\n\
Options:\n\
  --no-keepalive    Run directly in the current terminal without a tmux keepalive session\n\
  --cwd <DIR>       Working directory for the session (defaults to current directory)\n\
  --project <NAME>  Fuzzy-match a project directory from recent starts or ~/Codes\n\
  --dry-run         Print the resolved launch command and identity bindings without executing\n\
  -h, --help        Print this help message\n\n\
An optional `--` separates Corral options from `{canonical}` arguments (consumed by Corral).\n\
Any remaining arguments are forwarded verbatim to the `{canonical}` runtime."
        ));
    }
    let custom = crate::custom_runtimes::find_custom_runtime(config_path, alias)
        .ok()
        .flatten()?;
    let effort_line = custom
        .effort
        .as_deref()
        .map(|e| format!("  effort      : {e}\n"))
        .unwrap_or_default();
    let args_line = if custom.extra_args.is_empty() {
        String::new()
    } else {
        format!("  extra_args  : {}\n", custom.extra_args.join(" "))
    };
    let label = custom.display_name();
    Some(format!(
        "Launch custom runtime `{}` ({label}) via Corral.\n\n\
Preset:\n\
  base_runtime: {}\n\
  model       : {}\n\
{effort_line}{args_line}\n\
Usage: corral {} [OPTIONS] [--] [ARGS...]\n\n\
Options:\n\
  --no-keepalive    Run directly in the current terminal without a tmux keepalive session\n\
  --cwd <DIR>       Working directory for the session (defaults to current directory)\n\
  --project <NAME>  Fuzzy-match a project directory from recent starts or ~/Codes\n\
  --dry-run         Print the resolved launch command and identity bindings without executing\n\
  -h, --help        Print this help message\n\n\
An optional `--` separates Corral options from `{}` arguments (consumed by Corral).\n\
Passing `--model`/`--effort`/`--thinking` after `--` overrides the preset value.",
        custom.id, custom.base_runtime, custom.model, custom.id, custom.base_runtime
    ))
}

#[derive(Clone, Debug)]
pub struct DirectLaunchPlan {
    pub alias: String,
    pub runtime: String,
    pub custom_runtime: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: PathBuf,
    pub ident: String,
    pub keepalive_name: String,
    pub use_keepalive: bool,
    pub argv: Vec<String>,
    pub tmux_env: Vec<String>,
}

fn new_short_ident() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mix = (nanos as u64) ^ ((std::process::id() as u64).wrapping_mul(0x9e37_79b9));
    format!("{:08x}", (mix ^ (mix >> 32)) as u32)
}

fn tmux_bin() -> String {
    crate::paths::resolve_tmux_bin().to_string()
}

fn is_runtime_subcommand(runtime: &str, token: &str) -> bool {
    match runtime {
        "opencode" => matches!(
            token,
            "stats"
                | "session"
                | "mini"
                | "run"
                | "models"
                | "serve"
                | "web"
                | "acp"
                | "auth"
                | "agent"
                | "mcp"
                | "upgrade"
                | "uninstall"
        ),
        "antigravity" => matches!(
            token,
            "models" | "mcp" | "plugin" | "acp" | "--version" | "-v"
        ),
        _ => false,
    }
}

fn collect_candidate_projects() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_dir = |p: PathBuf| {
        if p.is_dir() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    };

    // 1. Recent quick-starts (`recent-starts.json`)
    let qs_path = crate::paths::quick_start_path();
    if let Ok(raw) = std::fs::read_to_string(&qs_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(arr) = val.as_array() {
                for item in arr {
                    if let Some(p) = item
                        .as_str()
                        .or_else(|| item.get("cwd").and_then(|v| v.as_str()))
                    {
                        push_dir(PathBuf::from(p));
                    }
                }
            }
        }
    }

    // 2. Snapshot CWDs if present
    let snap_path = crate::paths::sidebar_snapshot_path();
    if let Ok(snap) = crate::snapshot::SidebarSnapshot::read_cached_from(&snap_path) {
        for rows in snap.sessions.values() {
            for s in rows {
                if !s.cwd.trim().is_empty() {
                    push_dir(PathBuf::from(&s.cwd));
                }
            }
        }
    }

    // 3. Common ~/Codes & ~/Projects roots (depth 1)
    let home = crate::paths::home_dir();
    for root_name in ["Codes", "Projects", "src", "workspace"] {
        let root = home.join(root_name);
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir()
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
                {
                    push_dir(p);
                }
            }
        }
    }
    dirs
}

/// Fuzzy-resolves a project query against an explicit directory or `candidates`
/// (exact basename > prefix > substring, case-insensitive).
pub fn resolve_project_query_in(query: &str, candidates: &[PathBuf]) -> Option<PathBuf> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let direct = Path::new(q);
    if direct.is_dir() && (q.contains('/') || q.starts_with('.')) {
        return Some(std::fs::canonicalize(direct).unwrap_or_else(|_| direct.to_path_buf()));
    }
    let q_lower = q.to_ascii_lowercase();
    let mut best: Option<(u8, String, PathBuf)> = None;
    for cand in candidates {
        let label = cand
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let rank = if label == q_lower {
            0
        } else if label.starts_with(&q_lower) {
            1
        } else if label.contains(&q_lower)
            || cand
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains(&q_lower)
        {
            2
        } else {
            continue;
        };
        let replace = best
            .as_ref()
            .is_none_or(|(br, bl, _)| (rank, &label) < (*br, bl));
        if replace {
            best = Some((rank, label, cand.clone()));
        }
    }
    best.map(|(_, _, p)| p)
}

pub fn plan_direct_launch(
    alias: &str,
    raw_args: &[String],
    default_cwd: &Path,
) -> Result<(DirectLaunchPlan, bool)> {
    plan_direct_launch_with_config(alias, raw_args, default_cwd, None)
}

pub fn plan_direct_launch_with_config(
    alias: &str,
    raw_args: &[String],
    default_cwd: &Path,
    config_path: Option<&Path>,
) -> Result<(DirectLaunchPlan, bool)> {
    let resolved = resolve_runtime_target(config_path, alias)?;
    let runtime = resolved.base_runtime.as_str();
    let is_custom = resolved.custom.is_some();

    let mut use_keepalive = !crate::paths::corral_env_disabled("KEEPALIVE");
    let mut dry_run = false;
    let mut cwd_explicit = false;
    let mut cwd = default_cwd.to_path_buf();
    let mut project_query: Option<String> = None;
    let mut passthrough = Vec::new();
    let mut saw_separator = false;
    let mut i = 0usize;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if arg == "--" {
            saw_separator = true;
            passthrough.extend(raw_args[i + 1..].iter().cloned());
            break;
        } else if arg == "--no-keepalive" {
            use_keepalive = false;
            i += 1;
        } else if arg == "--dry-run" {
            dry_run = true;
            i += 1;
        } else if arg == "--cwd" && i + 1 < raw_args.len() {
            cwd = PathBuf::from(&raw_args[i + 1]);
            cwd_explicit = true;
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--cwd=") {
            cwd = PathBuf::from(val);
            cwd_explicit = true;
            i += 1;
        } else if arg == "--project" && i + 1 < raw_args.len() {
            project_query = Some(raw_args[i + 1].clone());
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--project=") {
            project_query = Some(val.to_string());
            i += 1;
        } else {
            passthrough.push(arg.clone());
            i += 1;
        }
    }

    if let Some(ref q) = project_query {
        let candidates = collect_candidate_projects();
        cwd = resolve_project_query_in(q, &candidates)
            .with_context(|| format!("no matching project found for '{q}'"))?;
    } else if !cwd_explicit
        && !saw_separator
        && passthrough.len() == 1
        && !passthrough[0].starts_with('-')
        && !passthrough[0].contains(' ')
        && (is_custom || !is_runtime_subcommand(runtime, &passthrough[0]))
    {
        let candidates = collect_candidate_projects();
        if let Some(matched) = resolve_project_query_in(&passthrough[0], &candidates) {
            cwd = matched;
            passthrough.clear();
        }
    }

    let cwd_abs = if cwd.is_absolute() {
        cwd
    } else {
        default_cwd.join(cwd)
    };
    let cwd_str = cwd_abs.to_string_lossy().to_string();

    let is_subcommand = !is_custom
        && passthrough
            .first()
            .is_some_and(|first| is_runtime_subcommand(runtime, first));
    if is_subcommand {
        use_keepalive = false;
    }
    let (base_argv, custom_runtime, model, effort) = if is_subcommand {
        let bin = match runtime {
            "antigravity" => "agy",
            other => other,
        };
        let mut v = vec![bin.to_string()];
        v.extend(passthrough);
        (v, None, None, None)
    } else {
        let planned = plan_runtime_create(config_path, alias, &cwd_str, None, None, &passthrough)?;
        (
            planned.argv,
            planned.custom_runtime,
            planned.model,
            planned.effort,
        )
    };

    let ident = new_short_ident();
    let (argv, tmux_env) = if use_keepalive {
        hosted_identity_bindings(runtime, &base_argv, &cwd_str, &ident)
    } else {
        (base_argv, Vec::new())
    };
    let keepalive_name = format!("corral-{runtime}-{ident}");

    Ok((
        DirectLaunchPlan {
            alias: alias.to_string(),
            runtime: runtime.to_string(),
            custom_runtime,
            model,
            effort,
            cwd: cwd_abs,
            ident,
            keepalive_name,
            use_keepalive,
            argv,
            tmux_env,
        },
        dry_run,
    ))
}

/// Runs a direct-launch subcommand (`corral claude|codex|opencode|cursor|pi|agy`).
/// Returns process exit code.
pub fn dispatch_direct_launch(alias: &str, args: &[String]) -> Result<i32> {
    dispatch_direct_launch_with_prepare(alias, args, None)
}

/// Runs a direct-launch subcommand, invoking `prepare_keepalive` immediately before
/// spawning a tmux keepalive session (skipped for `--help`, `--dry-run`, or `--no-keepalive`).
pub fn dispatch_direct_launch_with_prepare(
    alias: &str,
    args: &[String],
    prepare_keepalive: Option<fn(&str) -> PathBuf>,
) -> Result<i32> {
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        if let Some(help) = direct_launch_help_text(alias) {
            println!("{help}");
            return Ok(0);
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (plan, dry_run) = plan_direct_launch(alias, args, &cwd)?;
    if dry_run {
        let mut obj = serde_json::json!({
            "alias": plan.alias,
            "runtime": plan.runtime,
            "cwd": plan.cwd,
            "keepalive_name": plan.keepalive_name,
            "use_keepalive": plan.use_keepalive,
            "argv": plan.argv,
            "tmux_env": plan.tmux_env,
        });
        if let Some(map) = obj.as_object_mut() {
            if let Some(ref c) = plan.custom_runtime {
                map.insert("custom_runtime".into(), serde_json::json!(c));
            }
            if let Some(ref m) = plan.model {
                map.insert("model".into(), serde_json::json!(m));
            }
            if let Some(ref e) = plan.effort {
                map.insert("effort".into(), serde_json::json!(e));
            }
        }
        println!("{}", serde_json::to_string_pretty(&obj)?);
        return Ok(0);
    }

    if !plan.use_keepalive || plan.argv.is_empty() {
        let mut cmd = Command::new(&plan.argv[0]);
        cmd.args(&plan.argv[1..]).current_dir(&plan.cwd);
        crate::shell_env::apply_to_command(&mut cmd);
        // Apply `-e KEY=VAL` env pairs directly
        let mut idx = 0;
        while idx + 1 < plan.tmux_env.len() {
            if plan.tmux_env[idx] == "-e" {
                if let Some((k, v)) = plan.tmux_env[idx + 1].split_once('=') {
                    cmd.env(k, v);
                }
                idx += 2;
            } else {
                idx += 1;
            }
        }
        let status = cmd
            .status()
            .with_context(|| format!("failed launching {}", plan.argv[0]))?;
        return Ok(status.code().unwrap_or(1));
    }

    // Launch inside tmux keepalive session and attach (or host inside TUI when enabled)
    let conf_path = prepare_keepalive
        .map(|f| f(KEEPALIVE_SOCKET))
        .unwrap_or_else(crate::paths::keepalive_tmux_conf_path);
    let mut tmux_args = Vec::new();
    if conf_path.is_file() {
        tmux_args.push("-f".to_string());
        tmux_args.push(conf_path.display().to_string());
    }
    tmux_args.extend([
        "-L".to_string(),
        KEEPALIVE_SOCKET.to_string(),
        "new-session".to_string(),
    ]);
    let launch_tui = {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
            && crate::paths::corral_env("DIRECT_TUI").as_deref() == Some("1")
            && crate::shell_env::which("corral-tui-rs").is_some()
    };
    if launch_tui {
        tmux_args.push("-d".to_string());
    }
    tmux_args.extend([
        "-s".to_string(),
        plan.keepalive_name.clone(),
        "-c".to_string(),
        plan.cwd.to_string_lossy().to_string(),
        "-e".to_string(),
        format!("CORRAL_RUNTIME={}", plan.runtime),
        "-e".to_string(),
        format!("CORRAL_SESSION_ID={}", plan.ident),
        "-e".to_string(),
        "COLORTERM=truecolor".to_string(),
    ]);
    tmux_args.extend(plan.tmux_env.clone());
    tmux_args.push("--".to_string());
    tmux_args.extend(plan.argv.clone());

    let mut tmux_cmd = Command::new(tmux_bin());
    tmux_cmd.args(&tmux_args);
    crate::shell_env::apply_to_command(&mut tmux_cmd);
    let status = tmux_cmd.status().with_context(|| {
        format!(
            "failed launching tmux keepalive session {}",
            plan.keepalive_name
        )
    })?;
    if launch_tui && status.success() {
        if let Some(tui_bin) = crate::shell_env::which("corral-tui-rs") {
            let tui_status = Command::new(tui_bin)
                .env("PATH", crate::shell_env::resolved_path())
                .status()
                .with_context(|| "failed launching corral-tui-rs")?;
            return Ok(tui_status.code().unwrap_or(1));
        }
    }
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_launch_allowlist_has_six_active_runtimes_and_rejects_kimi() {
        assert_eq!(DIRECT_LAUNCH_SUBCOMMANDS.len(), 6);
        assert_eq!(canonical_direct_runtime("claude"), Some("claude"));
        assert_eq!(canonical_direct_runtime("codex"), Some("codex"));
        assert_eq!(canonical_direct_runtime("opencode"), Some("opencode"));
        assert_eq!(canonical_direct_runtime("cursor"), Some("cursor"));
        assert_eq!(canonical_direct_runtime("pi"), Some("pi"));
        assert_eq!(canonical_direct_runtime("agy"), Some("antigravity"));
        assert_eq!(canonical_direct_runtime("kimi"), None);
    }

    #[test]
    fn direct_launch_help_returns_usage_for_all_six() {
        for alias in DIRECT_LAUNCH_SUBCOMMANDS {
            let text = direct_launch_help_text(alias).unwrap();
            assert!(text.contains(&format!("Usage: corral {alias}")));
        }
        assert!(direct_launch_help_text("kimi").is_none());
    }

    #[test]
    fn opencode_and_agy_subcommands_bypass_keepalive_and_flags() {
        let (plan, _) =
            plan_direct_launch("opencode", &["stats".into()], Path::new("/tmp")).unwrap();
        assert!(!plan.use_keepalive);
        assert_eq!(plan.argv, vec!["opencode", "stats"]);

        let (agy_plan, _) =
            plan_direct_launch("agy", &["--version".into()], Path::new("/tmp")).unwrap();
        assert!(!agy_plan.use_keepalive);
        assert_eq!(agy_plan.argv, vec!["agy", "--version"]);
    }

    #[test]
    fn resolve_project_query_ranks_exact_prefix_substring() {
        let cands = vec![
            PathBuf::from("/tmp/Corral-Tools"),
            PathBuf::from("/tmp/Corral"),
            PathBuf::from("/tmp/my-corral-app"),
        ];
        assert_eq!(
            resolve_project_query_in("corral", &cands),
            Some(PathBuf::from("/tmp/Corral"))
        );
        assert_eq!(
            resolve_project_query_in("corral-t", &cands),
            Some(PathBuf::from("/tmp/Corral-Tools"))
        );
        assert_eq!(
            resolve_project_query_in("my-corral", &cands),
            Some(PathBuf::from("/tmp/my-corral-app"))
        );
        assert_eq!(resolve_project_query_in("nonexistent", &cands), None);
    }

    #[test]
    fn direct_launch_preserves_subcommands_and_aliases() {
        assert_eq!(canonical_direct_runtime("cursor-agent"), Some("cursor"));
        assert_eq!(canonical_direct_runtime("antigravity"), Some("antigravity"));
        assert_eq!(canonical_direct_runtime("kimi"), None);

        let cwd = std::env::temp_dir();
        let (oc_plan, _) = plan_direct_launch("opencode", &["stats".to_string()], &cwd).unwrap();
        assert_eq!(oc_plan.argv, vec!["opencode", "stats"]);

        let (agy_plan, _) = plan_direct_launch("agy", &["models".to_string()], &cwd).unwrap();
        assert_eq!(agy_plan.argv, vec!["agy", "models"]);
    }

    #[test]
    fn direct_launch_help_documents_separator_without_stray_backslash() {
        for alias in DIRECT_LAUNCH_SUBCOMMANDS {
            let text = direct_launch_help_text(alias).unwrap();
            assert!(
                text.contains(&format!("Usage: corral {alias} [OPTIONS] [--] [ARGS...]")),
                "missing [--] in usage for {alias}: {text}"
            );
            assert!(
                !text.contains("\\"),
                "stray backslash in help text for {alias}: {text}"
            );
        }
    }

    #[test]
    fn direct_launch_consumes_single_double_dash_separator() {
        let cwd = std::env::temp_dir();
        let args: Vec<String> = [
            "--no-keepalive",
            "--cwd",
            "/tmp/blind-mc-cli",
            "--dry-run",
            "--",
            "--model",
            "deepseek-v4.1-flash",
            "--no-skills",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (plan, dry_run) = plan_direct_launch("pi", &args, &cwd).unwrap();
        assert!(dry_run);
        assert!(!plan.use_keepalive);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/blind-mc-cli"));
        assert!(
            !plan.argv.iter().any(|a| a == "--"),
            "Corral separator `--` must not leak into runtime argv: {:?}",
            plan.argv
        );
        let tail = &plan.argv[plan.argv.len() - 3..];
        assert_eq!(tail, &["--model", "deepseek-v4.1-flash", "--no-skills"]);
    }

    #[test]
    fn direct_launch_separator_protects_runtime_flags_and_second_double_dash() {
        let cwd = std::env::temp_dir();
        let args: Vec<String> = ["--", "--dry-run", "--cwd", "/runtime-cwd", "--", "-prompt"]
            .into_iter()
            .map(String::from)
            .collect();
        let (plan, dry_run) = plan_direct_launch("pi", &args, &cwd).unwrap();
        assert!(!dry_run, "--dry-run after `--` belongs to runtime");
        assert_eq!(plan.cwd, cwd, "--cwd after `--` belongs to runtime");
        let tail = &plan.argv[plan.argv.len() - 5..];
        assert_eq!(
            tail,
            &["--dry-run", "--cwd", "/runtime-cwd", "--", "-prompt"]
        );
    }

    #[test]
    fn direct_launch_builtin_ignores_remembered_runtime_defaults() {
        let cwd = std::env::temp_dir();
        let cfg = cwd.join(format!("corral-dl-no-default-{}.json", std::process::id()));
        let _ = std::fs::write(&cfg, "{\"schema_version\": 1, \"runtimes\": []}");
        for alias in ["agy", "claude", "codex", "pi", "cursor", "opencode"] {
            let Ok((plan, _)) = plan_direct_launch_with_config(alias, &[], &cwd, Some(&cfg)) else {
                continue;
            };
            assert_eq!(
                plan.model, None,
                "{alias}: CLI direct launch must not inject remembered default model"
            );
            assert_eq!(
                plan.effort, None,
                "{alias}: CLI direct launch must not inject remembered default effort"
            );
            assert!(
                !plan.argv.iter().any(|a| a == "--model" || a == "-m"),
                "{alias}: CLI direct launch argv must not inject --model/-m: {:?}",
                plan.argv
            );
        }
        let _ = std::fs::remove_file(&cfg);
    }
}
