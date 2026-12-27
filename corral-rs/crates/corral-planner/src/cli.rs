use crate::scheduler::{run_plan_sync, RunOptions};
use crate::schema::{E2eCase, PlanGraph};
use crate::store::{PlanStore, RunStatus};
use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use corral_core::model_profiles::{
    load_effective_profiles, rank_profiles_for_role, remove_user_profile, resolve_target,
    upsert_user_profile, ModelProfile, RankQuery,
};
use serde_json::json;
use std::collections::BTreeMap;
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
    /// Inspect full plan snapshot (graph, spec, E2E cases, node run status, session slots)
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
        reset_session: bool,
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
    /// Approve or reject a HITL gate node
    Gate {
        #[command(subcommand)]
        action: GateAction,
    },
    /// Inspect or customize shared multi-dimensional model-specialty profiles
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// Update an E2E acceptance case status (used by independent verification/audit nodes)
    Case {
        #[command(subcommand)]
        action: CaseAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum GateAction {
    /// Approve a waiting HITL gate so downstream nodes unlock
    Approve {
        plan_id: String,
        node_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        run_now: bool,
        #[arg(long, default_value_t = 2)]
        parallel: usize,
        #[arg(long)]
        no_worktree: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Reject a HITL gate with feedback and route back to producer (preserving session slot)
    Reject {
        plan_id: String,
        node_id: String,
        #[arg(long)]
        note: String,
        #[arg(long)]
        run_now: bool,
        #[arg(long, default_value_t = 2)]
        parallel: usize,
        #[arg(long)]
        no_worktree: bool,
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelsAction {
    /// List available model-specialty profiles (pass --all to include uninstalled/disabled)
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Create or override a user model-specialty profile
    Set {
        id: String,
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
        #[arg(long, value_delimiter = ',')]
        strengths: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        avoid_for: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        preconditions: Vec<String>,
        #[arg(long, default_value = "")]
        notes: String,
        #[arg(long)]
        compact: bool,
    },
    /// Remove a user override or custom profile by ID
    Remove {
        id: String,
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
        compact: bool,
    },
    /// Rank Pareto `(model × effort)` profiles for a role using hard gates, 8-axis weights,
    /// optional sparse domain bonus, heterogeneous verification bonus, and local pass-rate feedback
    Rank {
        #[arg(long)]
        role: String,
        #[arg(long)]
        domain: Option<String>,
        #[arg(long)]
        exclude_family: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        compact: bool,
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
            let warnings = graph.lint_metacognition();
            if warnings.is_empty() {
                render_json(&json!({ "ok": true, "data": summary }), compact)
            } else {
                render_json(
                    &json!({ "ok": true, "data": summary, "warnings": warnings }),
                    compact,
                )
            }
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
            reset_session,
            run_now,
            dry_run,
            parallel,
            no_worktree,
            compact,
        } => {
            let reset_nodes = store.reset_from_node(&plan_id, &node_id, reset_session)?;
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
        PlannerCommand::Gate { action } => match action {
            GateAction::Approve {
                plan_id,
                node_id,
                note,
                run_now,
                parallel,
                no_worktree,
                compact,
            } => {
                let gate = store.approve_gate(&plan_id, &node_id, note.as_deref())?;
                if run_now {
                    let outcome = run_plan_sync(
                        store,
                        &plan_id,
                        &RunOptions {
                            max_parallel: parallel.clamp(1, 8),
                            use_worktree: !no_worktree,
                            ..RunOptions::default()
                        },
                    )?;
                    render_json(
                        &json!({ "ok": true, "data": { "gate": gate, "outcome": outcome } }),
                        compact,
                    )
                } else {
                    render_json(&json!({ "ok": true, "data": { "gate": gate } }), compact)
                }
            }
            GateAction::Reject {
                plan_id,
                node_id,
                note,
                run_now,
                parallel,
                no_worktree,
                compact,
            } => {
                let reset_nodes = store.reject_gate(&plan_id, &node_id, &note)?;
                if run_now {
                    let outcome = run_plan_sync(
                        store,
                        &plan_id,
                        &RunOptions {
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
                        &json!({ "ok": true, "data": { "plan_id": plan_id, "node_id": node_id, "reset_nodes": reset_nodes } }),
                        compact,
                    )
                }
            }
        },
        PlannerCommand::Models { action } => match action {
            ModelsAction::List { all, compact } => {
                let profiles = load_effective_profiles(None, None, all)?;
                render_json(
                    &json!({ "ok": true, "data": { "profiles": profiles } }),
                    compact,
                )
            }
            ModelsAction::Set {
                id,
                runtime,
                model,
                effort,
                cost_tier,
                speed_tier,
                disabled,
                strengths,
                avoid_for,
                preconditions,
                notes,
                compact,
            } => {
                let saved = upsert_user_profile(
                    None,
                    ModelProfile {
                        id,
                        runtime,
                        model,
                        effort,
                        model_family: None,
                        cost_tier,
                        speed_tier,
                        enabled: !disabled,
                        scores: BTreeMap::new(),
                        domain_scores: BTreeMap::new(),
                        escalate_to: None,
                        strengths,
                        avoid_for,
                        preconditions,
                        notes,
                    },
                )?;
                render_json(
                    &json!({ "ok": true, "data": { "profile": saved } }),
                    compact,
                )
            }
            ModelsAction::Remove { id, compact } => {
                let removed = remove_user_profile(None, &id)?;
                render_json(
                    &json!({ "ok": true, "data": { "id": id, "removed": removed } }),
                    compact,
                )
            }
            ModelsAction::Resolve {
                hint,
                runtime,
                model,
                effort,
                compact,
            } => {
                let profiles = load_effective_profiles(None, None, false)?;
                let target = resolve_target(
                    runtime.as_deref(),
                    model.as_deref(),
                    effort.as_deref(),
                    Some(hint.as_str()),
                    None,
                    &profiles,
                );
                render_json(
                    &json!({ "ok": true, "data": { "target": target } }),
                    compact,
                )
            }
            ModelsAction::Rank {
                role,
                domain,
                exclude_family,
                all,
                compact,
            } => {
                let profiles = load_effective_profiles(None, None, all)?;
                let empirical = store.load_profile_feedback(&role).unwrap_or_default();
                let result = rank_profiles_for_role(
                    &profiles,
                    &RankQuery {
                        role,
                        domain,
                        exclude_family,
                        empirical,
                    },
                );
                render_json(&json!({ "ok": true, "data": result }), compact)
            }
        },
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
