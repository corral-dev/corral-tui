use crate::schema::{EdgeKind, NodeKind, PlanGraph, PlanNode};
use crate::store::{NodeRunPatch, NodeStatus, PlanStore, RunStatus};
use crate::worktree::{self, WorktreeHandle};
use anyhow::{anyhow, Result};
use std::collections::HashMap;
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

/// Mechanical DAG scheduler:
/// - Reloads live `plan.json` on every scheduling pass so upcoming pending edits apply immediately
/// - Dispatches ready nodes in bounded parallel waves via `std::thread::scope`
/// - Runs deterministic `acceptance.commands` gates before accepting completion
/// - Allocates native `git worktree` when >=2 agent nodes are ready in parallel in a git repo
/// - Enforces bounded `on_fail` retries and isolates blocked branches while continuing independent ones
/// - Pushes concise per-node completion/block receipts to `initiator_session_ref`
pub fn run_plan_sync(store: &PlanStore, plan_id: &str, opts: &RunOptions) -> Result<RunOutcome> {
    store.set_plan_status(plan_id, RunStatus::Running)?;
    let summary = store.get_summary(plan_id)?;
    let plan_dir = PathBuf::from(&summary.plan_dir);
    let worktrees_root = plan_dir.join("worktrees");
    let root_dir = store.root_dir().to_path_buf();
    let git_lock = Mutex::new(());

    loop {
        let current_summary = store.get_summary(plan_id)?;
        if current_summary.status == RunStatus::Aborted {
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
            store.set_plan_status(plan_id, final_status.clone())?;
            return build_outcome(store, plan_id, final_status);
        }

        let parallel_agents = runnable
            .iter()
            .filter(|n| n.kind == NodeKind::Agent)
            .count();
        let use_worktree = opts.use_worktree
            && parallel_agents >= 2
            && worktree::is_git_repo(Path::new(&graph.repo_path));

        let chunk_size = opts.max_parallel.max(1);
        for chunk in runnable.chunks(chunk_size) {
            let latest_summary = store.get_summary(plan_id)?;
            if latest_summary.status == RunStatus::Aborted {
                return build_outcome(store, plan_id, RunStatus::Aborted);
            }

            let results: Vec<Result<()>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|node| {
                        let graph = &graph;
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
                                            retry_count: None,
                                            session_ref: None,
                                            worktree_path: None,
                                            last_error: Some("Waiting for human gate approval"),
                                        },
                                    )?;
                                    notify_initiator(
                                        graph,
                                        opts,
                                        &format!(
                                            "[Corral Planner] Gate '{}' ({}) awaiting approval.",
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
        NodeRunPatch {
            retry_count: None,
            session_ref: None,
            worktree_path: None,
            last_error: None,
        },
    )?;

    if opts.dry_run {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Passed,
            NodeRunPatch {
                retry_count: None,
                session_ref: None,
                worktree_path: None,
                last_error: None,
            },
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
                NodeRunPatch {
                    retry_count: None,
                    session_ref: None,
                    worktree_path: None,
                    last_error: None,
                },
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

fn execute_agent_node(
    store: &PlanStore,
    graph: &PlanGraph,
    node: &PlanNode,
    worktrees_root: &Path,
    use_worktree: bool,
    git_lock: &Mutex<()>,
    opts: &RunOptions,
) -> Result<()> {
    let wt: Option<WorktreeHandle> = if use_worktree && !opts.dry_run {
        let _guard = git_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some(worktree::create_worktree(
            Path::new(&graph.repo_path),
            worktrees_root,
            &graph.plan_id,
            &node.id,
        )?)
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

    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Running,
        NodeRunPatch {
            retry_count: None,
            session_ref: None,
            worktree_path: wt_path_str.as_deref(),
            last_error: None,
        },
    )?;

    if opts.dry_run {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Passed,
            NodeRunPatch {
                retry_count: None,
                session_ref: None,
                worktree_path: None,
                last_error: None,
            },
        )?;
        return Ok(());
    }

    let cleanup_wt = |handle: &Option<WorktreeHandle>| {
        if let Some(h) = handle {
            let _guard = git_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = worktree::remove_worktree(&h.repo_path, &h.worktree_path, &h.branch);
        }
    };

    let prompt = build_isolated_prompt(store, graph, node)?;
    let corral_bin = resolve_corral_bin(opts);
    let runtime = node
        .target
        .as_ref()
        .and_then(|t| t.runtime.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            opts.default_runtime
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            std::env::var("CORRAL_PLANNER_RUNTIME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "pi".to_string());

    let mut create_cmd = Command::new(&corral_bin);
    create_cmd
        .args(["run", "create", "--runtime", &runtime, "--cwd"])
        .arg(&abs_cwd);
    if runtime != "opencode" {
        if let Some(model) = node
            .target
            .as_ref()
            .and_then(|t| t.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            create_cmd.args(["--model", model]);
        }
    }
    let task_ref = format!("{}:{}", graph.plan_id, node.id);
    create_cmd.args([
        "--prompt",
        &prompt,
        "--task-ref",
        &task_ref,
        "--no-reply-footer",
        "--json",
        "--compact",
    ]);

    let create_output = create_cmd.output()?;
    let create_stdout = String::from_utf8_lossy(&create_output.stdout);
    let create_stderr = String::from_utf8_lossy(&create_output.stderr);
    let create_json: Option<serde_json::Value> = serde_json::from_str(create_stdout.trim()).ok();
    if !create_output.status.success()
        || create_json
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            != Some(true)
    {
        cleanup_wt(&wt);
        let detail = create_json
            .as_ref()
            .and_then(|v| v.get("error"))
            .map(|v| v.to_string())
            .filter(|s| s != "null")
            .unwrap_or_else(|| {
                if !create_stderr.trim().is_empty() {
                    create_stderr.trim().to_string()
                } else {
                    create_stdout.trim().to_string()
                }
            });
        handle_node_failure(
            store,
            graph,
            node,
            &format!("agent run create failed: {detail}"),
            opts,
        )?;
        return Ok(());
    }

    let create_val = create_json.unwrap();
    let run_id = create_val
        .pointer("/data/run/run_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(run_id) = run_id else {
        cleanup_wt(&wt);
        handle_node_failure(
            store,
            graph,
            node,
            "agent run create returned no run_id",
            opts,
        )?;
        return Ok(());
    };

    let initial_session_ref = create_val
        .pointer("/data/run/session_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            create_val
                .pointer("/data/session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string);
    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Running,
        NodeRunPatch {
            retry_count: None,
            session_ref: initial_session_ref.as_deref(),
            worktree_path: wt_path_str.as_deref(),
            last_error: None,
        },
    )?;

    // Wait until the delegated run reaches a settled execution state, respecting abort and timeout.
    let deadline = Instant::now() + Duration::from_secs(opts.node_timeout_secs.max(1));
    let settled_run = loop {
        if store.get_summary(&graph.plan_id)?.status == RunStatus::Aborted {
            let _ = Command::new(&corral_bin)
                .args(["run", "interrupt", &run_id, "--json", "--compact"])
                .output();
            cleanup_wt(&wt);
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = Command::new(&corral_bin)
                .args(["run", "interrupt", &run_id, "--json", "--compact"])
                .output();
            cleanup_wt(&wt);
            handle_node_failure(
                store,
                graph,
                node,
                &format!(
                    "agent run '{run_id}' timed out after {}s",
                    opts.node_timeout_secs
                ),
                opts,
            )?;
            return Ok(());
        }
        let wait_output = Command::new(&corral_bin)
            .args([
                "run",
                "wait",
                &run_id,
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
                let val: serde_json::Value = match serde_json::from_str(stdout.trim()) {
                    Ok(v) => v,
                    Err(err) => {
                        cleanup_wt(&wt);
                        handle_node_failure(
                            store,
                            graph,
                            node,
                            &format!("failed to parse corral run wait output: {err}"),
                            opts,
                        )?;
                        return Ok(());
                    }
                };
                let run_obj = val
                    .pointer("/data/run")
                    .or_else(|| val.pointer("/data/runs/0"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                break run_obj;
            }
            code => {
                let stderr = String::from_utf8_lossy(&wait_output.stderr);
                let stdout = String::from_utf8_lossy(&wait_output.stdout);
                cleanup_wt(&wt);
                handle_node_failure(
                    store,
                    graph,
                    node,
                    &format!(
                        "corral run wait failed (exit {code:?}): {} {}",
                        stderr.trim(),
                        stdout.trim()
                    ),
                    opts,
                )?;
                return Ok(());
            }
        }
    };

    let final_session_ref = settled_run
        .get("session_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(sref) = final_session_ref {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::Running,
            NodeRunPatch {
                retry_count: None,
                session_ref: Some(sref),
                worktree_path: wt_path_str.as_deref(),
                last_error: None,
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
        cleanup_wt(&wt);
        handle_node_failure(
            store,
            graph,
            node,
            &format!("agent run '{run_id}' did not complete: {err_detail}"),
            opts,
        )?;
        return Ok(());
    }

    // Run deterministic acceptance commands before marking passed
    if !node.acceptance.commands.is_empty() {
        store.upsert_node_run(
            &graph.plan_id,
            &node.id,
            NodeStatus::CiGate,
            NodeRunPatch {
                retry_count: None,
                session_ref: final_session_ref,
                worktree_path: wt_path_str.as_deref(),
                last_error: None,
            },
        )?;
        if let Err(err) = run_commands(&node.acceptance.commands, &exec_cwd) {
            cleanup_wt(&wt);
            handle_node_failure(store, graph, node, &err.to_string(), opts)?;
            return Ok(());
        }
    }

    // Check bound E2E cases if any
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
            cleanup_wt(&wt);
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

    // Auto-commit and merge worktree back on pass (serialized across parallel workers)
    if let Some(handle) = &wt {
        let merge_res = {
            let _guard = git_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            worktree::merge_and_cleanup(handle)
        };
        if let Err(err) = merge_res {
            cleanup_wt(&wt);
            handle_node_failure(store, graph, node, &err.to_string(), opts)?;
            return Ok(());
        }
    }

    store.upsert_node_run(
        &graph.plan_id,
        &node.id,
        NodeStatus::Passed,
        NodeRunPatch {
            retry_count: None,
            session_ref: final_session_ref,
            worktree_path: None,
            last_error: None,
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
            store.upsert_node_run(
                &graph.plan_id,
                &node.id,
                NodeStatus::Pending,
                NodeRunPatch {
                    retry_count: Some(current_retries + 1),
                    session_ref: None,
                    worktree_path: None,
                    last_error: Some(reason),
                },
            )?;
            store.upsert_node_run(
                &graph.plan_id,
                &target_id,
                NodeStatus::Pending,
                NodeRunPatch {
                    retry_count: None,
                    session_ref: None,
                    worktree_path: None,
                    last_error: Some(&format!("Retry triggered by '{}': {}", node.id, reason)),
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
            session_ref: None,
            worktree_path: None,
            last_error: Some(reason),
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

fn build_isolated_prompt(store: &PlanStore, graph: &PlanGraph, node: &PlanNode) -> Result<String> {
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
    if !node.inputs.is_empty() {
        prompt.push_str("\nDeclared Inputs (context-isolated):\n");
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
