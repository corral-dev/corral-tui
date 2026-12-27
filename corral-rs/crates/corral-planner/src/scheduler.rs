use crate::schema::{EdgeKind, NodeKind, PlanGraph, PlanNode};
use crate::store::{NodeRunPatch, NodeStatus, PlanSessionPatch, PlanStore, RunStatus};
use crate::worktree::{self, MergeOutcome, WorktreeHandle};
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub dry_run: bool,
    pub corral_bin: Option<String>,
    pub max_parallel: usize,
    pub use_worktree: bool,
    pub default_runtime: Option<String>,
    pub node_timeout_secs: u64,
    pub inject_recall_pitfalls: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            corral_bin: None,
            max_parallel: 2,
            use_worktree: true,
            default_runtime: None,
            node_timeout_secs: 1800,
            inject_recall_pitfalls: true,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RunOutcome {
    pub plan_id: String,
    pub status: RunStatus,
    pub passed_nodes: Vec<String>,
    pub blocked_nodes: Vec<String>,
    pub waiting_gate_nodes: Vec<String>,
}

struct PlanRunGuard<'a> {
    store: &'a PlanStore,
    plan_id: &'a str,
    released: bool,
}

impl<'a> PlanRunGuard<'a> {
    fn release(&mut self, status: RunStatus) -> Result<()> {
        if !self.released {
            self.released = true;
            self.store.release_plan_run(self.plan_id, status)?;
        }
        Ok(())
    }
}

impl Drop for PlanRunGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self
                .store
                .release_plan_run(self.plan_id, RunStatus::Blocked);
        }
    }
}

/// Mechanical DAG scheduler:
/// - Acquires a single-flight PID-backed lock per `plan_id`
/// - Reloads live `plan.json` on every scheduling pass so pending edits apply immediately
/// - Enforces strict per-`session_slot` mutual exclusion while running distinct slots in parallel
/// - Reuses sessions via `corral run submit` on shared slots (and `"initiator"`) or creates fresh
///   sessions via `corral run create` resolved through `corral_core::model_profiles`
/// - Manages slot-scoped `git worktree` lifecycles with three-tier conflict fusion
/// - Enforces deterministic `acceptance.commands` and E2E case gates, bounded `on_fail` retries,
///   and pushes concise per-node receipts to `initiator_session_ref`
pub fn run_plan_sync(store: &PlanStore, plan_id: &str, opts: &RunOptions) -> Result<RunOutcome> {
    if !store.try_claim_plan_run(plan_id, std::process::id())? {
        bail!("plan '{}' is already running", plan_id);
    }
    let mut guard = PlanRunGuard {
        store,
        plan_id,
        released: false,
    };

    let summary = store.get_summary(plan_id)?;
    let plan_dir = PathBuf::from(&summary.plan_dir);
    let worktrees_root = plan_dir.join("worktrees");
    let root_dir = store.root_dir().to_path_buf();
    let git_lock = Mutex::new(());

    loop {
        let current_summary = store.get_summary(plan_id)?;
        if current_summary.status == RunStatus::Aborted {
            guard.release(RunStatus::Aborted)?;
            return build_outcome(store, plan_id, RunStatus::Aborted);
        }

        // Reload live plan.json every pass
        let graph = store.load_graph(plan_id)?;
        let node_runs = store.load_node_runs(plan_id)?;

        let runnable: Vec<PlanNode> = graph
            .nodes
            .iter()
            .filter(|node| {
                let status = node_runs
                    .get(&node.id)
                    .map(|r| r.status.clone())
                    .unwrap_or(NodeStatus::Pending);
                if status != NodeStatus::Pending {
                    return false;
                }
                let upstream = graph.upstream_dependencies(&node.id);
                upstream.iter().all(|dep| {
                    node_runs
                        .get(dep)
                        .map(|r| r.status == NodeStatus::Passed)
                        .unwrap_or(false)
                })
            })
            .cloned()
            .collect();

        if runnable.is_empty() {
            let final_status = classify_terminal_status(&graph, &node_runs);
            if final_status == RunStatus::Completed && !opts.dry_run {
                cleanup_completed_slot_worktrees(store, &graph, &git_lock);
            }
            guard.release(final_status.clone())?;
            if final_status == RunStatus::Completed && !opts.dry_run {
                if let Ok(done_summary) = store.get_summary(plan_id) {
                    let body = if done_summary.e2e_total > 0 {
                        format!(
                            "Plan completed ({}/{} nodes, {}/{} E2E)",
                            done_summary.passed_nodes,
                            done_summary.node_count,
                            done_summary.e2e_passed,
                            done_summary.e2e_total
                        )
                    } else {
                        format!(
                            "Plan completed ({}/{} nodes)",
                            done_summary.passed_nodes, done_summary.node_count
                        )
                    };
                    let dedupe = format!(
                        "planner:{plan_id}:completed:{}",
                        Utc::now().timestamp_millis()
                    );
                    let _ = store.record_notification_event(
                        plan_id,
                        "completed",
                        &format!("Plan: {}", graph.title),
                        &body,
                        graph.initiator_session_ref.as_deref(),
                        &dedupe,
                    );
                }
            }
            return build_outcome(store, plan_id, final_status);
        }

        // Enforce strict per-slot mutual exclusion: at most one node per slot in a wave.
        let mut wave: Vec<PlanNode> = Vec::new();
        let mut used_slots: HashSet<String> = HashSet::new();
        for node in &runnable {
            if let Some(slot) = node.effective_slot() {
                if !used_slots.insert(slot.to_string()) {
                    continue;
                }
            }
            wave.push(node.clone());
        }

        let parallel_agents = wave.iter().filter(|n| n.kind == NodeKind::Agent).count();
        let repo_is_git = opts.use_worktree && worktree::is_git_repo(Path::new(&graph.repo_path));
        let wave_has_parallel_agents = repo_is_git && parallel_agents >= 2;

        let chunk_size = opts.max_parallel.max(1);
        for chunk in wave.chunks(chunk_size) {
            let latest_summary = store.get_summary(plan_id)?;
            if latest_summary.status == RunStatus::Aborted {
                guard.release(RunStatus::Aborted)?;
                return build_outcome(store, plan_id, RunStatus::Aborted);
            }

            let results: Vec<Result<()>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|node| {
                        let graph = &graph;
                        let node_runs = &node_runs;
                        let worktrees_root = &worktrees_root;
                        let root_dir = &root_dir;
                        let git_lock = &git_lock;
                        scope.spawn(move || {
                            let worker_store = PlanStore::open(root_dir.clone())?;
                            match node.kind {
                                NodeKind::Gate => {
                                    worker_store.upsert_node_run(
                                        plan_id,
                                        &node.id,
                                        NodeStatus::Blocked,
                                        NodeRunPatch {
                                            last_error: Some("Waiting for human gate approval"),
                                            ..Default::default()
                                        },
                                    )?;
                                    if !opts.dry_run {
                                        let dedupe = format!(
                                            "planner:{plan_id}:gate:{}:{}",
                                            node.id,
                                            Utc::now().timestamp_millis()
                                        );
                                        let _ = worker_store.record_notification_event(
                                            plan_id,
                                            "waiting",
                                            &format!("Plan: {}", graph.title),
                                            &format!(
                                                "Gate '{}' ({}) awaiting human approval",
                                                node.title, node.id
                                            ),
                                            graph.initiator_session_ref.as_deref(),
                                            &dedupe,
                                        );
                                    }
                                    notify_initiator_for_review(&worker_store, graph, node, opts);
                                    Ok(())
                                }
                                NodeKind::Shell => {
                                    execute_shell_node(&worker_store, graph, node, opts)
                                }
                                NodeKind::Agent => {
                                    let node_needs_worktree = wave_has_parallel_agents
                                        || (repo_is_git
                                            && node.effective_slot() != Some("initiator")
                                            && graph.has_downstream_parallel_agents(&node.id));
                                    execute_agent_node(
                                        &worker_store,
                                        graph,
                                        node,
                                        node_runs,
                                        worktrees_root,
                                        node_needs_worktree,
                                        git_lock,
                                        opts,
                                    )
                                }
                            }
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(anyhow!("planner worker thread panicked")))
                    })
                    .collect()
            });

            for res in results {
                res?;
            }
        }
    }
}

