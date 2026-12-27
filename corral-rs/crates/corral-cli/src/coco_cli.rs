//! CLI commands for Coco's canonical timeline, loop rotation, and full-autonomy
//! concurrent background sub-loop jobs (`corral coco ...`).

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::DateTime;
use clap::Subcommand;
use corral_core::coco_memory::CocoMemoryStore;
use corral_core::coco_timeline::{
    now_unix_ms, AutonomousPolicyConfig, CocoJob, CocoMatter, CocoMute, CocoTimelineStore,
    NewCocoMatter, SleepConsolidationConfig, DEFAULT_THREAD_ID,
};
use serde_json::json;

#[derive(Debug, Subcommand)]
pub enum CocoCommands {
    /// Manage concurrent background sub-loop tasks
    Job {
        #[command(subcommand)]
        sub: CocoJobCommands,
    },
    /// Search past Coco conversations across rotated loops
    Recall {
        query: String,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Manage reminders, commitments, and coding-session watches
    Matter {
        #[command(subcommand)]
        sub: CocoMatterCommands,
    },
    /// Manage muted topics that Coco will not proactively bring up
    Mute {
        #[command(subcommand)]
        sub: CocoMuteCommands,
    },
    /// Proactive evaluation utilities
    Proactive {
        #[command(subcommand)]
        sub: CocoProactiveCommands,
    },
    /// Inspect or run idle-window sleep-time memory consolidation
    Sleep {
        #[command(subcommand)]
        sub: CocoSleepCommands,
    },
    /// Rotate Coco's active foreground loop while keeping the continuous timeline
    Rotate {
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "manual_rotate")]
        reason: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Enable Coco in host settings (`~/.config/corral/coco.json`)
    Enable {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Disable Coco in host settings (`~/.config/corral/coco.json`)
    Disable {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Show Coco feature toggle, front-office availability, and resolved model
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Ask Coco's fast front-office directly (non-blocking dispatch to background jobs)
    Ask {
        prompt: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect structured front-office agent loop traces (context stats, tool calls, latency, tokens)
    Trace {
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Internal detached worker entrypoint executed by `job spawn`
    #[command(hide = true)]
    RunJob { job_id: String },
}

#[derive(Debug, Subcommand)]
pub enum CocoMatterCommands {
    /// Add a reminder, commitment, or coding-session watch
    Add {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        /// Relative duration from now (e.g. 30s, 15m, 2h, 1d)
        #[arg(long = "in")]
        in_dur: Option<String>,
        /// Absolute due timestamp (RFC3339/ISO-8601 or Unix milliseconds)
        #[arg(long)]
        due_at: Option<String>,
        #[arg(long)]
        window_minutes: Option<i64>,
        #[arg(long)]
        session_key: Option<String>,
        #[arg(long)]
        cwd_match: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// List matters (reminders, commitments, session watches)
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Defer ("later") a matter while preserving its original due_at_ms
    Snooze {
        matter_id: String,
        #[arg(long = "in")]
        in_dur: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Mark a matter as already handled
    Done {
        matter_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Dismiss a matter without notifying again
    Dismiss {
        matter_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CocoMuteCommands {
    /// Suppress future proactive nudges matching a topic substring
    Add {
        #[arg(long)]
        topic: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long = "for")]
        for_dur: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// List active mutes
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Remove a mute rule
    Remove {
        mute_id: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CocoProactiveCommands {
    /// Inspect Coco's autonomous proactive gate, unseen signals, cooldowns, and recent ledger
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Run a single proactive evaluation pass (deterministic Tier-0 + optional Tier-1 triage)
    Tick {
        #[arg(long)]
        now_ms: Option<i64>,
        #[arg(long)]
        quiet_hours: Option<String>,
        #[arg(long)]
        allow_llm: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CocoSleepCommands {
    /// Inspect sleep-time consolidation gate, cursor, and thread rolling summary
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Run one idle-window sleep-time consolidation pass
    Run {
        #[arg(long)]
        now_ms: Option<i64>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        allow_llm: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CocoJobCommands {
    /// Spawn a detached background sub-loop task and return immediately
    Spawn {
        /// Task instructions (self-contained brief)
        prompt: String,
        /// Short human-readable title shown in status pills
        #[arg(long)]
        title: String,
        /// Working directory for the background task (defaults to current dir)
        #[arg(long)]
        cwd: Option<String>,
        /// Preferred runtime (pi, claude, codex, opencode)
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// List background sub-loop jobs
    List {
        #[arg(long)]
        active: bool,
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Show status and result summary of a single job
    Status {
        job_id: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Cancel a running or queued background job
    Cancel {
        job_id: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

pub fn run_coco_command(sub: CocoCommands) -> Result<()> {
    match sub {
        CocoCommands::Job { sub } => run_job_command(sub),
        CocoCommands::Recall {
            query,
            limit,
            json: as_json,
            compact,
        } => {
            let tl = CocoTimelineStore::open_default()?;
            let events = tl.search_events(DEFAULT_THREAD_ID, &query, limit)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "count": events.len(), "events": events }),
                    compact,
                );
            } else if events.is_empty() {
                println!("No matching Coco conversation history.");
            } else {
                for ev in events {
                    println!(
                        "- [#{}] ({}) {}",
                        ev.seq,
                        ev.role,
                        ev.text.replace('\n', " ")
                    );
                }
            }
            Ok(())
        }
        CocoCommands::Matter { sub } => run_matter_command(sub),
        CocoCommands::Mute { sub } => run_mute_command(sub),
        CocoCommands::Proactive { sub } => run_proactive_command(sub),
        CocoCommands::Sleep { sub } => run_sleep_command(sub),
        CocoCommands::Rotate {
            runtime,
            model,
            reason,
            json: as_json,
            compact,
        } => {
            let mem_seq = CocoMemoryStore::open_default()
                .ok()
                .and_then(|s| s.latest_audit_seq().ok())
                .unwrap_or(0);
            let mut tl = CocoTimelineStore::open_default()?;
            let (new_loop, handoff, brief) = tl.rotate_loop(
                DEFAULT_THREAD_ID,
                runtime.as_deref(),
                model.as_deref(),
                &reason,
                mem_seq,
                &[],
                "coco-cli",
            )?;
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "loop": new_loop,
                        "handoff": handoff,
                        "rollover_brief": brief,
                    }),
                    compact,
                );
            } else {
                println!(
                    "Rotated Coco loop to `{}` (runtime={}).",
                    new_loop.loop_id, new_loop.runtime
                );
            }
            Ok(())
        }
        CocoCommands::Enable {
            json: as_json,
            compact,
        } => {
            let settings = corral_core::coco_frontoffice::set_coco_enabled(true)?;
            let model = corral_core::llm_gateway::resolve_coco_llm_display(5);
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "enabled": settings.enabled,
                        "frontoffice_available": corral_core::coco_frontoffice::frontoffice_available(),
                        "resolved_model": model,
                    }),
                    compact,
                );
            } else {
                println!("Coco enabled.");
            }
            Ok(())
        }
        CocoCommands::Disable {
            json: as_json,
            compact,
        } => {
            let settings = corral_core::coco_frontoffice::set_coco_enabled(false)?;
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "enabled": settings.enabled,
                        "frontoffice_available": corral_core::coco_frontoffice::frontoffice_available(),
                    }),
                    compact,
                );
            } else {
                println!("Coco disabled.");
            }
            Ok(())
        }
        CocoCommands::Status {
            json: as_json,
            compact,
        } => {
            let enabled = corral_core::coco_frontoffice::coco_enabled();
            let fo_avail = corral_core::coco_frontoffice::frontoffice_available();
            let model = corral_core::llm_gateway::resolve_coco_llm_display(5);
            let settings = corral_core::coco_frontoffice::load_coco_settings();
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "enabled": enabled,
                        "frontoffice_available": fo_avail,
                        "configured_model": settings.model,
                        "resolved_model": model,
                        "settings_path": corral_core::coco_frontoffice::coco_settings_path().display().to_string(),
                    }),
                    compact,
                );
            } else {
                println!(
                    "Coco: {} (front-office: {}, model: {})",
                    if enabled { "enabled" } else { "disabled" },
                    if fo_avail { "available" } else { "unavailable" },
                    model.as_deref().unwrap_or("none")
                );
            }
            Ok(())
        }
        CocoCommands::Ask {
            prompt,
            json: as_json,
            compact,
        } => {
            let coco_dir = corral_core::paths::ensure_coco_workspace();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let outcome = corral_core::coco_frontoffice::run_frontoffice_turn(
                &coco_dir,
                DEFAULT_THREAD_ID,
                &prompt,
                None,
                None,
                "cli",
                cancel,
            )?;
            if as_json || compact {
                emit_json(&json!({ "ok": true, "outcome": outcome }), compact);
            } else {
                println!("{}", outcome.reply);
                let trace_hint = outcome
                    .trace_id
                    .as_deref()
                    .map(|t| format!(" · trace={t}"))
                    .unwrap_or_default();
                let tok_hint = if outcome.total_tokens > 0 {
                    format!(" · tokens={}", outcome.total_tokens)
                } else {
                    String::new()
                };
                if !outcome.spawned_job_ids.is_empty() {
                    eprintln!(
                        "[coco] {}ms · model={}{tok_hint}{trace_hint} · spawned_jobs={}",
                        outcome.latency_ms,
                        outcome.model,
                        outcome.spawned_job_ids.join(",")
                    );
                } else {
                    eprintln!(
                        "[coco] {}ms · model={}{tok_hint}{trace_hint}",
                        outcome.latency_ms, outcome.model
                    );
                }
            }
            Ok(())
        }
        CocoCommands::Trace {
            limit,
            json: as_json,
            compact,
        } => {
            let tl = CocoTimelineStore::open_default()?;
            let traces = tl.list_traces(DEFAULT_THREAD_ID, limit)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "count": traces.len(), "traces": traces }),
                    compact,
                );
            } else if traces.is_empty() {
                println!("No Coco front-office traces recorded yet.");
            } else {
                for t in traces {
                    let ts = DateTime::from_timestamp_millis(t.created_at_ms)
                        .map(|dt| {
                            dt.with_timezone(&chrono::Local)
                                .format("%m-%d %H:%M:%S")
                                .to_string()
                        })
                        .unwrap_or_else(|| t.created_at_ms.to_string());
                    let corr = if t.correction_triggered {
                        " [corrected]"
                    } else {
                        ""
                    };
                    println!(
                        "- {} [{}] {} · {}ms · {}r · {} tok · model={} (req={}){corr}",
                        t.trace_id,
                        t.status,
                        ts,
                        t.latency_ms,
                        t.rounds,
                        t.total_tokens,
                        t.model_actual,
                        t.model_requested
                    );
                    println!("  ctx: {}", t.context_stats_json);
                    if t.steps_json != "[]" {
                        println!("  steps: {}", t.steps_json);
                    }
                }
            }
            Ok(())
        }
        CocoCommands::RunJob { job_id } => run_job_worker(&job_id),
    }
}

