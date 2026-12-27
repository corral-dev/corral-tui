//! Pure-Rust Corral CLI (`corral-rs`) built on decoupled `corral-core`,
//! `corral-daemon`, `corral-remote`, `seshkit-core`, and `seshctl-core`.

#![allow(unused_imports)]
mod coco_cli;
mod compat_cli;
mod describe_catalog;
mod envelope;
mod memory_cli;
mod plugins_cli;
mod queries;
mod recall;
mod remote_cli;
mod runs;
mod supervisor;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use corral_core::control::{
    build_create_argv, build_resume_argv, detect_installed_runtimes, load_active_runs,
};
use corral_core::direct_launch::dispatch_direct_launch_with_prepare;
use corral_core::handoff::{notify_handoff_source, prepare_handoff};
use corral_core::paths::{attention_db_path, cache_dir, control_root, sidebar_snapshot_path};
use corral_core::plugins::{dispatch_plugin_cli, resolve_command_plugin};
use corral_core::scanner::{list_hosted_tmux_sessions, scan_sidebar_snapshot, ScanConfig};
use corral_daemon::push::{now_unix_f64 as push_now_unix_f64, PushDevice, PushEngine, PushReceipt};
use corral_daemon::reclaim::{reclaim_hosted_sessions, ReclaimConfig};
use corral_daemon::{run_loop, run_loop_with_artifacts_hook, run_once, DaemonConfig};
use corral_remote::config::{
    ensure_initialized_state, load_state_from, paired_device_public_keys, remote_dir,
};
use corral_remote::gateway::{
    run_gateway_async_with_p2p, run_gateway_blocking, GatewayConfig, P2pGatewayConfig,
};
use corral_remote::relay_client::{run_relay_loop, RelayClientConfig, RelayPushBridge};
use corral_remote::worker::{run_worker_async, run_worker_blocking, WorkerConfig};
use serde_json::json;

use crate::compat_cli::{
    cmd_root_json, dispatch_cache, dispatch_plan, dispatch_shim, dispatch_skills, CacheCommands,
    PlanCommands, ShimCommands, SkillsCommands,
};
use crate::envelope::{json_errors, ok_envelope, print_json, CliError};
use crate::plugins_cli::{
    dispatch_internal_hidden, dispatch_internal_lease, dispatch_plugin, official_hint_for_command,
    resolve_disabled_command, resolve_path_plugin, InternalHiddenCommands, InternalLeaseCommands,
    PluginCommands,
};
use crate::remote_cli::{
    cmd_login, cmd_logout, cmd_pair, cmd_status, cmd_whoami, dispatch_remote, RemoteCommands,
};

mod cli_args;
mod dispatch;
mod update_cmd;

use cli_args::*;
use dispatch::dispatch_command;
use update_cmd::*;

fn handle_cli_result(res: Result<(), CliError>, json_mode: bool, compact: bool) {
    if let Err(err) = res {
        if json_mode || compact {
            print_json(&err.to_envelope(), compact);
        } else {
            eprintln!("error [{}]: {}", err.code, err.message);
            if let Some(ref hint) = err.hint {
                eprintln!("hint: {hint}");
            }
        }
        std::process::exit(err.exit_code);
    }
}

fn raw_argv_prefers_json_errors() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--json" || a == "--compact") {
        return true;
    }
    let mut format_non_json = false;
    let mut i = 1usize;
    while i < args.len() {
        if args[i] == "--format" && i + 1 < args.len() {
            let v = args[i + 1].to_ascii_lowercase();
            if v == "tsv" || v == "text" {
                format_non_json = true;
            }
            i += 2;
            continue;
        }
        if let Some(v) = args[i].strip_prefix("--format=") {
            let low = v.to_ascii_lowercase();
            if low == "tsv" || low == "text" {
                format_non_json = true;
            }
        }
        i += 1;
    }
    if format_non_json {
        return false;
    }
    matches!(
        args.get(1).map(String::as_str),
        Some(
            "list"
                | "search"
                | "show"
                | "share"
                | "export"
                | "context"
                | "plan"
                | "peers"
                | "describe"
                | "diagnose"
                | "run"
                | "runs"
                | "send"
                | "a2a"
                | "skills"
                | "plugin"
                | "cache"
                | "runtime"
                | "runtimes"
        )
    )
}