fn execute_shell_node(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    opts: &RunOptions,
) -> Result<()> {
    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::CiGate,
        NodeRunPatch::default(),
    )?;

    if opts.dry_run {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Passed,
            NodeRunPatch::default(),
        )?;
        return Ok(());
    }

    let commands = if !node.acceptance.commands.is_empty() {
        node.acceptance.commands.clone()
    } else if !node.goal.trim().is_empty() {
        vec![node.goal.clone()]
    } else {
        Vec::new()
    };

    match run_commands(&commands, Path::new(&graph.repo_path)) {
        Ok(()) => {
            store.upsert_node_run(
                &graph.plan_id,
                &node.id,
                NodeStatus::Passed,
                NodeRunPatch::default(),
            )?;
            notify_initiator(
                graph,
                opts,
                &format!(
                    "[Corral Planner] Passed shell gate '{}' ({}).",
                    node.title, node.id
                ),
            );
        }
        Err(err) => {
            handle_node_failure(store, graph, node, &err.to_string(), opts)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_agent_node(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    node_runs: &HashMap<String, crate::store::NodeRunRecord>,
    worktrees_root: &Path,
    wave_needs_worktree: bool,
    git_lock: &Mutex<()>,
    opts: &RunOptions,
) -> Result<()> {
    let slot_opt = node.effective_slot().map(str::to_string);
    let slot_has_more_pending = slot_opt.as_deref().is_some_and(|slot| {
        graph.nodes.iter().any(|other| {
            other.id != node.id
                && other.effective_slot() == Some(slot)
                && node_runs
                    .get(&other.id)
                    .map(|r| r.status == NodeStatus::Pending)
                    .unwrap_or(true)
        })
    });
    let another_slot_depends_on_me = graph.edges.iter().any(|e| {
        e.kind == EdgeKind::DependsOn
            && e.from == node.id
            && graph
                .nodes
                .iter()
                .find(|n| n.id == e.to)
                .is_some_and(|down| down.effective_slot() != slot_opt.as_deref())
    });

    // Resolve or allocate slot-scoped (or node-scoped) worktree.
    let existing_slot = if let Some(slot) = slot_opt.as_deref() {
        store.get_plan_session(&graph.plan_id, slot)?
    } else {
        None
    };

    let wt: Option<WorktreeHandle> = if opts.dry_run {
        None
    } else if let Some(rec) = &existing_slot {
        match (&rec.worktree_path, &rec.worktree_branch) {
            (Some(wt_p), Some(wt_b)) if Path::new(wt_p).exists() => {
                let handle = WorktreeHandle {
                    repo_path: PathBuf::from(&graph.repo_path),
                    worktree_path: PathBuf::from(wt_p),
                    branch: wt_b.clone(),
                };
                // Keep reused slot worktree synced with commits merged into main by sibling slots.
                let sync_res = {
                    let _guard = git_lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    worktree::sync_from_main(&handle)
                };
                match sync_res {
                    Ok(MergeOutcome::Merged) => Some(handle),
                    Ok(MergeOutcome::Conflict {
                        conflicted_files,
                        stderr,
                    }) => {
                        let files_str = if conflicted_files.is_empty() {
                            "(unknown)".to_string()
                        } else {
                            conflicted_files.join(", ")
                        };
                        let msg = format!(
                            "failed to sync main into reused slot worktree '{}' (branch='{}', files: {}): {}",
                            handle.worktree_path.display(),
                            handle.branch,
                            files_str,
                            stderr
                        );
                        handle_node_failure(store, graph, node, &msg, opts)?;
                        return Ok(());
                    }
                    Err(err) => {
                        handle_node_failure(
                            store,
                            graph,
                            node,
                            &format!("failed to sync slot worktree from main: {err}"),
                            opts,
                        )?;
                        return Ok(());
                    }
                }
            }
            _ if wave_needs_worktree => {
                let key = format!("slot-{}", rec.slot_id);
                let handle = {
                    let _guard = git_lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    worktree::create_worktree_for_key(
                        Path::new(&graph.repo_path),
                        worktrees_root,
                        &graph.plan_id,
                        &key,
                    )?
                };
                store.upsert_plan_session(
                    &graph.plan_id,
                    &rec.slot_id,
                    PlanSessionPatch {
                        worktree_path: Some(Some(&handle.worktree_path.to_string_lossy())),
                        worktree_branch: Some(Some(&handle.branch)),
                        ..Default::default()
                    },
                )?;
                Some(handle)
            }
            _ => None,
        }
    } else if wave_needs_worktree {
        let key = if let Some(slot) = slot_opt.as_deref() {
            format!("slot-{slot}")
        } else {
            node.id.clone()
        };
        let handle = {
            let _guard = git_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            worktree::create_worktree_for_key(
                Path::new(&graph.repo_path),
                worktrees_root,
                &graph.plan_id,
                &key,
            )?
        };
        if let Some(slot) = slot_opt.as_deref() {
            store.upsert_plan_session(
                &graph.plan_id,
                slot,
                PlanSessionPatch {
                    worktree_path: Some(Some(&handle.worktree_path.to_string_lossy())),
                    worktree_branch: Some(Some(&handle.branch)),
                    ..Default::default()
                },
            )?;
        }
        Some(handle)
    } else {
        None
    };

    let exec_cwd = wt
        .as_ref()
        .map(|h| h.worktree_path.clone())
        .unwrap_or_else(|| PathBuf::from(&graph.repo_path));
    let abs_cwd = std::fs::canonicalize(&exec_cwd).unwrap_or_else(|_| exec_cwd.clone());
    let wt_path_str = wt
        .as_ref()
        .map(|h| h.worktree_path.to_string_lossy().to_string());

    if let Some(slot) = slot_opt.as_deref() {
        store.upsert_plan_session(
            &graph.plan_id,
            slot,
            PlanSessionPatch {
                busy_node_id: Some(Some(&node.id)),
                ..Default::default()
            },
        )?;
    }

    let clear_busy = |s: &PlanStore| {
        if let Some(slot) = slot_opt.as_deref() {
            let _ = s.upsert_plan_session(
                &graph.plan_id,
                slot,
                PlanSessionPatch {
                    busy_node_id: Some(None),
                    ..Default::default()
                },
            );
        }
    };

    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Running,
        NodeRunPatch {
            worktree_path: wt_path_str.as_deref(),
            ..Default::default()
        },
    )?;

    if opts.dry_run {
        clear_busy(store);
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Passed,
            NodeRunPatch::default(),
        )?;
        return Ok(());
    }

    // Keep slot-scoped worktrees alive while the plan may still route follow-up
    // nodes, review_gate iterations, or on_fail/gate-reject feedback back into the
    // slot's live session cwd.
    let slot_may_receive_followup = slot_opt.is_some()
        && (slot_has_more_pending
            || node.review_gate
            || graph.edges.iter().any(|e| {
                e.kind == EdgeKind::OnFail
                    && (e.to == node.id
                        || graph
                            .nodes
                            .iter()
                            .find(|n| n.id == e.to)
                            .is_some_and(|t| t.effective_slot() == slot_opt.as_deref()))
            }));
    let keep_slot_worktree = slot_has_more_pending || slot_may_receive_followup;

    let cleanup_wt = |handle: &Option<WorktreeHandle>, preserve_for_slot: bool| {
        if preserve_for_slot {
            return;
        }
        if let Some(h) = handle {
            let _guard = git_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = worktree::remove_worktree(&h.repo_path, &h.worktree_path, &h.branch);
            if let Some(slot) = slot_opt.as_deref() {
                let _ = store.clear_slot_worktree(&graph.plan_id, slot);
            }
        }
    };

    let previous_error = node_runs
        .get(&node.id)
        .and_then(|r| r.last_error.as_deref());
    let prompt = build_node_prompt(
        store,
        graph,
        node,
        previous_error,
        opts.inject_recall_pitfalls,
    )?;
    let corral_bin = resolve_corral_bin(opts);
    let task_ref = format!("{}:{}", graph.plan_id, node.id);

    // Determine whether to reuse an existing session or launch a fresh one.
    let reuse_session_ref: Option<String> = if node.reset_session {
        None
    } else {
        match slot_opt.as_deref() {
            Some("initiator") => graph.initiator_session_ref.clone(),
            Some(slot) => store
                .get_plan_session(&graph.plan_id, slot)?
                .and_then(|r| r.session_ref),
            None => None,
        }
    };

    let previous_retry_count = node_runs.get(&node.id).map(|r| r.retry_count).unwrap_or(0);
    let (launch_output, resolved_rt, resolved_model, resolved_profile_id) = if let Some(ref sref) =
        reuse_session_ref
    {
        let out = invoke_run_submit(&corral_bin, sref, &prompt, &task_ref)?;
        (out, None, None, None)
    } else {
        let profiles = corral_core::model_profiles::load_effective_profiles(None, None, false)
            .unwrap_or_default();
        let mut target = corral_core::model_profiles::resolve_target(
            node.target.as_ref().and_then(|t| t.runtime.as_deref()),
            node.target.as_ref().and_then(|t| t.model.as_deref()),
            node.target.as_ref().and_then(|t| t.effort.as_deref()),
            node.target
                .as_ref()
                .and_then(|t| t.capability_hint.as_deref()),
            opts.default_runtime.as_deref(),
            &profiles,
        );
        // Auto-escalate along Pareto `(model × effort)` chain when retrying in a fresh session.
        if previous_retry_count > 0 || previous_error.is_some() {
            if let Some(ref pid) = target.profile_id {
                if let Some(esc) = corral_core::model_profiles::escalated_profile(pid, &profiles) {
                    target.profile_id = Some(esc.profile.id.clone());
                    target.runtime = esc.profile.runtime.clone();
                    target.model = esc.profile.model.clone();
                    target.effort = esc.profile.effort.clone();
                }
            }
        }
        let mut cmd = Command::new(&corral_bin);
        cmd.args(["run", "create", "--runtime", &target.runtime, "--cwd"])
            .arg(&abs_cwd);
        if target.runtime != "opencode" {
            if let Some(ref model) = target.model {
                cmd.args(["--model", model]);
            }
        }
        if let Some(ref effort) = target.effort {
            if !effort.trim().is_empty() {
                cmd.args(["--effort", effort]);
            }
        }
        cmd.args([
            "--prompt",
            &prompt,
            "--task-ref",
            &task_ref,
            "--from-agent",
            "none",
            "--no-reply-footer",
            "--json",
            "--compact",
        ]);
        (
            cmd.output()?,
            Some(target.runtime),
            target.model,
            target.profile_id,
        )
    };
    let launch_stdout = String::from_utf8_lossy(&launch_output.stdout);
    let launch_stderr = String::from_utf8_lossy(&launch_output.stderr);
    let launch_json: Option<serde_json::Value> = serde_json::from_str(launch_stdout.trim()).ok();
    if !launch_output.status.success()
        || launch_json
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            != Some(true)
    {
        cleanup_wt(&wt, keep_slot_worktree);
        clear_busy(store);
        let detail = launch_json
            .as_ref()
            .and_then(|v| v.get("error"))
            .map(|v| v.to_string())
            .filter(|s| s != "null")
            .unwrap_or_else(|| {
                if !launch_stderr.trim().is_empty() {
                    launch_stderr.trim().to_string()
                } else {
                    launch_stdout.trim().to_string()
                }
            });
        let action = if reuse_session_ref.is_some() {
            "submit"
        } else {
            "create"
        };
        handle_node_failure(
            store,
            graph,
            node,
            &format!("agent run {action} failed: {detail}"),
            opts,
        )?;
        return Ok(());
    }

    let launch_val = launch_json.unwrap();
    let run_id = launch_val
        .pointer("/data/run/run_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(run_id) = run_id else {
        cleanup_wt(&wt, keep_slot_worktree);
        clear_busy(store);
        handle_node_failure(
            store,
            graph,
            node,
            "agent run launch returned no run_id",
            opts,
        )?;
        return Ok(());
    };

    let initial_session_ref = launch_val
        .pointer("/data/run/session_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            launch_val
                .pointer("/data/session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
        .or_else(|| reuse_session_ref.clone());

    if let (Some(slot), Some(sref)) = (slot_opt.as_deref(), initial_session_ref.as_ref()) {
        store.upsert_plan_session(
            &graph.plan_id,
            slot,
            PlanSessionPatch {
                session_ref: Some(Some(sref)),
                runtime: resolved_rt.as_deref().map(Some),
                model: resolved_model.as_deref().map(Some),
                ..Default::default()
            },
        )?;
    }

    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Running,
        NodeRunPatch {
            session_ref: initial_session_ref.as_deref(),
            run_id: Some(Some(&run_id)),
            worktree_path: wt_path_str.as_deref(),
            ..Default::default()
        },
    )?;

    let settled_run = match wait_for_run(
        store,
        &graph.plan_id,
        &corral_bin,
        &run_id,
        opts.node_timeout_secs,
    ) {
        Ok(Some(obj)) => obj,
        Ok(None) => {
            cleanup_wt(&wt, keep_slot_worktree);
            clear_busy(store);
            return Ok(());
        }
        Err(err) => {
            cleanup_wt(&wt, keep_slot_worktree);
            clear_busy(store);
            handle_node_failure(store, graph, node, &err.to_string(), opts)?;
            return Ok(());
        }
    };

    let final_session_ref = settled_run
        .get("session_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(initial_session_ref.as_deref());
    if let (Some(slot), Some(sref)) = (slot_opt.as_deref(), final_session_ref) {
        store.upsert_plan_session(
            &graph.plan_id,
            slot,
            PlanSessionPatch {
                session_ref: Some(Some(sref)),
                ..Default::default()
            },
        )?;
    }
    if let Some(sref) = final_session_ref {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Running,
            NodeRunPatch {
                session_ref: Some(sref),
                run_id: Some(Some(&run_id)),
                worktree_path: wt_path_str.as_deref(),
                ..Default::default()
            },
        )?;
    }

    let execution = settled_run
        .get("execution")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    if execution != "completed" {
        let err_detail = settled_run
            .get("error")
            .filter(|v| !v.is_null())
            .map(|v| v.to_string())
            .unwrap_or_else(|| format!("execution={execution}"));
        cleanup_wt(&wt, keep_slot_worktree);
        clear_busy(store);
        handle_node_failure(
            store,
            graph,
            node,
            &format!("agent run '{run_id}' did not complete: {err_detail}"),
            opts,
        )?;
        return Ok(());
    }

    // Run deterministic acceptance commands before marking passed.
    if !node.acceptance.commands.is_empty() {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::CiGate,
            NodeRunPatch {
                session_ref: final_session_ref,
                run_id: Some(Some(&run_id)),
                worktree_path: wt_path_str.as_deref(),
                ..Default::default()
            },
        )?;
        if let Err(err) = run_commands(&node.acceptance.commands, &exec_cwd) {
            cleanup_wt(&wt, keep_slot_worktree);
            clear_busy(store);
            handle_node_failure(store, graph, node, &err.to_string(), opts)?;
            return Ok(());
        }
    }

    // Check bound E2E cases if any.
    if !node.acceptance.case_ids.is_empty() {
        let cases = store.load_e2e_cases(&graph.plan_id)?;
        let mut failing_ids: Vec<String> = Vec::new();
        let mut detail_lines: Vec<String> = Vec::new();
        let mut preferred_targets: Vec<String> = Vec::new();

        for cid in &node.acceptance.case_ids {
            match cases.iter().find(|c| &c.id == cid) {
                Some(case) if case.passes => {}
                Some(case) => {
                    failing_ids.push(case.id.clone());
                    let owner = case.node_id.trim();
                    if !owner.is_empty()
                        && owner != node.id
                        && !preferred_targets.iter().any(|t| t == owner)
                    {
                        preferred_targets.push(owner.to_string());
                    }
                    let ev = case
                        .last_evidence
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("(no failure evidence recorded)");
                    detail_lines.push(format!(
                        "- {} [owner={}]: {} | evidence: {}",
                        case.id,
                        if owner.is_empty() {
                            "unassigned"
                        } else {
                            owner
                        },
                        truncate(&case.description, 160),
                        truncate(ev, 320)
                    ));
                }
                None => {
                    failing_ids.push(cid.clone());
                    detail_lines.push(format!("- {cid}: case missing from e2e_cases.json"));
                }
            }
        }

        if !failing_ids.is_empty() {
            if let Some(ref pid) = resolved_profile_id {
                let _ = store.record_profile_outcome(pid, &node.role, false);
            }
            let mut reason = format!(
                "unpassed E2E acceptance cases ({}):\n{}",
                failing_ids.join(", "),
                detail_lines.join("\n")
            );
            if let Some(ver_notes) = store
                .read_node_artifact(&graph.plan_id, &node.id, "deliverable.md")
                .or_else(|| store.read_node_artifact(&graph.plan_id, &node.id, "audit.md"))
            {
                reason.push_str(&format!(
                    "\n\nVerifier report ({}):\n{}",
                    node.id,
                    truncate(&ver_notes, 800)
                ));
            }
            cleanup_wt(&wt, keep_slot_worktree);
            clear_busy(store);
            handle_node_failure_with_targets(
                store,
                graph,
                node,
                &reason,
                &preferred_targets,
                opts,
            )?;
            return Ok(());
        }
    }

    // Three-tier git merge & conflict fusion (slot-scoped).
    let should_merge_now = !slot_has_more_pending || another_slot_depends_on_me;
    if let Some(handle) = &wt {
        if should_merge_now {
            let merge_res = {
                let _guard = git_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                worktree::try_merge_into_main(handle)
            };
            match merge_res {
                Ok(MergeOutcome::Merged) => {
                    if !keep_slot_worktree {
                        let _guard = git_lock
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let _ = worktree::remove_worktree(
                            &handle.repo_path,
                            &handle.worktree_path,
                            &handle.branch,
                        );
                        if let Some(slot) = slot_opt.as_deref() {
                            let _ = store.clear_slot_worktree(&graph.plan_id, slot);
                        }
                    }
                }
                Ok(MergeOutcome::Conflict {
                    conflicted_files,
                    stderr,
                }) => {
                    let fused = attempt_initiator_conflict_fusion(
                        store,
                        graph,
                        node,
                        handle,
                        &conflicted_files,
                        &stderr,
                        &corral_bin,
                        git_lock,
                        opts,
                    )?;
                    if fused {
                        if !keep_slot_worktree {
                            let _guard = git_lock
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            let _ = worktree::remove_worktree(
                                &handle.repo_path,
                                &handle.worktree_path,
                                &handle.branch,
                            );
                            if let Some(slot) = slot_opt.as_deref() {
                                let _ = store.clear_slot_worktree(&graph.plan_id, slot);
                            }
                        }
                    } else {
                        // Never delete branch/worktree on unresolved conflict.
                        clear_busy(store);
                        let files_str = if conflicted_files.is_empty() {
                            "(unknown)".to_string()
                        } else {
                            conflicted_files.join(", ")
                        };
                        let msg = format!(
                            "git merge conflict preserved (branch='{}', worktree='{}', files: {}): {}",
                            handle.branch,
                            handle.worktree_path.display(),
                            files_str,
                            stderr
                        );
                        let _ =
                            store.write_node_artifact(&graph.plan_id, &node.id, "audit.md", &msg);
                        store.upsert_node_run(
                            &graph.plan_id,
                            &node.id,
                            NodeStatus::Blocked,
                            NodeRunPatch {
                                session_ref: final_session_ref,
                                run_id: Some(Some(&run_id)),
                                worktree_path: wt_path_str.as_deref(),
                                last_error: Some(&msg),
                                ..Default::default()
                            },
                        )?;
                        let dedupe = format!(
                            "planner:{}:conflict:{}:{}",
                            graph.plan_id,
                            node.id,
                            Utc::now().timestamp_millis()
                        );
                        let _ = store.record_notification_event(
                            &graph.plan_id,
                            "aborted",
                            &format!("Plan: {}", graph.title),
                            &format!(
                                "Merge conflict on '{}' preserved at branch '{}': {}",
                                node.title,
                                handle.branch,
                                truncate(&files_str, 160)
                            ),
                            graph.initiator_session_ref.as_deref(),
                            &dedupe,
                        );
                        notify_initiator(
                            graph,
                            opts,
                            &format!(
                                "[Corral Planner] Merge conflict on '{}' ({}) preserved at branch '{}': {}",
                                node.title,
                                node.id,
                                handle.branch,
                                truncate(&files_str, 180)
                            ),
                        );
                        return Ok(());
                    }
                }
                Err(err) => {
                    // Preserve worktree on unexpected merge error as well.
                    clear_busy(store);
                    let msg = format!(
                        "merge failed (worktree preserved at '{}', branch='{}'): {}",
                        handle.worktree_path.display(),
                        handle.branch,
                        err
                    );
                    let _ = store.write_node_artifact(&graph.plan_id, &node.id, "audit.md", &msg);
                    store.upsert_node_run(
                        &graph.plan_id,
                        &node.id,
                        NodeStatus::Blocked,
                        NodeRunPatch {
                            session_ref: final_session_ref,
                            run_id: Some(Some(&run_id)),
                            worktree_path: wt_path_str.as_deref(),
                            last_error: Some(&msg),
                            ..Default::default()
                        },
                    )?;
                    return Ok(());
                }
            }
        }
    }

    clear_busy(store);
    let next_wt_path = if keep_slot_worktree {
        wt_path_str.as_deref()
    } else {
        None
    };

    if node.review_gate {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::AwaitingReview,
            NodeRunPatch {
                session_ref: final_session_ref,
                run_id: Some(Some(&run_id)),
                worktree_path: next_wt_path,
                last_error: Some("Awaiting human review"),
                ..Default::default()
            },
        )?;
        let dedupe = format!(
            "planner:{}:review:{}:{}",
            graph.plan_id,
            node.id,
            Utc::now().timestamp_millis()
        );
        let _ = store.record_notification_event(
            &graph.plan_id,
            "waiting",
            &format!("Plan: {}", graph.title),
            &format!(
                "Review checkpoint '{}' ({}) ready for your approval",
                node.title, node.id
            ),
            graph.initiator_session_ref.as_deref(),
            &dedupe,
        );
        notify_initiator_for_review(store, graph, node, opts);
        return Ok(());
    }

    if let Some(ref pid) = resolved_profile_id {
        let _ = store.record_profile_outcome(pid, &node.role, true);
    }

    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Passed,
        NodeRunPatch {
            session_ref: final_session_ref,
            run_id: Some(Some(&run_id)),
            worktree_path: next_wt_path,
            last_error: None,
            ..Default::default()
        },
    )?;
    notify_initiator(
        graph,
        opts,
        &format!(
            "[Corral Planner] Node '{}' ({}, role={}) passed.",
            node.title, node.id, node.role
        ),
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn attempt_initiator_conflict_fusion(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    handle: &WorktreeHandle,
    conflicted_files: &[String],
    stderr: &str,
    corral_bin: &str,
    git_lock: &Mutex<()>,
    opts: &RunOptions,
) -> Result<bool> {
    let Some(initiator) = graph
        .initiator_session_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };

    let summary = store.get_summary(&graph.plan_id)?;
    let plan_dir = PathBuf::from(&summary.plan_dir);
    let mut prompt = format!(
        "[corral-planner:{}/{}:merge]\nA parallel git merge conflict occurred while merging branch '{}' (worktree: '{}') into '{}'.\n\nConflicted files:\n{}\n\nGit stderr:\n{}\n\nTask:\n1. Inspect both sides with global project intent.\n2. Merge branch '{}' cleanly into '{}' resolving all conflicts semantically (preserve intended work from both nodes).\n3. Commit the merge and verify tests pass.\n",
        graph.plan_id,
        node.id,
        handle.branch,
        handle.worktree_path.display(),
        graph.repo_path,
        conflicted_files
            .iter()
            .map(|f| format!("- {f}"))
            .collect::<Vec<_>>()
            .join("\n"),
        stderr,
        handle.branch,
        graph.repo_path,
    );

    if let Ok(handoff) =
        std::fs::read_to_string(plan_dir.join("nodes").join(&node.id).join("handoff.md"))
    {
        prompt.push_str(&format!(
            "\nThis node handoff ({}):\n{}\n",
            node.id, handoff
        ));
    }

    for other in &graph.nodes {
        if other.id == node.id {
            continue;
        }
        let hp = plan_dir.join("nodes").join(&other.id).join("handoff.md");
        if let Ok(text) = std::fs::read_to_string(hp) {
            if !text.trim().is_empty() {
                prompt.push_str(&format!(
                    "\nSibling node handoff ({}):\n{}\n",
                    other.id,
                    truncate(&text, 600)
                ));
            }
        }
    }

    let task_ref = format!("{}:{}:merge", graph.plan_id, node.id);
    let submit_out = invoke_run_submit(corral_bin, initiator, &prompt, &task_ref)?;
    let stdout = String::from_utf8_lossy(&submit_out.stdout);
    let val: Option<serde_json::Value> = serde_json::from_str(stdout.trim()).ok();
    if !submit_out.status.success()
        || val
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            != Some(true)
    {
        return Ok(false);
    }
    let Some(fusion_run_id) = val
        .as_ref()
        .and_then(|v| v.pointer("/data/run/run_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return Ok(false);
    };

    let Ok(Some(settled)) = wait_for_run(
        store,
        &graph.plan_id,
        corral_bin,
        &fusion_run_id,
        opts.node_timeout_secs,
    ) else {
        return Ok(false);
    };
    if settled.get("execution").and_then(|v| v.as_str()) != Some("completed") {
        return Ok(false);
    }

    let merged = {
        let _guard = git_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        worktree::is_branch_merged(Path::new(&graph.repo_path), &handle.branch)
    };
    if !merged {
        return Ok(false);
    }
    if !node.acceptance.commands.is_empty()
        && run_commands(&node.acceptance.commands, Path::new(&graph.repo_path)).is_err()
    {
        return Ok(false);
    }
    Ok(true)
}

fn wait_for_run(
    store: &PlanStore,
    plan_id: &str,
    corral_bin: &str,
    run_id: &str,
    timeout_secs: u64,
) -> Result<Option<serde_json::Value>> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        if store.get_summary(plan_id)?.status == RunStatus::Aborted {
            let _ = Command::new(corral_bin)
                .args(["run", "interrupt", run_id, "--json", "--compact"])
                .output();
            return Ok(None);
        }
        if Instant::now() >= deadline {
            let _ = Command::new(corral_bin)
                .args(["run", "interrupt", run_id, "--json", "--compact"])
                .output();
            bail!("agent run '{run_id}' timed out after {timeout_secs}s");
        }
        let wait_output = Command::new(corral_bin)
            .args([
                "run",
                "wait",
                run_id,
                "--until",
                "settled",
                "--timeout",
                "30",
                "--json",
                "--compact",
            ])
            .output()?;
        match wait_output.status.code() {
            Some(6) => continue,
            Some(0) => {
                let stdout = String::from_utf8_lossy(&wait_output.stdout);
                let val: serde_json::Value = serde_json::from_str(stdout.trim())
                    .map_err(|err| anyhow!("failed to parse corral run wait output: {err}"))?;
                let run_obj = val
                    .pointer("/data/run")
                    .or_else(|| val.pointer("/data/runs/0"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                return Ok(Some(run_obj));
            }
            code => {
                let stderr = String::from_utf8_lossy(&wait_output.stderr);
                let stdout = String::from_utf8_lossy(&wait_output.stdout);
                bail!(
                    "corral run wait failed (exit {code:?}): {} {}",
                    stderr.trim(),
                    stdout.trim()
                );
            }
        }
    }
}

fn handle_node_failure(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    reason: &str,
    opts: &RunOptions,
) -> Result<()> {
    handle_node_failure_with_targets(store, graph, node, reason, &[], opts)
}

pub(crate) fn handle_node_failure_with_targets(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    reason: &str,
    preferred_targets: &[String],
    opts: &RunOptions,
) -> Result<()> {
    let _ = store.write_node_artifact(&graph.plan_id, &node.id, "audit.md", reason);
    let runs = store.load_node_runs(&graph.plan_id)?;
    let current_retries = runs.get(&node.id).map(|r| r.retry_count).unwrap_or(0);

    let all_targets = graph.on_fail_targets(&node.id);
    let selected_targets: Vec<(String, u32)> = if !preferred_targets.is_empty() {
        let matched: Vec<(String, u32)> = all_targets
            .iter()
            .filter(|(tid, _)| preferred_targets.iter().any(|p| p == tid))
            .cloned()
            .collect();
        if matched.is_empty() {
            all_targets
        } else {
            matched
        }
    } else {
        all_targets
    };

    let eligible_targets: Vec<(String, u32)> = selected_targets
        .into_iter()
        .filter(|(_, max_retries)| current_retries < *max_retries)
        .collect();

    if !eligible_targets.is_empty() {
        let retry_msg = format!("Retry triggered by '{}':\n{}", node.id, reason);
        let max_budget = eligible_targets.iter().map(|(_, m)| *m).max().unwrap_or(3);
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Pending,
            NodeRunPatch {
                retry_count: Some(current_retries + 1),
                last_error: Some(reason),
                ..Default::default()
            },
        )?;

        let mut routed_ids: Vec<String> = Vec::new();
        let mut cascaded_ids: Vec<String> = Vec::new();
        for (target_id, _) in &eligible_targets {
            let target_retries = runs.get(target_id).map(|r| r.retry_count).unwrap_or(0);
            store.upsert_node_run(
                &graph.plan_id,
                target_id,
                NodeStatus::Pending,
                NodeRunPatch {
                    retry_count: Some(target_retries + 1),
                    last_error: Some(&retry_msg),
                    ..Default::default()
                },
            )?;
            routed_ids.push(target_id.clone());

            // Cascade reset to any intermediate `depends_on` nodes between target_id and node.id.
            for mid in graph.intermediate_nodes_between(target_id, &node.id) {
                if routed_ids.iter().any(|r| r == &mid) || cascaded_ids.iter().any(|c| c == &mid) {
                    continue;
                }
                let cascade_note = format!(
                    "Reset because upstream '{}' is redoing after '{}' rejection",
                    target_id, node.id
                );
                store.upsert_node_run(
                    &graph.plan_id,
                    &mid,
                    NodeStatus::Pending,
                    NodeRunPatch {
                        last_error: Some(&cascade_note),
                        ..Default::default()
                    },
                )?;
                cascaded_ids.push(mid);
            }
        }

        let cascade_suffix = if cascaded_ids.is_empty() {
            String::new()
        } else {
            format!(
                " (cascaded intermediate reset: {})",
                cascaded_ids.join(", ")
            )
        };
        notify_initiator(
            graph,
            opts,
            &format!(
                "[Corral Planner] '{}' rejected (attempt {}/{}), routing back to [{}]{}: {}",
                node.id,
                current_retries + 1,
                max_budget,
                routed_ids.join(", "),
                cascade_suffix,
                truncate(reason, 220)
            ),
        );
        return Ok(());
    }

    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Blocked,
        NodeRunPatch {
            retry_count: Some(current_retries),
            last_error: Some(reason),
            ..Default::default()
        },
    )?;
    if !opts.dry_run {
        let dedupe = format!(
            "planner:{}:blocked:{}:{}",
            graph.plan_id,
            node.id,
            Utc::now().timestamp_millis()
        );
        let _ = store.record_notification_event(
            &graph.plan_id,
            "aborted",
            &format!("Plan: {}", graph.title),
            &format!("Blocked on '{}': {}", node.title, truncate(reason, 180)),
            graph.initiator_session_ref.as_deref(),
            &dedupe,
        );
    }
    notify_initiator(
        graph,
        opts,
        &format!(
            "[Corral Planner] Node '{}' ({}) blocked: {}",
            node.title,
            node.id,
            truncate(reason, 220)
        ),
    );
    Ok(())
}