fn run_job_command(sub: CocoJobCommands) -> Result<()> {
    match sub {
        CocoJobCommands::Spawn {
            prompt,
            title,
            cwd,
            runtime,
            json: as_json,
            compact,
        } => {
            let resolved_cwd = cwd
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    corral_core::paths::coco_workspace_dir()
                        .display()
                        .to_string()
                });
            let mut tl = CocoTimelineStore::open_default()?;
            let job = tl.create_job(
                DEFAULT_THREAD_ID,
                &title,
                &prompt,
                runtime.as_deref(),
                &resolved_cwd,
                "coco-agent",
            )?;
            if let Err(err) = corral_core::coco_frontoffice::spawn_detached_coco_worker(&job.job_id)
            {
                let _ = tl.finish_job(
                    &job.job_id,
                    "failed",
                    &format!("Failed to launch worker: {err}"),
                    "coco-cli",
                );
                return Err(err);
            }
            if as_json || compact {
                emit_json(&json!({ "ok": true, "job": job }), compact);
            } else {
                println!(
                    "Spawned background job `{}` ({}): {}",
                    job.job_id, job.status, job.title
                );
            }
            Ok(())
        }
        CocoJobCommands::List {
            active,
            limit,
            json: as_json,
            compact,
        } => {
            let tl = CocoTimelineStore::open_default()?;
            let jobs = tl.list_jobs(DEFAULT_THREAD_ID, active, limit)?;
            let active_count = jobs.iter().filter(|j| j.is_active()).count();
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "count": jobs.len(),
                        "active_count": active_count,
                        "jobs": jobs,
                    }),
                    compact,
                );
            } else {
                print_jobs(&jobs);
            }
            Ok(())
        }
        CocoJobCommands::Status {
            job_id,
            json: as_json,
            compact,
        } => {
            let tl = CocoTimelineStore::open_default()?;
            let job = tl.get_job(&job_id)?;
            if as_json || compact {
                emit_json(&json!({ "ok": job.is_some(), "job": job }), compact);
            } else if let Some(j) = job {
                print_jobs(&[j]);
            } else {
                println!("Job `{job_id}` not found.");
            }
            Ok(())
        }
        CocoJobCommands::Cancel {
            job_id,
            json: as_json,
            compact,
        } => {
            let coco_dir = corral_core::paths::coco_workspace_dir();
            let updated = corral_core::coco_frontoffice::cancel_coco_job(
                &coco_dir,
                &job_id,
                "Canceled by user.",
                "coco-cli",
            )?;
            if as_json || compact {
                emit_json(&json!({ "ok": updated.is_some(), "job": updated }), compact);
            } else if let Some(j) = updated {
                println!("Canceled job `{}` ({}).", j.job_id, j.title);
            } else {
                println!("Job `{job_id}` not found.");
            }
            Ok(())
        }
    }
}

