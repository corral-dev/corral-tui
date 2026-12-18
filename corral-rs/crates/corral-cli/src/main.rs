//! Pure-Rust Corral CLI (`corral-rs`) built on decoupled `corral-core`,
//! `corral-daemon`, `corral-remote`, `seshkit-core`, and `seshctl-core`.

mod compat_cli;
mod describe_catalog;
mod envelope;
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

#[derive(Parser)]
#[command(
    name = "corral",
    version,
    about = "Pure-Rust Corral CLI, scanner, daemon, and remote gateway (zero Python)"
)]
struct Cli {
    /// Legacy flat JSON array output of active sessions (prefer `corral list --json`)
    #[arg(long)]
    json: bool,
    /// Per-runtime scan depth for bare `corral --json` / non-TTY list
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Do not launch interactive TUI (emit flat JSON list instead)
    #[arg(long)]
    no_input: bool,
    /// Disable tmux keepalive hosting for this launch
    #[arg(long)]
    no_keepalive: bool,
    /// Disable ANSI color output (`NO_COLOR=1`)
    #[arg(long)]
    no_color: bool,
    /// Enable debug logging (`CORRAL_DEBUG=1`)
    #[arg(short = 'd', long)]
    debug: bool,
    /// Suppress debug/warning noise
    #[arg(short = 'q', long)]
    quiet: bool,
    /// Print short version string
    #[arg(short = 'v')]
    short_version: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum ControlCommands {
    /// Print launch argv for creating a new session via seshctl-core
    PlanCreate {
        #[arg(long)]
        runtime: String,
        #[arg(long, default_value = ".")]
        cwd: String,
        #[arg(long)]
        json: bool,
    },
    /// Print launch argv for resuming a session via seshctl-core
    PlanResume {
        #[arg(long)]
        runtime: String,
        #[arg(long)]
        session_id: String,
        #[arg(long, default_value = "")]
        path: String,
        #[arg(long, default_value = ".")]
        cwd: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
#[command(after_help = r#"Examples:
  corral run submit pi:4r7w9k2m --prompt "Run unit tests" --json
  corral run submit codex:9a1b2c3d --prompt-file task.md --on-busy queue --dry-run --json"#)]
struct RunSubmitArgs {
    /// Target session reference (<runtime>:<id>, e.g. pi:4r7w9k2m)
    target: String,
    /// Inline prompt text (mutually exclusive with --prompt-file)
    #[arg(long)]
    prompt: Option<String>,
    /// Read UTF-8 prompt from file path, or `-` for stdin
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Stable idempotency key; identical retry returns the existing run
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Optimistic-lock version token from `corral run status`
    #[arg(long)]
    if_version: Option<String>,
    /// Policy when target is busy: reject, queue (default), or steer
    #[arg(long, default_value = "queue")]
    on_busy: String,
    /// Max seconds a queued run may wait (1..=10800)
    #[arg(long)]
    queue_timeout: Option<u64>,
    /// Allow submitting even when another active run exists on the target
    #[arg(long)]
    allow_concurrent: bool,
    /// Link this run as a reply to an existing parent run ID
    #[arg(long)]
    reply_to: Option<String>,
    /// Start a fresh delegation chain instead of inheriting parent context
    #[arg(long)]
    new_chain: bool,
    /// Optional external task or issue reference stored on the run record
    #[arg(long)]
    task_ref: Option<String>,
    /// Validate inputs and print planned delivery without executing
    #[arg(long)]
    dry_run: bool,
    /// Sender session ref (<runtime>:<id>) or `none` (auto-detected by default)
    #[arg(long)]
    from_agent: Option<String>,
    /// Omit the default Corral reply-instruction footer
    #[arg(long)]
    no_reply_footer: bool,
    /// Output format: json or text (non-TTY defaults to json)
    #[arg(long)]
    format: Option<String>,
    /// Emit structured JSON envelope ({ok, data, error, meta})
    #[arg(long)]
    json: bool,
    /// Emit compact single-line JSON envelope
    #[arg(long)]
    compact: bool,
}

#[derive(Args)]
#[command(after_help = r#"Examples:
  corral run create --runtime pi --cwd /tmp/demo --model deepseek-v4.1-flash --prompt "Summarize README" --json
  corral run create --runtime pi --cwd /tmp/demo --prompt-file task.md --dry-run --json -- --no-skills --skill /tmp/s/SKILL.md"#)]
struct RunCreateArgs {
    /// Target runtime: claude, codex, opencode, cursor, pi, or antigravity
    #[arg(long)]
    runtime: String,
    /// Absolute working directory for the new hosted session
    #[arg(long)]
    cwd: String,
    /// Optional model identifier for the runtime (not supported on opencode)
    #[arg(long)]
    model: Option<String>,
    /// Inline initial prompt (mutually exclusive with --prompt-file)
    #[arg(long)]
    prompt: Option<String>,
    /// Read UTF-8 initial prompt from file path, or `-` for stdin
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Stable idempotency key; identical retry returns the existing run
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Optional external task or issue reference stored on the run record
    #[arg(long)]
    task_ref: Option<String>,
    /// Sender session ref (<runtime>:<id>) or `none` (auto-detected by default)
    #[arg(long)]
    from_agent: Option<String>,
    /// Omit the default Corral reply-instruction footer
    #[arg(long)]
    no_reply_footer: bool,
    /// Resolve launch argv and validate inputs without starting a session
    #[arg(long)]
    dry_run: bool,
    /// Output format: json or text (non-TTY defaults to json)
    #[arg(long)]
    format: Option<String>,
    /// Emit structured JSON envelope ({ok, data, error, meta})
    #[arg(long)]
    json: bool,
    /// Emit compact single-line JSON envelope
    #[arg(long)]
    compact: bool,
    /// Extra arguments forwarded verbatim to the runtime CLI after `--`
    #[arg(last = true, allow_hyphen_values = true, value_name = "RUNTIME_ARGS")]
    runtime_args: Vec<String>,
}

#[derive(Args)]
struct ListArgs {
    #[arg(long)]
    runtime: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    cwd: Option<String>,
    #[arg(long)]
    status: Option<String>,
    #[arg(long)]
    since: Option<String>,
    #[arg(long)]
    until: Option<String>,
    #[arg(short = 'n', long = "top")]
    top: Option<usize>,
    #[arg(long, default_value_t = 50)]
    limit: usize,
    #[arg(long, alias = "active")]
    live: bool,
    #[arg(long)]
    keepalive: bool,
    #[arg(long = "include-hidden")]
    include_hidden: bool,
    #[arg(long)]
    fresh: bool,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    format: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    compact: bool,
    #[arg(long)]
    fields: Option<String>,
}

#[derive(Args)]
struct SearchArgs {
    /// One or more search keywords (AND by default, OR with --any)
    #[arg(required = true)]
    keywords: Vec<String>,
    #[arg(long)]
    any: bool,
    #[arg(long)]
    deep: bool,
    #[arg(long)]
    scope: Option<String>,
    #[arg(long)]
    runtime: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    since: Option<String>,
    #[arg(long)]
    until: Option<String>,
    #[arg(short = 'n', long = "top")]
    top: Option<usize>,
    #[arg(long, default_value_t = 50)]
    limit: usize,
    #[arg(long, alias = "active")]
    live: bool,
    #[arg(long)]
    keepalive: bool,
    #[arg(long = "include-hidden")]
    include_hidden: bool,
    #[arg(long)]
    fresh: bool,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    format: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    compact: bool,
    #[arg(long)]
    fields: Option<String>,
}

#[derive(Args)]
struct RecallArgs {
    /// Natural-language or keyword query (or `index` / `status`)
    query: Vec<String>,
    /// Build or incrementally update the local recall index
    #[arg(long)]
    index: bool,
    /// Show recall index statistics
    #[arg(long)]
    status: bool,
    /// Skip local vector embedding during indexing (FTS5 BM25 only)
    #[arg(long)]
    lexical_only: bool,
    /// Force full rebuild when indexing
    #[arg(long)]
    force: bool,
    /// Never download model weights during indexing (strictly offline)
    #[arg(long)]
    no_download: bool,
    /// Search mode: hybrid (default), lexical, or semantic
    #[arg(long)]
    mode: Option<String>,
    /// Maximum number of sessions to return
    #[arg(short = 'n', long = "top", default_value_t = 8)]
    top: usize,
    /// Maximum matched chunks per session
    #[arg(long, default_value_t = 2)]
    chunks: usize,
    /// Filter by runtime (claude, codex, opencode, cursor, pi, antigravity)
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by project path substring
    #[arg(long)]
    project: Option<String>,
    /// Filter sessions updated since (e.g. 7d, 2026-12-01)
    #[arg(long)]
    since: Option<String>,
    /// Filter sessions updated until
    #[arg(long)]
    until: Option<String>,
    /// Boost chunks with troubleshooting, root-cause, pitfall, or fix signals
    #[arg(long)]
    pitfalls: bool,
    #[arg(long)]
    format: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    compact: bool,
}

#[derive(Args)]
struct ExportArgs {
    #[arg(long)]
    runtime: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    cwd: Option<String>,
    #[arg(long)]
    status: Option<String>,
    #[arg(long)]
    since: Option<String>,
    #[arg(long)]
    until: Option<String>,
    #[arg(long, default_value_t = 200)]
    limit: usize,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    format: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    compact: bool,
}

#[derive(Args)]
#[command(after_help = r#"Examples:
  corral send pi:4r7w9k2m "Please review the latest diff" --json
  corral send codex:9a1b2c3d --prompt-file msg.md --on-busy queue --ask --json"#)]
struct SendArgs {
    /// Target peer session reference (<runtime>:<id> from `corral peers`)
    target: String,
    /// Optional positional message (alternative to --prompt)
    message: Option<String>,
    /// Explicit message text flag (mutually exclusive with --prompt-file)
    #[arg(long)]
    prompt: Option<String>,
    /// Read UTF-8 message from file path, or `-` for stdin
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Request the receiver to report its final answer back when the turn ends
    #[arg(long, alias = "report-back")]
    ask: bool,
    /// Keep report-back disabled (default)
    #[arg(long)]
    no_report_back: bool,
    /// Omit the default reply instruction footer
    #[arg(long)]
    no_reply_footer: bool,
    /// Policy when receiver is busy: reject (default), queue, or steer
    #[arg(long, default_value = "reject")]
    on_busy: String,
    /// Max seconds a queued message may wait (1..=10800)
    #[arg(long)]
    queue_timeout: Option<u64>,
    /// Consume a parent run's reply grant and link into its chain
    #[arg(long)]
    reply_to: Option<String>,
    /// Start a new A2A message chain
    #[arg(long)]
    new_chain: bool,
    /// Sender session ref (<runtime>:<id>) or `none`
    #[arg(long)]
    from_agent: Option<String>,
    /// Stable idempotency key; identical retry returns the original run
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Validate target and quotas without sending
    #[arg(long)]
    dry_run: bool,
    /// Output format: json or text (non-TTY defaults to json)
    #[arg(long)]
    format: Option<String>,
    /// Emit structured JSON envelope ({ok, data, error, meta})
    #[arg(long)]
    json: bool,
    /// Emit compact single-line JSON envelope
    #[arg(long)]
    compact: bool,
}

#[derive(Subcommand)]
enum RunCommands {
    /// List delegated runs
    List {
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        active: bool,
        #[arg(long)]
        mine: bool,
        #[arg(short = 'n', long = "top", alias = "limit", default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Submit a delegated run to an existing session
    Submit(RunSubmitArgs),
    /// Create a fresh session and submit an initial run
    Create(RunCreateArgs),
    /// Wait for one or more runs to reach actionable/delivered/settled state (exits 6 on timeout)
    Wait {
        #[arg(required = true)]
        run_ids: Vec<String>,
        #[arg(long, default_value = "actionable")]
        until: String,
        #[arg(long, default_value_t = 60.0)]
        timeout: f64,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Show current status of one or more runs
    Status {
        #[arg(required = true)]
        run_ids: Vec<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Show events for a run
    Events {
        run_id: String,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(short = 'n', long = "top", default_value_t = 20)]
        top: usize,
        #[arg(long)]
        tail: Option<usize>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Show final result of a run
    Result {
        run_id: String,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Answer pending questions on a waiting_input run
    Answer {
        run_id: String,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        answers_json: String,
        #[arg(long)]
        if_version: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Queue a follow-up steering message on an active run
    Message {
        run_id: String,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        prompt_file: Option<PathBuf>,
        #[arg(long)]
        if_version: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Interrupt an active or queued run
    Interrupt {
        run_id: String,
        #[arg(long)]
        if_version: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Withdraw a queued follow-up message before dispatch
    Withdraw {
        run_id: String,
        #[arg(long)]
        message_id: String,
        #[arg(long)]
        if_version: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Recover supervision on an unsettled run without re-sending
    Recover {
        run_id: String,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Subcommand)]
enum A2aCommands {
    /// Inspect A2A status, pause state, active runs, and quotas
    Status {
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect recent A2A run ledger
    Ledger {
        #[arg(long, default_value_t = 24.0)]
        hours: f64,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Pause new A2A peer messaging (kill-switch)
    Pause {
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Resume A2A peer messaging
    Resume {
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Subcommand)]
enum InternalCommands {
    #[command(hide = true)]
    ClaudeModelEvent { ident: String, id: String },
    /// Internal entrypoint invoked by ~/.config/corral/plugins/a2a/bin/corral-a2a
    A2aDispatch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal Codex app-server WebSocket claim proxy
    CodexProxy {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal detached supervisor process for delegated runs
    RunSupervisor { run_id: String },
    /// Manage host-leases.sqlite3 entries
    Lease {
        #[command(subcommand)]
        sub: InternalLeaseCommands,
    },
    /// Manage hidden-sessions.sqlite3 entries
    Hidden {
        #[command(subcommand)]
        sub: InternalHiddenCommands,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Print build version and embedded crate info
    Version {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Check embedded engines, installed runtimes, tmux keepalive, and storage paths
    Doctor {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Scan all runtimes in-process via seshkit-core and emit sidebar-snapshot.json
    #[command(hide = true)]
    Scan {
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        write: bool,
        #[arg(long)]
        json: bool,
    },
    /// List active peer sessions with state, reachability, and recent edited files
    Peers {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        active: bool,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        files: bool,
        #[arg(long)]
        recent: Option<f64>,
        #[arg(short = 'n', long, alias = "top", default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// List recent sessions with merged titles, hosted tmux, and A2A status
    List(ListArgs),
    /// Search sessions across titles, paths, and optionally full conversation/activity
    Search(SearchArgs),
    /// Hybrid semantic + keyword session recall for AI agents (local-first)
    Recall(RecallArgs),
    /// Show plain-text conversation messages for a session (read-only)
    Show {
        session_ref: String,
        #[arg(short = 'n', long = "top", visible_aliases = ["messages", "last", "limit"])]
        top: Option<usize>,
        #[arg(long)]
        full: bool,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
        #[arg(long)]
        fields: Option<String>,
    },
    /// Show or export normalized transcript events (read-only)
    Share {
        session_ref: String,
        #[arg(long)]
        events: Option<String>,
        #[arg(long)]
        grep: Option<String>,
        #[arg(short = 'n', long = "top", alias = "tail")]
        top: Option<usize>,
        #[arg(long)]
        max_chars: Option<usize>,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Export filtered sessions as JSONL/JSON (read-only)
    Export(ExportArgs),
    /// Summarize active peers and recent sessions for a project, or single-session handoff context
    Context {
        /// Optional session reference (single-session handoff mode)
        session: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(short = 'n', long = "top", default_value_t = 15)]
        top: usize,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Machine-readable command catalog (core + installed plugins)
    Describe {
        targets: Vec<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Read-only diagnostics for Corral environment or a session
    Diagnose {
        session_ref: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Delegate, inspect, and control durable runs
    Run {
        #[command(subcommand)]
        sub: RunCommands,
    },
    /// Show active (unsettled) delegated runs (read-only shortcut)
    Runs {
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Send a peer A2A message to another session
    Send(SendArgs),
    /// A2A peer messaging status, ledger, and kill-switch controls
    A2a {
        #[command(subcommand)]
        sub: A2aCommands,
    },
    /// Manage installed external Corral plugins
    Plugin {
        #[command(subcommand)]
        sub: PluginCommands,
    },
    /// Passthrough to local agentflex binary
    #[command(hide = true)]
    Flex {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal plugin dispatch bridge
    #[command(hide = true)]
    Internal {
        #[command(subcommand)]
        sub: InternalCommands,
    },
    /// Pure seshctl-core launch/resume planning commands
    #[command(hide = true)]
    Control {
        #[command(subcommand)]
        sub: ControlCommands,
    },
    /// Run the pure-Rust background scanner and attention daemon
    #[command(hide = true)]
    Daemon {
        #[arg(long)]
        once: bool,
        #[arg(long, default_value_t = 5)]
        interval_secs: u64,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        attention_db: Option<PathBuf>,
        #[arg(long)]
        no_attention: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run the pure-Rust high-availability WebSocket/UDS remote gateway (zero PyO3)
    #[command(hide = true)]
    Gateway {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 7777)]
        port: u16,
        #[arg(long)]
        bridge_socket: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        worker_heartbeat_timeout_secs: u64,
        #[arg(last = true)]
        worker_argv: Vec<String>,
    },
    /// Run the pure-Rust UDS bridge worker paired with `corral-rs gateway`
    #[command(hide = true)]
    Worker {
        #[arg(long)]
        bridge_socket: Option<PathBuf>,
        #[arg(long, default_value_t = 10)]
        heartbeat_secs: u64,
    },
    /// Reclaim dead or expired idle hosted tmux sessions while protecting active viewers & A2A runs
    #[command(hide = true)]
    Reclaim {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        max_idle_secs: Option<f64>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect or pair remote host service
    Remote {
        #[command(subcommand)]
        sub: RemoteCommands,
    },
    /// Generate read-only external continuation plans (`corral plan continue`)
    Plan {
        #[command(subcommand)]
        sub: PlanCommands,
    },
    /// Inspect or clear safely rebuildable local Corral caches
    Cache {
        #[command(subcommand)]
        sub: CacheCommands,
    },
    /// Manage interactive shell shims for routing runtimes through Corral
    Shim {
        #[command(subcommand)]
        sub: ShimCommands,
    },
    /// Manage bundled Corral agent skills across installed runtimes
    Skills {
        #[command(subcommand)]
        sub: SkillsCommands,
    },
    /// Inspect pure-Rust remote identity & paired devices (compatibility alias)
    #[command(hide = true)]
    RemoteStatus {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Generate a one-time pairing code (compatibility alias)
    #[command(hide = true)]
    RemotePair {
        #[arg(long, default_value = "full")]
        mode: String,
        #[arg(long, default_value_t = 300)]
        ttl_secs: u64,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Run the unified all-in-one pure-Rust Corral host service (daemon + gateway + encrypted worker + relay)
    Serve {
        #[arg(long, default_value = "0.0.0.0")]
        host: String,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        no_daemon: bool,
        #[arg(long)]
        no_relay: bool,
        #[arg(long)]
        no_p2p: bool,
    },
    /// Launch the native Rust TUI (`corral-tui-rs`)
    Tui {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch a Claude Code session directly (active 6-runtime allowlist)
    #[command(disable_help_flag = true)]
    Claude {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch a Codex session directly (active 6-runtime allowlist)
    #[command(disable_help_flag = true)]
    Codex {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch an OpenCode session directly (active 6-runtime allowlist)
    #[command(disable_help_flag = true)]
    Opencode {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch a Cursor session directly (active 6-runtime allowlist)
    #[command(disable_help_flag = true, visible_aliases = ["cursor-agent", "agent"])]
    Cursor {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch a Pi session directly (active 6-runtime allowlist)
    #[command(disable_help_flag = true)]
    Pi {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch an Antigravity session directly (active 6-runtime allowlist)
    #[command(disable_help_flag = true, visible_alias = "antigravity")]
    Agy {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Sign in to multi-tenant public relay (`corral remote login`)
    Login {
        #[arg(long)]
        relay_url: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Clear saved relay account credentials (`corral remote logout`)
    Logout {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect saved relay account credentials (`corral remote whoami`)
    Whoami {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Generate a deterministic cross-assistant handoff package and target launch plan
    Handoff {
        /// Source session key (<runtime>:<id>)
        source: String,
        /// Target runtime (claude, codex, opencode, cursor, pi, agy)
        #[arg(long)]
        to: String,
        /// Optional override working directory
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect CLI install channel/version or upgrade the pure-Rust binary
    Update {
        /// Report current CLI version and install channel without modifying anything
        #[arg(long)]
        status: bool,
        /// Target version to install (e.g. 1.0.18 or v1.0.18)
        #[arg(long)]
        version: Option<String>,
        /// Skip macOS companion app update checks (also honored via CORRAL_UPDATE_NO_MAC=1)
        #[arg(long)]
        no_mac: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Dynamic routing for installed external plugins (e.g. smartlist, sl, quotas)
    #[command(external_subcommand)]
    External(Vec<String>),
}

fn find_tui_binary() -> Option<PathBuf> {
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

fn launch_tui(args: &[String]) -> Result<()> {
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

fn build_update_status_payload(exe: &std::path::Path) -> serde_json::Value {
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

fn parse_ver_tuple(text: &str) -> Option<Vec<u32>> {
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

fn brew_installed_version() -> Option<Vec<u32>> {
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

fn run_update_command(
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
struct BinaryFingerprint {
    canonical: PathBuf,
    len: u64,
    mtime: Option<std::time::SystemTime>,
}

fn binary_fingerprint(path: &std::path::Path) -> Option<BinaryFingerprint> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    Some(BinaryFingerprint {
        canonical,
        len: meta.len(),
        mtime: meta.modified().ok(),
    })
}

fn probe_binary_version(path: &std::path::Path) -> Option<String> {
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

fn dispatch_command(command: Commands) -> Result<()> {
    match command {
        Commands::Version {
            json: as_json,
            compact,
        } => {
            if as_json || compact {
                print_json(
                    &ok_envelope(
                        json!({
                            "package": "corral-rs",
                            "version": env!("CARGO_PKG_VERSION"),
                            "implementation": "rust",
                            "embedded": [
                                "corral-core",
                                "corral-daemon",
                                "corral-remote",
                                "seshkit-core",
                                "seshctl-core"
                            ],
                        }),
                        None,
                    ),
                    compact,
                );
            } else {
                println!(
                    "corral-rs {} (rust: corral-core + corral-daemon + corral-remote + seshkit-core + seshctl-core)",
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
        Commands::Doctor {
            json: as_json,
            compact,
        } => {
            let runtimes = detect_installed_runtimes();
            let hosted = list_hosted_tmux_sessions();
            let active_runs = load_active_runs();
            let tui_bin = find_tui_binary();
            let payload = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "cache_dir": cache_dir(),
                "control_root": control_root(),
                "snapshot_exists": sidebar_snapshot_path().is_file(),
                "control_db_exists": control_root().join("runs.sqlite3").is_file(),
                "hosted_tmux_sessions": hosted.len(),
                "active_delegated_runs": active_runs.len(),
                "tui_binary": tui_bin,
                "runtimes": runtimes,
            });
            if as_json || compact {
                print_json(&ok_envelope(payload, None), compact);
            } else {
                println!("corral-rs {} doctor", env!("CARGO_PKG_VERSION"));
                println!("  cache_dir            : {}", cache_dir().display());
                println!("  control_root         : {}", control_root().display());
                println!("  hosted tmux sessions : {}", hosted.len());
                println!("  active A2A runs      : {}", active_runs.len());
                println!(
                    "  corral-tui-rs        : {}",
                    tui_bin
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "not found".to_string())
                );
                let mut rts: Vec<_> = runtimes.into_iter().collect();
                rts.sort_by(|a, b| a.0.cmp(&b.0));
                for (rt, avail) in rts {
                    println!(
                        "  runtime {:<12} : {}",
                        rt,
                        if avail { "available" } else { "missing" }
                    );
                }
            }
        }
        Commands::Scan {
            limit,
            runtime,
            out,
            write,
            json: as_json,
        } => {
            let runtimes_filter = runtime.map(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
            let cfg = ScanConfig {
                limit_per_runtime: limit,
                runtimes_filter,
                ..Default::default()
            };
            let t0 = Instant::now();
            let snap = scan_sidebar_snapshot(&cfg);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let written_path = if write || out.is_some() {
                let target = out.unwrap_or_else(sidebar_snapshot_path);
                snap.write_atomic(&target)?;
                Some(target)
            } else {
                None
            };

            let by_runtime: serde_json::Map<String, serde_json::Value> = snap
                .sessions
                .iter()
                .map(|(k, v)| (k.clone(), json!(v.len())))
                .collect();

            if as_json {
                print_json(
                    &ok_envelope(
                        json!({
                            "total_sessions": snap.total_sessions(),
                            "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
                            "by_runtime": by_runtime,
                            "written_to": written_path,
                        }),
                        None,
                    ),
                    false,
                );
            } else {
                println!(
                    "Scanned {} sessions across {} runtimes in {:.1} ms",
                    snap.total_sessions(),
                    snap.sessions.len(),
                    elapsed_ms
                );
                for (rt, list) in &snap.sessions {
                    println!("  {:<12} {}", rt, list.len());
                }
                if let Some(p) = written_path {
                    println!("Wrote atomic snapshot -> {}", p.display());
                }
            }
        }
        Commands::Peers {
            project,
            active,
            runtime,
            files,
            recent,
            limit,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_peers(
                project, active, runtime, files, recent, limit, format, as_json, compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::List(ListArgs {
            runtime,
            project,
            cwd,
            status,
            since,
            until,
            top,
            limit,
            live,
            keepalive,
            include_hidden,
            fresh,
            out,
            format,
            json: as_json,
            compact,
            fields,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_list(
                runtime,
                project,
                cwd,
                status,
                since,
                until,
                top,
                limit,
                live,
                keepalive,
                include_hidden,
                fresh,
                out,
                format,
                as_json,
                compact,
                fields,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Recall(RecallArgs {
            query,
            index,
            status,
            lexical_only,
            force,
            no_download,
            mode,
            top,
            chunks,
            runtime,
            project,
            since,
            until,
            pitfalls,
            format,
            json: as_json,
            compact,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = recall::cmd_recall(
                query,
                index,
                status,
                lexical_only,
                force,
                no_download,
                mode,
                top,
                chunks,
                runtime,
                project,
                since,
                until,
                pitfalls,
                format,
                as_json,
                compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Search(SearchArgs {
            keywords,
            any,
            deep,
            scope,
            runtime,
            project,
            since,
            until,
            top,
            limit,
            live,
            keepalive,
            include_hidden,
            fresh,
            out,
            format,
            json: as_json,
            compact,
            fields,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_search(
                keywords,
                any,
                deep,
                scope,
                runtime,
                project,
                since,
                until,
                top,
                limit,
                live,
                keepalive,
                include_hidden,
                fresh,
                out,
                format,
                as_json,
                compact,
                fields,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Show {
            session_ref,
            top,
            full,
            out,
            format,
            json: as_json,
            compact,
            fields,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_show(
                session_ref,
                top,
                full,
                out,
                format,
                as_json,
                compact,
                fields,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Share {
            session_ref,
            events,
            grep,
            top,
            max_chars,
            out,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_share(
                session_ref,
                events,
                grep,
                top,
                max_chars,
                out,
                format,
                as_json,
                compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Export(ExportArgs {
            runtime,
            project,
            cwd,
            status,
            since,
            until,
            limit,
            out,
            format,
            json: as_json,
            compact,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_export(
                runtime, project, cwd, status, since, until, limit, out, format, as_json, compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Context {
            session,
            project,
            since,
            top,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_context(session, project, since, top, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Describe {
            targets,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_describe(targets, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Diagnose {
            session_ref,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_diagnose(session_ref, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Run { sub } => match sub {
            RunCommands::List {
                target,
                active,
                mine,
                limit,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_list(target, active, mine, limit, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Submit(RunSubmitArgs {
                target,
                prompt,
                prompt_file,
                idempotency_key,
                if_version,
                on_busy,
                queue_timeout,
                allow_concurrent,
                reply_to,
                new_chain,
                task_ref,
                dry_run,
                from_agent,
                no_reply_footer,
                format,
                json: as_json,
                compact,
            }) => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_submit(
                    target,
                    prompt,
                    prompt_file,
                    idempotency_key,
                    if_version,
                    on_busy,
                    queue_timeout,
                    allow_concurrent,
                    reply_to,
                    new_chain,
                    task_ref,
                    from_agent,
                    no_reply_footer,
                    dry_run,
                    format,
                    as_json,
                    compact,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Create(RunCreateArgs {
                runtime,
                cwd,
                model,
                prompt,
                prompt_file,
                idempotency_key,
                task_ref,
                from_agent,
                no_reply_footer,
                dry_run,
                format,
                json: as_json,
                compact,
                runtime_args,
            }) => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_create(
                    runtime,
                    cwd,
                    model,
                    prompt,
                    prompt_file,
                    idempotency_key,
                    task_ref,
                    from_agent,
                    no_reply_footer,
                    dry_run,
                    format,
                    as_json,
                    compact,
                    runtime_args,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Wait {
                run_ids,
                until,
                timeout,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_wait(run_ids, until, timeout, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Status {
                run_ids,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_status(run_ids, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Events {
                run_id,
                after,
                top,
                tail,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_events(run_id, after, top, tail, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Result {
                run_id,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_result(run_id, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Answer {
                run_id,
                request_id,
                answers_json,
                if_version,
                idempotency_key,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_answer(
                    run_id,
                    request_id,
                    answers_json,
                    if_version,
                    idempotency_key,
                    runs::RunOutputOpts {
                        format,
                        json: as_json,
                        compact,
                    },
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Message {
                run_id,
                prompt,
                prompt_file,
                if_version,
                idempotency_key,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_message(
                    run_id,
                    prompt,
                    prompt_file,
                    if_version,
                    idempotency_key,
                    runs::RunOutputOpts {
                        format,
                        json: as_json,
                        compact,
                    },
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Interrupt {
                run_id,
                if_version,
                idempotency_key,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_interrupt(
                    run_id,
                    if_version,
                    idempotency_key,
                    format,
                    as_json,
                    compact,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Withdraw {
                run_id,
                message_id,
                if_version,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_withdraw(
                    run_id, message_id, if_version, format, as_json, compact,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Recover {
                run_id,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_recover(run_id, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
        },
        Commands::Runs {
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = runs::cmd_run_list(None, true, false, 50, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Send(SendArgs {
            target,
            message,
            prompt,
            prompt_file,
            ask,
            no_report_back,
            no_reply_footer,
            on_busy,
            queue_timeout,
            reply_to,
            new_chain,
            from_agent,
            idempotency_key,
            dry_run,
            format,
            json: as_json,
            compact,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = runs::cmd_send(
                target,
                prompt.or(message),
                prompt_file,
                ask,
                no_report_back,
                no_reply_footer,
                on_busy,
                queue_timeout,
                reply_to,
                new_chain,
                from_agent,
                idempotency_key,
                dry_run,
                format,
                as_json,
                compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::A2a { sub } => match sub {
            A2aCommands::Status {
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_status(format, as_json, compact),
                    err_json,
                    compact,
                );
            }
            A2aCommands::Ledger {
                hours,
                limit,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_ledger(hours, limit, format, as_json, compact),
                    err_json,
                    compact,
                );
            }
            A2aCommands::Pause {
                reason,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_pause(reason, format, as_json, compact),
                    err_json,
                    compact,
                );
            }
            A2aCommands::Resume {
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_resume(format, as_json, compact),
                    err_json,
                    compact,
                );
            }
        },
        Commands::Plugin { sub } => {
            let (res, err_json, compact) = dispatch_plugin(sub);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Flex { args } => {
            handle_cli_result(runs::cmd_flex(&args), false, false);
        }
        Commands::Internal { sub } => match sub {
            InternalCommands::A2aDispatch { args } => {
                let mut full = vec!["corral".to_string()];
                if args
                    .first()
                    .is_some_and(|a| matches!(a.as_str(), "status" | "ledger" | "pause" | "resume"))
                {
                    full.push("a2a".to_string());
                }
                full.extend(args.clone());
                match Cli::try_parse_from(full) {
                    Ok(parsed) => {
                        if let Some(cmd) = parsed.command {
                            return dispatch_command(cmd);
                        }
                    }
                    Err(_) => {
                        let code = corral_core::a2a::dispatch_a2a(&args)?;
                        if code != 0 {
                            std::process::exit(code);
                        }
                    }
                }
            }
            InternalCommands::ClaudeModelEvent { ident, id } => {
                corral_core::model_switch::claude_hook::receive(&ident, &id)
            }
            InternalCommands::CodexProxy { args } => {
                let code = corral_core::codex_proxy::run_codex_proxy(&args)?;
                if code != 0 {
                    std::process::exit(code);
                }
            }
            InternalCommands::RunSupervisor { run_id } => {
                handle_cli_result(supervisor::run_supervisor_main(&run_id), true, false);
            }
            InternalCommands::Lease { sub } => {
                handle_cli_result(dispatch_internal_lease(sub), true, false);
            }
            InternalCommands::Hidden { sub } => {
                handle_cli_result(dispatch_internal_hidden(sub), true, false);
            }
        },
        Commands::Control { sub } => match sub {
            ControlCommands::PlanCreate {
                runtime,
                cwd,
                json: as_json,
            } => {
                let Some(argv) = build_create_argv(&runtime, &cwd) else {
                    bail!("unsupported runtime or invalid cwd: {runtime}");
                };
                if as_json {
                    print_json(&ok_envelope(json!({ "argv": argv }), None), false);
                } else {
                    println!("{}", argv.join(" "));
                }
            }
            ControlCommands::PlanResume {
                runtime,
                session_id,
                path,
                cwd,
                json: as_json,
            } => {
                let Some(argv) = build_resume_argv(&runtime, &session_id, &path, &cwd) else {
                    bail!("unsupported runtime or resume parameters: {runtime}");
                };
                if as_json {
                    print_json(&ok_envelope(json!({ "argv": argv }), None), false);
                } else {
                    println!("{}", argv.join(" "));
                }
            }
        },
        Commands::Daemon {
            once,
            interval_secs,
            limit,
            out,
            attention_db,
            no_attention,
            json: as_json,
        } => {
            let cfg = DaemonConfig {
                snapshot_path: out.unwrap_or_else(sidebar_snapshot_path),
                attention_db_path: attention_db.unwrap_or_else(attention_db_path),
                interval: Duration::from_secs(interval_secs.max(1)),
                limit_per_runtime: limit,
                write_attention: !no_attention,
                ..Default::default()
            };
            if once {
                let mut last_hash = None;
                let stats = run_once(&cfg, &mut last_hash)?;
                if as_json {
                    print_json(&ok_envelope(json!(stats), None), false);
                } else {
                    println!(
                        "corral-daemon tick: {} sessions, {} active A2A runs, {} attention updates, snapshot_written={} ({:.1} ms)",
                        stats.total_sessions,
                        stats.active_runs,
                        stats.attention_updated,
                        stats.snapshot_written,
                        stats.elapsed_ms
                    );
                }
            } else {
                let stop = Arc::new(AtomicBool::new(false));
                run_loop(&cfg, stop)?;
            }
        }
        Commands::Gateway {
            host,
            port,
            bridge_socket,
            worker_heartbeat_timeout_secs,
            worker_argv,
        } => {
            let cfg = GatewayConfig {
                listen_host: host,
                local_port: port,
                bridge_socket: bridge_socket
                    .unwrap_or_else(|| cache_dir().join("remote-bridge.sock")),
                version: env!("CARGO_PKG_VERSION").to_string(),
                worker_argv,
                worker_heartbeat_timeout_secs,
                discovery_json: None,
            };
            run_gateway_blocking(cfg).map_err(anyhow::Error::msg)?;
        }
        Commands::Worker {
            bridge_socket,
            heartbeat_secs,
        } => {
            let cfg = WorkerConfig::plaintext(
                bridge_socket.unwrap_or_else(|| cache_dir().join("remote-bridge.sock")),
                Duration::from_secs(heartbeat_secs.max(1)),
                env!("CARGO_PKG_VERSION").to_string(),
            );
            run_worker_blocking(cfg).map_err(anyhow::Error::msg)?;
        }
        Commands::Reclaim {
            dry_run,
            max_idle_secs,
            json: as_json,
        } => {
            let mut cfg = ReclaimConfig {
                dry_run,
                ..Default::default()
            };
            if let Some(secs) = max_idle_secs {
                cfg.max_idle_secs = Some(secs);
            }
            let report = reclaim_hosted_sessions(&cfg)?;
            if as_json {
                print_json(&ok_envelope(json!(report), None), false);
            } else {
                println!(
                    "Reclaim (dry_run={}): inspected={}, protected={}, candidates={}",
                    report.dry_run,
                    report.inspected,
                    report.protected,
                    report.candidates.len()
                );
                for c in &report.candidates {
                    println!(
                        "  {} ({}) reason={} killed={}",
                        c.tmux_name, c.socket, c.reason, c.killed
                    );
                }
            }
        }
        Commands::Remote { sub } => {
            let (res, as_json, compact) = dispatch_remote(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Plan { sub } => {
            let (res, as_json, compact) = dispatch_plan(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Cache { sub } => {
            let (res, as_json, compact) = dispatch_cache(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Shim { sub } => {
            let (res, as_json, compact) = dispatch_shim(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Skills { sub } => {
            let (res, as_json, compact) = dispatch_skills(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::RemoteStatus {
            json: as_json,
            compact,
        } => {
            let res = cmd_status(as_json, compact);
            handle_cli_result(res, as_json, compact);
        }
        Commands::RemotePair {
            mode,
            ttl_secs,
            json: as_json,
            compact,
        } => {
            let res = cmd_pair(false, mode, ttl_secs, false, as_json, compact);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Serve {
            host,
            port,
            no_daemon,
            no_relay,
            no_p2p,
        } => {
            let _ = corral_core::plugins::ensure_default_plugins_installed();
            let dir = remote_dir();
            let (state, id_key, host_ed_key) = ensure_initialized_state(&dir)?;
            let bind_port = port.unwrap_or(if state.local_port > 0 {
                state.local_port
            } else {
                8737
            });
            let bridge_sock = dir.join("remote-bridge.sock");
            let version = env!("CARGO_PKG_VERSION").to_string();
            let p2p_active = !no_p2p && state.p2p_enabled;
            let p2p_secret_key = if p2p_active {
                match corral_remote::config::load_or_create_p2p_key_in(&dir) {
                    Ok(k) => Some(k),
                    Err(e) => {
                        eprintln!("[corral-remote] warning: failed loading p2p.key: {e}");
                        None
                    }
                }
            } else {
                None
            };
            let p2p_endpoint_id = p2p_secret_key
                .as_ref()
                .map(corral_remote::p2p::endpoint_id_from_secret)
                .unwrap_or_default();
            let p2p_relay_spec = corral_remote::config::effective_p2p_relay_url(&state);

            println!(
                "corral-rs serve {} starting (host_id={}, ws={}:{}, relay={}, p2p={})",
                version,
                state.host_id,
                host,
                bind_port,
                if !no_relay && state.relay_enabled && !state.relay_url.is_empty() {
                    state.relay_url.as_str()
                } else {
                    "disabled"
                },
                if p2p_secret_key.is_some() {
                    p2p_endpoint_id.as_str()
                } else {
                    "disabled"
                }
            );

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let (sd_tx, sd_rx) = tokio::sync::watch::channel(false);
                let stop_flag = Arc::new(AtomicBool::new(false));

                // Start the background full-text search index & complete-catalog reconciler
                // off the interactive RPC path so `search.fulltext` and `sessions.list q=`
                // serve lock-free in-memory snapshots in milliseconds.
                corral_core::search_index::global_search_service()
                    .start_background(stop_flag.clone());

                // Heal enabled plugins' external dependencies (e.g. stale `subswap`) in the
                // background without delaying server readiness.
                corral_core::plugins::spawn_enabled_plugin_dependency_recovery();

                let status_tracker = corral_remote::status::RemoteStatusTracker::new();
                let push_engine = Arc::new(PushEngine::open(dir.clone()));
                let (push_tx, push_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                let (http_push_tx, http_push_rx) =
                    tokio::sync::mpsc::unbounded_channel::<corral_remote::http_push::HttpPushJob>();
                let (receipt_tx, mut receipt_rx) =
                    tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
                let http_push_task = corral_remote::http_push::spawn_http_push_worker(
                    http_push_rx,
                    receipt_tx.clone(),
                    sd_rx.clone(),
                );
                let push_bridge = RelayPushBridge {
                    outbound_rx: Arc::new(tokio::sync::Mutex::new(push_rx)),
                    receipt_tx,
                };
                let relay_ws_active =
                    !no_relay && state.relay_enabled && !state.relay_url.is_empty();
                let push_host_id = state.host_id.clone();

                let pe_receipt = push_engine.clone();
                let tracker_receipt = status_tracker.clone();
                let mut sd_rx_receipt = sd_rx.clone();
                let receipt_task = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            Some(val) = receipt_rx.recv() => {
                                if let Ok(r) = serde_json::from_value::<PushReceipt>(val) {
                                    tracker_receipt.record_push_receipt_outcome(
                                        r.ok,
                                        &r.code,
                                        &r.reason,
                                    );
                                    pe_receipt.on_push_receipt(&r, push_now_unix_f64());
                                }
                            }
                            _ = sd_rx_receipt.changed() => {
                                if *sd_rx_receipt.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                });

                // Register live quota snapshot observer so manual UI refreshes also evaluate
                // Subswap quota-recovery transitions immediately.
                {
                    let pe_q = push_engine.clone();
                    let dir_q = dir.clone();
                    let tx_q = push_tx.clone();
                    let http_tx_q = http_push_tx.clone();
                    let host_id_q = push_host_id.clone();
                    let tracker_q = status_tracker.clone();
                    corral_remote::rpc::plugins::set_quotas_snapshot_observer(Arc::new(move |payload| {
                        let st = load_state_from(&dir_q);
                        let devices: Vec<PushDevice> = st
                            .devices
                            .iter()
                            .map(|d| PushDevice {
                                id: d.id.clone(),
                                public_key: d.public_key.clone(),
                                push_token: d.push_token.clone(),
                                push_env: d.push_env.clone(),
                                push_gateway_url: d.push_gateway_url.clone(),
                                push_grant: d.push_grant.clone(),
                                notify_completed: d.notify_completed,
                                notify_aborted: d.notify_aborted,
                                notify_transient: d.notify_transient,
                                notify_quota_recovered: d.notify_quota_recovered,
                            })
                            .collect();
                        let (_, quota_events) = pe_q.on_quotas_snapshot(
                            payload,
                            &devices,
                            push_now_unix_f64(),
                            |dev, pt| {
                                corral_remote::http_push::seal_for_paired_device(
                                    &id_key,
                                    &dev.public_key,
                                    pt,
                                )
                                .inspect_err(|e| {
                                    tracker_q.record_push_seal_error(dev.device_key(), &e.to_string());
                                })
                            },
                            |frame| {
                                corral_remote::http_push::dispatch_push_payload(
                                    &frame.gateway_url,
                                    &frame.grant,
                                    &frame.token,
                                    &frame.env,
                                    &frame.payload,
                                    &frame.id,
                                    &host_id_q,
                                    relay_ws_active,
                                    &http_tx_q,
                                    &tx_q,
                                    || Ok(serde_json::to_vec(&frame)?),
                                )
                            },
                        );
                        for ev in quota_events {
                            let summary = serde_json::json!({
                                "key": ev.key,
                                "id": ev.key,
                                "runtime": ev.runtime,
                                "title": ev.title,
                                "cwd": "",
                                "status": "",
                                "live": false,
                                "mtime": ev.ts,
                                "last_agent": ev.body,
                                "completion_id": ev.completion_id,
                            });
                            corral_remote::push::broadcast_global_sessions_notification(
                                &ev.kind, summary,
                            );
                        }
                    }));
                }

                // Periodic Subswap quota-recovery monitor when the `subswap` plugin is enabled.
                {
                    let sf_q = stop_flag.clone();
                    let pe_q = push_engine.clone();
                    std::thread::spawn(move || {
                        let mut last_live_probe = 0.0f64;
                        while !sf_q.load(std::sync::atomic::Ordering::Relaxed) {
                            if corral_remote::plugin_rpc::global_plugin_rpc_manager()
                                .has_quotas_plugin()
                            {
                                let now = push_now_unix_f64();
                                let do_live = pe_q.needs_live_quota_refresh(now)
                                    && (now - last_live_probe) >= 60.0;
                                if do_live {
                                    last_live_probe = now;
                                }
                                let _ = corral_remote::rpc::plugins::fetch_quotas_snapshot(do_live);
                            }
                            for _ in 0..40 {
                                if sf_q.load(std::sync::atomic::Ordering::Relaxed) {
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(500));
                            }
                        }
                    });
                }

                let daemon_handle = if !no_daemon {
                    let sf = stop_flag.clone();
                    let pe = push_engine.clone();
                    let dir_push = dir.clone();
                    let tx_push = push_tx.clone();
                    let http_tx_push = http_push_tx.clone();
                    let host_id_push = push_host_id.clone();
                    let tracker_push = status_tracker.clone();
                    Some(std::thread::spawn(move || {
                        let _ = run_loop_with_artifacts_hook(&DaemonConfig::default(), sf, move |artifacts| {
                            let snap = &artifacts.snapshot;
                            if artifacts.stats.snapshot_written
                                || artifacts.stats.attention_updated > 0
                            {
                                // Immediately push updated session list (red dots / live state)
                                // to all connected LAN + Relay clients without waiting for the
                                // 1-second SubscriptionHub poll timer.
                                corral_remote::push::notify_global_sessions_changed();
                                corral_core::search_index::global_search_service()
                                    .notify_snapshot_updated();
                            }
                            let st = load_state_from(&dir_push);
                            let devices: Vec<PushDevice> = st
                                .devices
                                .iter()
                                .filter(|d| !d.push_token.trim().is_empty())
                                .map(|d| PushDevice {
                                    id: d.id.clone(),
                                    public_key: d.public_key.clone(),
                                    push_token: d.push_token.clone(),
                                    push_env: d.push_env.clone(),
                                    push_gateway_url: d.push_gateway_url.clone(),
                                    push_grant: d.push_grant.clone(),
                                    notify_completed: d.notify_completed,
                                    notify_aborted: d.notify_aborted,
                                    notify_transient: d.notify_transient,
                                    notify_quota_recovered: d.notify_quota_recovered,
                                })
                                .collect();
                            let installed = detect_installed_runtimes();
                            let visible = |rt: &str| installed.get(rt) == Some(&true);
                            let filtered_snapshot = snap.sessions.keys().any(|rt| !visible(rt)).then(|| {
                                let mut filtered = snap.clone();
                                filtered.sessions.retain(|rt, _| visible(rt));
                                filtered
                            });
                            let now = push_now_unix_f64();
                            let (_, local_events) = pe.on_snapshot_with_attention(
                                filtered_snapshot.as_ref().unwrap_or(snap),
                                &artifacts.attention_map,
                                &devices,
                                now,
                                |dev, pt| {
                                    corral_remote::http_push::seal_for_paired_device(
                                        &id_key,
                                        &dev.public_key,
                                        pt,
                                    )
                                    .inspect_err(|e| {
                                        tracker_push
                                            .record_push_seal_error(dev.device_key(), &e.to_string());
                                    })
                                },
                                |frame| {
                                    corral_remote::http_push::dispatch_push_payload(
                                        &frame.gateway_url,
                                        &frame.grant,
                                        &frame.token,
                                        &frame.env,
                                        &frame.payload,
                                        &frame.id,
                                        &host_id_push,
                                        relay_ws_active,
                                        &http_tx_push,
                                        &tx_push,
                                        || Ok(serde_json::to_vec(&frame)?),
                                    )
                                },
                            );
                            for ev in local_events {
                                if let Some((rt, sid)) = ev.key.split_once(':') {
                                    if let Some(sess) = snap
                                        .sessions
                                        .get(rt)
                                        .and_then(|list| list.iter().find(|s| s.id == sid))
                                    {
                                        let summary =
                                            corral_remote::rpc::session_list::build_session_summary_payload_with(
                                                sess,
                                                &artifacts.active_runs,
                                                &artifacts.attention_map,
                                                now,
                                            );
                                        corral_remote::push::broadcast_global_sessions_notification(
                                            &ev.kind, summary,
                                        );
                                    }
                                }
                            }
                        });
                    }))
                } else {
                    None
                };

                let discovery_pub_hex: String = corral_remote::crypto::public_key_bytes(&id_key)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let discovery_json = serde_json::json!({
                    "ok": true,
                    "version": version.clone(),
                    "host_id": state.host_id.clone(),
                    "host_name": state.host_name.clone(),
                    "public_key": discovery_pub_hex,
                    "relay_url": if !no_relay && state.relay_enabled { state.relay_url.as_str() } else { "" },
                    "p2p_enabled": p2p_secret_key.is_some(),
                    "p2p_endpoint_id": p2p_endpoint_id,
                    "local_port": bind_port,
                }).to_string();
                let gw_cfg = GatewayConfig {
                    listen_host: host,
                    local_port: bind_port,
                    bridge_socket: bridge_sock.clone(),
                    version: version.clone(),
                    worker_argv: Vec::new(),
                    worker_heartbeat_timeout_secs: 30,
                    discovery_json: Some(discovery_json),
                };
                let p2p_cfg = p2p_secret_key.map(|secret_key| P2pGatewayConfig {
                    secret_key,
                    relay_url: if p2p_relay_spec.is_empty() {
                        None
                    } else {
                        Some(p2p_relay_spec)
                    },
                    bind_addr: None,
                    status_tracker: Some(status_tracker.clone()),
                });
                let sd_rx_gw = sd_rx.clone();
                let gw_task = tokio::spawn(async move {
                    if let Err(e) = run_gateway_async_with_p2p(gw_cfg, p2p_cfg, sd_rx_gw).await {
                        eprintln!("[corral-gateway] error: {e}");
                    }
                });

                corral_remote::live_stream::start_global_live_stream_service();
                let allowed_device_keys = paired_device_public_keys(&state);
                let host_mldsa65_seed = match corral_remote::config::load_or_create_mldsa65_seed_in(&dir) {
                    Ok(seed) => Some(seed),
                    Err(e) => {
                        eprintln!("[corral-remote] warning: failed loading mldsa65.key: {e}");
                        None
                    }
                };
                let wk_cfg = WorkerConfig {
                    bridge_socket: bridge_sock,
                    heartbeat_interval: Duration::from_secs(10),
                    version: version.clone(),
                    host_static_private: Some(id_key),
                    allowed_device_keys: allowed_device_keys.clone(),
                    host_mldsa65_seed,
                    allowed_device_pq_keys: std::collections::HashMap::new(),
                    compress_responses: true,
                    status_tracker: Some(status_tracker.clone()),
                };
                let mut sd_rx_wk = sd_rx.clone();
                let wk_task = tokio::spawn(async move {
                    let mut backoff = Duration::from_millis(500);
                    let max_backoff = Duration::from_secs(5);
                    loop {
                        if *sd_rx_wk.borrow() {
                            break;
                        }
                        let started = std::time::Instant::now();
                        match run_worker_async(wk_cfg.clone(), sd_rx_wk.clone()).await {
                            Ok(()) if *sd_rx_wk.borrow() => break,
                            Ok(()) => {
                                eprintln!("[corral-worker] exited unexpectedly; restarting");
                            }
                            Err(e) => {
                                if *sd_rx_wk.borrow() {
                                    break;
                                }
                                eprintln!("[corral-worker] error: {e}; restarting");
                            }
                        }
                        if started.elapsed() >= Duration::from_secs(30) {
                            backoff = Duration::from_millis(500);
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = sd_rx_wk.changed() => {
                                if *sd_rx_wk.borrow() {
                                    break;
                                }
                            }
                        }
                        backoff = (backoff * 2).min(max_backoff);
                    }
                });

                let relay_task = if !no_relay && state.relay_enabled && !state.relay_url.is_empty()
                {
                    let rcfg = RelayClientConfig {
                        relay_ws_url: format!("{}/v2/host", state.relay_url.trim_end_matches('/')),
                        identity_private: id_key,
                        host_ed25519_seed: host_ed_key,
                        allowed_device_keys,
                        host_mldsa65_seed,
                        allowed_device_pq_keys: std::collections::HashMap::new(),
                        version: version.clone(),
                        compress_responses: true,
                        status_tracker: Some(status_tracker.clone()),
                        push_bridge: Some(push_bridge),
                    };
                    Some(tokio::spawn(run_relay_loop(rcfg, sd_rx.clone())))
                } else {
                    None
                };

                // Write remote.pid + periodic remote-status.json for Corral.app discovery
                let pid_path = dir.join("remote.pid");
                let status_path = dir.join("remote-status.json");
                let _ = std::fs::write(&pid_path, format!("{}\n", std::process::id()));

                // Keep `keepalive.tmux.conf` current, heal TrueColor, and recycle any idle
                // keepalive server whose tmux binary drifted after an out-of-band `tmux` upgrade.
                let _ = corral_tmux::ensure_keepalive_tmux_conf();
                let _ = corral_tmux::heal_keepalive_server_version_skew(None);
                let _ = corral_tmux::ensure_truecolor_on_socket(&corral_tmux::tmux_socket_name());

                // Advertise `_corral._tcp` via macOS native `dns-sd -R` (zero deps)
                let short_hid: String = state.host_id.chars().take(8).collect();
                let mdns_name = format!(
                    "Corral-{}",
                    if short_hid.is_empty() {
                        "dev"
                    } else {
                        &short_hid
                    }
                );
                let mut mdns_child = if state.local_enabled && cfg!(target_os = "macos") {
                    Command::new("/usr/bin/dns-sd")
                        .args([
                            "-R",
                            &mdns_name,
                            "_corral._tcp",
                            "local",
                            &bind_port.to_string(),
                            &format!("hid={}", state.host_id),
                            "v=2",
                        ])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .ok()
                } else {
                    None
                };
                let mdns_active = mdns_child.is_some();

                let status_path_bg = status_path.clone();
                let mut sd_rx_status = sd_rx.clone();
                let version_status = version.clone();
                let relay_enabled_status =
                    !no_relay && state.relay_enabled && !state.relay_url.is_empty();
                let tracker_status = status_tracker.clone();
                let watch_exe = if !remote_cli::is_custom_state_dir()
                    && std::env::var("CORRAL_REMOTE_NO_SELF_RESTART").ok().as_deref() != Some("1")
                {
                    std::env::current_exe()
                        .ok()
                        .map(|p| remote_cli::stable_corral_exe(&p))
                } else {
                    None
                };
                let initial_exe_fp = watch_exe.as_deref().and_then(binary_fingerprint);
                let status_task = tokio::spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_secs(3));
                    let mut tick_count: u64 = 0;
                    let mut handoff_triggered = false;
                    loop {
                        let payload = tracker_status.snapshot_json(
                            &version_status,
                            bind_port,
                            mdns_active,
                            relay_enabled_status,
                        );
                        let tmp = status_path_bg.with_extension("json.tmp");
                        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
                            if std::fs::write(&tmp, bytes).is_ok() {
                                let _ = std::fs::rename(&tmp, &status_path_bg);
                            }
                        }
                        // Detect out-of-band CLI upgrades (e.g. `brew upgrade corral` or `install.sh`)
                        // via a cheap stat/readlink every 15s and hand off cleanly to the new binary.
                        tick_count = tick_count.wrapping_add(1);
                        if !handoff_triggered && tick_count.is_multiple_of(5) {
                            if let (Some(ref exe), Some(ref initial_fp)) =
                                (&watch_exe, &initial_exe_fp)
                            {
                                if let Some(current_fp) = binary_fingerprint(exe) {
                                    if &current_fp != initial_fp {
                                        let exe_clone = exe.clone();
                                        let running_ver = version_status.clone();
                                        let new_ver = tokio::task::spawn_blocking(move || {
                                            probe_binary_version(&exe_clone)
                                        })
                                        .await
                                        .ok()
                                        .flatten();
                                        if let Some(new_ver) = new_ver {
                                            if new_ver != running_ver {
                                                handoff_triggered = true;
                                                let mut cmd = Command::new(exe);
                                                cmd.args(["remote", "on", "--force", "--quiet"])
                                                    .stdin(std::process::Stdio::null())
                                                    .stdout(std::process::Stdio::null())
                                                    .stderr(std::process::Stdio::null());
                                                #[cfg(unix)]
                                                {
                                                    use std::os::unix::process::CommandExt;
                                                    cmd.process_group(0);
                                                }
                                                let _ = cmd.spawn();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // Periodically recycle an idle keepalive server if `tmux` was upgraded
                        // out-of-band (every ~5 minutes; never touches servers with live panes).
                        if tick_count.is_multiple_of(100) {
                            let _ = tokio::task::spawn_blocking(|| {
                                let _ = corral_tmux::heal_keepalive_server_version_skew(None);
                            })
                            .await;
                        }
                        tokio::select! {
                            _ = tick.tick() => {}
                            _ = sd_rx_status.changed() => {
                                if *sd_rx_status.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                });

                #[cfg(unix)]
                {
                    let mut sigterm =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .ok();
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = async {
                            if let Some(ref mut s) = sigterm {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {}
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
                stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = sd_tx.send(true);
                corral_remote::live_stream::stop_global_live_stream_service();
                if let Some(ref mut child) = mdns_child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = status_task.await;
                let _ = http_push_task.await;
                let _ = receipt_task.await;
                let _ = wk_task.await;
                let _ = gw_task.await;
                if let Some(rtask) = relay_task {
                    let _ = rtask.await;
                }
                if let Some(dh) = daemon_handle {
                    let _ = dh.join();
                }
                let _ = std::fs::remove_file(&pid_path);
            });
        }
        Commands::Tui { args } => {
            launch_tui(&args)?;
        }
        Commands::Claude { args } => {
            let raw = raw_direct_launch_args_from_env(&["claude"], args);
            let code = dispatch_direct_launch_with_prepare(
                "claude",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Codex { args } => {
            let raw = raw_direct_launch_args_from_env(&["codex"], args);
            let code = dispatch_direct_launch_with_prepare(
                "codex",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Opencode { args } => {
            let raw = raw_direct_launch_args_from_env(&["opencode"], args);
            let code = dispatch_direct_launch_with_prepare(
                "opencode",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Cursor { args } => {
            let raw = raw_direct_launch_args_from_env(&["cursor", "cursor-agent", "agent"], args);
            let code = dispatch_direct_launch_with_prepare(
                "cursor",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Pi { args } => {
            let raw = raw_direct_launch_args_from_env(&["pi"], args);
            let code = dispatch_direct_launch_with_prepare(
                "pi",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Agy { args } => {
            let raw = raw_direct_launch_args_from_env(&["agy", "antigravity"], args);
            let code = dispatch_direct_launch_with_prepare(
                "agy",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Login {
            relay_url,
            json: as_json,
            compact,
        } => {
            handle_cli_result(cmd_login(relay_url, as_json, compact), as_json, compact);
        }
        Commands::Logout {
            json: as_json,
            compact,
        } => {
            handle_cli_result(cmd_logout(as_json, compact), as_json, compact);
        }
        Commands::Whoami {
            json: as_json,
            compact,
        } => {
            handle_cli_result(cmd_whoami(as_json, compact), as_json, compact);
        }
        Commands::Handoff {
            source,
            to,
            cwd,
            json: as_json,
            compact,
        } => {
            let plan = prepare_handoff(&source, &to, cwd.as_deref())?;
            let hosted = list_hosted_tmux_sessions();
            if let Some(h) = hosted.iter().find(|h| {
                format!("{}:{}", h.runtime, h.ident) == source
                    || source.ends_with(&format!(":{}", h.ident))
            }) {
                let _ = notify_handoff_source(&h.tmux_name, &to);
            }
            if as_json || compact {
                print_json(&ok_envelope(json!(plan), None), compact);
            } else {
                println!("Handoff package: {}", plan.package_path.display());
                println!("Target runtime : {}", plan.target_runtime);
                println!("Working dir    : {}", plan.cwd);
                println!("Launch argv    : {}", plan.argv.join(" "));
            }
        }
        Commands::Update {
            status,
            version,
            no_mac,
            json: as_json,
            compact,
        } => {
            run_update_command(status, version, no_mac, as_json, compact)?;
        }
        Commands::External(args) => {
            let Some(cmd) = args.first() else {
                return launch_tui(&[]);
            };
            if let Some((_name, entry)) = resolve_command_plugin(cmd) {
                let code = dispatch_plugin_cli(&entry, &args)?;
                if code != 0 {
                    std::process::exit(code);
                }
            } else if let Some(official) = official_hint_for_command(cmd)
                .filter(|name| corral_core::plugins::is_default_enabled_official_plugin(name))
                .filter(|_| resolve_disabled_command(cmd).is_none())
            {
                let _ = corral_core::plugins::ensure_default_plugins_installed();
                if let Some((_name, entry)) = resolve_command_plugin(cmd) {
                    let code = dispatch_plugin_cli(&entry, &args)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                } else {
                    let err = CliError::not_found(format!(
                        "command '{cmd}' requires official plugin '{official}', which is not installed"
                    ))
                    .with_hint(format!(
                        "Install it via `corral plugin install {official}`."
                    ))
                    .with_next(format!("corral plugin install {official}"));
                    let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                    handle_cli_result(Err(err), json_out, false);
                }
            } else if let Some(path_bin) = resolve_path_plugin(cmd) {
                let status = Command::new(path_bin).args(&args[1..]).status()?;
                if !status.success() {
                    std::process::exit(status.code().unwrap_or(1));
                }
            } else if let Some((pname, _entry)) = resolve_disabled_command(cmd) {
                let err = CliError::conflict(
                    "plugin_disabled",
                    format!("command '{cmd}' belongs to disabled plugin '{pname}'"),
                )
                .with_hint(format!("Run `corral plugin enable {pname}` to enable it."))
                .with_next(format!("corral plugin enable {pname}"));
                let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                handle_cli_result(Err(err), json_out, false);
            } else if let Some(official) = official_hint_for_command(cmd) {
                let err = CliError::not_found(format!(
                    "command '{cmd}' requires official plugin '{official}', which is not installed"
                ))
                .with_hint(format!(
                    "Install it via `corral plugin install {official}`."
                ))
                .with_next(format!("corral plugin install {official}"));
                let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                handle_cli_result(Err(err), json_out, false);
            } else {
                let err = CliError::usage(format!("unrecognized subcommand '{cmd}'"))
                    .with_hint("Run `corral describe` or `corral plugin list` to inspect available commands.")
                    .with_next("corral describe");
                let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                handle_cli_result(Err(err), json_out, false);
            }
        }
    }
    Ok(())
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