fn build_node_prompt(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    previous_error: Option<&str>,
    inject_recall_pitfalls: bool,
) -> Result<String> {
    let summary = store.get_summary(&graph.plan_id)?;
    let cases = store.load_e2e_cases(&graph.plan_id)?;
    let bound_cases: Vec<_> = cases
        .into_iter()
        .filter(|c| c.node_id == node.id || node.acceptance.case_ids.contains(&c.id))
        .collect();

    let mut prompt = format!(
        "[corral-planner:{}/{}]\nRole: {}\nPlan: {} ({})\nNode: {} ({})\nGoal:\n{}\n",
        graph.plan_id,
        node.id,
        if node.role.is_empty() {
            "specialist"
        } else {
            &node.role
        },
        graph.title,
        graph.plan_id,
        node.title,
        node.id,
        node.goal
    );
    if let Some(err) = previous_error.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!("\nPrevious Feedback / Error to Address:\n{err}\n"));
    }
    if !node.inputs.is_empty() {
        prompt.push_str("\nDeclared Inputs:\n");
        for inp in &node.inputs {
            prompt.push_str(&format!("- {}\n", inp));
        }
    }
    if !node.outputs.is_empty() {
        prompt.push_str("\nDeclared Outputs:\n");
        for out in &node.outputs {
            prompt.push_str(&format!("- {}\n", out));
        }
    }
    if let Some(skills_block) = crate::context::format_curated_skills_section(
        &node.skills,
        Path::new(&graph.repo_path),
        &[],
    ) {
        prompt.push_str(&skills_block);
    }
    if inject_recall_pitfalls {
        if let Some(pitfall_block) =
            crate::context::format_recall_pitfalls_section(&graph.repo_path, node, None)
        {
            prompt.push_str(&pitfall_block);
        }
    }
    if !bound_cases.is_empty() {
        prompt.push_str("\nBound E2E Acceptance Cases:\n");
        prompt.push_str(&serde_json::to_string_pretty(&bound_cases)?);
        prompt.push('\n');
    }
    if !node.acceptance.case_ids.is_empty() {
        prompt.push_str(&format!(
            "\nAfter verifying bound E2E cases, record results with:\n  corral planner case pass {} <case_id> --evidence \"...\"\n  corral planner case fail {} <case_id> --evidence \"...\"\n",
            graph.plan_id, graph.plan_id
        ));
    }
    let node_artifact_dir = Path::new(&summary.plan_dir).join("nodes").join(&node.id);
    let deliverable_path = node_artifact_dir.join("deliverable.md");
    let handoff_path = node_artifact_dir.join("handoff.md");
    prompt.push_str(&format!(
        "\nPlan directory: {}\nArtifacts to write when complete:\n1. Human-facing deliverable ({}): ultra-concise factual summary for human review (prefer Markdown tables, ```mermaid diagrams, key metrics/tradeoffs, and local screenshot images `![caption](path)` saved under `{}` or the repo; no long prose{}).\n2. Downstream machine handoff ({}): concise technical notes for downstream workers (changed files, contracts, test commands).\n",
        summary.plan_dir,
        deliverable_path.display(),
        node_artifact_dir.display(),
        if node.review_gate { "; REQUIRED — this node pauses for human review" } else { "" },
        handoff_path.display(),
    ));
    Ok(prompt)
}