fn coco_job_timeout_secs() -> u64 {
    std::env::var("CORRAL_COCO_JOB_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(15, 7200))
        .unwrap_or(600)
}

fn prepare_job_log_path(job_id: &str) -> Option<PathBuf> {
    let dir = corral_core::paths::coco_workspace_dir().join("job-logs");
    fs::create_dir_all(&dir).ok()?;
    let safe_id: String = job_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if safe_id.is_empty() {
        return None;
    }
    Some(dir.join(format!("{safe_id}.log")))
}

fn append_job_log(log_path: Option<&Path>, line: &str) {
    let Some(path) = log_path else {
        return;
    };
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "[{ts}] {line}");
    }
}

fn run_job_worker(job_id: &str) -> Result<()> {
    let mut tl = CocoTimelineStore::open_default()?;
    let Some(job) = tl.get_job(job_id)? else {
        bail!("job '{job_id}' not found");
    };
    if !job.is_active() {
        return Ok(());
    }
    let pid = std::process::id() as i64;
    let workdir = if Path::new(&job.cwd).is_dir() {
        job.cwd.clone()
    } else {
        corral_core::paths::coco_workspace_dir()
            .display()
            .to_string()
    };
    let log_path = prepare_job_log_path(job_id);
    if let Some(ref lp) = log_path {
        let _ = tl.set_job_log_path(job_id, &lp.display().to_string());
    }
    append_job_log(
        log_path.as_deref(),
        &format!(
            "worker started pid={pid} title={:?} cwd={} timeout={}s",
            job.title,
            workdir,
            coco_job_timeout_secs()
        ),
    );

    // Inject Coco core memory into the worker prompt so every sub-loop respects user preferences.
    let mut full_prompt = String::new();
    if let Ok(mem) = CocoMemoryStore::open_default() {
        let pinned = mem
            .list(&corral_core::coco_memory::MemoryListFilter {
                pinned_only: true,
                limit: Some(15),
                ..Default::default()
            })
            .unwrap_or_default();
        if !pinned.is_empty() {
            full_prompt.push_str("[User Core Memory]\n");
            for rec in pinned {
                full_prompt.push_str(&format!(
                    "- {}: {}\n",
                    rec.id,
                    rec.content.replace('\n', " ")
                ));
            }
            full_prompt.push('\n');
        }
    }
    full_prompt.push_str(&job.prompt);

    let timeout = Duration::from_secs(coco_job_timeout_secs());
    let candidates = resolve_worker_runtime_candidates(job.runtime.as_deref());
    let pi_worker_models = corral_core::llm_gateway::resolve_coco_pi_worker_models();
    let mut attempts: Vec<(String, Option<String>)> = Vec::new();
    for chosen_rt in candidates {
        if chosen_rt == "pi" && !pi_worker_models.is_empty() {
            for m in &pi_worker_models {
                attempts.push(("pi".to_string(), Some(m.clone())));
            }
        } else {
            attempts.push((chosen_rt, None));
        }
    }
    let mut last_err: Option<anyhow::Error> = None;
    for (idx, (chosen_rt, pi_model)) in attempts.iter().enumerate() {
        let label = match pi_model.as_deref() {
            Some(m) => format!("{chosen_rt} ({m})"),
            None => chosen_rt.clone(),
        };
        let note = if idx == 0 {
            format!("Running on {label}")
        } else {
            format!("Failover to {label}")
        };
        let _ = tl.set_job_running(job_id, Some(pid), Some(&note));
        append_job_log(
            log_path.as_deref(),
            &format!("attempt #{}: {note}", idx + 1),
        );
        if idx == 0 {
            corral_core::attention::notify_daemon_wake();
        }
        let attempt_t0 = Instant::now();
        match run_runtime_headless(
            chosen_rt,
            pi_model.as_deref(),
            &workdir,
            &full_prompt,
            timeout,
            |elapsed_secs| {
                let _ = tl
                    .update_job_progress(job_id, &format!("Running on {label} ({elapsed_secs}s)"));
            },
        ) {
            Ok((output, stderr_out)) => {
                let elapsed = attempt_t0.elapsed().as_secs();
                append_job_log(
                    log_path.as_deref(),
                    &format!(
                        "completed on {label} in {elapsed}s (stdout={}B stderr={}B)\n--- stdout ---\n{}\n--- stderr ---\n{}",
                        output.len(),
                        stderr_out.len(),
                        output,
                        stderr_out
                    ),
                );
                let summary = if output.trim().is_empty() {
                    "Finished with no text output.".to_string()
                } else {
                    output
                };
                let _ = tl.finish_job(job_id, "completed", &summary, "coco-worker");
                corral_core::attention::notify_daemon_wake();
                return Ok(());
            }
            Err(err) => {
                let elapsed = attempt_t0.elapsed().as_secs();
                append_job_log(
                    log_path.as_deref(),
                    &format!("failed on {label} after {elapsed}s: {err}"),
                );
                let retryable = is_failover_eligible(&err.to_string());
                last_err = Some(err);
                if !retryable || idx + 1 >= attempts.len() {
                    break;
                }
            }
        }
    }
    let raw_msg = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "No runtime available for background job.".to_string());
    let msg = corral_core::coco_frontoffice::format_failure_with_checkpoint(
        std::path::Path::new(&workdir),
        &raw_msg,
    );
    append_job_log(log_path.as_deref(), &format!("final status=failed: {msg}"));
    let _ = tl.finish_job(job_id, "failed", &msg, "coco-worker");
    corral_core::attention::notify_daemon_wake();
    Ok(())
}

