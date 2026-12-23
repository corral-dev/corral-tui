use crate::schema::{EdgeKind, NodeKind, PlanGraph, PlanNode};
use crate::store::{NodeRunPatch, NodeStatus, PlanSessionPatch, PlanStore, RunStatus};
use crate::worktree::{self, MergeOutcome, WorktreeHandle};
use anyhow::{anyhow, bail, Result};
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
            guard.release(final_status.clone())?;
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
        let use_worktree = opts.use_worktree
            && parallel_agents >= 2
            && worktree::is_git_repo(Path::new(&graph.repo_path));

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
                                    notify_initiator(
                                        graph,
                                        opts,
                                        &format!(
                                            "[Corral Planner] Gate '{}' ({}) awaiting human approval.",
                                            node.title, node.id
                                        ),
                                    );
                                    Ok(())
                                }
                                NodeKind::Shell => {
                                    execute_shell_node(&worker_store, graph, node, opts)
                                }
                                NodeKind::Agent => execute_agent_node(
                                    &worker_store,
                                    graph,
                                    node,
                                    node_runs,
                                    worktrees_root,
                                    use_worktree,
                                    git_lock,
                                    opts,
                                ),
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
            (Some(wt_p), Some(wt_b)) if Path::new(wt_p).exists() => Some(WorktreeHandle {
                repo_path: PathBuf::from(&graph.repo_path),
                worktree_path: PathBuf::from(wt_p),
                branch: wt_b.clone(),
            }),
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
    let prompt = build_node_prompt(store, graph, node, previous_error)?;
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

    let (mut launch_cmd, resolved_rt, resolved_model) = if let Some(ref sref) = reuse_session_ref {
        let mut cmd = Command::new(&corral_bin);
        cmd.args([
            "run",
            "submit",
            sref,
            "--prompt",
            &prompt,
            "--task-ref",
            &task_ref,
            "--on-busy",
            "queue",
            "--no-reply-footer",
            "--json",
            "--compact",
        ]);
        (cmd, None, None)
    } else {
        let profiles = corral_core::model_profiles::load_effective_profiles(None, None, false)
            .unwrap_or_default();
        let target = corral_core::model_profiles::resolve_target(
            node.target.as_ref().and_then(|t| t.runtime.as_deref()),
            node.target.as_ref().and_then(|t| t.model.as_deref()),
            node.target.as_ref().and_then(|t| t.effort.as_deref()),
            node.target
                .as_ref()
                .and_then(|t| t.capability_hint.as_deref()),
            opts.default_runtime.as_deref(),
            &profiles,
        );
        let mut cmd = Command::new(&corral_bin);
        cmd.args(["run", "create", "--runtime", &target.runtime, "--cwd"])
            .arg(&abs_cwd);
        if target.runtime != "opencode" {
            if let Some(ref model) = target.model {
                cmd.args(["--model", model]);
            }
        }
        cmd.args([
            "--prompt",
            &prompt,
            "--task-ref",
            &task_ref,
            "--no-reply-footer",
            "--json",
            "--compact",
        ]);
        (cmd, Some(target.runtime), target.model)
    };

    let launch_output = launch_cmd.output()?;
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
        cleanup_wt(&wt, slot_has_more_pending);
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
        cleanup_wt(&wt, slot_has_more_pending);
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
            cleanup_wt(&wt, slot_has_more_pending);
            clear_busy(store);
            return Ok(());
        }
        Err(err) => {
            cleanup_wt(&wt, slot_has_more_pending);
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
        cleanup_wt(&wt, slot_has_more_pending);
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
            cleanup_wt(&wt, slot_has_more_pending);
            clear_busy(store);
            handle_node_failure(store, graph, node, &err.to_string(), opts)?;
            return Ok(());
        }
    }

    // Check bound E2E cases if any.
    if !node.acceptance.case_ids.is_empty() {
        let cases = store.load_e2e_cases(&graph.plan_id)?;
        let failing: Vec<String> = node
            .acceptance
            .case_ids
            .iter()
            .filter(|cid| {
                cases
                    .iter()
                    .find(|c| &c.id == *cid)
                    .map(|c| !c.passes)
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if !failing.is_empty() {
            cleanup_wt(&wt, slot_has_more_pending);
            clear_busy(store);
            handle_node_failure(
                store,
                graph,
                node,
                &format!("unpassed E2E acceptance cases: {}", failing.join(", ")),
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
                    if !slot_has_more_pending {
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
                        if !slot_has_more_pending {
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
    let next_wt_path = if slot_has_more_pending {
        wt_path_str.as_deref()
    } else {
        None
    };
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
    let submit_out = Command::new(corral_bin)
        .args([
            "run",
            "submit",
            initiator,
            "--prompt",
            &prompt,
            "--task-ref",
            &task_ref,
            "--on-busy",
            "queue",
            "--no-reply-footer",
            "--json",
            "--compact",
        ])
        .output()?;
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
    let _ = store.write_node_artifact(&graph.plan_id, &node.id, "audit.md", reason);
    let runs = store.load_node_runs(&graph.plan_id)?;
    let current_retries = runs.get(&node.id).map(|r| r.retry_count).unwrap_or(0);

    if let Some((target_id, max_retries)) = graph.on_fail_target(&node.id) {
        if current_retries < max_retries {
            let retry_msg = format!("Retry triggered by '{}': {}", node.id, reason);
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
            store.upsert_node_run(
                &graph.plan_id,
                &target_id,
                NodeStatus::Pending,
                NodeRunPatch {
                    last_error: Some(&retry_msg),
                    ..Default::default()
                },
            )?;
            notify_initiator(
                graph,
                opts,
                &format!(
                    "[Corral Planner] '{}' rejected (attempt {}/{}), routing back to '{}': {}",
                    node.id,
                    current_retries + 1,
                    max_retries,
                    target_id,
                    truncate(reason, 180)
                ),
            );
            return Ok(());
        }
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
    if !node.skills.is_empty() {
        prompt.push_str(&format!(
            "\nReferenced Skills: {}\n",
            node.skills.join(", ")
        ));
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
    prompt.push_str(&format!(
        "\nPlan directory: {}\nWrite concise handoff summary to nodes/{}/handoff.md when complete.\n",
        summary.plan_dir, node.id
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