fn run_commands(commands: &[String], cwd: &Path) -> Result<()> {
    for cmd_str in commands {
        let output = Command::new("/bin/sh")
            .args(["-c", cmd_str])
            .current_dir(cwd)
            .output()?;
        if !output.status.success() {
            return Err(anyhow!(
                "command `{}` failed (exit {:?}): {}",
                cmd_str,
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    Ok(())
}

fn classify_terminal_status(
    graph: &PlanGraph,
    runs: &HashMap<String, crate::store::NodeRunRecord>,
) -> RunStatus {
    let all_passed = graph.nodes.iter().all(|n| {
        runs.get(&n.id)
            .map(|r| r.status == NodeStatus::Passed)
            .unwrap_or(false)
    });
    if all_passed {
        RunStatus::Completed
    } else {
        RunStatus::Blocked
    }
}

fn build_outcome(store: &PlanStore, plan_id: &str, status: RunStatus) -> Result<RunOutcome> {
    let graph = store.load_graph(plan_id)?;
    let runs = store.load_node_runs(plan_id)?;
    let mut passed_nodes = Vec::new();
    let mut blocked_nodes = Vec::new();
    let mut waiting_gate_nodes = Vec::new();
    for node in &graph.nodes {
        let st = runs
            .get(&node.id)
            .map(|r| r.status.clone())
            .unwrap_or(NodeStatus::Pending);
        match st {
            NodeStatus::Passed => passed_nodes.push(node.id.clone()),
            NodeStatus::AwaitingReview => waiting_gate_nodes.push(node.id.clone()),
            NodeStatus::Blocked if node.kind == NodeKind::Gate => {
                waiting_gate_nodes.push(node.id.clone())
            }
            NodeStatus::Blocked | NodeStatus::Failed => blocked_nodes.push(node.id.clone()),
            _ => {}
        }
    }
    Ok(RunOutcome {
        plan_id: plan_id.to_string(),
        status,
        passed_nodes,
        blocked_nodes,
        waiting_gate_nodes,
    })
}

fn resolve_corral_bin(opts: &RunOptions) -> String {
    opts.corral_bin
        .clone()
        .or_else(|| {
            std::env::var("CORRAL_BIN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "corral".to_string())
}

/// Runs `corral run submit` honoring its `--dry-run` -> `--if-version` optimistic lock contract
/// and passing `--from-agent none` so planner-owned slot continuations never trip `self_target`
/// or peer A2A quotas. If the underlying executable (e.g. a unit-test mock) already returns a
/// concrete `data.run.run_id` without handling `--dry-run`, that response is returned directly.
fn invoke_run_submit(
    corral_bin: &str,
    session_ref: &str,
    prompt: &str,
    task_ref: &str,
) -> Result<std::process::Output> {
    let probe = Command::new(corral_bin)
        .args([
            "run",
            "submit",
            session_ref,
            "--prompt",
            prompt,
            "--task-ref",
            task_ref,
            "--on-busy",
            "queue",
            "--from-agent",
            "none",
            "--no-reply-footer",
            "--dry-run",
            "--json",
            "--compact",
        ])
        .output()?;

    let probe_stdout = String::from_utf8_lossy(&probe.stdout);
    let probe_json: Option<serde_json::Value> = serde_json::from_str(probe_stdout.trim()).ok();

    if !probe.status.success() {
        return Ok(probe);
    }

    // Real `corral run submit --dry-run` returns `{ data: { dry_run: true, target: { version } } }`.
    let version = probe_json
        .as_ref()
        .filter(|v| {
            v.pointer("/data/dry_run")
                .and_then(|d| d.as_bool())
                .unwrap_or(false)
        })
        .and_then(|v| v.pointer("/data/target/version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let Some(if_version) = version else {
        // Test mocks that ignore `--dry-run` and directly return `data.run.run_id` stop here.
        return Ok(probe);
    };

    let out = Command::new(corral_bin)
        .args([
            "run",
            "submit",
            session_ref,
            "--prompt",
            prompt,
            "--task-ref",
            task_ref,
            "--if-version",
            &if_version,
            "--on-busy",
            "queue",
            "--from-agent",
            "none",
            "--no-reply-footer",
            "--json",
            "--compact",
        ])
        .output()?;
    Ok(out)
}

fn notify_initiator(graph: &PlanGraph, opts: &RunOptions, message: &str) {
    if opts.dry_run {
        return;
    }
    let Some(session_ref) = graph.initiator_session_ref.as_deref() else {
        return;
    };
    let corral_bin = resolve_corral_bin(opts);
    let _ = Command::new(corral_bin)
        .args([
            "send",
            session_ref,
            "--prompt",
            message,
            "--on-busy",
            "queue",
            "--no-reply-footer",
        ])
        .output();
}

/// Wakes the initiating Orchestrator Agent when a `review_gate` or standalone `gate`
/// pauses for human sign-off, handing it the compact worker deliverable so the
/// Orchestrator distills an ultra-concise visual brief for the user.
fn notify_initiator_for_review(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    opts: &RunOptions,
) {
    if opts.dry_run {
        return;
    }
    if graph
        .initiator_session_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return;
    }

    let summary = store.get_summary(&graph.plan_id).ok();
    let plan_dir = summary.as_ref().map(|s| PathBuf::from(&s.plan_dir));
    let repo_dir = Path::new(&graph.repo_path);

    let read_compact_artifact = |target_id: &str| -> Option<String> {
        let mut candidates = Vec::new();
        if let Some(ref pdir) = plan_dir {
            candidates.push(pdir.join("nodes").join(target_id).join("deliverable.md"));
            candidates.push(pdir.join("nodes").join(target_id).join("handoff.md"));
        }
        candidates.push(
            repo_dir
                .join("nodes")
                .join(target_id)
                .join("deliverable.md"),
        );
        candidates.push(repo_dir.join("nodes").join(target_id).join("handoff.md"));
        for path in candidates {
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Some(truncate(trimmed, 1800));
                }
            }
        }
        None
    };

    let mut digest = String::new();
    if node.kind == NodeKind::Gate {
        for up in graph.upstream_dependencies(&node.id) {
            if let Some(text) = read_compact_artifact(&up) {
                digest.push_str(&format!("\n### Upstream `{up}` Deliverable\n{text}\n"));
            }
        }
    } else if let Some(text) = read_compact_artifact(&node.id) {
        digest.push_str(&format!(
            "\n### Worker Deliverable (`{}`)\n{text}\n",
            node.id
        ));
    }

    let mut msg = format!(
        "[Corral Planner · Review Checkpoint] Plan '{}' ({}) paused at '{}' ({}, role={}).\n\
         Action required as Orchestrator Agent:\n\
         1. Distill the worker deliverable below into an ULTRA-CONCISE brief for the user (1 sentence or 1 short paragraph, prefer tables/Mermaid/embedded images, zero walls of text) and ask whether to proceed or refine.\n\
         2. If approved: `corral planner gate approve {} {} --run-now --compact`\n\
         3. If changes requested: `corral planner gate reject {} {} --note \"<concise feedback>\" --run-now --compact` (reuses the worker's session slot in-place).\n",
        graph.title,
        graph.plan_id,
        node.title,
        node.id,
        if node.role.is_empty() {
            "specialist"
        } else {
            &node.role
        },
        graph.plan_id,
        node.id,
        graph.plan_id,
        node.id,
    );
    if !digest.is_empty() {
        msg.push_str(&truncate(&digest, 2400));
    }
    notify_initiator(graph, opts, &msg);
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub fn has_on_fail_edge(graph: &PlanGraph, from: &str) -> bool {
    graph
        .edges
        .iter()
        .any(|e| e.kind == EdgeKind::OnFail && e.from == from)
}

fn cleanup_completed_slot_worktrees(store: &PlanStore, graph: &PlanGraph, git_lock: &Mutex<()>) {
    let Ok(sessions) = store.load_plan_sessions(&graph.plan_id) else {
        return;
    };
    let repo_path = Path::new(&graph.repo_path);
    for (slot_id, rec) in sessions {
        if let (Some(wt_path), Some(branch)) = (rec.worktree_path, rec.worktree_branch) {
            let _guard = git_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = worktree::remove_worktree(repo_path, Path::new(&wt_path), &branch);
            let _ = store.clear_slot_worktree(&graph.plan_id, &slot_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{NodeAcceptance, PlanEdge, SessionMode};
    use tempfile::tempdir;

    fn make_agent(id: &str, role: &str, slot: Option<&str>, fresh: bool) -> PlanNode {
        PlanNode {
            id: id.into(),
            title: id.into(),
            kind: NodeKind::Agent,
            role: role.into(),
            goal: format!("goal for {id}"),
            inputs: vec![],
            outputs: vec![],
            acceptance: NodeAcceptance::default(),
            skills: vec![],
            target: None,
            session_mode: if fresh {
                Some(SessionMode::Fresh)
            } else {
                slot.map(|_| SessionMode::Slot)
            },
            session_slot: slot.map(str::to_string),
            reset_session: false,
            review_gate: false,
        }
    }

    #[test]
    fn precision_multi_target_on_fail_and_intermediate_cascade_reset() {
        let dir = tempdir().unwrap();
        let store = PlanStore::open(dir.path().to_path_buf()).unwrap();
        let graph = PlanGraph {
            plan_id: "plan-multi-fail".into(),
            title: "Multi-target rejection test".into(),
            repo_path: dir.path().to_string_lossy().into_owned(),
            initiator_session_ref: None,
            nodes: vec![
                make_agent("arch", "architect", Some("arch-slot"), false),
                make_agent("backend-api", "backend-engineer", Some("api-slot"), false),
                make_agent("backend-util", "backend-engineer", Some("util-slot"), false),
                make_agent("integration", "backend-engineer", Some("int-slot"), false),
                make_agent("verify", "verifier", None, true),
            ],
            edges: vec![
                PlanEdge {
                    from: "arch".into(),
                    to: "backend-api".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "arch".into(),
                    to: "backend-util".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "backend-api".into(),
                    to: "integration".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "integration".into(),
                    to: "verify".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "backend-util".into(),
                    to: "verify".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "verify".into(),
                    to: "backend-api".into(),
                    kind: EdgeKind::OnFail,
                    max_retries: Some(3),
                },
                PlanEdge {
                    from: "verify".into(),
                    to: "backend-util".into(),
                    kind: EdgeKind::OnFail,
                    max_retries: Some(3),
                },
            ],
        };
        assert!(graph.lint_metacognition().is_empty());
        store.save_plan(&graph, None, None).unwrap();

        for id in ["arch", "backend-api", "backend-util", "integration"] {
            store
                .upsert_node_run(
                    &graph.plan_id,
                    id,
                    NodeStatus::Passed,
                    NodeRunPatch::default(),
                )
                .unwrap();
        }
        let verify_node = graph.nodes.iter().find(|n| n.id == "verify").unwrap();
        let reason =
            "e2e-01 [owner=backend-api]: HTTP 500 on POST /orders | evidence: missing null guard";
        handle_node_failure_with_targets(
            &store,
            &graph,
            verify_node,
            reason,
            &["backend-api".to_string()],
            &RunOptions {
                dry_run: true,
                ..RunOptions::default()
            },
        )
        .unwrap();

        let runs = store.load_node_runs(&graph.plan_id).unwrap();
        // Only backend-api + intermediate integration + verify reset; arch and backend-util stay Passed!
        assert_eq!(runs["arch"].status, NodeStatus::Passed);
        assert_eq!(runs["backend-util"].status, NodeStatus::Passed);
        assert_eq!(runs["backend-api"].status, NodeStatus::Pending);
        assert_eq!(runs["backend-api"].retry_count, 1);
        assert!(runs["backend-api"]
            .last_error
            .as_deref()
            .unwrap()
            .contains("missing null guard"));
        assert_eq!(runs["integration"].status, NodeStatus::Pending);
        assert_eq!(runs["verify"].status, NodeStatus::Pending);
        assert_eq!(runs["verify"].retry_count, 1);
    }

    #[test]
    fn lint_metacognition_flags_missing_arch_verifier_shared_slot_and_on_fail() {
        let bad = PlanGraph {
            plan_id: "bad-plan".into(),
            title: "Bad Plan".into(),
            repo_path: "/tmp".into(),
            initiator_session_ref: None,
            nodes: vec![
                make_agent("backend-api", "backend-engineer", Some("shared"), false),
                make_agent("verify", "verifier", Some("shared"), false),
            ],
            edges: vec![PlanEdge {
                from: "backend-api".into(),
                to: "verify".into(),
                kind: EdgeKind::DependsOn,
                max_retries: None,
            }],
        };
        let warnings = bad.lint_metacognition();
        assert!(warnings.iter().any(|w| w.contains("shares session_slot")));
        assert!(warnings.iter().any(|w| w.contains("no on_fail edge")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("no upstream architecture design")));
    }

    #[test]
    fn profile_feedback_persists_and_loads_by_role() {
        let dir = tempdir().unwrap();
        let store = PlanStore::open(dir.path().to_path_buf()).unwrap();
        store
            .record_profile_outcome("deepseek-flash-max", "backend-deterministic", true)
            .unwrap();
        store
            .record_profile_outcome("deepseek-flash-max", "backend-deterministic", true)
            .unwrap();
        store
            .record_profile_outcome("deepseek-flash-max", "backend-deterministic", false)
            .unwrap();
        let fb = store
            .load_profile_feedback("backend-deterministic")
            .unwrap();
        assert_eq!(fb["deepseek-flash-max"].passed, 2);
        assert_eq!(fb["deepseek-flash-max"].rejected, 1);
    }

    #[test]
    fn upstream_single_agent_feeding_parallel_wave_uses_worktree_and_commits_for_downstream() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = crate::worktree::git_cmd(&repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("README.md"), "# repo\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init"]);

        // Fake `corral` shim: writes ARCH.md in arch's cwd, asserts ARCH.md exists in
        // backend-api & backend-util worktree cwds, and writes separate files cleanly.
        let fake_bin = dir.path().join("fake-corral.sh");
        std::fs::write(
            &fake_bin,
            r#"#!/usr/bin/env bash
set -euo pipefail
sub1="${1:-}"; sub2="${2:-}"
if [[ "$sub1" == "run" && "$sub2" == "create" ]]; then
  cwd=""; task_ref=""
  shift 2
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --cwd) cwd="$2"; shift 2 ;;
      --task-ref) task_ref="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  node_id="${task_ref##*:}"
  case "$node_id" in
    arch)
      echo "arch-contract-v1" > "$cwd/ARCH.md"
      ;;
    backend-api)
      test -f "$cwd/ARCH.md" || { echo "MISSING ARCH.md in $cwd" >&2; exit 1; }
      echo "api" > "$cwd/api.txt"
      ;;
    backend-util)
      test -f "$cwd/ARCH.md" || { echo "MISSING ARCH.md in $cwd" >&2; exit 1; }
      echo "util" > "$cwd/util.txt"
      ;;
    verify)
      test -f "$cwd/ARCH.md" && test -f "$cwd/api.txt" && test -f "$cwd/util.txt"
      ;;
  esac
  printf '{"ok":true,"data":{"run":{"run_id":"run_%s","session_ref":"pi:%s","execution":"running"}}}\n' "$node_id" "$node_id"
  exit 0
fi
if [[ "$sub1" == "run" && "$sub2" == "wait" ]]; then
  printf '{"ok":true,"data":{"run":{"run_id":"%s","execution":"completed"}}}\n' "${3:-run_x}"
  exit 0
fi
printf '{"ok":true,"data":{}}\n'
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let store = PlanStore::open(dir.path().join("plans")).unwrap();
        let graph = PlanGraph {
            plan_id: "plan-wt-visibility".into(),
            title: "Wave 1 arch visible to Wave 2 worktrees".into(),
            repo_path: repo.to_string_lossy().into_owned(),
            initiator_session_ref: None,
            nodes: vec![
                make_agent("arch", "architect", Some("arch-slot"), false),
                make_agent("backend-api", "backend-engineer", Some("api-slot"), false),
                make_agent("backend-util", "backend-engineer", Some("util-slot"), false),
                make_agent("verify", "verifier", None, true),
            ],
            edges: vec![
                PlanEdge {
                    from: "arch".into(),
                    to: "backend-api".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "arch".into(),
                    to: "backend-util".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "backend-api".into(),
                    to: "verify".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "backend-util".into(),
                    to: "verify".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
            ],
        };
        assert!(graph.has_downstream_parallel_agents("arch"));
        assert!(!graph.has_downstream_parallel_agents("verify"));
        store.save_plan(&graph, None, None).unwrap();

        let outcome = run_plan_sync(
            &store,
            &graph.plan_id,
            &RunOptions {
                dry_run: false,
                max_parallel: 2,
                use_worktree: true,
                corral_bin: Some(fake_bin.to_string_lossy().into_owned()),
                default_runtime: Some("pi".into()),
                inject_recall_pitfalls: false,
                ..RunOptions::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(outcome.passed_nodes.len(), 4);
        assert!(repo.join("ARCH.md").is_file());
        assert!(repo.join("api.txt").is_file());
        assert!(repo.join("util.txt").is_file());
    }
}