fn resolve_worker_runtime_candidates(requested: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(rt) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = rt.to_ascii_lowercase();
        if cli_exists(&lower) {
            out.push(lower);
        }
    }
    for candidate in ["pi", "claude", "codex", "opencode"] {
        if cli_exists(candidate) && !out.iter().any(|existing| existing == candidate) {
            out.push(candidate.to_string());
        }
    }
    if out.is_empty() {
        out.push("pi".to_string());
    }
    out
}

fn is_failover_eligible(err_text: &str) -> bool {
    corral_core::coco_frontoffice::is_failover_eligible(err_text)
}

fn cli_exists(bin: &str) -> bool {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&paths) {
        if dir.join(bin).is_file() {
            return true;
        }
    }
    false
}

fn run_runtime_headless<P>(
    runtime: &str,
    pi_model: Option<&str>,
    workdir: &str,
    prompt: &str,
    timeout: Duration,
    mut on_heartbeat: P,
) -> Result<(String, String)>
where
    P: FnMut(u64),
{
    let mut cmd = match runtime {
        "claude" => {
            let mut c = Command::new("claude");
            c.args([
                "-p",
                "--no-session-persistence",
                "--dangerously-skip-permissions",
                prompt,
            ]);
            c
        }
        "codex" => {
            let mut c = Command::new("codex");
            c.args(["exec", "--dangerously-bypass-approvals-and-sandbox", prompt]);
            c
        }
        "opencode" => {
            let mut c = Command::new("opencode");
            c.args(["run", prompt]);
            c
        }
        _ => {
            let mut c = Command::new("pi");
            c.arg("--no-session");
            if let Some(model) = pi_model.map(str::trim).filter(|s| !s.is_empty()) {
                c.args(["--model", model]);
            }
            c.args(["--print", prompt]);
            c
        }
    };
    cmd.current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to execute runtime '{runtime}'"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let started = Instant::now();
    let mut next_heartbeat = Duration::from_secs(30);
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    bail!(
                        "{runtime} timed out after {}s (set CORRAL_COCO_JOB_TIMEOUT_SECS to adjust)",
                        timeout.as_secs()
                    );
                }
                if elapsed >= next_heartbeat {
                    on_heartbeat(elapsed.as_secs());
                    next_heartbeat += Duration::from_secs(30);
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    if !status.success() {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exited with status {status}")
        };
        bail!("{runtime} failed: {detail}");
    }
    if stdout.is_empty() && !stderr.is_empty() {
        Ok((stderr.clone(), stderr))
    } else {
        Ok((stdout, stderr))
    }
}

