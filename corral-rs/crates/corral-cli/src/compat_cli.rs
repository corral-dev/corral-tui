//! Additional CLI compatibility & maintenance subcommands:
//! - `corral plan continue <session> --instruction <text>`
//! - `corral cache status|clear [--dry-run]`
//! - `corral shim status|install|uninstall [--shell bash|zsh|fish] [--dry-run]`
//! - `corral skills status|install|uninstall [--dry-run]`
//! - `corral --json` (root flat array compat)

use std::fs;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use corral_core::paths::{cache_dir, home_dir};
use corral_core::scanner::{scan_sidebar_snapshot, ScanConfig};
use serde_json::{json, Value};

use crate::envelope::{
    ok_envelope, print_json, resolve_format, CliError, EXIT_NOT_FOUND, EXIT_USAGE,
};

const SHIM_SCRIPT_VERSION: u32 = 3;
const SHIM_BLOCK_BEGIN: &str = "# >>> corral shim >>>";
const SHIM_BLOCK_END: &str = "# <<< corral shim <<<";

#[derive(Subcommand)]
pub enum PlanCommands {
    /// Generate a read-only external continuation argv for a session with a new instruction
    Continue {
        /// Session reference (`runtime:id`, short ID, or corral ID)
        session: String,
        /// Instruction to pass to the native runtime continuation command
        #[arg(long)]
        instruction: String,
        /// Per-runtime scan depth when resolving short references
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Subcommand)]
pub enum CacheCommands {
    /// Inspect local rebuildable Corral cache files
    Status {
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Clear safely rebuildable local caches (preserves layout, attention, and custom titles)
    Clear {
        /// Preview which cache files would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Subcommand)]
pub enum ShimCommands {
    /// Inspect interactive shell shim installation status
    Status {
        /// Target shell (`zsh`, `bash`, or `fish`); auto-detected if omitted
        #[arg(long)]
        shell: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Install interactive shell functions that route active runtimes through `corral`
    Install {
        /// Target shell (`zsh`, `bash`, or `fish`); auto-detected if omitted
        #[arg(long)]
        shell: Option<String>,
        /// Preview without writing script or shell rc files
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Remove the Corral shell shim block and generated script
    Uninstall {
        /// Target shell (`zsh`, `bash`, or `fish`); auto-detected if omitted
        #[arg(long)]
        shell: Option<String>,
        /// Preview without modifying rc files or deleting scripts
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Subcommand)]
pub enum SkillsCommands {
    /// Inspect bundled Corral skill installation state across installed runtimes
    Status {
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Install or update the bundled `corral` skill into detected runtime skill roots
    Install {
        #[arg(long)]
        runtime: Option<String>,
        /// Preview actions without writing files or manifest
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Remove Corral-managed bundled skill files (never deletes user-modified skills)
    Uninstall {
        #[arg(long)]
        runtime: Option<String>,
        /// Preview actions without removing files or updating manifest
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

pub fn dispatch_plan(sub: PlanCommands) -> (Result<(), CliError>, bool, bool) {
    match sub {
        PlanCommands::Continue {
            session,
            instruction,
            limit,
            format,
            json,
            compact,
        } => {
            let json_err = crate::envelope::json_errors(format.as_deref(), json, compact);
            (
                cmd_plan_continue(session, instruction, limit, format, json, compact),
                json_err,
                compact,
            )
        }
    }
}

pub fn dispatch_cache(sub: CacheCommands) -> (Result<(), CliError>, bool, bool) {
    match sub {
        CacheCommands::Status {
            format,
            json,
            compact,
        } => {
            let json_err = crate::envelope::json_errors(format.as_deref(), json, compact);
            (cmd_cache_status(format, json, compact), json_err, compact)
        }
        CacheCommands::Clear {
            dry_run,
            format,
            json,
            compact,
        } => {
            let json_err = crate::envelope::json_errors(format.as_deref(), json, compact);
            (
                cmd_cache_clear(dry_run, format, json, compact),
                json_err,
                compact,
            )
        }
    }
}

pub fn dispatch_shim(sub: ShimCommands) -> (Result<(), CliError>, bool, bool) {
    match sub {
        ShimCommands::Status {
            shell,
            json,
            compact,
        } => (cmd_shim_status(shell, json, compact), json, compact),
        ShimCommands::Install {
            shell,
            dry_run,
            json,
            compact,
        } => (
            cmd_shim_install(shell, dry_run, json, compact),
            json,
            compact,
        ),
        ShimCommands::Uninstall {
            shell,
            dry_run,
            json,
            compact,
        } => (
            cmd_shim_uninstall(shell, dry_run, json, compact),
            json,
            compact,
        ),
    }
}

pub fn dispatch_skills(sub: SkillsCommands) -> (Result<(), CliError>, bool, bool) {
    match sub {
        SkillsCommands::Status {
            runtime,
            format,
            json,
            compact,
        } => {
            let json_err = crate::envelope::json_errors(format.as_deref(), json, compact);
            (
                cmd_skills_status(runtime, format, json, compact),
                json_err,
                compact,
            )
        }
        SkillsCommands::Install {
            runtime,
            dry_run,
            format,
            json,
            compact,
        } => {
            let json_err = crate::envelope::json_errors(format.as_deref(), json, compact);
            (
                cmd_skills_install(runtime, dry_run, format, json, compact),
                json_err,
                compact,
            )
        }
        SkillsCommands::Uninstall {
            runtime,
            dry_run,
            format,
            json,
            compact,
        } => {
            let json_err = crate::envelope::json_errors(format.as_deref(), json, compact);
            (
                cmd_skills_uninstall(runtime, dry_run, format, json, compact),
                json_err,
                compact,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 1. `corral --json` root flat array compat
// ---------------------------------------------------------------------------

pub fn cmd_root_json(limit: usize) -> Result<(), CliError> {
    let snap = scan_sidebar_snapshot(&ScanConfig {
        limit_per_runtime: limit.max(1),
        ..Default::default()
    });
    let mut rows: Vec<Value> = snap
        .sessions
        .values()
        .flatten()
        .filter(|s| s.source != "kimi")
        .map(|s| {
            json!({
                "key": s.key(),
                "source": s.source,
                "runtime": s.source,
                "id": s.id,
                "short_id": s.short_id,
                "corral_id": format!("{}:{}", s.source, s.short_id),
                "title": s.native_title.as_deref().unwrap_or(&s.fallback_title),
                "cwd": s.cwd,
                "mtime": s.effective_mtime(),
                "live": s.live,
                "hosted": s.keepalive_name.is_some(),
                "status": s.status_tag,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b["mtime"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["mtime"].as_f64().unwrap_or(0.0))
    });
    print_json(&Value::Array(rows), false);
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. `corral plan continue`
// ---------------------------------------------------------------------------

fn build_continue_argv(
    runtime: &str,
    session_id: &str,
    path: &str,
    instruction: &str,
) -> Option<Vec<String>> {
    match runtime {
        "claude" => Some(vec![
            "claude".into(),
            "--dangerously-skip-permissions".into(),
            "--resume".into(),
            session_id.into(),
            "--print".into(),
            instruction.into(),
        ]),
        "codex" => Some(vec![
            "codex".into(),
            "exec".into(),
            "resume".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
            session_id.into(),
            instruction.into(),
        ]),
        "opencode" => Some(vec![
            "opencode".into(),
            "run".into(),
            "-s".into(),
            session_id.into(),
            instruction.into(),
        ]),
        "cursor" => Some(vec![
            "agent".into(),
            "--force".into(),
            "--resume".into(),
            session_id.into(),
            "--print".into(),
            instruction.into(),
        ]),
        "pi" => {
            let target = if !path.trim().is_empty() {
                path
            } else {
                session_id
            };
            Some(vec![
                "pi".into(),
                "--session".into(),
                target.into(),
                "-p".into(),
                instruction.into(),
            ])
        }
        "antigravity" => Some(vec![
            "agy".into(),
            "--dangerously-skip-permissions".into(),
            "-p".into(),
            instruction.into(),
            "--conversation".into(),
            session_id.into(),
            "--output-format".into(),
            "json".into(),
        ]),
        _ => None,
    }
}

pub fn cmd_plan_continue(
    session_ref: String,
    instruction: String,
    limit: usize,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    if instruction.trim().is_empty() {
        return Err(CliError::usage("Continuation instruction cannot be empty"));
    }
    let opts = seshkit_core::parsers::ScanOptions {
        limit: limit.max(1),
        include_missing_cwd: true,
        home: home_dir(),
    };
    let info = crate::queries::resolve_session_ref(&session_ref, &opts).map_err(|_| CliError {
        exit_code: EXIT_NOT_FOUND,
        code: "not_found".into(),
        message: format!("Session not found: {session_ref}"),
        hint: Some("Search sessions with `corral list --json`".into()),
        next_commands: vec!["corral list --json".into()],
    })?;
    if info.source == "kimi" {
        return Err(CliError {
            exit_code: EXIT_USAGE,
            code: "dormant_runtime".into(),
            message: "Runtime 'kimi' is dormant and not supported for continuation plans".into(),
            hint: None,
            next_commands: Vec::new(),
        });
    }
    let Some(argv) = build_continue_argv(&info.source, &info.id, &info.path, &instruction) else {
        return Err(CliError {
            exit_code: 1,
            code: "not_resumable".into(),
            message: format!(
                "Runtime '{}' does not support native continuation plans",
                info.source
            ),
            hint: None,
            next_commands: vec![format!("corral context {}:{}", info.source, info.id)],
        });
    };
    let cwd = if !info.cwd.trim().is_empty() && Path::new(&info.cwd).is_dir() {
        info.cwd.clone()
    } else {
        home_dir().display().to_string()
    };
    let ref_id = format!("{}:{}", info.source, info.short_id);
    let data = json!({
        "session_ref": ref_id,
        "runtime": info.source,
        "id": info.id,
        "cwd": info.cwd,
        "capabilities": {
            "resume": true,
            "continue_with_instruction": true,
            "execution": "external_only",
        },
        "launch": {
            "argv": argv,
            "cwd": cwd,
        },
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("session_ref: {ref_id}");
        println!("cwd: {cwd}");
        println!("argv: {}", argv.join(" "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. `corral cache status|clear`
// ---------------------------------------------------------------------------

fn rebuildable_cache_files(dir: &Path) -> Vec<(PathBuf, u64)> {
    const REBUILDABLE_NAMES: &[&str] = &[
        "sidebar-snapshot.json",
        "conversation-index.sqlite3",
        "conversation-index.sqlite3-wal",
        "conversation-index.sqlite3-shm",
        "scan-index.sqlite3",
        "scan-index.sqlite3-wal",
        "scan-index.sqlite3-shm",
        "search-catalog.sqlite3",
        "search-catalog.sqlite3-wal",
        "search-catalog.sqlite3-shm",
        "conversation-cache.sqlite3",
        "conversation-cache.sqlite3-wal",
        "conversation-cache.sqlite3-shm",
        "cache.sqlite3",
        "cache.sqlite3-wal",
        "cache.sqlite3-shm",
    ];
    let mut out = Vec::new();
    for name in REBUILDABLE_NAMES {
        let p = dir.join(name);
        if let Ok(meta) = fs::metadata(&p) {
            if meta.is_file() {
                out.push((p, meta.len()));
            }
        }
    }
    out
}

pub fn cmd_cache_status(
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let dir = cache_dir();
    let files = rebuildable_cache_files(&dir);
    let size_bytes: u64 = files.iter().map(|(_, sz)| *sz).sum();
    let entries: Vec<Value> = files
        .iter()
        .map(|(p, sz)| {
            json!({
                "name": p.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                "path": p,
                "size_bytes": sz,
            })
        })
        .collect();
    let data = json!({
        "enabled": true,
        "path": dir,
        "size_bytes": size_bytes,
        "rebuildable_count": entries.len(),
        "files": entries,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Cache dir: {}", dir.display());
        println!("Rebuildable files: {} ({} bytes)", files.len(), size_bytes);
    }
    Ok(())
}

pub fn cmd_cache_clear(
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let dir = cache_dir();
    let files = rebuildable_cache_files(&dir);
    let freed_bytes: u64 = files.iter().map(|(_, sz)| *sz).sum();
    let names: Vec<String> = files
        .iter()
        .filter_map(|(p, _)| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .collect();
    let status = if files.is_empty() {
        "unchanged"
    } else if dry_run {
        "would_clear"
    } else {
        for (p, _) in &files {
            if let Err(e) = fs::remove_file(p) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(CliError {
                        exit_code: 1,
                        code: "cache_error".into(),
                        message: format!("Failed removing {}: {e}", p.display()),
                        hint: None,
                        next_commands: Vec::new(),
                    });
                }
            }
        }
        "cleared"
    };
    let data = json!({
        "status": status,
        "dry_run": dry_run,
        "path": dir,
        "removed_files": names,
        "freed_bytes": freed_bytes,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!(
            "Cache {status}: {} file(s), {} bytes",
            names.len(),
            freed_bytes
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. `corral shim status|install|uninstall`
// ---------------------------------------------------------------------------

fn resolve_shell_name(explicit: Option<String>) -> Result<String, CliError> {
    let raw = explicit
        .or_else(|| std::env::var("SHELL").ok())
        .unwrap_or_else(|| "zsh".to_string());
    let base = Path::new(&raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&raw)
        .to_lowercase();
    match base.as_str() {
        "zsh" | "bash" | "fish" => Ok(base),
        other => Err(CliError::usage(format!(
            "Unsupported shell '{other}'; expected one of: zsh, bash, fish"
        ))),
    }
}

fn shim_script_path(shell: &str) -> PathBuf {
    let ext = if shell == "fish" { "fish" } else { "sh" };
    cache_dir().join("shim").join(format!("corral-shim.{ext}"))
}

fn shell_rc_path(shell: &str) -> PathBuf {
    let home = home_dir();
    match shell {
        "bash" => home.join(".bashrc"),
        "fish" => home
            .join(".config")
            .join("fish")
            .join("conf.d")
            .join("corral-shim.fish"),
        _ => home.join(".zshrc"),
    }
}

fn render_posix_shim_script() -> String {
    format!(
        r#"# corral-shim-version: {SHIM_SCRIPT_VERSION}
# Managed by `corral shim install`. Do not edit manually.

_corral_shim_exec() {{
  local rt="$1"
  local bin="$2"
  shift 2
  if [ ! -t 0 ] || [ ! -t 1 ] || [ -n "${{CORRAL_SHIM_ACTIVE:-}}" ] || [ -n "${{CORRAL_RUNTIME:-}}" ] || [ -n "${{SC_RUNTIME:-}}" ]; then
    command "$bin" "$@"
    return $?
  fi
  if ! command -v corral >/dev/null 2>&1; then
    command "$bin" "$@"
    return $?
  fi
  local first="${{1:-}}"
  case "$first" in
    exec|apply|run|acp|update|upgrade|doctor|mcp|config|install|uninstall|login|logout|status|whoami|about|models|help|version|completion|agents|agent|plugin|plugins|mic-serve|remote-control|changelog)
      command "$bin" "$@"
      return $?
      ;;
  esac
  local arg
  for arg in "$@"; do
    case "$arg" in
      -p|--print|--prompt|-h|--help|-v|-V|--version|--json|--output-format|--headless|--no-interactive)
        command "$bin" "$@"
        return $?
        ;;
    esac
  done
  CORRAL_SHIM_ACTIVE=1 corral "$rt" "$@"
}}

claude() {{ _corral_shim_exec claude claude "$@"; }}
codex() {{ _corral_shim_exec codex codex "$@"; }}
opencode() {{ _corral_shim_exec opencode opencode "$@"; }}
pi() {{ _corral_shim_exec pi pi "$@"; }}
agy() {{ _corral_shim_exec agy agy "$@"; }}
"#
    )
}

fn render_fish_shim_script() -> String {
    format!(
        r#"# corral-shim-version: {SHIM_SCRIPT_VERSION}
# Managed by `corral shim install`. Do not edit manually.

function _corral_shim_exec
    set -l rt $argv[1]
    set -l bin $argv[2]
    set -l rest $argv[3..-1]
    if not isatty stdin; or not isatty stdout; or set -q CORRAL_SHIM_ACTIVE; or set -q CORRAL_RUNTIME; or set -q SC_RUNTIME
        command $bin $rest
        return $status
    end
    if not type -q corral
        command $bin $rest
        return $status
    end
    if test (count $rest) -ge 1
        switch $rest[1]
            case exec apply run acp update upgrade doctor mcp config install uninstall login logout status whoami about models help version completion agents agent plugin plugins mic-serve remote-control changelog
                command $bin $rest
                return $status
        end
    end
    for arg in $rest
        switch $arg
            case -p --print --prompt -h --help -v -V --version --json --output-format --headless --no-interactive
                command $bin $rest
                return $status
        end
    end
    CORRAL_SHIM_ACTIVE=1 corral $rt $rest
end

function claude --wraps claude; _corral_shim_exec claude claude $argv; end
function codex --wraps codex; _corral_shim_exec codex codex $argv; end
function opencode --wraps opencode; _corral_shim_exec opencode opencode $argv; end
function pi --wraps pi; _corral_shim_exec pi pi $argv; end
function agy --wraps agy; _corral_shim_exec agy agy $argv; end
"#
    )
}

fn render_rc_block(shell: &str, script_path: &Path) -> String {
    let p = script_path.display();
    let line = if shell == "fish" {
        format!("test -f \"{p}\"; and source \"{p}\"")
    } else {
        format!("[ -f \"{p}\" ] && . \"{p}\"")
    };
    format!("{SHIM_BLOCK_BEGIN}\n{line}\n{SHIM_BLOCK_END}\n")
}

fn strip_rc_block(content: &str) -> (String, bool) {
    let mut out = String::new();
    let mut in_block = false;
    let mut removed = false;
    for line in content.lines() {
        if line.trim() == SHIM_BLOCK_BEGIN {
            in_block = true;
            removed = true;
            continue;
        }
        if in_block {
            if line.trim() == SHIM_BLOCK_END {
                in_block = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    (out, removed)
}

pub fn cmd_shim_status(
    shell: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let shell_name = resolve_shell_name(shell)?;
    let script = shim_script_path(&shell_name);
    let rc = shell_rc_path(&shell_name);
    let script_text = fs::read_to_string(&script).ok();
    let script_exists = script_text.is_some();
    let version_marker = format!("# corral-shim-version: {SHIM_SCRIPT_VERSION}");
    let up_to_date = script_text
        .as_deref()
        .is_some_and(|t| t.contains(&version_marker));
    let rc_configured = fs::read_to_string(&rc)
        .ok()
        .is_some_and(|t| t.contains(SHIM_BLOCK_BEGIN));
    let installed = script_exists && rc_configured;
    let data = json!({
        "shell": shell_name,
        "installed": installed,
        "up_to_date": installed && up_to_date,
        "script_version": SHIM_SCRIPT_VERSION,
        "script_path": script,
        "rc_path": rc,
        "rc_configured": rc_configured,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!(
            "Shim ({shell_name}): installed={installed}, up_to_date={}, rc={}",
            installed && up_to_date,
            rc.display()
        );
    }
    Ok(())
}

pub fn cmd_shim_install(
    shell: Option<String>,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let shell_name = resolve_shell_name(shell)?;
    let script = shim_script_path(&shell_name);
    let rc = shell_rc_path(&shell_name);
    let desired_script = if shell_name == "fish" {
        render_fish_shim_script()
    } else {
        render_posix_shim_script()
    };
    let desired_block = render_rc_block(&shell_name, &script);
    let existing_script = fs::read_to_string(&script).unwrap_or_default();
    let existing_rc = fs::read_to_string(&rc).unwrap_or_default();
    let (cleaned_rc, _) = strip_rc_block(&existing_rc);
    let mut updated_rc = cleaned_rc;
    if !updated_rc.is_empty() && !updated_rc.ends_with('\n') {
        updated_rc.push('\n');
    }
    updated_rc.push_str(&desired_block);
    let would_change = existing_script != desired_script || existing_rc != updated_rc;
    let changed = would_change && !dry_run;
    if changed {
        if let Some(parent) = script.parent() {
            fs::create_dir_all(parent).map_err(|e| CliError {
                exit_code: 1,
                code: "io_error".into(),
                message: format!("Failed creating shim directory: {e}"),
                hint: None,
                next_commands: Vec::new(),
            })?;
        }
        fs::write(&script, &desired_script).map_err(|e| CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed writing shim script: {e}"),
            hint: None,
            next_commands: Vec::new(),
        })?;
        if let Some(parent) = rc.parent() {
            fs::create_dir_all(parent).map_err(|e| CliError {
                exit_code: 1,
                code: "io_error".into(),
                message: format!("Failed creating shell rc directory: {e}"),
                hint: None,
                next_commands: Vec::new(),
            })?;
        }
        fs::write(&rc, &updated_rc).map_err(|e| CliError {
            exit_code: 1,
            code: "io_error".into(),
            message: format!("Failed updating {}: {e}", rc.display()),
            hint: None,
            next_commands: Vec::new(),
        })?;
    }
    let data = json!({
        "shell": shell_name,
        "script_path": script,
        "rc_path": rc,
        "changed": changed,
        "would_change": would_change,
        "dry_run": dry_run,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else if dry_run {
        println!(
            "[dry-run] shim install ({shell_name}): would_change={would_change}, rc={}",
            rc.display()
        );
    } else {
        println!("Installed Corral shim for {shell_name} ({})", rc.display());
    }
    Ok(())
}

pub fn cmd_shim_uninstall(
    shell: Option<String>,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let shell_name = resolve_shell_name(shell)?;
    let script = shim_script_path(&shell_name);
    let rc = shell_rc_path(&shell_name);
    let existing_rc = fs::read_to_string(&rc).unwrap_or_default();
    let (cleaned_rc, had_block) = strip_rc_block(&existing_rc);
    let had_script = script.exists();
    let would_change = had_block || had_script;
    let changed = would_change && !dry_run;
    if changed {
        if had_block {
            fs::write(&rc, &cleaned_rc).map_err(|e| CliError {
                exit_code: 1,
                code: "io_error".into(),
                message: format!("Failed updating {}: {e}", rc.display()),
                hint: None,
                next_commands: Vec::new(),
            })?;
        }
        if had_script {
            let _ = fs::remove_file(&script);
        }
    }
    let data = json!({
        "shell": shell_name,
        "script_path": script,
        "rc_path": rc,
        "changed": changed,
        "would_change": would_change,
        "dry_run": dry_run,
    });
    if as_json || compact {
        print_json(&ok_envelope(data, None), compact);
    } else if dry_run {
        println!("[dry-run] shim uninstall ({shell_name}): would_change={would_change}");
    } else {
        println!("Uninstalled Corral shim for {shell_name} (changed={changed})");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. `corral skills status|install|uninstall`
// ---------------------------------------------------------------------------

pub fn cmd_skills_status(
    runtime: Option<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let data = corral_core::skill_bundle::status(runtime.as_deref());
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else if let Some(targets) = data.get("targets").and_then(Value::as_array) {
        for t in targets {
            let root = t["resolved_root"].as_str().unwrap_or("");
            let rts = t["runtimes"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let state = t["skills"]["corral"].as_str().unwrap_or("");
            println!("  {root}  [{rts}]  corral={state}");
        }
    }
    Ok(())
}

pub fn cmd_skills_install(
    runtime: Option<String>,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let data = corral_core::skill_bundle::install(dry_run, runtime.as_deref())
        .map_err(|e| CliError::usage(e.to_string()))?;
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        let actions = data["actions"].as_array().map_or(0, Vec::len);
        let conflicts = data["conflicts"].as_array().map_or(0, Vec::len);
        println!(
            "Skills install (dry_run={dry_run}): {actions} action(s), {conflicts} conflict(s)"
        );
    }
    Ok(())
}

pub fn cmd_skills_uninstall(
    runtime: Option<String>,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let data = corral_core::skill_bundle::uninstall(dry_run, runtime.as_deref())
        .map_err(|e| CliError::usage(e.to_string()))?;
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        let actions = data["actions"].as_array().map_or(0, Vec::len);
        println!("Skills uninstall (dry_run={dry_run}): {actions} action(s)");
    }
    Ok(())
}