fn main() -> Result<()> {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            use clap::error::ErrorKind;
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                err.exit();
            }
            if raw_argv_prefers_json_errors() {
                let compact = std::env::args().any(|a| a == "--compact");
                let cli_err = CliError::usage(err.to_string().trim().to_string())
                    .with_hint("Run `corral describe` or `<command> --help` for usage.");
                print_json(&cli_err.to_envelope(), compact);
                std::process::exit(crate::envelope::EXIT_USAGE);
            }
            err.exit();
        }
    };

    if cli.no_color {
        std::env::set_var("NO_COLOR", "1");
    }
    if cli.quiet {
        std::env::remove_var("DEBUG");
        std::env::remove_var("CORRAL_DEBUG");
    } else if cli.debug {
        std::env::set_var("DEBUG", "1");
        std::env::set_var("CORRAL_DEBUG", "1");
    }
    if cli.no_keepalive {
        std::env::set_var("CORRAL_KEEPALIVE", "0");
    }
    if cli.short_version {
        println!("corral {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let Some(command) = cli.command else {
        let non_tty = !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal();
        if cli.json || cli.no_input || non_tty {
            handle_cli_result(cmd_root_json(cli.limit), true, false);
            return Ok(());
        }
        return launch_tui(&[]);
    };
    dispatch_command(command)
}

/// Recovers raw arguments after a direct-launch subcommand token so a leading
/// `--` (e.g. `corral pi -- --dry-run` or `corral pi -- -- -prompt`) is not
/// silently consumed by clap before `plan_direct_launch` parses Corral flags.
fn raw_direct_launch_args_from_env(
    subcommand_tokens: &[&str],
    parsed_fallback: Vec<String>,
) -> Vec<String> {
    let env_args: Vec<String> = std::env::args().collect();
    extract_raw_direct_launch_args(&env_args, subcommand_tokens).unwrap_or(parsed_fallback)
}

fn extract_raw_direct_launch_args(
    env_args: &[String],
    subcommand_tokens: &[&str],
) -> Option<Vec<String>> {
    let mut i = 1usize;
    while i < env_args.len() {
        let tok = env_args[i].as_str();
        if matches!(
            tok,
            "--json"
                | "--no-input"
                | "--no-keepalive"
                | "--no-color"
                | "-d"
                | "--debug"
                | "-q"
                | "--quiet"
                | "-v"
        ) || tok.starts_with("--limit=")
        {
            i += 1;
        } else if tok == "--limit" {
            i += 2;
        } else if subcommand_tokens
            .iter()
            .any(|candidate| tok.eq_ignore_ascii_case(candidate))
        {
            return Some(env_args[i + 1..].to_vec());
        } else {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn extract_raw_direct_launch_args_preserves_leading_double_dash() {
        let argv = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            super::extract_raw_direct_launch_args(
                &argv(&["corral", "pi", "--", "--dry-run"]),
                &["pi"],
            ),
            Some(argv(&["--", "--dry-run"]))
        );
        assert_eq!(
            super::extract_raw_direct_launch_args(
                &argv(&[
                    "corral",
                    "--no-keepalive",
                    "--limit",
                    "50",
                    "agy",
                    "--",
                    "--",
                    "-p"
                ]),
                &["agy", "antigravity"],
            ),
            Some(argv(&["--", "--", "-p"]))
        );
    }

    use super::*;

    #[test]
    fn cli_parses_all_contract_subcommands() {
        assert!(Cli::try_parse_from(["corral", "peers", "--active", "--format", "tsv"]).is_ok());
        assert!(Cli::try_parse_from([
            "corral", "list", "--since", "7d", "-n", "10", "--format", "tsv"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "corral", "search", "corral", "--any", "--deep", "--format", "tsv"
        ])
        .is_ok());
        assert!(
            Cli::try_parse_from(["corral", "show", "codex:abc", "-n", "5", "--compact"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "corral",
            "share",
            "codex:abc",
            "-n",
            "5",
            "--format",
            "tsv"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["corral", "plugin", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["corral", "a2a", "status", "--compact"]).is_ok());
        assert!(
            Cli::try_parse_from(["corral", "run", "list", "--active", "--format", "tsv"]).is_ok()
        );
        assert!(Cli::try_parse_from(["corral", "remote", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["corral", "remote-status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["corral", "quotas", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["corral", "update", "--status", "--json"]).is_ok());
        assert!(Cli::try_parse_from([
            "corral",
            "update",
            "--version",
            "1.0.18",
            "--no-mac",
            "--json"
        ])
        .is_ok());
    }

    #[test]
    fn detect_install_channel_distinguishes_dev_brew_and_script() {
        assert_eq!(
            detect_install_channel(std::path::Path::new(
                "/tmp/corral-rs/target/release/corral-rs"
            )),
            ("dev", true)
        );
        assert_eq!(
            detect_install_channel(std::path::Path::new(
                "/opt/homebrew/Cellar/corral/1.0.18/bin/corral-rs"
            )),
            ("brew", false)
        );
        assert_eq!(
            detect_install_channel(std::path::Path::new("/Users/demo/.local/bin/corral-rs")),
            ("script", false)
        );
    }

    #[test]
    fn update_status_payload_matches_mac_cli_sync_contract() {
        let payload =
            build_update_status_payload(std::path::Path::new("/Users/demo/.local/bin/corral-rs"));
        assert_eq!(payload["ok"], json!(true));
        assert_eq!(payload["cli"]["version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(payload["cli"]["channel"], json!("script"));
        assert_eq!(payload["cli"]["editable_like"], json!(false));
    }
}