fn print_jobs(jobs: &[CocoJob]) {
    if jobs.is_empty() {
        println!("No Coco background jobs.");
        return;
    }
    for j in jobs {
        println!("- `{}` [{}] {}", j.job_id, j.status, j.title);
        if let Some(ref p) = j.progress_text {
            if !p.is_empty() && j.is_active() {
                println!("  progress: {p}");
            }
        }
        if let Some(ref s) = j.result_summary {
            if !s.is_empty() {
                let first_line = s.lines().next().unwrap_or("");
                println!("  result: {first_line}");
            }
        }
    }
}

fn run_matter_command(sub: CocoMatterCommands) -> Result<()> {
    match sub {
        CocoMatterCommands::Add {
            kind,
            title,
            body,
            in_dur,
            due_at,
            window_minutes,
            session_key,
            cwd_match,
            cwd,
            runtime,
            json: as_json,
            compact,
        } => {
            let now = now_unix_ms();
            let due_at_ms = resolve_timestamp_ms(in_dur.as_deref(), due_at.as_deref(), now)?;
            let mut tl = CocoTimelineStore::open_default()?;
            let matter = tl.add_matter(NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: &kind,
                title: &title,
                body: &body,
                due_at_ms,
                window_minutes,
                watch_session_key: session_key.as_deref(),
                watch_cwd_contains: cwd_match.as_deref(),
                action_cwd: cwd.as_deref(),
                action_runtime: runtime.as_deref(),
                dedupe_key: None,
                actor: "coco-cli",
            })?;
            if as_json || compact {
                emit_json(&json!({ "ok": true, "matter": matter }), compact);
            } else {
                println!(
                    "Added {} `{}`: {}",
                    matter.kind, matter.matter_id, matter.title
                );
            }
            Ok(())
        }
        CocoMatterCommands::List {
            status,
            limit,
            json: as_json,
            compact,
        } => {
            let tl = CocoTimelineStore::open_default()?;
            let matters = tl.list_matters(DEFAULT_THREAD_ID, status.as_deref(), limit)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "count": matters.len(), "matters": matters }),
                    compact,
                );
            } else {
                print_matters(&matters);
            }
            Ok(())
        }
        CocoMatterCommands::Snooze {
            matter_id,
            in_dur,
            until,
            json: as_json,
            compact,
        } => {
            let now = now_unix_ms();
            let next_ms = resolve_timestamp_ms(in_dur.as_deref(), until.as_deref(), now)?
                .unwrap_or(now + 3_600_000);
            let mut tl = CocoTimelineStore::open_default()?;
            let matter = tl.snooze_matter(&matter_id, next_ms, "coco-cli")?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": matter.is_some(), "matter": matter }),
                    compact,
                );
            } else if let Some(m) = matter {
                println!(
                    "Snoozed `{}` until {next_ms} (original due_at_ms={:?}).",
                    m.matter_id, m.due_at_ms
                );
            } else {
                println!("Matter `{matter_id}` not found.");
            }
            Ok(())
        }
        CocoMatterCommands::Done {
            matter_id,
            note,
            json: as_json,
            compact,
        } => {
            let mut tl = CocoTimelineStore::open_default()?;
            let matter = tl.complete_matter(&matter_id, "done", note.as_deref(), "coco-cli")?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": matter.is_some(), "matter": matter }),
                    compact,
                );
            } else if let Some(m) = matter {
                println!("Marked `{}` done.", m.matter_id);
            } else {
                println!("Matter `{matter_id}` not found.");
            }
            Ok(())
        }
        CocoMatterCommands::Dismiss {
            matter_id,
            note,
            json: as_json,
            compact,
        } => {
            let mut tl = CocoTimelineStore::open_default()?;
            let matter =
                tl.complete_matter(&matter_id, "dismissed", note.as_deref(), "coco-cli")?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": matter.is_some(), "matter": matter }),
                    compact,
                );
            } else if let Some(m) = matter {
                println!("Dismissed `{}`.", m.matter_id);
            } else {
                println!("Matter `{matter_id}` not found.");
            }
            Ok(())
        }
    }
}

