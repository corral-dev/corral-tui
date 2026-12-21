pub mod cli;
pub mod scheduler;
pub mod schema;
pub mod store;
pub mod worktree;

#[cfg(test)]
mod tests {
    use crate::scheduler::{run_plan_sync, RunOptions};
    use crate::schema::{
        E2eCase, EdgeKind, NodeAcceptance, NodeKind, PlanEdge, PlanGraph, PlanNode,
    };
    use crate::store::{NodeStatus, PlanStore, RunStatus};
    use tempfile::tempdir;

    fn sample_graph(repo: &str) -> PlanGraph {
        PlanGraph {
            plan_id: "plan-demo-1".to_string(),
            title: "Build Corral Planner".to_string(),
            repo_path: repo.to_string(),
            initiator_session_ref: None,
            nodes: vec![
                PlanNode {
                    id: "spec".into(),
                    title: "Architecture & Spec".into(),
                    kind: NodeKind::Shell,
                    role: "architect".into(),
                    goal: "true".into(),
                    inputs: vec![],
                    outputs: vec!["spec.md".into()],
                    acceptance: NodeAcceptance {
                        commands: vec!["true".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                },
                PlanNode {
                    id: "ui".into(),
                    title: "WebView Canvas".into(),
                    kind: NodeKind::Shell,
                    role: "ui-designer".into(),
                    goal: "true".into(),
                    inputs: vec!["spec.md".into()],
                    outputs: vec!["dist/index.html".into()],
                    acceptance: NodeAcceptance {
                        commands: vec!["true".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                },
                PlanNode {
                    id: "audit".into(),
                    title: "E2E Audit".into(),
                    kind: NodeKind::Shell,
                    role: "evaluator".into(),
                    goal: "true".into(),
                    inputs: vec!["dist/index.html".into()],
                    outputs: vec![],
                    acceptance: NodeAcceptance {
                        commands: vec!["true".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                },
            ],
            edges: vec![
                PlanEdge {
                    from: "spec".into(),
                    to: "ui".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "ui".into(),
                    to: "audit".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "audit".into(),
                    to: "ui".into(),
                    kind: EdgeKind::OnFail,
                    max_retries: Some(2),
                },
            ],
        }
    }

    #[test]
    fn validates_dag_allows_on_fail_feedback_and_rejects_depends_on_cycle() {
        let dir = tempdir().unwrap();
        let mut g = sample_graph(dir.path().to_str().unwrap());
        assert!(g.validate().is_ok());

        g.edges.push(PlanEdge {
            from: "audit".into(),
            to: "spec".into(),
            kind: EdgeKind::DependsOn,
            max_retries: None,
        });
        assert!(g.validate().is_err());
    }

    #[test]
    fn store_case_mutation_and_shell_dag_execution_and_rerun() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let g = sample_graph(repo.path().to_str().unwrap());
        let cases = vec![E2eCase {
            id: "e2e-01".into(),
            node_id: "audit".into(),
            category: "functional".into(),
            description: "Canvas renders nodes".into(),
            steps: vec!["Open canvas".into(), "Verify 3 nodes".into()],
            passes: false,
            last_evidence: None,
        }];

        store.save_plan(&g, Some("# Spec"), Some(&cases)).unwrap();
        let updated = store
            .set_case_result("plan-demo-1", "e2e-01", true, Some("verified".into()))
            .unwrap();
        assert!(updated.passes);

        let outcome = run_plan_sync(&store, "plan-demo-1", &RunOptions::default()).unwrap();
        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(outcome.passed_nodes.len(), 3);

        let reset = store.reset_from_node("plan-demo-1", "ui").unwrap();
        assert_eq!(reset, vec!["ui".to_string(), "audit".to_string()]);
        let runs = store.load_node_runs("plan-demo-1").unwrap();
        assert_eq!(runs.get("spec").unwrap().status, NodeStatus::Passed);
        assert_eq!(runs.get("ui").unwrap().status, NodeStatus::Pending);
        assert_eq!(runs.get("audit").unwrap().status, NodeStatus::Pending);
    }

    #[test]
    fn bounded_on_fail_retry_exhausts_into_blocked() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let mut g = sample_graph(repo.path().to_str().unwrap());
        g.nodes[2].acceptance.commands = vec!["exit 1".into()];
        store.save_plan(&g, None, None).unwrap();

        let outcome = run_plan_sync(&store, "plan-demo-1", &RunOptions::default()).unwrap();
        assert_eq!(outcome.status, RunStatus::Blocked);
        assert_eq!(outcome.blocked_nodes, vec!["audit".to_string()]);
        let runs = store.load_node_runs("plan-demo-1").unwrap();
        assert_eq!(runs.get("audit").unwrap().retry_count, 2);
    }

    #[test]
    fn summary_populates_node_and_e2e_counts() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let g = sample_graph(repo.path().to_str().unwrap());
        let cases = vec![
            E2eCase {
                id: "e2e-01".into(),
                node_id: "audit".into(),
                category: "functional".into(),
                description: "first".into(),
                steps: vec![],
                passes: true,
                last_evidence: None,
            },
            E2eCase {
                id: "e2e-02".into(),
                node_id: "audit".into(),
                category: "functional".into(),
                description: "second".into(),
                steps: vec![],
                passes: false,
                last_evidence: None,
            },
        ];
        store.save_plan(&g, None, Some(&cases)).unwrap();
        let s0 = store.get_summary("plan-demo-1").unwrap();
        assert_eq!(s0.node_count, 3);
        assert_eq!(s0.passed_nodes, 0);
        assert_eq!(s0.e2e_total, 2);
        assert_eq!(s0.e2e_passed, 1);

        let listed = store.list_plans(None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_count, 3);
        assert_eq!(listed[0].e2e_passed, 1);

        run_plan_sync(&store, "plan-demo-1", &RunOptions::default()).unwrap();
        let s1 = store.get_summary("plan-demo-1").unwrap();
        assert_eq!(s1.passed_nodes, 3);
    }

    #[test]
    fn worktree_merge_auto_commits_uncommitted_edits() {
        let repo = tempdir().unwrap();
        let wt_root = tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let out = crate::worktree::git_cmd(repo.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@local"]);
        std::fs::write(repo.path().join("README.md"), "init\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init"]);

        let handle =
            crate::worktree::create_worktree(repo.path(), wt_root.path(), "plan-wt", "node-a")
                .unwrap();
        std::fs::write(handle.worktree_path.join("feature.txt"), "hello\n").unwrap();
        crate::worktree::merge_and_cleanup(&handle).unwrap();

        let merged = std::fs::read_to_string(repo.path().join("feature.txt")).unwrap();
        assert_eq!(merged, "hello\n");
        assert!(!handle.worktree_path.exists());
    }

    #[test]
    fn parallel_wave_runs_ready_shell_nodes_concurrently() {
        use std::time::Instant;
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let g = PlanGraph {
            plan_id: "plan-par".into(),
            title: "Parallel".into(),
            repo_path: repo.path().to_str().unwrap().into(),
            initiator_session_ref: None,
            nodes: vec![
                PlanNode {
                    id: "a".into(),
                    title: "A".into(),
                    kind: NodeKind::Shell,
                    role: "worker".into(),
                    goal: "sleep 0.35".into(),
                    inputs: vec![],
                    outputs: vec![],
                    acceptance: NodeAcceptance {
                        commands: vec!["sleep 0.35".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                },
                PlanNode {
                    id: "b".into(),
                    title: "B".into(),
                    kind: NodeKind::Shell,
                    role: "worker".into(),
                    goal: "sleep 0.35".into(),
                    inputs: vec![],
                    outputs: vec![],
                    acceptance: NodeAcceptance {
                        commands: vec!["sleep 0.35".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                },
            ],
            edges: vec![],
        };
        store.save_plan(&g, None, None).unwrap();
        let start = Instant::now();
        let outcome = run_plan_sync(
            &store,
            "plan-par",
            &RunOptions {
                max_parallel: 2,
                ..RunOptions::default()
            },
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(outcome.status, RunStatus::Completed);
        assert!(
            elapsed.as_millis() < 620,
            "expected concurrent execution (<620ms), got {:?}",
            elapsed
        );
    }

    #[cfg(unix)]
    #[test]
    fn agent_node_uses_run_create_and_wait_and_persists_session_ref() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let bin_dir = tempdir().unwrap();
        let mock = bin_dir.path().join("mock-corral");
        let log_file = bin_dir.path().join("argv.log");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"create\" ]; then\n  echo '{{\"ok\":true,\"data\":{{\"status\":\"created\",\"session_id\":\"ses_abc\",\"run\":{{\"run_id\":\"run_123\",\"session_ref\":\"pi:mock1234\",\"execution\":\"running\"}}}}}}'\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"wait\" ]; then\n  echo '{{\"ok\":true,\"data\":{{\"run\":{{\"run_id\":\"run_123\",\"session_ref\":\"pi:mock1234\",\"execution\":\"completed\"}}}}}}'\n  exit 0\nfi\necho '{{\"ok\":true}}'\n",
            log_file.display()
        );
        std::fs::write(&mock, script).unwrap();
        let mut perms = std::fs::metadata(&mock).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock, perms).unwrap();

        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let g = PlanGraph {
            plan_id: "plan-agent".into(),
            title: "Agent Mock".into(),
            repo_path: repo.path().to_str().unwrap().into(),
            initiator_session_ref: Some("antigravity:init1".into()),
            nodes: vec![PlanNode {
                id: "n1".into(),
                title: "Build".into(),
                kind: NodeKind::Agent,
                role: "engineer".into(),
                goal: "Do thing".into(),
                inputs: vec![],
                outputs: vec![],
                acceptance: NodeAcceptance {
                    commands: vec!["true".into()],
                    case_ids: vec![],
                },
                skills: vec![],
                target: None,
            }],
            edges: vec![],
        };
        store.save_plan(&g, None, None).unwrap();
        let outcome = run_plan_sync(
            &store,
            "plan-agent",
            &RunOptions {
                corral_bin: Some(mock.to_string_lossy().to_string()),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.status, RunStatus::Completed);
        let runs = store.load_node_runs("plan-agent").unwrap();
        assert_eq!(
            runs.get("n1").unwrap().session_ref.as_deref(),
            Some("pi:mock1234")
        );
        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("run create --runtime pi --cwd"));
        assert!(logged.contains("[corral-planner:plan-agent/n1]"));
        assert!(logged.contains("run wait run_123 --until settled"));
        assert!(logged.contains("--no-reply-footer"));
    }
}
