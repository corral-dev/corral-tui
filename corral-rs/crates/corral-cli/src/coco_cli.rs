//! CLI commands for Coco's canonical timeline, loop rotation, and full-autonomy
//! concurrent background sub-loop jobs (`corral coco ...`).

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use chrono::DateTime;
use clap::Subcommand;
use corral_core::coco_memory::CocoMemoryStore;
use corral_core::coco_timeline::{
    now_unix_ms, CocoJob, CocoMatter, CocoMute, CocoTimelineStore, NewCocoMatter, DEFAULT_THREAD_ID,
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
    /// Run a single deterministic proactive evaluation pass
    Tick {
        #[arg(long)]
        now_ms: Option<i64>,
        #[arg(long)]
        quiet_hours: Option<String>,
        #[arg(long)]
        dry_run: bool,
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
            if let Err(err) = spawn_detached_worker(&job.job_id) {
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
            let mut tl = CocoTimelineStore::open_default()?;
            let existing = tl.get_job(&job_id)?;
            if let Some(ref j) = existing {
                if j.is_active() {
                    if let Some(pid) = j.worker_pid {
                        terminate_pid(pid);
                    }
                }
            }
            let updated = tl.finish_job(&job_id, "canceled", "Canceled by user.", "coco-cli")?;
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

pub fn spawn_detached_worker(job_id: &str) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let mut cmd = Command::new(exe);
    cmd.args(["coco", "run-job", job_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let _child = cmd
        .spawn()
        .context("failed to spawn detached coco worker")?;
    Ok(())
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

    let candidates = resolve_worker_runtime_candidates(job.runtime.as_deref());
    let mut last_err: Option<anyhow::Error> = None;
    for (idx, chosen_rt) in candidates.iter().enumerate() {
        let note = if idx == 0 {
            format!("Running on {chosen_rt}")
        } else {
            format!("Failover to {chosen_rt}")
        };
        let _ = tl.set_job_running(job_id, Some(pid), Some(&note));
        if idx == 0 {
            corral_core::attention::notify_daemon_wake();
        }
        match run_runtime_headless(chosen_rt, &workdir, &full_prompt) {
            Ok(output) => {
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
                let retryable = is_failover_eligible(&err.to_string());
                last_err = Some(err);
                if !retryable || idx + 1 >= candidates.len() {
                    break;
                }
            }
        }
    }
    let msg = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "No runtime available for background job.".to_string());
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
    let lower = err_text.to_ascii_lowercase();
    [
        "usage limit",
        "quota",
        "rate limit",
        "too many requests",
        "429",
        "overloaded",
        "capacity",
        "credit balance",
        "exhausted",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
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

fn run_runtime_headless(runtime: &str, workdir: &str, prompt: &str) -> Result<String> {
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
            c.args(["--no-session", "--print", prompt]);
            c
        }
    };
    cmd.current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd
        .output()
        .with_context(|| format!("failed to execute runtime '{runtime}'"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exited with status {}", output.status)
        };
        bail!("{runtime} failed: {detail}");
    }
    if stdout.is_empty() && !stderr.is_empty() {
        Ok(stderr)
    } else {
        Ok(stdout)
    }
}

#[cfg(unix)]
fn terminate_pid(pid: i64) {
    if pid > 0 {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
}

#[cfg(not(unix))]
fn terminate_pid(_pid: i64) {}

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

fn run_proactive_command(sub: CocoProactiveCommands) -> Result<()> {
    match sub {
        CocoProactiveCommands::Tick {
            now_ms,
            quiet_hours,
            dry_run,
            json: as_json,
            compact,
        } => {
            let ts = now_ms.unwrap_or_else(now_unix_ms);
            let mut tl = CocoTimelineStore::open_default()?;
            let mut emitted_jobs = Vec::new();
            let unnotified = tl.list_unnotified_finished_jobs(DEFAULT_THREAD_ID, 20)?;
            for j in unnotified {
                emitted_jobs.push(json!({
                    "kind": "job_finished",
                    "job_id": j.job_id,
                    "title": j.title,
                    "status": j.status,
                }));
                if !dry_run {
                    let _ = tl.mark_job_notified(&j.job_id, ts);
                }
            }
            let candidates = if dry_run {
                Vec::new()
            } else {
                let cands = tl.evaluate_due_matters_at(
                    DEFAULT_THREAD_ID,
                    ts,
                    quiet_hours.as_deref(),
                    "coco-cli",
                )?;
                for c in &cands {
                    let _ = tl.record_outreach_and_event(DEFAULT_THREAD_ID, c, ts, "coco-cli");
                }
                cands
            };
            if as_json || compact {
                emit_json(
                    &json!({
                        "ok": true,
                        "now_ms": ts,
                        "dry_run": dry_run,
                        "job_triggers": emitted_jobs,
                        "candidates": candidates,
                    }),
                    compact,
                );
            } else {
                println!(
                    "Proactive tick: {} job triggers, {} matter candidates.",
                    emitted_jobs.len(),
                    candidates.len()
                );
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