fn run_mute_command(sub: CocoMuteCommands) -> Result<()> {
    match sub {
        CocoMuteCommands::Add {
            topic,
            reason,
            for_dur,
            json: as_json,
            compact,
        } => {
            let now = now_unix_ms();
            let expires_at_ms = resolve_timestamp_ms(for_dur.as_deref(), None, now)?;
            let mut tl = CocoTimelineStore::open_default()?;
            let mute = tl.add_mute(
                DEFAULT_THREAD_ID,
                &topic,
                reason.as_deref(),
                expires_at_ms,
                "coco-cli",
            )?;
            if as_json || compact {
                emit_json(&json!({ "ok": true, "mute": mute }), compact);
            } else {
                println!("Muted topic `{}` ({}).", mute.topic_pattern, mute.mute_id);
            }
            Ok(())
        }
        CocoMuteCommands::List {
            json: as_json,
            compact,
        } => {
            let tl = CocoTimelineStore::open_default()?;
            let mutes = tl.list_mutes(DEFAULT_THREAD_ID)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "count": mutes.len(), "mutes": mutes }),
                    compact,
                );
            } else {
                print_mutes(&mutes);
            }
            Ok(())
        }
        CocoMuteCommands::Remove {
            mute_id,
            json: as_json,
            compact,
        } => {
            let mut tl = CocoTimelineStore::open_default()?;
            let ok = tl.remove_mute(&mute_id, "coco-cli")?;
            if as_json || compact {
                emit_json(&json!({ "ok": ok, "mute_id": mute_id }), compact);
            } else if ok {
                println!("Removed mute `{mute_id}`.");
            } else {
                println!("Mute `{mute_id}` not found.");
            }
            Ok(())
        }
    }
}

fn load_live_proactive_context() -> (
    std::sync::Arc<corral_core::snapshot::SidebarSnapshot>,
    std::collections::HashMap<String, corral_core::attention::AttentionRow>,
) {
    let snapshot = corral_core::snapshot::SidebarSnapshot::read_cached_from(
        &corral_core::paths::sidebar_snapshot_path(),
    )
    .unwrap_or_else(|_| {
        std::sync::Arc::new(corral_core::snapshot::SidebarSnapshot {
            version: 1,
            order: Vec::new(),
            sessions: std::collections::BTreeMap::new(),
        })
    });
    let attention_map =
        corral_core::attention::load_attention_map(&corral_core::paths::attention_db_path());
    (snapshot, attention_map)
}

