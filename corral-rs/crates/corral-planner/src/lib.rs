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
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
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
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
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
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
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

        let reset = store.reset_from_node("plan-demo-1", "ui", false).unwrap();
        assert_eq!(reset, vec!["ui".to_string(), "audit".to_string()]);
        let runs = store.load_node_runs("plan-demo-1").unwrap();
        assert_eq!(runs.get("spec").unwrap().status, NodeStatus::Passed);
        assert_eq!(runs.get("ui").unwrap().status, NodeStatus::Pending);
        assert_eq!(runs.get("audit").unwrap().status, NodeStatus::Pending);
        // Bound e2e case on downstream 'audit' must be reset so reruns cannot reuse stale passes.
        let reloaded_cases = store.load_e2e_cases("plan-demo-1").unwrap();
        assert!(!reloaded_cases[0].passes);
        assert!(reloaded_cases[0].last_evidence.is_none());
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
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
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
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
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
                session_mode: None,
                session_slot: None,
                reset_session: false,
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
        assert!(logged.contains("run create --runtime "));
        assert!(logged.contains("[corral-planner:plan-agent/n1]"));
        assert!(logged.contains("run wait run_123 --until settled"));
        assert!(logged.contains("--no-reply-footer"));
    }

    #[cfg(unix)]
    fn write_exec_script(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn init_git_repo(repo: &std::path::Path) {
        let run_git = |args: &[&str]| {
            let out = crate::worktree::git_cmd(repo).args(args).output().unwrap();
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
        std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init"]);
    }

    #[cfg(unix)]
    #[test]
    fn session_slot_reuses_session_respects_reset_and_initiator_slot() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let bin_dir = tempdir().unwrap();
        let mock = bin_dir.path().join("mock-corral");
        let log_file = bin_dir.path().join("argv.log");
        let counter_file = bin_dir.path().join("cnt.txt");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"create\" ]; then\n  c=$(cat '{}' 2>/dev/null || echo 0)\n  c=$((c+1))\n  echo \"$c\" > '{}'\n  echo \"{{\\\"ok\\\":true,\\\"data\\\":{{\\\"run\\\":{{\\\"run_id\\\":\\\"run_c$c\\\",\\\"session_ref\\\":\\\"pi:slot_$c\\\",\\\"execution\\\":\\\"running\\\"}}}}}}\"\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"submit\" ]; then\n  c=$(cat '{}' 2>/dev/null || echo 0)\n  c=$((c+1))\n  echo \"$c\" > '{}'\n  echo \"{{\\\"ok\\\":true,\\\"data\\\":{{\\\"run\\\":{{\\\"run_id\\\":\\\"run_s$c\\\",\\\"session_ref\\\":\\\"$3\\\",\\\"execution\\\":\\\"running\\\"}}}}}}\"\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"wait\" ]; then\n  echo \"{{\\\"ok\\\":true,\\\"data\\\":{{\\\"run\\\":{{\\\"run_id\\\":\\\"$3\\\",\\\"execution\\\":\\\"completed\\\"}}}}}}\"\n  exit 0\nfi\necho '{{\"ok\":true}}'\n",
            log_file.display(),
            counter_file.display(),
            counter_file.display(),
            counter_file.display(),
            counter_file.display()
        );
        write_exec_script(&mock, &script);

        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let mk_node = |id: &str,
                       mode: Option<crate::schema::SessionMode>,
                       slot: Option<&str>,
                       reset: bool| PlanNode {
            id: id.into(),
            title: id.into(),
            kind: NodeKind::Agent,
            role: "dev".into(),
            goal: "step".into(),
            inputs: vec![],
            outputs: vec![],
            acceptance: NodeAcceptance::default(),
            skills: vec![],
            target: Some(crate::schema::NodeTarget {
                runtime: Some("pi".into()),
                ..Default::default()
            }),
            session_mode: mode,
            session_slot: slot.map(str::to_string),
            reset_session: reset,
        };
        let g = PlanGraph {
            plan_id: "plan-slot".into(),
            title: "Slot Test".into(),
            repo_path: repo.path().to_str().unwrap().into(),
            initiator_session_ref: Some("claude:init9".into()),
            nodes: vec![
                mk_node(
                    "n1",
                    Some(crate::schema::SessionMode::Slot),
                    Some("backend"),
                    false,
                ),
                mk_node(
                    "n2",
                    Some(crate::schema::SessionMode::Slot),
                    Some("backend"),
                    false,
                ),
                mk_node(
                    "n3",
                    Some(crate::schema::SessionMode::Slot),
                    Some("backend"),
                    true,
                ),
                mk_node(
                    "n4",
                    Some(crate::schema::SessionMode::Slot),
                    Some("initiator"),
                    false,
                ),
            ],
            edges: vec![
                PlanEdge {
                    from: "n1".into(),
                    to: "n2".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "n2".into(),
                    to: "n3".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "n3".into(),
                    to: "n4".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
            ],
        };
        store.save_plan(&g, None, None).unwrap();
        let outcome = run_plan_sync(
            &store,
            "plan-slot",
            &RunOptions {
                corral_bin: Some(mock.to_string_lossy().to_string()),
                use_worktree: false,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.status, RunStatus::Completed);

        let runs = store.load_node_runs("plan-slot").unwrap();
        assert_eq!(
            runs.get("n1").unwrap().session_ref.as_deref(),
            Some("pi:slot_1")
        );
        assert_eq!(
            runs.get("n2").unwrap().session_ref.as_deref(),
            Some("pi:slot_1")
        );
        assert_eq!(
            runs.get("n3").unwrap().session_ref.as_deref(),
            Some("pi:slot_3")
        );
        assert_eq!(
            runs.get("n4").unwrap().session_ref.as_deref(),
            Some("claude:init9")
        );
        assert!(runs.get("n1").unwrap().run_id.is_some());

        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("run submit pi:slot_1"));
        assert!(logged.contains("run submit claude:init9"));
        assert_eq!(logged.matches("run create ").count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn same_slot_nodes_serialize_in_scheduler() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let bin_dir = tempdir().unwrap();
        let mock = bin_dir.path().join("mock-corral");
        let events_file = bin_dir.path().join("events.log");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"create\" ]; then\n  echo \"create\" >> '{}'\n  echo '{{\"ok\":true,\"data\":{{\"run\":{{\"run_id\":\"r1\",\"session_ref\":\"pi:ser1\",\"execution\":\"running\"}}}}}}'\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"submit\" ]; then\n  echo \"submit\" >> '{}'\n  echo '{{\"ok\":true,\"data\":{{\"run\":{{\"run_id\":\"r2\",\"session_ref\":\"pi:ser1\",\"execution\":\"running\"}}}}}}'\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"wait\" ]; then\n  echo \"wait-start-$3\" >> '{}'\n  sleep 0.15\n  echo \"wait-end-$3\" >> '{}'\n  echo \"{{\\\"ok\\\":true,\\\"data\\\":{{\\\"run\\\":{{\\\"run_id\\\":\\\"$3\\\",\\\"execution\\\":\\\"completed\\\"}}}}}}\"\n  exit 0\nfi\necho '{{\"ok\":true}}'\n",
            events_file.display(),
            events_file.display(),
            events_file.display(),
            events_file.display()
        );
        write_exec_script(&mock, &script);

        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let mk = |id: &str| PlanNode {
            id: id.into(),
            title: id.into(),
            kind: NodeKind::Agent,
            role: "dev".into(),
            goal: "work".into(),
            inputs: vec![],
            outputs: vec![],
            acceptance: NodeAcceptance::default(),
            skills: vec![],
            target: Some(crate::schema::NodeTarget {
                runtime: Some("pi".into()),
                ..Default::default()
            }),
            session_mode: Some(crate::schema::SessionMode::Slot),
            session_slot: Some("shared".into()),
            reset_session: false,
        };
        let g = PlanGraph {
            plan_id: "plan-serial".into(),
            title: "Serial Slot".into(),
            repo_path: repo.path().to_str().unwrap().into(),
            initiator_session_ref: None,
            nodes: vec![mk("a"), mk("b")],
            edges: vec![],
        };
        store.save_plan(&g, None, None).unwrap();
        let outcome = run_plan_sync(
            &store,
            "plan-serial",
            &RunOptions {
                corral_bin: Some(mock.to_string_lossy().to_string()),
                max_parallel: 4,
                use_worktree: false,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.status, RunStatus::Completed);
        let ev = std::fs::read_to_string(&events_file).unwrap();
        let lines: Vec<&str> = ev.lines().collect();
        // Second node must only start after the first finishes.
        let end_r1 = lines.iter().position(|&l| l == "wait-end-r1").unwrap();
        let start_r2 = lines.iter().position(|&l| l == "wait-start-r2").unwrap();
        assert!(
            end_r1 < start_r2,
            "expected serialized execution, got {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn conflict_preserves_worktree_and_escalates_to_initiator_fusion() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        init_git_repo(repo.path());
        let bin_dir = tempdir().unwrap();
        let mock = bin_dir.path().join("mock-corral");
        let log_file = bin_dir.path().join("argv.log");
        let repo_str = repo.path().display().to_string();
        // Every node writes a conflicting line to shared.txt inside its own worktree cwd.
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"create\" ]; then\n  cwd=\"\"\n  prev=\"\"\n  for a in \"$@\"; do\n    if [ \"$prev\" = \"--cwd\" ]; then cwd=\"$a\"; fi\n    prev=\"$a\"\n  done\n  echo \"edit-from-$cwd\" > \"$cwd/shared.txt\"\n  echo '{{\"ok\":true,\"data\":{{\"run\":{{\"run_id\":\"r_node\",\"session_ref\":\"pi:w1\",\"execution\":\"running\"}}}}}}'\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"submit\" ]; then\n  echo '{{\"ok\":true,\"data\":{{\"run\":{{\"run_id\":\"r_fusion\",\"session_ref\":\"claude:boss\",\"execution\":\"running\"}}}}}}'\n  exit 0\nfi\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"wait\" ]; then\n  echo \"{{\\\"ok\\\":true,\\\"data\\\":{{\\\"run\\\":{{\\\"run_id\\\":\\\"$3\\\",\\\"execution\\\":\\\"completed\\\"}}}}}}\"\n  exit 0\nfi\necho '{{\"ok\":true}}'\n",
            log_file.display()
        );
        write_exec_script(&mock, &script);

        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let mk = |id: &str| PlanNode {
            id: id.into(),
            title: id.into(),
            kind: NodeKind::Agent,
            role: "dev".into(),
            goal: "edit shared.txt".into(),
            inputs: vec![],
            outputs: vec![],
            acceptance: NodeAcceptance::default(),
            skills: vec![],
            target: Some(crate::schema::NodeTarget {
                runtime: Some("pi".into()),
                ..Default::default()
            }),
            session_mode: Some(crate::schema::SessionMode::Fresh),
            session_slot: None,
            reset_session: false,
        };
        let g = PlanGraph {
            plan_id: "plan-conflict".into(),
            title: "Conflict".into(),
            repo_path: repo_str,
            initiator_session_ref: Some("claude:boss".into()),
            nodes: vec![mk("left"), mk("right")],
            edges: vec![],
        };
        store.save_plan(&g, None, None).unwrap();
        let outcome = run_plan_sync(
            &store,
            "plan-conflict",
            &RunOptions {
                corral_bin: Some(mock.to_string_lossy().to_string()),
                max_parallel: 2,
                use_worktree: true,
                ..RunOptions::default()
            },
        )
        .unwrap();
        // Fusion mock did not actually merge the branch, so the conflicting node must block
        // and preserve its worktree and branch intact.
        assert_eq!(outcome.status, RunStatus::Blocked);
        assert_eq!(outcome.blocked_nodes.len(), 1);
        let blocked_id = &outcome.blocked_nodes[0];
        let runs = store.load_node_runs("plan-conflict").unwrap();
        let wt_path = runs.get(blocked_id).unwrap().worktree_path.clone().unwrap();
        assert!(
            std::path::Path::new(&wt_path).exists(),
            "expected conflicted worktree preserved at {wt_path}"
        );
        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            logged.contains("run submit claude:boss"),
            "expected initiator conflict fusion escalation, got: {logged}"
        );
    }

    #[test]
    fn hitl_gate_approve_unlocks_and_reject_preserves_producer_slot() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let g = PlanGraph {
            plan_id: "plan-gate".into(),
            title: "Gate Flow".into(),
            repo_path: repo.path().to_str().unwrap().into(),
            initiator_session_ref: None,
            nodes: vec![
                PlanNode {
                    id: "build".into(),
                    title: "Build".into(),
                    kind: NodeKind::Shell,
                    role: "dev".into(),
                    goal: "true".into(),
                    inputs: vec![],
                    outputs: vec![],
                    acceptance: NodeAcceptance {
                        commands: vec!["true".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                    session_mode: Some(crate::schema::SessionMode::Slot),
                    session_slot: Some("dev-slot".into()),
                    reset_session: false,
                },
                PlanNode {
                    id: "review".into(),
                    title: "Human Review".into(),
                    kind: NodeKind::Gate,
                    role: "owner".into(),
                    goal: "Inspect output".into(),
                    inputs: vec![],
                    outputs: vec![],
                    acceptance: NodeAcceptance::default(),
                    skills: vec![],
                    target: None,
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
                },
                PlanNode {
                    id: "ship".into(),
                    title: "Ship".into(),
                    kind: NodeKind::Shell,
                    role: "release".into(),
                    goal: "true".into(),
                    inputs: vec![],
                    outputs: vec![],
                    acceptance: NodeAcceptance {
                        commands: vec!["true".into()],
                        case_ids: vec![],
                    },
                    skills: vec![],
                    target: None,
                    session_mode: None,
                    session_slot: None,
                    reset_session: false,
                },
            ],
            edges: vec![
                PlanEdge {
                    from: "build".into(),
                    to: "review".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
                PlanEdge {
                    from: "review".into(),
                    to: "ship".into(),
                    kind: EdgeKind::DependsOn,
                    max_retries: None,
                },
            ],
        };
        store.save_plan(&g, None, None).unwrap();
        store
            .upsert_plan_session(
                "plan-gate",
                "dev-slot",
                crate::store::PlanSessionPatch {
                    session_ref: Some(Some("pi:keepme")),
                    ..Default::default()
                },
            )
            .unwrap();

        let o1 = run_plan_sync(&store, "plan-gate", &RunOptions::default()).unwrap();
        assert_eq!(o1.waiting_gate_nodes, vec!["review".to_string()]);

        // Rejecting routes back to 'build' while preserving dev-slot's session_ref.
        let reset = store
            .reject_gate("plan-gate", "review", "Make header calmer")
            .unwrap();
        assert!(reset.contains(&"build".to_string()));
        let slot = store
            .get_plan_session("plan-gate", "dev-slot")
            .unwrap()
            .unwrap();
        assert_eq!(slot.session_ref.as_deref(), Some("pi:keepme"));

        let o2 = run_plan_sync(&store, "plan-gate", &RunOptions::default()).unwrap();
        assert_eq!(o2.waiting_gate_nodes, vec!["review".to_string()]);

        store
            .approve_gate("plan-gate", "review", Some("LGTM"))
            .unwrap();
        let o3 = run_plan_sync(&store, "plan-gate", &RunOptions::default()).unwrap();
        assert_eq!(o3.status, RunStatus::Completed);
        assert_eq!(o3.passed_nodes.len(), 3);
    }

    #[test]
    fn single_flight_lock_rejects_live_pid_and_recovers_dead_pid() {
        let root = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let store = PlanStore::open(root.path().to_path_buf()).unwrap();
        let g = sample_graph(repo.path().to_str().unwrap());
        store.save_plan(&g, None, None).unwrap();

        // Simulate another live PID (PID 1 is launchd/init, always alive on Unix; use self or parent).
        #[cfg(unix)]
        let other_live_pid = std::os::unix::process::parent_id();
        #[cfg(not(unix))]
        let other_live_pid = std::process::id();

        store
            .set_plan_status("plan-demo-1", RunStatus::Running)
            .unwrap();
        store
            .set_plan_owner_pid("plan-demo-1", Some(other_live_pid))
            .unwrap();
        assert!(store.is_plan_actively_running("plan-demo-1").unwrap());
        assert!(!store
            .try_claim_plan_run("plan-demo-1", std::process::id())
            .unwrap());

        // Simulate dead PID crash recovery.
        store
            .set_plan_owner_pid("plan-demo-1", Some(99_999_999))
            .unwrap();
        assert!(!store.is_plan_actively_running("plan-demo-1").unwrap());
        assert_eq!(
            store.get_summary("plan-demo-1").unwrap().status,
            RunStatus::Blocked
        );
        assert!(store
            .try_claim_plan_run("plan-demo-1", std::process::id())
            .unwrap());
        store
            .release_plan_run("plan-demo-1", RunStatus::Completed)
            .unwrap();
    }
}
