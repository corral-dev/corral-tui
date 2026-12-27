#[allow(unused_imports)]
use crate::*;

#[derive(Parser)]
#[command(
    name = "corral",
    version,
    about = "Pure-Rust Corral CLI, scanner, daemon, and remote gateway (zero Python)"
)]
pub(crate) struct Cli {
    /// Legacy flat JSON array output of active sessions (prefer `corral list --json`)
    #[arg(long)]
    pub(crate) json: bool,
    /// Per-runtime scan depth for bare `corral --json` / non-TTY list
    #[arg(long, default_value_t = 200)]
    pub(crate) limit: usize,
    /// Do not launch interactive TUI (emit flat JSON list instead)
    #[arg(long)]
    pub(crate) no_input: bool,
    /// Disable tmux keepalive hosting for this launch
    #[arg(long)]
    pub(crate) no_keepalive: bool,
    /// Disable ANSI color output (`NO_COLOR=1`)
    #[arg(long)]
    pub(crate) no_color: bool,
    /// Enable debug logging (`CORRAL_DEBUG=1`)
    #[arg(short = 'd', long)]
    pub(crate) debug: bool,
    /// Suppress debug/warning noise
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,
    /// Print short version string
    #[arg(short = 'v')]
    pub(crate) short_version: bool,
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

#[derive(Subcommand)]
pub(crate) enum ControlCommands {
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
pub(crate) struct RunSubmitArgs {
    /// Target session reference (<runtime>:<id>, e.g. pi:4r7w9k2m)
    pub(crate) target: String,
    /// Inline prompt text (mutually exclusive with --prompt-file)
    #[arg(long)]
    pub(crate) prompt: Option<String>,
    /// Read UTF-8 prompt from file path, or `-` for stdin
    #[arg(long)]
    pub(crate) prompt_file: Option<PathBuf>,
    /// Stable idempotency key; identical retry returns the existing run
    #[arg(long)]
    pub(crate) idempotency_key: Option<String>,
    /// Optimistic-lock version token from `corral run status`
    #[arg(long)]
    pub(crate) if_version: Option<String>,
    /// Policy when target is busy: reject, queue (default), or steer
    #[arg(long, default_value = "queue")]
    pub(crate) on_busy: String,
    /// Max seconds a queued run may wait (1..=10800)
    #[arg(long)]
    pub(crate) queue_timeout: Option<u64>,
    /// Allow submitting even when another active run exists on the target
    #[arg(long)]
    pub(crate) allow_concurrent: bool,
    /// Link this run as a reply to an existing parent run ID
    #[arg(long)]
    pub(crate) reply_to: Option<String>,
    /// Start a fresh delegation chain instead of inheriting parent context
    #[arg(long)]
    pub(crate) new_chain: bool,
    /// Optional external task or issue reference stored on the run record
    #[arg(long)]
    pub(crate) task_ref: Option<String>,
    /// Validate inputs and print planned delivery without executing
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Sender session ref (<runtime>:<id>) or `none` (auto-detected by default)
    #[arg(long)]
    pub(crate) from_agent: Option<String>,
    /// Omit the default Corral reply-instruction footer
    #[arg(long)]
    pub(crate) no_reply_footer: bool,
    /// Output format: json or text (non-TTY defaults to json)
    #[arg(long)]
    pub(crate) format: Option<String>,
    /// Emit structured JSON envelope ({ok, data, error, meta})
    #[arg(long)]
    pub(crate) json: bool,
    /// Emit compact single-line JSON envelope
    #[arg(long)]
    pub(crate) compact: bool,
}

#[derive(Args)]
#[command(after_help = r#"Examples:
  corral run create --runtime pi --cwd /tmp/demo --model deepseek-v4.1-flash --prompt "Summarize README" --json
  corral run create --runtime pi --cwd /tmp/demo --prompt-file task.md --dry-run --json -- --no-skills --skill /tmp/s/SKILL.md"#)]
pub(crate) struct RunCreateArgs {
    /// Target runtime: claude, codex, opencode, cursor, pi, or antigravity
    #[arg(long)]
    pub(crate) runtime: String,
    /// Absolute working directory for the new hosted session
    #[arg(long)]
    pub(crate) cwd: String,
    /// Optional model identifier for the runtime (not supported on opencode)
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Optional reasoning effort / thinking level (forwarded per runtime)
    #[arg(long)]
    pub(crate) effort: Option<String>,
    /// Inline initial prompt (mutually exclusive with --prompt-file)
    #[arg(long)]
    pub(crate) prompt: Option<String>,
    /// Read UTF-8 initial prompt from file path, or `-` for stdin
    #[arg(long)]
    pub(crate) prompt_file: Option<PathBuf>,
    /// Stable idempotency key; identical retry returns the existing run
    #[arg(long)]
    pub(crate) idempotency_key: Option<String>,
    /// Optional external task or issue reference stored on the run record
    #[arg(long)]
    pub(crate) task_ref: Option<String>,
    /// Sender session ref (<runtime>:<id>) or `none` (auto-detected by default)
    #[arg(long)]
    pub(crate) from_agent: Option<String>,
    /// Omit the default Corral reply-instruction footer
    #[arg(long)]
    pub(crate) no_reply_footer: bool,
    /// Resolve launch argv and validate inputs without starting a session
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Output format: json or text (non-TTY defaults to json)
    #[arg(long)]
    pub(crate) format: Option<String>,
    /// Emit structured JSON envelope ({ok, data, error, meta})
    #[arg(long)]
    pub(crate) json: bool,
    /// Emit compact single-line JSON envelope
    #[arg(long)]
    pub(crate) compact: bool,
    /// Extra arguments forwarded verbatim to the runtime CLI after `--`
    #[arg(last = true, allow_hyphen_values = true, value_name = "RUNTIME_ARGS")]
    pub(crate) runtime_args: Vec<String>,
}

#[derive(Args)]
pub(crate) struct ListArgs {
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    #[arg(long)]
    pub(crate) project: Option<String>,
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    #[arg(long)]
    pub(crate) status: Option<String>,
    #[arg(long)]
    pub(crate) since: Option<String>,
    #[arg(long)]
    pub(crate) until: Option<String>,
    #[arg(short = 'n', long = "top")]
    pub(crate) top: Option<usize>,
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    #[arg(long, alias = "active")]
    pub(crate) live: bool,
    #[arg(long)]
    pub(crate) keepalive: bool,
    #[arg(long = "include-hidden")]
    pub(crate) include_hidden: bool,
    #[arg(long)]
    pub(crate) fresh: bool,
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    #[arg(long)]
    pub(crate) format: Option<String>,
    #[arg(long)]
    pub(crate) json: bool,
    #[arg(long)]
    pub(crate) compact: bool,
    #[arg(long)]
    pub(crate) fields: Option<String>,
}

#[derive(Args)]
pub(crate) struct SearchArgs {
    /// One or more search keywords (AND by default, OR with --any)
    #[arg(required = true)]
    pub(crate) keywords: Vec<String>,
    #[arg(long)]
    pub(crate) any: bool,
    #[arg(long)]
    pub(crate) deep: bool,
    #[arg(long)]
    pub(crate) scope: Option<String>,
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    #[arg(long)]
    pub(crate) project: Option<String>,
    #[arg(long)]
    pub(crate) since: Option<String>,
    #[arg(long)]
    pub(crate) until: Option<String>,
    #[arg(short = 'n', long = "top")]
    pub(crate) top: Option<usize>,
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    #[arg(long, alias = "active")]
    pub(crate) live: bool,
    #[arg(long)]
    pub(crate) keepalive: bool,
    #[arg(long = "include-hidden")]
    pub(crate) include_hidden: bool,
    #[arg(long)]
    pub(crate) fresh: bool,
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    #[arg(long)]
    pub(crate) format: Option<String>,
    #[arg(long)]
    pub(crate) json: bool,
    #[arg(long)]
    pub(crate) compact: bool,
    #[arg(long)]
    pub(crate) fields: Option<String>,
}

#[derive(Args)]
pub(crate) struct RecallArgs {
    /// Natural-language or keyword query (or `index` / `status`)
    pub(crate) query: Vec<String>,
    /// Build or incrementally update the local recall index
    #[arg(long)]
    pub(crate) index: bool,
    /// Show recall index statistics
    #[arg(long)]
    pub(crate) status: bool,
    /// Skip local vector embedding during indexing (FTS5 BM25 only)
    #[arg(long)]
    pub(crate) lexical_only: bool,
    /// Force full rebuild when indexing
    #[arg(long)]
    pub(crate) force: bool,
    /// Never download model weights during indexing (strictly offline)
    #[arg(long)]
    pub(crate) no_download: bool,
    /// Search mode: hybrid (default), lexical, or semantic
    #[arg(long)]
    pub(crate) mode: Option<String>,
    /// Maximum number of sessions to return
    #[arg(short = 'n', long = "top", default_value_t = 8)]
    pub(crate) top: usize,
    /// Maximum matched chunks per session
    #[arg(long, default_value_t = 2)]
    pub(crate) chunks: usize,
    /// Filter by runtime (claude, codex, opencode, cursor, pi, antigravity)
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Filter by project path substring
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// Filter sessions updated since (e.g. 7d, 2026-12-01)
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// Filter sessions updated until
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Boost chunks with troubleshooting, root-cause, pitfall, or fix signals
    #[arg(long)]
    pub(crate) pitfalls: bool,
    #[arg(long)]
    pub(crate) format: Option<String>,
    #[arg(long)]
    pub(crate) json: bool,
    #[arg(long)]
    pub(crate) compact: bool,
}

#[derive(Args)]
pub(crate) struct ExportArgs {
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    #[arg(long)]
    pub(crate) project: Option<String>,
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    #[arg(long)]
    pub(crate) status: Option<String>,
    #[arg(long)]
    pub(crate) since: Option<String>,
    #[arg(long)]
    pub(crate) until: Option<String>,
    #[arg(long, default_value_t = 200)]
    pub(crate) limit: usize,
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    #[arg(long)]
    pub(crate) format: Option<String>,
    #[arg(long)]
    pub(crate) json: bool,
    #[arg(long)]
    pub(crate) compact: bool,
}

#[derive(Args)]
#[command(after_help = r#"Examples:
  corral send pi:4r7w9k2m "Please review the latest diff" --json
  corral send codex:9a1b2c3d --prompt-file msg.md --on-busy queue --ask --json"#)]
pub(crate) struct SendArgs {
    /// Target peer session reference (<runtime>:<id> from `corral peers`)
    pub(crate) target: String,
    /// Optional positional message (alternative to --prompt)
    pub(crate) message: Option<String>,
    /// Explicit message text flag (mutually exclusive with --prompt-file)
    #[arg(long)]
    pub(crate) prompt: Option<String>,
    /// Read UTF-8 message from file path, or `-` for stdin
    #[arg(long)]
    pub(crate) prompt_file: Option<PathBuf>,
    /// Request the receiver to report its final answer back when the turn ends
    #[arg(long, alias = "report-back")]
    pub(crate) ask: bool,
    /// Keep report-back disabled (default)
    #[arg(long)]
    pub(crate) no_report_back: bool,
    /// Omit the default reply instruction footer
    #[arg(long)]
    pub(crate) no_reply_footer: bool,
    /// Policy when receiver is busy: reject (default), queue, or steer
    #[arg(long, default_value = "reject")]
    pub(crate) on_busy: String,
    /// Max seconds a queued message may wait (1..=10800)
    #[arg(long)]
    pub(crate) queue_timeout: Option<u64>,
    /// Consume a parent run's reply grant and link into its chain
    #[arg(long)]
    pub(crate) reply_to: Option<String>,
    /// Start a new A2A message chain
    #[arg(long)]
    pub(crate) new_chain: bool,
    /// Sender session ref (<runtime>:<id>) or `none`
    #[arg(long)]
    pub(crate) from_agent: Option<String>,
    /// Stable idempotency key; identical retry returns the original run
    #[arg(long)]
    pub(crate) idempotency_key: Option<String>,
    /// Validate target and quotas without sending
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Output format: json or text (non-TTY defaults to json)
    #[arg(long)]
    pub(crate) format: Option<String>,
    /// Emit structured JSON envelope ({ok, data, error, meta})
    #[arg(long)]
    pub(crate) json: bool,
    /// Emit compact single-line JSON envelope
    #[arg(long)]
    pub(crate) compact: bool,
}

#[derive(Subcommand)]
pub(crate) enum RunCommands {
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
pub(crate) enum A2aCommands {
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
pub(crate) enum InternalCommands {
    #[command(hide = true)]
    ClaudeModelEvent { ident: String, id: String },
    /// Internal entrypoint invoked by ~/.config/corral/plugins/a2a/bin/corral-a2a
    A2aDispatch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal entrypoint invoked by ~/.config/corral/plugins/planner/bin/corral-planner
    PlannerDispatch {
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
pub(crate) enum Commands {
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
    /// Build a clickable corral://session/... deep link for a session reference
    Link {
        /// Session reference (<runtime>:<corral_id>, <runtime>:<id>, or existing corral:// URL)
        session_ref: String,
        /// Omit the ?host=<8-char> query parameter
        #[arg(long)]
        no_host: bool,
        /// Optional target view hint: chat or terminal
        #[arg(long)]
        view: Option<String>,
        /// Request opening in a split pane on macOS
        #[arg(long)]
        split: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Open a session or corral:// deep link in the Corral app
    Open {
        /// Session reference (e.g. codex:nk5wt3ph) or corral:// URL
        target: String,
        /// Omit the ?host=<8-char> query parameter when resolving a session reference
        #[arg(long)]
        no_host: bool,
        /// Optional target view hint: chat or terminal
        #[arg(long)]
        view: Option<String>,
        /// Request opening in a split pane on macOS
        #[arg(long)]
        split: bool,
        /// Print the resolved URL without launching the system handler
        #[arg(long)]
        dry_run: bool,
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
    /// Manage Coco's daemon-owned personal memory (list, remember, search, forget, audit)
    Memory {
        #[command(subcommand)]
        sub: memory_cli::MemoryCommands,
    },
    /// Manage Coco's canonical timeline, loop rotation, and background sub-loop jobs
    Coco {
        #[command(subcommand)]
        sub: coco_cli::CocoCommands,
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
    /// Run or inspect the independent persistent ACP keepalive broker (`corral acp-broker`)
    #[command(name = "acp-broker", hide = true)]
    AcpBroker {
        #[command(subcommand)]
        action: AcpBrokerAction,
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
    /// Manage shared multi-dimensional model-specialty metadata profiles
    Models {
        #[command(subcommand)]
        sub: ModelsCommands,
    },
    /// Manage user-defined custom runtimes (base runtime + model/effort/args + short name)
    #[command(visible_alias = "runtimes")]
    Runtime {
        #[command(subcommand)]
        sub: RuntimeCommands,
    },
    /// Dynamic routing for installed external plugins (e.g. smartlist, sl, quotas)
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Debug, Subcommand)]
pub(crate) enum RuntimeCommands {
    /// List configured custom runtimes (and optionally built-in active runtimes)
    #[command(visible_alias = "ls")]
    List {
        /// Include built-in runtimes plus disabled/uninstalled custom runtimes
        #[arg(long)]
        all: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Add a new custom runtime preset (fails on conflict unless --force is passed)
    Add {
        /// Short alias name (e.g. ds, opus, oc-gpt5)
        id: String,
        /// Base active runtime (claude, codex, opencode, cursor, pi, antigravity)
        #[arg(long)]
        base: String,
        /// Model identifier passed to the base runtime
        #[arg(long)]
        model: String,
        /// Optional human-readable display name
        #[arg(long)]
        name: Option<String>,
        /// Optional reasoning/thinking effort level
        #[arg(long)]
        effort: Option<String>,
        /// Repeatable extra argument appended on launch
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Save as disabled
        #[arg(long)]
        disabled: bool,
        /// Overwrite existing entry with the same ID
        #[arg(long)]
        force: bool,
        /// Validate and preview the resolved launch argv without writing
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
        /// Extra arguments appended verbatim after `--`
        #[arg(last = true, allow_hyphen_values = true, value_name = "EXTRA_ARGS")]
        extra_args: Vec<String>,
    },
    /// Create or update a custom runtime preset
    Set {
        /// Short alias name (e.g. ds, opus, oc-gpt5)
        id: String,
        /// Base active runtime (claude, codex, opencode, cursor, pi, antigravity)
        #[arg(long)]
        base: String,
        /// Model identifier passed to the base runtime
        #[arg(long)]
        model: String,
        /// Optional human-readable display name
        #[arg(long)]
        name: Option<String>,
        /// Optional reasoning/thinking effort level
        #[arg(long)]
        effort: Option<String>,
        /// Repeatable extra argument appended on launch
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Save as disabled
        #[arg(long)]
        disabled: bool,
        /// Validate and preview the resolved launch argv without writing
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
        /// Extra arguments appended verbatim after `--`
        #[arg(last = true, allow_hyphen_values = true, value_name = "EXTRA_ARGS")]
        extra_args: Vec<String>,
    },
    /// Inspect a custom runtime preset and preview its resolved launch argv
    Show {
        id: String,
        #[arg(long, default_value = ".")]
        cwd: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Remove a custom runtime preset by short ID
    #[command(visible_alias = "rm")]
    Remove {
        id: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ModelsCommands {
    /// List effective model-specialty profiles (installed runtimes by default)
    List {
        /// Include profiles for runtimes that are not installed or disabled
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Create or override a user model-specialty profile
    Set {
        /// Profile ID (e.g. pi-cost-impl or my-3d-specialist)
        id: String,
        /// Target runtime (claude, codex, opencode, cursor, pi, antigravity)
        #[arg(long)]
        runtime: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long, default_value = "medium")]
        cost_tier: String,
        #[arg(long, default_value = "medium")]
        speed_tier: String,
        #[arg(long)]
        disabled: bool,
        /// Comma-separated strengths (e.g. code-review,3d,geometry)
        #[arg(long, value_delimiter = ',')]
        strengths: Vec<String>,
        /// Comma-separated anti-patterns (e.g. ui-design,user-facing-chat)
        #[arg(long, value_delimiter = ',')]
        avoid_for: Vec<String>,
        /// Comma-separated preconditions
        #[arg(long, value_delimiter = ',')]
        preconditions: Vec<String>,
        #[arg(long, default_value = "")]
        notes: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Remove a user override or custom profile by ID
    Remove {
        id: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Resolve a natural-language capability hint to an installed runtime/model target
    Resolve {
        #[arg(long)]
        hint: String,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum AcpBrokerAction {
    /// Run the independent persistent ACP broker Unix-socket server
    Serve {
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        #[arg(long)]
        no_warm: bool,
    },
    /// Query broker liveness, PID, warm sessions, and active turns
    Status {
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Ensure the independent ACP broker is running and print its PID
    Ensure {
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Stop the independent ACP broker (refuses while turns are active unless --force)
    Stop {
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}