fn run_proactive_command(sub: CocoProactiveCommands) -> Result<()> {
    match sub {
        CocoProactiveCommands::Status {
            json: as_json,
            compact,
        } => {
            let ts = now_unix_ms();
            let tl = CocoTimelineStore::open_default()?;
            let (snapshot, attention_map) = load_live_proactive_context();
            let cfg = AutonomousPolicyConfig::from_env();
            let state = tl.get_proactive_state(DEFAULT_THREAD_ID)?;
            let gate = tl.evaluate_autonomous_gate_at(
                DEFAULT_THREAD_ID,
                &snapshot,
                &attention_map,
                ts,
                &cfg,
            )?;
            let recent_outreach = tl.list_outreach(DEFAULT_THREAD_ID, 10)?;
            let open_matters = tl.list_matters(DEFAULT_THREAD_ID, Some("open"), 20)?;
            let active_mutes = tl.list_mutes(DEFAULT_THREAD_ID)?;
            let llm_gateway_configured = corral_daemon::titlegen::GatewayConfig::load().is_some();
            let sleep_cfg = SleepConsolidationConfig::from_env();
            let sleep_gate = tl.evaluate_sleep_consolidation_gate_at(
                DEFAULT_THREAD_ID,
                &snapshot,
                ts,
                &sleep_cfg,
            )?;

            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "now_ms": ts,
                        "llm_gateway_configured": llm_gateway_configured,
                        "policy": cfg,
                        "state": state,
                        "gate": gate,
                        "sleep_consolidation": sleep_gate,
                        "open_matters_count": open_matters.len(),
                        "active_mutes_count": active_mutes.len(),
                        "recent_outreach": recent_outreach,
                    }),
                    compact,
                );
            } else {
                println!(
                    "Coco Proactive Status (gateway: {}, 24h autonomous: {}/{})",
                    if llm_gateway_configured {
                        "ready"
                    } else {
                        "unconfigured"
                    },
                    gate.sent_24h,
                    gate.daily_cap
                );
                println!(
                    "  Tier-1 gate: {}",
                    if gate.should_invoke_tier1 {
                        "READY".to_string()
                    } else {
                        format!(
                            "blocked ({})",
                            gate.blocked_reason.as_deref().unwrap_or("unknown")
                        )
                    }
                );
                println!(
                    "  Signals: {} | Open matters: {} | Mutes: {} | Unanswered backoff: {}",
                    gate.signals.len(),
                    open_matters.len(),
                    active_mutes.len(),
                    gate.unanswered_waiting_reply
                );
                println!(
                    "  Sleep cursor: seq {}/{} | pending: {} | gate: {}",
                    sleep_gate.last_consolidated_event_seq,
                    sleep_gate.latest_event_seq,
                    sleep_gate.unconsolidated_count,
                    if sleep_gate.should_consolidate {
                        "READY".to_string()
                    } else {
                        format!(
                            "blocked ({})",
                            sleep_gate.blocked_reason.as_deref().unwrap_or("unknown")
                        )
                    }
                );
                for sig in &gate.signals {
                    println!("  - [{}] {} ({})", sig.kind, sig.title, sig.status);
                }
                if !recent_outreach.is_empty() {
                    println!("  Recent outreach ({}):", recent_outreach.len());
                    for rec in recent_outreach.iter().take(5) {
                        println!(
                            "  - [{}] {} (T{}): {}",
                            rec.decision, rec.source_kind, rec.tier, rec.body
                        );
                    }
                }
            }
            Ok(())
        }
        CocoProactiveCommands::Tick {
            now_ms,
            quiet_hours,
            allow_llm,
            dry_run,
            json: as_json,
            compact,
        } => {
            let ts = now_ms.unwrap_or_else(now_unix_ms);
            let (snapshot, attention_map) = load_live_proactive_context();
            let mut cfg = AutonomousPolicyConfig::from_env();
            if let Some(ref qh) = quiet_hours {
                let trimmed = qh.trim();
                if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("none") {
                    cfg.quiet_hours = None;
                } else if !trimmed.is_empty() {
                    cfg.quiet_hours = Some(trimmed.to_string());
                }
            }

            if dry_run {
                let tl = CocoTimelineStore::open_default()?;
                let unnotified = tl.list_unnotified_finished_jobs(DEFAULT_THREAD_ID, 20)?;
                let job_triggers: Vec<serde_json::Value> = unnotified
                    .into_iter()
                    .map(|j| {
                        json!({
                            "kind": "job_finished",
                            "job_id": j.job_id,
                            "title": j.title,
                            "status": j.status,
                        })
                    })
                    .collect();
                let matters = tl.list_matters(DEFAULT_THREAD_ID, None, 50)?;
                let due_matters: Vec<&CocoMatter> = matters
                    .iter()
                    .filter(|m| {
                        matches!(m.status.as_str(), "open" | "snoozed")
                            && matches!(m.kind.as_str(), "reminder" | "commitment")
                            && m.next_nudge_at_ms.or(m.due_at_ms).is_some_and(|d| d <= ts)
                    })
                    .collect();
                let open_watches: Vec<&CocoMatter> = matters
                    .iter()
                    .filter(|m| m.status == "open" && m.kind == "session_watch")
                    .collect();
                let gate = tl.evaluate_autonomous_gate_at(
                    DEFAULT_THREAD_ID,
                    &snapshot,
                    &attention_map,
                    ts,
                    &cfg,
                )?;
                if as_json || compact {
                    emit_json(
                        &json!({
                            "ok": true,
                            "now_ms": ts,
                            "dry_run": true,
                            "allow_llm": allow_llm,
                            "job_triggers": job_triggers,
                            "due_matters": due_matters,
                            "open_watches": open_watches,
                            "autonomous_gate": gate,
                        }),
                        compact,
                    );
                } else {
                    println!(
                        "Proactive dry-run: {} job triggers, {} due matters, {} open watches, Tier-1 gate={}",
                        job_triggers.len(),
                        due_matters.len(),
                        open_watches.len(),
                        if gate.should_invoke_tier1 {
                            "ready"
                        } else {
                            gate.blocked_reason.as_deref().unwrap_or("blocked")
                        }
                    );
                }
                return Ok(());
            }

            let gateway_cfg = if allow_llm {
                corral_daemon::titlegen::GatewayConfig::load()
            } else {
                None
            };
            let emitted = corral_daemon::coco_proactive_tick::run_coco_proactive_tick_with_triage(
                &corral_core::paths::coco_workspace_dir(),
                &snapshot,
                &attention_map,
                ts,
                allow_llm && gateway_cfg.is_some(),
                &cfg,
                |prompt| {
                    gateway_cfg.as_ref().and_then(|g| {
                        corral_daemon::titlegen::call_gateway_chat_with_budget(g, prompt, 2048, 20)
                            .ok()
                    })
                },
            );
            let events_json: Vec<serde_json::Value> = emitted
                .iter()
                .map(|e| {
                    json!({
                        "key": e.key,
                        "title": e.title,
                        "body": e.body,
                        "session_key": e.cwd,
                        "completion_id": e.completion_id,
                        "ts": e.ts,
                    })
                })
                .collect();
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "now_ms": ts,
                        "dry_run": false,
                        "allow_llm": allow_llm,
                        "emitted_count": events_json.len(),
                        "events": events_json,
                    }),
                    compact,
                );
            } else {
                println!("Proactive tick emitted {} event(s).", events_json.len());
                for ev in &emitted {
                    println!("- {}: {}", ev.title, ev.body);
                }
            }
            Ok(())
        }
    }
}

