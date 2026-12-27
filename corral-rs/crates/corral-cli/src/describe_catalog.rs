//! Structured command catalog (`corral describe [target...]`) covering core
//! commands, subcommands, argument schemas, field docs, and installed plugins.

use serde_json::{json, Value};

pub fn builtin_command_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "list",
            "source": "core",
            "side_effect": "read",
            "help": "List recent sessions across active runtimes",
            "args": [
                {"name": "--runtime", "type": "string", "help": "Filter by runtime (claude, codex, opencode, cursor, pi, antigravity)"},
                {"name": "--project", "type": "string", "help": "Filter by project path"},
                {"name": "--cwd", "type": "string", "help": "Filter by substring in session cwd"},
                {"name": "--status", "type": "string", "choices": ["done", "pending", "aborted", "unknown"]},
                {"name": "--since", "type": "string", "help": "Start bound (7d, 24h, YYYY-MM-DD, unix ts)"},
                {"name": "--until", "type": "string", "help": "End bound"},
                {"name": "-n/--top", "type": "integer", "help": "Cap returned sessions"},
                {"name": "--limit", "type": "integer", "default": 50, "help": "Per-runtime scan depth"},
                {"name": "--live", "type": "bool", "help": "Only live sessions"},
                {"name": "--keepalive", "type": "bool", "help": "Only hosted keepalive sessions"},
                {"name": "--include-hidden", "type": "bool", "help": "Include plugin-hidden sessions"},
                {"name": "--fresh", "type": "bool", "help": "Bypass snapshot cache"},
                {"name": "--out", "type": "path", "help": "Write full envelope to path and return summary"},
                {"name": "--fields", "type": "string", "help": "Comma-separated session field projection"},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["ref", "corral_id", "link", "id", "runtime", "title", "status", "status_tag", "attention", "live", "keepalive", "mtime", "time", "cwd", "cwd_display", "history_path", "size_kb", "resumable", "resume_command", "last_user", "last_agent", "last_msg_role", "initiated_by"]
        }),
        json!({
            "name": "search",
            "source": "core",
            "side_effect": "read",
            "help": "Search sessions by metadata or --deep conversation/activity",
            "args": [
                {"name": "keywords", "type": "string[]", "required": true},
                {"name": "--any", "type": "bool", "help": "OR keywords instead of AND"},
                {"name": "--deep", "type": "bool", "help": "Search full conversation/activity"},
                {"name": "--scope", "type": "string", "choices": ["conversation", "activity"], "default": "conversation"},
                {"name": "--runtime", "type": "string"},
                {"name": "--project", "type": "string"},
                {"name": "--since", "type": "string"},
                {"name": "--until", "type": "string"},
                {"name": "-n/--top", "type": "integer"},
                {"name": "--limit", "type": "integer", "default": 50},
                {"name": "--live", "type": "bool"},
                {"name": "--keepalive", "type": "bool"},
                {"name": "--include-hidden", "type": "bool"},
                {"name": "--fresh", "type": "bool"},
                {"name": "--out", "type": "path"},
                {"name": "--fields", "type": "string"},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["ref", "corral_id", "link", "score", "matched_via", "matched_fields", "snippet", "sessions", "hits", "history_read_failures", "failed_runtimes", "next_commands"]
        }),
        json!({
            "name": "recall",
            "source": "core",
            "side_effect": "read",
            "help": "Hybrid semantic + keyword session recall for AI agents (local-first FTS5 BM25 + model2vec-rs int8 vectors)",
            "args": [
                {"name": "query", "type": "string[]", "help": "Natural-language or keyword query (or `index` / `status`)"},
                {"name": "--index", "type": "bool", "help": "Build or incrementally update the local recall index"},
                {"name": "--status", "type": "bool", "help": "Show recall index statistics"},
                {"name": "--lexical-only", "type": "bool", "help": "Skip local vector embedding when indexing"},
                {"name": "--force", "type": "bool", "help": "Force full rebuild when indexing"},
                {"name": "--no-download", "type": "bool", "help": "Strictly offline indexing (never download model weights)"},
                {"name": "--mode", "type": "string", "choices": ["hybrid", "lexical", "semantic"], "default": "hybrid"},
                {"name": "-n/--top", "type": "integer", "default": 8},
                {"name": "--chunks", "type": "integer", "default": 2},
                {"name": "--runtime", "type": "string"},
                {"name": "--project", "type": "string"},
                {"name": "--since", "type": "string"},
                {"name": "--until", "type": "string"},
                {"name": "--pitfalls", "type": "bool", "help": "Boost chunks containing root-cause, pitfall, error, or fix signals"},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--json", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["query", "mode_requested", "mode_used", "query_profile", "elapsed_ms", "indexed_sessions", "embedded_chunks", "embed_model_id", "hint", "hits"]
        }),
        json!({
            "name": "peers",
            "source": "core",
            "side_effect": "read",
            "help": "List peer sessions with state, reachability, and recent edited files",
            "args": [
                {"name": "--project", "type": "string"},
                {"name": "--active", "type": "bool"},
                {"name": "--runtime", "type": "string"},
                {"name": "--files", "type": "bool", "help": "Include touched_files for idle sessions too"},
                {"name": "--recent", "type": "float", "help": "Include sessions active within N hours"},
                {"name": "-n/--limit/--top", "type": "integer", "default": 30},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["self", "count", "peers", "next_commands", "peers[].ref", "peers[].link", "peers[].state", "peers[].reachable", "peers[].control", "peers[].same_project", "peers[].touched_files", "peers[].last_user", "peers[].last_agent"]
        }),
        json!({
            "name": "show",
            "source": "core",
            "side_effect": "read",
            "help": "Show conversation messages and session metadata (read-only)",
            "args": [
                {"name": "session_ref", "type": "string", "required": true},
                {"name": "-n/--top/--messages/--last/--limit", "type": "integer", "default": 20},
                {"name": "--full", "type": "bool"},
                {"name": "--out", "type": "path"},
                {"name": "--fields", "type": "string"},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["ref", "corral_id", "link", "runtime", "title", "status", "messages", "message_count_shown", "message_count_total", "control", "session_origin"]
        }),
        json!({
            "name": "link",
            "source": "core",
            "side_effect": "read",
            "help": "Build a clickable corral://session/... deep link for a session reference",
            "args": [
                {"name": "session_ref", "type": "string", "required": true},
                {"name": "--no-host", "type": "bool", "help": "Omit the ?host=<8-char> query parameter"},
                {"name": "--view", "type": "string", "choices": ["chat", "terminal"], "help": "Optional target view hint"},
                {"name": "--split", "type": "bool", "help": "Request opening in a split pane on macOS"},
                {"name": "--format", "type": "string", "choices": ["json", "text"], "default": "text"},
                {"name": "--json", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["ref", "key", "corral_id", "host", "link"]
        }),
        json!({
            "name": "open",
            "source": "core",
            "side_effect": "write",
            "help": "Open a session or corral:// deep link in the Corral app",
            "args": [
                {"name": "target", "type": "string", "required": true, "help": "Session reference (e.g. codex:nk5wt3ph) or corral:// URL"},
                {"name": "--no-host", "type": "bool", "help": "Omit the ?host=<8-char> query parameter when resolving a session ref"},
                {"name": "--view", "type": "string", "choices": ["chat", "terminal"], "help": "Optional target view hint"},
                {"name": "--split", "type": "bool", "help": "Request opening in a split pane on macOS"},
                {"name": "--dry-run", "type": "bool", "help": "Print the resolved URL without launching the system handler"},
                {"name": "--format", "type": "string", "choices": ["json", "text"], "default": "text"},
                {"name": "--json", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["target", "link", "opened", "dry_run"]
        }),
        json!({
            "name": "share",
            "source": "core",
            "side_effect": "read",
            "help": "Show or export normalized transcript events (untruncated by default)",
            "args": [
                {"name": "session_ref", "type": "string", "required": true},
                {"name": "--events", "type": "string", "help": "Comma-separated: user_message,assistant_message,thinking,tool_call,tool_result"},
                {"name": "--grep", "type": "string"},
                {"name": "-n/--top/--tail", "type": "integer"},
                {"name": "--max-chars", "type": "integer", "help": "Optional max chars per field (default untruncated)"},
                {"name": "--out", "type": "path"},
                {"name": "--format", "type": "string", "choices": ["json", "jsonl", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ],
            "fields": ["schema", "event_count", "counts", "events[].id", "events[].kind", "events[].name", "events[].input", "events[].call_id", "events[].status", "events[].output", "events[].text"]
        }),
        json!({
            "name": "export",
            "source": "core",
            "side_effect": "read",
            "help": "Export filtered sessions as JSONL/JSON (read-only)",
            "args": [
                {"name": "--runtime", "type": "string"},
                {"name": "--project", "type": "string"},
                {"name": "--cwd", "type": "string"},
                {"name": "--status", "type": "string", "choices": ["done", "pending", "aborted", "unknown"]},
                {"name": "--since", "type": "string"},
                {"name": "--until", "type": "string"},
                {"name": "--limit", "type": "integer", "default": 200},
                {"name": "--out", "type": "path"},
                {"name": "--format", "type": "string", "choices": ["json", "jsonl"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "context",
            "source": "core",
            "side_effect": "read",
            "help": "Build single-session handoff context (`corral context <session>`) or project summary (`corral context --project <dir>`)",
            "args": [
                {"name": "session", "type": "string", "required": false},
                {"name": "--project", "type": "string"},
                {"name": "--since", "type": "string"},
                {"name": "-n/--top", "type": "integer", "default": 15},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "plan continue",
            "source": "core",
            "side_effect": "read",
            "help": "Generate read-only external continuation argv for a session with a new instruction",
            "args": [
                {"name": "session", "type": "string", "required": true},
                {"name": "--instruction", "type": "string", "required": true},
                {"name": "--limit", "type": "integer", "default": 200},
                {"name": "--format", "type": "string", "choices": ["json", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "describe",
            "source": "core",
            "side_effect": "read",
            "help": "Machine-readable command catalog (core + installed plugins)",
            "args": [
                {"name": "target", "type": "string...", "required": false},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "diagnose",
            "source": "core",
            "side_effect": "read",
            "help": "Read-only diagnostics for Corral environment, logs, tmux keepalive, or a session",
            "args": [
                {"name": "session_ref", "type": "string", "required": false},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "run list",
            "source": "core",
            "side_effect": "read",
            "help": "List delegated runs",
            "args": [
                {"name": "--target", "type": "string"},
                {"name": "--active", "type": "bool"},
                {"name": "--mine", "type": "bool"},
                {"name": "-n/--top/--limit", "type": "integer", "default": 30},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"], "default": "json"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "run submit",
            "source": "core",
            "side_effect": "write",
            "help": "Submit a delegated run to an existing session",
            "args": [
                {"name": "target", "type": "string", "required": true},
                {"name": "--prompt", "type": "string"},
                {"name": "--prompt-file", "type": "path"},
                {"name": "--idempotency-key", "type": "string"},
                {"name": "--if-version", "type": "string"},
                {"name": "--on-busy", "type": "string", "choices": ["reject", "queue", "steer"], "default": "queue"},
                {"name": "--queue-timeout", "type": "integer"},
                {"name": "--allow-concurrent", "type": "bool"},
                {"name": "--reply-to", "type": "string"},
                {"name": "--new-chain", "type": "bool"},
                {"name": "--task-ref", "type": "string"},
                {"name": "--from-agent", "type": "string"},
                {"name": "--no-reply-footer", "type": "bool"},
                {"name": "--dry-run", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "run create",
            "source": "core",
            "side_effect": "write",
            "risk": "write_local",
            "help": "Create a fresh hosted session on corral-keepalive and submit an initial run",
            "args": [
                {"name": "--runtime", "type": "string", "required": true, "choices": ["claude", "codex", "opencode", "cursor", "pi", "antigravity"], "help": "Target runtime"},
                {"name": "--cwd", "type": "path", "required": true, "help": "Absolute working directory for the new session"},
                {"name": "--model", "type": "string", "help": "Optional model identifier (not supported on opencode)"},
                {"name": "--prompt", "type": "string", "help": "Inline initial prompt (mutually exclusive with --prompt-file)"},
                {"name": "--prompt-file", "type": "path", "help": "Read UTF-8 initial prompt from file path or `-` for stdin"},
                {"name": "--idempotency-key", "type": "string", "help": "Stable key; identical retry returns the existing run"},
                {"name": "--task-ref", "type": "string", "help": "Optional external task/issue reference"},
                {"name": "--from-agent", "type": "string", "help": "Sender ref (<runtime>:<id>) or `none`"},
                {"name": "--no-reply-footer", "type": "bool", "help": "Omit default reply-instruction footer"},
                {"name": "--dry-run", "type": "bool", "help": "Resolve launch argv without creating a session"},
                {"name": "--compact", "type": "bool", "help": "Compact single-line JSON output"},
                {"name": "-- <runtime-args...>", "type": "string[]", "help": "Extra arguments forwarded verbatim to the runtime CLI after `--`"}
            ],
            "examples": [
                "corral run create --runtime pi --cwd /tmp/demo --model deepseek-v4.1-flash --prompt-file task.md --json -- --no-skills --skill /tmp/s/SKILL.md"
            ]
        }),
        json!({
            "name": "run wait",
            "source": "core",
            "side_effect": "read",
            "help": "Wait for one or more runs to reach actionable/delivered/settled state",
            "args": [
                {"name": "run_ids", "type": "string[]", "required": true},
                {"name": "--until", "type": "string", "choices": ["actionable", "delivered", "settled"], "default": "actionable"},
                {"name": "--timeout", "type": "float", "default": 60.0},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "run status",
            "source": "core",
            "side_effect": "read",
            "help": "Show current status of one or more runs",
            "args": [
                {"name": "run_ids", "type": "string[]", "required": true},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "run events",
            "source": "core",
            "side_effect": "read",
            "help": "Show events for a run",
            "args": [
                {"name": "run_id", "type": "string", "required": true},
                {"name": "--after", "type": "integer", "default": 0},
                {"name": "-n/--top", "type": "integer", "default": 20},
                {"name": "--tail", "type": "integer"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "run result",
            "source": "core",
            "side_effect": "read",
            "help": "Show final result of a run",
            "args": [{"name": "run_id", "type": "string", "required": true}, {"name": "--compact", "type": "bool"}]
        }),
        json!({
            "name": "run answer",
            "source": "core",
            "side_effect": "write",
            "help": "Answer pending questions on a waiting_input run",
            "args": [
                {"name": "run_id", "type": "string", "required": true},
                {"name": "--request-id", "type": "string", "required": true},
                {"name": "--answers-json", "type": "string", "required": true},
                {"name": "--if-version", "type": "string"},
                {"name": "--idempotency-key", "type": "string"}
            ]
        }),
        json!({
            "name": "run message",
            "source": "core",
            "side_effect": "write",
            "help": "Queue a follow-up steering message on an active run",
            "args": [
                {"name": "run_id", "type": "string", "required": true},
                {"name": "--prompt", "type": "string"},
                {"name": "--prompt-file", "type": "path"},
                {"name": "--if-version", "type": "string"},
                {"name": "--idempotency-key", "type": "string"}
            ]
        }),
        json!({
            "name": "run interrupt",
            "source": "core",
            "side_effect": "write",
            "help": "Interrupt an active or queued run",
            "args": [
                {"name": "run_id", "type": "string", "required": true},
                {"name": "--if-version", "type": "string"},
                {"name": "--idempotency-key", "type": "string"}
            ]
        }),
        json!({
            "name": "run withdraw",
            "source": "core",
            "side_effect": "write",
            "help": "Withdraw a queued follow-up message before dispatch",
            "args": [
                {"name": "run_id", "type": "string", "required": true},
                {"name": "--message-id", "type": "string", "required": true},
                {"name": "--if-version", "type": "string"}
            ]
        }),
        json!({
            "name": "run recover",
            "source": "core",
            "side_effect": "write",
            "help": "Re-attach/restart supervision on an unsettled run without re-sending",
            "args": [{"name": "run_id", "type": "string", "required": true}]
        }),
        json!({
            "name": "send",
            "source": "core",
            "side_effect": "write",
            "help": "Send a peer A2A message to another session",
            "args": [
                {"name": "target", "type": "string", "required": true},
                {"name": "message", "type": "string", "required": false},
                {"name": "--prompt", "type": "string"},
                {"name": "--prompt-file", "type": "path", "help": "Path or '-' for stdin"},
                {"name": "--ask/--report-back", "type": "bool"},
                {"name": "--no-report-back", "type": "bool"},
                {"name": "--no-reply-footer", "type": "bool"},
                {"name": "--on-busy", "type": "string", "choices": ["reject", "queue"], "default": "reject"},
                {"name": "--queue-timeout", "type": "integer", "default": 10800},
                {"name": "--reply-to", "type": "string"},
                {"name": "--new-chain", "type": "bool"},
                {"name": "--from-agent", "type": "string"},
                {"name": "--idempotency-key", "type": "string"},
                {"name": "--dry-run", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "a2a status",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect A2A pause state, active runs, and quotas"
        }),
        json!({
            "name": "a2a ledger",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect recent A2A run ledger and aggregated pairs",
            "args": [{"name": "--hours", "type": "float", "default": 24.0}, {"name": "--limit", "type": "integer", "default": 50}, {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"]}]
        }),
        json!({
            "name": "a2a pause",
            "source": "core",
            "side_effect": "write",
            "help": "Pause new A2A peer messaging (kill-switch)",
            "args": [{"name": "--reason", "type": "string"}]
        }),
        json!({
            "name": "a2a resume",
            "source": "core",
            "side_effect": "write",
            "help": "Resume A2A peer messaging and recover paused runs"
        }),
        json!({
            "name": "skills status",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect bundled Corral skill installation state across runtimes",
            "args": [{"name": "--runtime", "type": "string"}, {"name": "--compact", "type": "bool"}]
        }),
        json!({
            "name": "skills install",
            "source": "core",
            "side_effect": "write",
            "help": "Install or update the bundled Corral skill into runtime skill dirs",
            "args": [{"name": "--runtime", "type": "string"}, {"name": "--dry-run", "type": "bool"}, {"name": "--compact", "type": "bool"}]
        }),
        json!({
            "name": "skills uninstall",
            "source": "core",
            "side_effect": "write",
            "help": "Remove Corral-managed bundled skill files",
            "args": [{"name": "--runtime", "type": "string"}, {"name": "--dry-run", "type": "bool"}, {"name": "--compact", "type": "bool"}]
        }),
        json!({
            "name": "cache status",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect rebuildable local Corral cache files"
        }),
        json!({
            "name": "cache clear",
            "source": "core",
            "side_effect": "write",
            "help": "Clear rebuildable local caches (preserving layout, attention, titles)",
            "args": [{"name": "--dry-run", "type": "bool"}]
        }),
        json!({
            "name": "shim status",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect shell shim installation status"
        }),
        json!({
            "name": "shim install",
            "source": "core",
            "side_effect": "write",
            "help": "Install interactive shell shims for routing runtimes through Corral"
        }),
        json!({
            "name": "shim uninstall",
            "source": "core",
            "side_effect": "write",
            "help": "Remove Corral shell shim block and script"
        }),
        json!({
            "name": "plugin list",
            "source": "core",
            "side_effect": "read",
            "help": "List installed plugins and PATH corral-* binaries"
        }),
        json!({
            "name": "plugin doctor",
            "source": "core",
            "side_effect": "read",
            "help": "Check health of installed plugins and external dependencies (--fix)"
        }),
        json!({
            "name": "plugin install",
            "source": "core",
            "side_effect": "write",
            "help": "Install a plugin from local directory or official catalog (--editable, --dry-run, --no-skill-sync)"
        }),
        json!({
            "name": "plugin upgrade",
            "source": "core",
            "side_effect": "write",
            "help": "Upgrade installed official/local plugins (--all, --dry-run, --no-skill-sync)"
        }),
        json!({
            "name": "plugin bootstrap",
            "source": "core",
            "side_effect": "write",
            "help": "Install missing default official plugins (--no-skill-sync)"
        }),
        json!({
            "name": "plugin init",
            "source": "core",
            "side_effect": "write",
            "help": "Scaffold a new Corral external plugin directory"
        }),
        json!({
            "name": "plugin remove",
            "source": "core",
            "side_effect": "write",
            "help": "Remove an installed plugin (--purge-state, --dry-run, --no-skill-sync)"
        }),
        json!({
            "name": "plugin enable",
            "source": "core",
            "side_effect": "write",
            "help": "Enable an installed plugin (--dry-run, --no-skill-sync)"
        }),
        json!({
            "name": "plugin disable",
            "source": "core",
            "side_effect": "write",
            "help": "Disable an installed plugin (--dry-run, --no-skill-sync)"
        }),
        json!({
            "name": "remote status",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect remote host service status, identity & paired devices"
        }),
        json!({
            "name": "remote pair",
            "source": "core",
            "side_effect": "write",
            "help": "Generate one-time pairing link and code"
        }),
        json!({
            "name": "remote login",
            "source": "core",
            "side_effect": "write",
            "help": "Sign in to public multi-tenant relay via GitHub device code"
        }),
        json!({
            "name": "remote logout",
            "source": "core",
            "side_effect": "write",
            "help": "Clear saved relay account credentials"
        }),
        json!({
            "name": "remote whoami",
            "source": "core",
            "side_effect": "read",
            "help": "Inspect saved relay account credentials"
        }),
        json!({
            "name": "login",
            "source": "core",
            "side_effect": "write",
            "help": "Alias for `corral remote login`"
        }),
        json!({
            "name": "logout",
            "source": "core",
            "side_effect": "write",
            "help": "Alias for `corral remote logout`"
        }),
        json!({
            "name": "whoami",
            "source": "core",
            "side_effect": "read",
            "help": "Alias for `corral remote whoami`"
        }),
        json!({
            "name": "handoff",
            "source": "core",
            "side_effect": "write",
            "help": "Generate a deterministic cross-assistant handoff package"
        }),
        json!({
            "name": "update",
            "source": "core",
            "side_effect": "write",
            "help": "Inspect CLI install channel/version or upgrade"
        }),
        json!({
            "name": "doctor",
            "source": "core",
            "side_effect": "read",
            "help": "Check installed runtimes, tmux keepalive, and storage paths"
        }),
        json!({
            "name": "version",
            "source": "core",
            "side_effect": "read",
            "help": "Print build version and embedded crate info"
        }),
        json!({
            "name": "runtime",
            "source": "core",
            "side_effect": "write",
            "help": "Manage user-defined custom runtimes (short name -> base runtime + model/effort/args)"
        }),
        json!({
            "name": "runtime list",
            "source": "core",
            "side_effect": "read",
            "help": "List configured custom runtimes (pass --all to include built-in active runtimes)",
            "args": [
                {"name": "--all", "type": "bool"},
                {"name": "--format", "type": "string", "choices": ["json", "tsv", "text"]},
                {"name": "--json", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "runtime add",
            "source": "core",
            "side_effect": "write",
            "help": "Add a custom runtime preset (fails on duplicate unless --force)",
            "args": [
                {"name": "id", "type": "string", "required": true},
                {"name": "--base", "type": "string", "required": true},
                {"name": "--model", "type": "string", "required": true},
                {"name": "--name", "type": "string"},
                {"name": "--effort", "type": "string"},
                {"name": "--arg", "type": "string[]"},
                {"name": "--disabled", "type": "bool"},
                {"name": "--force", "type": "bool"},
                {"name": "--dry-run", "type": "bool"},
                {"name": "--json", "type": "bool"},
                {"name": "--compact", "type": "bool"}
            ]
        }),
        json!({
            "name": "runtime set",
            "source": "core",
            "side_effect": "write",
            "help": "Create or overwrite a custom runtime preset"
        }),
        json!({
            "name": "runtime show",
            "source": "core",
            "side_effect": "read",
            "help": "Show a custom runtime preset and preview its launch argv"
        }),
        json!({
            "name": "runtime remove",
            "source": "core",
            "side_effect": "write",
            "help": "Remove a custom runtime preset by short ID"
        }),
        json!({
            "name": "flex",
            "source": "core",
            "side_effect": "exec",
            "help": "Passthrough to local agentflex (or npx agentflex@latest)"
        }),
    ]
}
