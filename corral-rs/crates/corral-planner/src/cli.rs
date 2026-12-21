use crate::scheduler::{run_plan_sync, RunOptions};
use crate::schema::{E2eCase, PlanGraph};
use crate::store::{PlanStore, RunStatus};
use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "corral planner",
    about = "Upfront ATDD/TDD & critical-path DAG planner"
)]
pub struct PlannerCli {
    #[command(subcommand)]
    pub command: PlannerCommand,
}

#[derive(Debug, Subcommand)]
pub enum PlannerCommand {
    /// Create or update a plan from plan.json (+ optional spec.md and e2e_cases.json)
    Init {
        #[arg(long)]
        plan_file: PathBuf,
        #[arg(long)]
        spec_file: Option<PathBuf>,
        #[arg(long)]
        cases_file: Option<PathBuf>,
        #[arg(long)]
        compact: bool,
    },
    /// Update an existing plan's graph, spec, or E2E cases
    Update {
        #[arg(long)]
        plan_file: PathBuf,
        #[arg(long)]
        spec_file: Option<PathBuf>,
        #[arg(long)]
        cases_file: Option<PathBuf>,
        #[arg(long)]
        compact: bool,
    },
    /// List plans (optionally filtered by initiator session ref)
    List {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect full plan snapshot (graph, spec, E2E cases, node run status)
    Status {
        plan_id: String,
        #[arg(long)]
        compact: bool,
    },
    /// Execute a plan along its DAG
    Run {
        plan_id: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value_t = 2)]
        parallel: usize,
        #[arg(long)]
        no_worktree: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Abort an active plan run
    Abort {
        plan_id: String,
        #[arg(long)]
        compact: bool,
    },
    /// Reset a node and its downstream dependents to pending, optionally running immediately
    Rerun {
        plan_id: String,
        node_id: String,
        #[arg(long)]
        run_now: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value_t = 2)]
        parallel: usize,
        #[arg(long)]
        no_worktree: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Update an E2E acceptance case status (used by independent verification/audit nodes)
    Case {
        #[command(subcommand)]
        action: CaseAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum CaseAction {
    Pass {
        plan_id: String,
        case_id: String,
        #[arg(long)]
        evidence: Option<String>,
        #[arg(long)]
        compact: bool,
    },
    Fail {
        plan_id: String,
        case_id: String,
        #[arg(long)]
        evidence: Option<String>,
        #[arg(long)]
        compact: bool,
    },
}

pub fn dispatch_args(args: &[String]) -> Result<String> {
    let mut argv = vec!["corral-planner".to_string()];
    argv.extend(args.iter().cloned());
    let parsed = PlannerCli::try_parse_from(argv)?;
    let store = PlanStore::default_root()?;
    execute_command(&store, parsed.command)
}

pub fn execute_command(store: &PlanStore, command: PlannerCommand) -> Result<String> {
    match command {
        PlannerCommand::Init {
            plan_file,
            spec_file,
            cases_file,
            compact,
        }
        | PlannerCommand::Update {
            plan_file,
            spec_file,
            cases_file,
            compact,
        } => {
            let graph: PlanGraph = serde_json::from_str(&fs::read_to_string(&plan_file)?)?;
            let spec = match spec_file {
                Some(p) => Some(fs::read_to_string(p)?),
                None => None,
            };
            let cases: Option<Vec<E2eCase>> = match cases_file {
                Some(p) => Some(serde_json::from_str(&fs::read_to_string(p)?)?),
                None => None,
            };
            let summary = store.save_plan(&graph, spec.as_deref(), cases.as_deref())?;
            render_json(&json!({ "ok": true, "data": summary }), compact)
        }
        PlannerCommand::List { session, compact } => {
            let plans = store.list_plans(session.as_deref())?;
            render_json(&json!({ "ok": true, "data": { "plans": plans } }), compact)
        }
        PlannerCommand::Status { plan_id, compact } => {
            let snap = store.snapshot(&plan_id)?;
            render_json(&json!({ "ok": true, "data": snap }), compact)
        }
        PlannerCommand::Run {
            plan_id,
            dry_run,
            parallel,
            no_worktree,
            compact,
        } => {
            let outcome = run_plan_sync(
                store,
                &plan_id,
                &RunOptions {
                    dry_run,
                    max_parallel: parallel.clamp(1, 8),
                    use_worktree: !no_worktree,
                    ..RunOptions::default()
                },
            )?;
            render_json(&json!({ "ok": true, "data": outcome }), compact)
        }
        PlannerCommand::Abort { plan_id, compact } => {
            store.set_plan_status(&plan_id, RunStatus::Aborted)?;
            render_json(
                &json!({ "ok": true, "data": { "plan_id": plan_id, "status": "aborted" } }),
                compact,
            )
        }
        PlannerCommand::Rerun {
            plan_id,
            node_id,
            run_now,
            dry_run,
            parallel,
            no_worktree,
            compact,
        } => {
            let reset_nodes = store.reset_from_node(&plan_id, &node_id)?;
            if run_now {
                let outcome = run_plan_sync(
                    store,
                    &plan_id,
                    &RunOptions {
                        dry_run,
                        max_parallel: parallel.clamp(1, 8),
                        use_worktree: !no_worktree,
                        ..RunOptions::default()
                    },
                )?;
                render_json(
                    &json!({ "ok": true, "data": { "reset_nodes": reset_nodes, "outcome": outcome } }),
                    compact,
                )
            } else {
                render_json(
                    &json!({ "ok": true, "data": { "plan_id": plan_id, "reset_nodes": reset_nodes } }),
                    compact,
                )
            }
        }
        PlannerCommand::Case { action } => match action {
            CaseAction::Pass {
                plan_id,
                case_id,
                evidence,
                compact,
            } => {
                let updated = store.set_case_result(&plan_id, &case_id, true, evidence)?;
                render_json(&json!({ "ok": true, "data": updated }), compact)
            }
            CaseAction::Fail {
                plan_id,
                case_id,
                evidence,
                compact,
            } => {
                let updated = store.set_case_result(&plan_id, &case_id, false, evidence)?;
                render_json(&json!({ "ok": true, "data": updated }), compact)
            }
        },
    }
}

fn render_json(val: &serde_json::Value, compact: bool) -> Result<String> {
    if compact {
        serde_json::to_string(val).map_err(|e| anyhow!(e))
    } else {
        serde_json::to_string_pretty(val).map_err(|e| anyhow!(e))
    }
}