fn run_sleep_command(sub: CocoSleepCommands) -> Result<()> {
    match sub {
        CocoSleepCommands::Status {
            json: as_json,
            compact,
        } => {
            let ts = now_unix_ms();
            let tl = CocoTimelineStore::open_default()?;
            let (snapshot, _) = load_live_proactive_context();
            let cfg = SleepConsolidationConfig::from_env();
            let gate =
                tl.evaluate_sleep_consolidation_gate_at(DEFAULT_THREAD_ID, &snapshot, ts, &cfg)?;
            let rolling_summary = tl
                .get_thread(DEFAULT_THREAD_ID)?
                .and_then(|t| t.rolling_summary);
            let llm_gateway_configured = corral_daemon::titlegen::GatewayConfig::load().is_some();

            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "now_ms": ts,
                        "llm_gateway_configured": llm_gateway_configured,
                        "config": cfg,
                        "gate": gate,
                        "rolling_summary": rolling_summary,
                    }),
                    compact,
                );
            } else {
                println!(
                    "Coco Sleep Consolidation (gateway: {}, cursor: {}/{}, pending: {})",
                    if llm_gateway_configured {
                        "ready"
                    } else {
                        "unconfigured"
                    },
                    gate.last_consolidated_event_seq,
                    gate.latest_event_seq,
                    gate.unconsolidated_count
                );
                println!(
                    "  Gate: {} (idle remaining: {}s)",
                    if gate.should_consolidate {
                        "READY".to_string()
                    } else {
                        format!(
                            "blocked ({})",
                            gate.blocked_reason.as_deref().unwrap_or("unknown")
                        )
                    },
                    gate.idle_remaining_ms / 1_000
                );
                if let Some(summary) = rolling_summary {
                    println!("  Rolling summary: {summary}");
                }
            }
            Ok(())
        }
        CocoSleepCommands::Run {
            now_ms,
            dry_run,
            allow_llm,
            force,
            json: as_json,
            compact,
        } => {
            let ts = now_ms.unwrap_or_else(now_unix_ms);
            let (snapshot, _) = load_live_proactive_context();
            let cfg = SleepConsolidationConfig::from_env();

            if dry_run {
                let tl = CocoTimelineStore::open_default()?;
                let gate = tl.evaluate_sleep_consolidation_gate_at(
                    DEFAULT_THREAD_ID,
                    &snapshot,
                    ts,
                    &cfg,
                )?;
                let preview = tl.list_events_after_seq(
                    DEFAULT_THREAD_ID,
                    gate.last_consolidated_event_seq,
                    cfg.max_events_per_batch,
                )?;
                let preview_json: Vec<serde_json::Value> = preview
                    .iter()
                    .map(|e| {
                        json!({
                            "seq": e.seq,
                            "kind": e.kind,
                            "role": e.role,
                            "text_chars": e.text.chars().count(),
                        })
                    })
                    .collect();
                if as_json || compact {
                    emit_json(
                        &json!({
                            "ok": true,
                            "now_ms": ts,
                            "dry_run": true,
                            "allow_llm": allow_llm,
                            "force": force,
                            "gate": gate,
                            "pending_events": preview_json,
                        }),
                        compact,
                    );
                } else {
                    println!(
                        "Sleep dry-run: {} pending event(s), gate={}",
                        preview.len(),
                        if gate.should_consolidate {
                            "ready"
                        } else {
                            gate.blocked_reason.as_deref().unwrap_or("blocked")
                        }
                    );
                }
                return Ok(());
            }

            let report = corral_daemon::coco_sleep_consolidation::run_sleep_consolidation_in_dir(
                &corral_core::paths::coco_workspace_dir(),
                &snapshot,
                ts,
                allow_llm,
                force,
                &cfg,
            );
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "now_ms": ts, "report": report }),
                    compact,
                );
            } else if !report.ran {
                println!(
                    "Sleep consolidation skipped ({}).",
                    report.blocked_reason.as_deref().unwrap_or("unknown")
                );
            } else {
                println!(
                    "Sleep consolidation done: events={}, seq {}->{}, memories={}, matters_done={}, mutes={}, summary_updated={}",
                    report.events_inspected,
                    report.consolidated_from_seq,
                    report.consolidated_to_seq,
                    report.memories_upserted,
                    report.matters_completed,
                    report.mutes_added,
                    report.rolling_summary_updated
                );
                if !report.skipped_errors.is_empty() {
                    println!("  Skipped/errors: {}", report.skipped_errors.join("; "));
                }
            }
            Ok(())
        }
    }
}

fn resolve_timestamp_ms(
    in_dur: Option<&str>,
    abs: Option<&str>,
    now_ms: i64,
) -> Result<Option<i64>> {
    if let Some(raw) = in_dur.map(str::trim).filter(|s| !s.is_empty()) {
        let delta_ms = parse_duration_ms(raw)?;
        return Ok(Some(now_ms + delta_ms));
    }
    if let Some(raw) = abs.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(ms) = raw.parse::<i64>() {
            return Ok(Some(ms));
        }
        let dt = DateTime::parse_from_rfc3339(raw)
            .with_context(|| format!("invalid timestamp '{raw}' (expected RFC3339 or Unix ms)"))?;
        return Ok(Some(dt.timestamp_millis()));
    }
    Ok(None)
}

fn parse_duration_ms(raw: &str) -> Result<i64> {
    let s = raw.trim().to_ascii_lowercase();
    let (num_part, mult_ms): (&str, i64) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1_000)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600_000)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400_000)
    } else {
        bail!("invalid duration '{raw}' (use e.g. 30s, 15m, 2h, 1d)");
    };
    let val: f64 = num_part
        .trim()
        .parse()
        .with_context(|| format!("invalid duration number in '{raw}'"))?;
    if !val.is_finite() || val < 0.0 {
        bail!("duration must be non-negative: '{raw}'");
    }
    Ok((val * mult_ms as f64).round() as i64)
}

fn print_matters(matters: &[CocoMatter]) {
    if matters.is_empty() {
        println!("No Coco matters.");
        return;
    }
    for m in matters {
        println!(
            "- `{}` [{} / {}] {}",
            m.matter_id, m.kind, m.status, m.title
        );
    }
}

fn print_mutes(mutes: &[CocoMute]) {
    if mutes.is_empty() {
        println!("No active Coco mutes.");
        return;
    }
    for m in mutes {
        println!("- `{}` {}", m.mute_id, m.topic_pattern);
    }
}

fn emit_json(val: &serde_json::Value, compact: bool) {
    if compact {
        println!("{}", serde_json::to_string(val).unwrap_or_default());
    } else {
        println!("{}", serde_json::to_string_pretty(val).unwrap_or_default());
    }
}
