#[allow(unused_imports)]
use crate::*;

pub(crate) fn dispatch_command(command: Commands) -> Result<()> {
    match command {
        Commands::Version {
            json: as_json,
            compact,
        } => {
            if as_json || compact {
                print_json(
                    &ok_envelope(
                        json!({
                            "package": "corral-rs",
                            "version": env!("CARGO_PKG_VERSION"),
                            "implementation": "rust",
                            "embedded": [
                                "corral-core",
                                "corral-daemon",
                                "corral-remote",
                                "seshkit-core",
                                "seshctl-core"
                            ],
                        }),
                        None,
                    ),
                    compact,
                );
            } else {
                println!(
                    "corral-rs {} (rust: corral-core + corral-daemon + corral-remote + seshkit-core + seshctl-core)",
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
        Commands::Doctor {
            json: as_json,
            compact,
        } => {
            let runtimes = detect_installed_runtimes();
            let hosted = list_hosted_tmux_sessions();
            let active_runs = load_active_runs();
            let tui_bin = find_tui_binary();
            let payload = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "cache_dir": cache_dir(),
                "control_root": control_root(),
                "snapshot_exists": sidebar_snapshot_path().is_file(),
                "control_db_exists": control_root().join("runs.sqlite3").is_file(),
                "hosted_tmux_sessions": hosted.len(),
                "active_delegated_runs": active_runs.len(),
                "tui_binary": tui_bin,
                "runtimes": runtimes,
            });
            if as_json || compact {
                print_json(&ok_envelope(payload, None), compact);
            } else {
                println!("corral-rs {} doctor", env!("CARGO_PKG_VERSION"));
                println!("  cache_dir            : {}", cache_dir().display());
                println!("  control_root         : {}", control_root().display());
                println!("  hosted tmux sessions : {}", hosted.len());
                println!("  active A2A runs      : {}", active_runs.len());
                println!(
                    "  corral-tui-rs        : {}",
                    tui_bin
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "not found".to_string())
                );
                let mut rts: Vec<_> = runtimes.into_iter().collect();
                rts.sort_by(|a, b| a.0.cmp(&b.0));
                for (rt, avail) in rts {
                    println!(
                        "  runtime {:<12} : {}",
                        rt,
                        if avail { "available" } else { "missing" }
                    );
                }
            }
        }
        Commands::Scan {
            limit,
            runtime,
            out,
            write,
            json: as_json,
        } => {
            let runtimes_filter = runtime.map(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
            let cfg = ScanConfig {
                limit_per_runtime: limit,
                runtimes_filter,
                ..Default::default()
            };
            let t0 = Instant::now();
            let snap = scan_sidebar_snapshot(&cfg);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let written_path = if write || out.is_some() {
                let target = out.unwrap_or_else(sidebar_snapshot_path);
                snap.write_atomic(&target)?;
                Some(target)
            } else {
                None
            };

            let by_runtime: serde_json::Map<String, serde_json::Value> = snap
                .sessions
                .iter()
                .map(|(k, v)| (k.clone(), json!(v.len())))
                .collect();

            if as_json {
                print_json(
                    &ok_envelope(
                        json!({
                            "total_sessions": snap.total_sessions(),
                            "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
                            "by_runtime": by_runtime,
                            "written_to": written_path,
                        }),
                        None,
                    ),
                    false,
                );
            } else {
                println!(
                    "Scanned {} sessions across {} runtimes in {:.1} ms",
                    snap.total_sessions(),
                    snap.sessions.len(),
                    elapsed_ms
                );
                for (rt, list) in &snap.sessions {
                    println!("  {:<12} {}", rt, list.len());
                }
                if let Some(p) = written_path {
                    println!("Wrote atomic snapshot -> {}", p.display());
                }
            }
        }
        Commands::Peers {
            project,
            active,
            runtime,
            files,
            recent,
            limit,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_peers(
                project, active, runtime, files, recent, limit, format, as_json, compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::List(ListArgs {
            runtime,
            project,
            cwd,
            status,
            since,
            until,
            top,
            limit,
            live,
            keepalive,
            include_hidden,
            fresh,
            out,
            format,
            json: as_json,
            compact,
            fields,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_list(
                runtime,
                project,
                cwd,
                status,
                since,
                until,
                top,
                limit,
                live,
                keepalive,
                include_hidden,
                fresh,
                out,
                format,
                as_json,
                compact,
                fields,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Recall(RecallArgs {
            query,
            index,
            status,
            lexical_only,
            force,
            no_download,
            mode,
            top,
            chunks,
            runtime,
            project,
            since,
            until,
            pitfalls,
            format,
            json: as_json,
            compact,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = recall::cmd_recall(
                query,
                index,
                status,
                lexical_only,
                force,
                no_download,
                mode,
                top,
                chunks,
                runtime,
                project,
                since,
                until,
                pitfalls,
                format,
                as_json,
                compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Search(SearchArgs {
            keywords,
            any,
            deep,
            scope,
            runtime,
            project,
            since,
            until,
            top,
            limit,
            live,
            keepalive,
            include_hidden,
            fresh,
            out,
            format,
            json: as_json,
            compact,
            fields,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_search(
                keywords,
                any,
                deep,
                scope,
                runtime,
                project,
                since,
                until,
                top,
                limit,
                live,
                keepalive,
                include_hidden,
                fresh,
                out,
                format,
                as_json,
                compact,
                fields,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Show {
            session_ref,
            top,
            full,
            out,
            format,
            json: as_json,
            compact,
            fields,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_show(
                session_ref,
                top,
                full,
                out,
                format,
                as_json,
                compact,
                fields,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Share {
            session_ref,
            events,
            grep,
            top,
            max_chars,
            out,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_share(
                session_ref,
                events,
                grep,
                top,
                max_chars,
                out,
                format,
                as_json,
                compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Link {
            session_ref,
            no_host,
            view,
            split,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res =
                queries::cmd_link(session_ref, no_host, view, split, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Open {
            target,
            no_host,
            view,
            split,
            dry_run,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_open(
                target, no_host, view, split, dry_run, format, as_json, compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Export(ExportArgs {
            runtime,
            project,
            cwd,
            status,
            since,
            until,
            limit,
            out,
            format,
            json: as_json,
            compact,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_export(
                runtime, project, cwd, status, since, until, limit, out, format, as_json, compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::Context {
            session,
            project,
            since,
            top,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_context(session, project, since, top, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Describe {
            targets,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_describe(targets, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Diagnose {
            session_ref,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = queries::cmd_diagnose(session_ref, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Run { sub } => match sub {
            RunCommands::List {
                target,
                active,
                mine,
                limit,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_list(target, active, mine, limit, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Submit(RunSubmitArgs {
                target,
                prompt,
                prompt_file,
                idempotency_key,
                if_version,
                on_busy,
                queue_timeout,
                allow_concurrent,
                reply_to,
                new_chain,
                task_ref,
                dry_run,
                from_agent,
                no_reply_footer,
                format,
                json: as_json,
                compact,
            }) => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_submit(
                    target,
                    prompt,
                    prompt_file,
                    idempotency_key,
                    if_version,
                    on_busy,
                    queue_timeout,
                    allow_concurrent,
                    reply_to,
                    new_chain,
                    task_ref,
                    from_agent,
                    no_reply_footer,
                    dry_run,
                    format,
                    as_json,
                    compact,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Create(RunCreateArgs {
                runtime,
                cwd,
                model,
                effort,
                prompt,
                prompt_file,
                idempotency_key,
                task_ref,
                from_agent,
                no_reply_footer,
                dry_run,
                format,
                json: as_json,
                compact,
                runtime_args,
            }) => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_create(
                    runtime,
                    cwd,
                    model,
                    effort,
                    prompt,
                    prompt_file,
                    idempotency_key,
                    task_ref,
                    from_agent,
                    no_reply_footer,
                    dry_run,
                    format,
                    as_json,
                    compact,
                    runtime_args,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Wait {
                run_ids,
                until,
                timeout,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_wait(run_ids, until, timeout, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Status {
                run_ids,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_status(run_ids, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Events {
                run_id,
                after,
                top,
                tail,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_events(run_id, after, top, tail, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Result {
                run_id,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_result(run_id, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Answer {
                run_id,
                request_id,
                answers_json,
                if_version,
                idempotency_key,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_answer(
                    run_id,
                    request_id,
                    answers_json,
                    if_version,
                    idempotency_key,
                    runs::RunOutputOpts {
                        format,
                        json: as_json,
                        compact,
                    },
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Message {
                run_id,
                prompt,
                prompt_file,
                if_version,
                idempotency_key,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_message(
                    run_id,
                    prompt,
                    prompt_file,
                    if_version,
                    idempotency_key,
                    runs::RunOutputOpts {
                        format,
                        json: as_json,
                        compact,
                    },
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Interrupt {
                run_id,
                if_version,
                idempotency_key,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_interrupt(
                    run_id,
                    if_version,
                    idempotency_key,
                    format,
                    as_json,
                    compact,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Withdraw {
                run_id,
                message_id,
                if_version,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_withdraw(
                    run_id, message_id, if_version, format, as_json, compact,
                );
                handle_cli_result(res, err_json, compact);
            }
            RunCommands::Recover {
                run_id,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                let res = runs::cmd_run_recover(run_id, format, as_json, compact);
                handle_cli_result(res, err_json, compact);
            }
        },
        Commands::Runs {
            format,
            json: as_json,
            compact,
        } => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = runs::cmd_run_list(None, true, false, 50, format, as_json, compact);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Send(SendArgs {
            target,
            message,
            prompt,
            prompt_file,
            ask,
            no_report_back,
            no_reply_footer,
            on_busy,
            queue_timeout,
            reply_to,
            new_chain,
            from_agent,
            idempotency_key,
            dry_run,
            format,
            json: as_json,
            compact,
        }) => {
            let err_json = json_errors(format.as_deref(), as_json, compact);
            let res = runs::cmd_send(
                target,
                prompt.or(message),
                prompt_file,
                ask,
                no_report_back,
                no_reply_footer,
                on_busy,
                queue_timeout,
                reply_to,
                new_chain,
                from_agent,
                idempotency_key,
                dry_run,
                format,
                as_json,
                compact,
            );
            handle_cli_result(res, err_json, compact);
        }
        Commands::A2a { sub } => match sub {
            A2aCommands::Status {
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_status(format, as_json, compact),
                    err_json,
                    compact,
                );
            }
            A2aCommands::Ledger {
                hours,
                limit,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_ledger(hours, limit, format, as_json, compact),
                    err_json,
                    compact,
                );
            }
            A2aCommands::Pause {
                reason,
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_pause(reason, format, as_json, compact),
                    err_json,
                    compact,
                );
            }
            A2aCommands::Resume {
                format,
                json: as_json,
                compact,
            } => {
                let err_json = json_errors(format.as_deref(), as_json, compact);
                handle_cli_result(
                    runs::cmd_a2a_resume(format, as_json, compact),
                    err_json,
                    compact,
                );
            }
        },
        Commands::Memory { sub } => {
            if let Err(err) = memory_cli::run_memory_command(sub) {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
        Commands::Coco { sub } => {
            if let Err(err) = coco_cli::run_coco_command(sub) {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
        Commands::Plugin { sub } => {
            let (res, err_json, compact) = dispatch_plugin(sub);
            handle_cli_result(res, err_json, compact);
        }
        Commands::Models { sub } => {
            dispatch_models(sub);
        }
        Commands::Runtime { sub } => {
            dispatch_runtime(sub);
        }
        Commands::Flex { args } => {
            handle_cli_result(runs::cmd_flex(&args), false, false);
        }
        Commands::Internal { sub } => match sub {
            InternalCommands::PlannerDispatch { args } => {
                match corral_planner::cli::dispatch_args(&args) {
                    Ok(output) => {
                        if !output.is_empty() {
                            println!("{output}");
                        }
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        std::process::exit(1);
                    }
                }
            }
            InternalCommands::A2aDispatch { args } => {
                let mut full = vec!["corral".to_string()];
                if args
                    .first()
                    .is_some_and(|a| matches!(a.as_str(), "status" | "ledger" | "pause" | "resume"))
                {
                    full.push("a2a".to_string());
                }
                full.extend(args.clone());
                match Cli::try_parse_from(full) {
                    Ok(parsed) => {
                        if let Some(cmd) = parsed.command {
                            return dispatch_command(cmd);
                        }
                    }
                    Err(_) => {
                        let code = corral_core::a2a::dispatch_a2a(&args)?;
                        if code != 0 {
                            std::process::exit(code);
                        }
                    }
                }
            }
            InternalCommands::ClaudeModelEvent { ident, id } => {
                corral_core::model_switch::claude_hook::receive(&ident, &id)
            }
            InternalCommands::CodexProxy { args } => {
                let code = corral_core::codex_proxy::run_codex_proxy(&args)?;
                if code != 0 {
                    std::process::exit(code);
                }
            }
            InternalCommands::RunSupervisor { run_id } => {
                handle_cli_result(supervisor::run_supervisor_main(&run_id), true, false);
            }
            InternalCommands::Lease { sub } => {
                handle_cli_result(dispatch_internal_lease(sub), true, false);
            }
            InternalCommands::Hidden { sub } => {
                handle_cli_result(dispatch_internal_hidden(sub), true, false);
            }
        },
        Commands::Control { sub } => match sub {
            ControlCommands::PlanCreate {
                runtime,
                cwd,
                json: as_json,
            } => {
                let planned = corral_core::custom_runtimes::plan_runtime_create(
                    None,
                    &runtime,
                    &cwd,
                    None,
                    None,
                    &[],
                )?;
                if as_json {
                    print_json(
                        &ok_envelope(
                            json!({
                                "runtime": planned.base_runtime,
                                "custom_runtime": planned.custom_runtime,
                                "model": planned.model,
                                "effort": planned.effort,
                                "argv": planned.argv,
                            }),
                            None,
                        ),
                        false,
                    );
                } else {
                    println!("{}", planned.argv.join(" "));
                }
            }
            ControlCommands::PlanResume {
                runtime,
                session_id,
                path,
                cwd,
                json: as_json,
            } => {
                let Some(argv) = build_resume_argv(&runtime, &session_id, &path, &cwd) else {
                    bail!("unsupported runtime or resume parameters: {runtime}");
                };
                if as_json {
                    print_json(&ok_envelope(json!({ "argv": argv }), None), false);
                } else {
                    println!("{}", argv.join(" "));
                }
            }
        },
        Commands::Daemon {
            once,
            interval_secs,
            limit,
            out,
            attention_db,
            no_attention,
            json: as_json,
        } => {
            let cfg = DaemonConfig {
                snapshot_path: out.unwrap_or_else(sidebar_snapshot_path),
                attention_db_path: attention_db.unwrap_or_else(attention_db_path),
                interval: Duration::from_secs(interval_secs.max(1)),
                limit_per_runtime: limit,
                write_attention: !no_attention,
                ..Default::default()
            };
            if once {
                let mut last_hash = None;
                let stats = run_once(&cfg, &mut last_hash)?;
                if as_json {
                    print_json(&ok_envelope(json!(stats), None), false);
                } else {
                    println!(
                        "corral-daemon tick: {} sessions, {} active A2A runs, {} attention updates, snapshot_written={} ({:.1} ms)",
                        stats.total_sessions,
                        stats.active_runs,
                        stats.attention_updated,
                        stats.snapshot_written,
                        stats.elapsed_ms
                    );
                }
            } else {
                let stop = Arc::new(AtomicBool::new(false));
                run_loop(&cfg, stop)?;
            }
        }
        Commands::Gateway {
            host,
            port,
            bridge_socket,
            worker_heartbeat_timeout_secs,
            worker_argv,
        } => {
            let cfg = GatewayConfig {
                listen_host: host,
                local_port: port,
                bridge_socket: bridge_socket
                    .unwrap_or_else(|| cache_dir().join("remote-bridge.sock")),
                version: env!("CARGO_PKG_VERSION").to_string(),
                worker_argv,
                worker_heartbeat_timeout_secs,
                discovery_json: None,
            };
            run_gateway_blocking(cfg).map_err(anyhow::Error::msg)?;
        }
        Commands::Worker {
            bridge_socket,
            heartbeat_secs,
        } => {
            let cfg = WorkerConfig::plaintext(
                bridge_socket.unwrap_or_else(|| cache_dir().join("remote-bridge.sock")),
                Duration::from_secs(heartbeat_secs.max(1)),
                env!("CARGO_PKG_VERSION").to_string(),
            );
            run_worker_blocking(cfg).map_err(anyhow::Error::msg)?;
        }
        Commands::Reclaim {
            dry_run,
            max_idle_secs,
            json: as_json,
        } => {
            let mut cfg = ReclaimConfig {
                dry_run,
                ..Default::default()
            };
            if let Some(secs) = max_idle_secs {
                cfg.max_idle_secs = Some(secs);
            }
            let report = reclaim_hosted_sessions(&cfg)?;
            if as_json {
                print_json(&ok_envelope(json!(report), None), false);
            } else {
                println!(
                    "Reclaim (dry_run={}): inspected={}, protected={}, candidates={}",
                    report.dry_run,
                    report.inspected,
                    report.protected,
                    report.candidates.len()
                );
                for c in &report.candidates {
                    println!(
                        "  {} ({}) reason={} killed={}",
                        c.tmux_name, c.socket, c.reason, c.killed
                    );
                }
            }
        }
        Commands::Remote { sub } => {
            let (res, as_json, compact) = dispatch_remote(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Plan { sub } => {
            let (res, as_json, compact) = dispatch_plan(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Cache { sub } => {
            let (res, as_json, compact) = dispatch_cache(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Shim { sub } => {
            let (res, as_json, compact) = dispatch_shim(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::Skills { sub } => {
            let (res, as_json, compact) = dispatch_skills(sub);
            handle_cli_result(res, as_json, compact);
        }
        Commands::RemoteStatus {
            json: as_json,
            compact,
        } => {
            let res = cmd_status(as_json, compact);
            handle_cli_result(res, as_json, compact);
        }
        Commands::RemotePair {
            mode,
            ttl_secs,
            json: as_json,
            compact,
        } => {
            let res = cmd_pair(false, mode, ttl_secs, false, as_json, compact);
            handle_cli_result(res, as_json, compact);
        }
        Commands::AcpBroker { action } => {
            #[cfg(not(unix))]
            {
                let _ = action;
                anyhow::bail!("independent ACP broker is only supported on Unix platforms");
            }
            #[cfg(unix)]
            {
                match action {
                    AcpBrokerAction::Serve { socket, no_warm } => {
                        let sock =
                            socket.unwrap_or_else(corral_remote::acp_broker::broker_socket_path);
                        let stop_flag = Arc::new(AtomicBool::new(false));
                        let stop_for_sig = stop_flag.clone();
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?;
                        let sig_handle = std::thread::Builder::new()
                            .name("corral-acp-broker-sig".to_string())
                            .spawn(move || {
                                rt.block_on(async move {
                                    let mut sigterm = tokio::signal::unix::signal(
                                        tokio::signal::unix::SignalKind::terminate(),
                                    )
                                    .ok();
                                    tokio::select! {
                                        _ = tokio::signal::ctrl_c() => {}
                                        _ = async {
                                            if let Some(ref mut s) = sigterm {
                                                s.recv().await;
                                            } else {
                                                std::future::pending::<()>().await;
                                            }
                                        } => {}
                                    }
                                    stop_for_sig.store(true, std::sync::atomic::Ordering::SeqCst);
                                });
                            });
                        let res = corral_remote::acp_broker::run_broker_server(
                            &sock,
                            !no_warm,
                            stop_flag.clone(),
                        );
                        stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        let _ = sig_handle;
                        if let Err(e) = res {
                            anyhow::bail!("{e}");
                        }
                    }
                    AcpBrokerAction::Status {
                        socket,
                        json: as_json,
                        compact,
                    } => {
                        let sock =
                            socket.unwrap_or_else(corral_remote::acp_broker::broker_socket_path);
                        let status = corral_remote::acp_broker::query_broker_status(&sock);
                        if as_json || compact {
                            print_json(&ok_envelope(serde_json::to_value(&status)?, None), compact);
                        } else if status.running {
                            println!(
                                "corral acp-broker running (pid={}, version={}, warm={}, active={}, socket={})",
                                status.broker_pid.unwrap_or(0),
                                status.version.as_deref().unwrap_or("unknown"),
                                status.warm_sessions.len(),
                                status.active_keys.len(),
                                status.socket_path
                            );
                        } else {
                            println!(
                                "corral acp-broker not running (socket={})",
                                status.socket_path
                            );
                        }
                    }
                    AcpBrokerAction::Ensure {
                        socket,
                        json: as_json,
                        compact,
                    } => {
                        let sock =
                            socket.unwrap_or_else(corral_remote::acp_broker::broker_socket_path);
                        let exe = std::env::current_exe()
                            .ok()
                            .map(|p| remote_cli::stable_corral_exe(&p));
                        match corral_remote::acp_broker::ensure_broker_running(
                            &sock,
                            exe.as_deref(),
                        ) {
                            Ok(pid) => {
                                if as_json || compact {
                                    print_json(
                                        &ok_envelope(
                                            serde_json::json!({
                                                "running": true,
                                                "broker_pid": pid,
                                                "socket_path": sock.display().to_string(),
                                            }),
                                            None,
                                        ),
                                        compact,
                                    );
                                } else {
                                    println!(
                                        "corral acp-broker running (pid={pid}, socket={})",
                                        sock.display()
                                    );
                                }
                            }
                            Err(e) => anyhow::bail!("{e}"),
                        }
                    }
                    AcpBrokerAction::Stop {
                        socket,
                        force,
                        json: as_json,
                        compact,
                    } => {
                        let sock =
                            socket.unwrap_or_else(corral_remote::acp_broker::broker_socket_path);
                        match corral_remote::acp_broker::request_broker_shutdown(&sock, force) {
                            Ok(()) => {
                                if as_json || compact {
                                    print_json(
                                        &ok_envelope(
                                            serde_json::json!({
                                                "stopped": true,
                                                "socket_path": sock.display().to_string(),
                                            }),
                                            None,
                                        ),
                                        compact,
                                    );
                                } else {
                                    println!(
                                        "corral acp-broker stopped (socket={})",
                                        sock.display()
                                    );
                                }
                            }
                            Err((msg, active_keys)) => {
                                if !active_keys.is_empty() {
                                    eprintln!(
                                        "error [acp_broker_busy]: {msg} (active: {})",
                                        active_keys.join(", ")
                                    );
                                    std::process::exit(5);
                                }
                                anyhow::bail!("{msg}");
                            }
                        }
                    }
                }
            }
        }
        Commands::Serve {
            host,
            port,
            no_daemon,
            no_relay,
            no_p2p,
        } => {
            let _ = corral_core::plugins::ensure_default_plugins_installed();
            let dir = remote_dir();
            // Migrate a pre-fix launchd plist (for example a missing
            // AssociatedBundleIdentifiers key) when an upgraded binary starts
            // under the old job definition.
            remote_cli::migrate_launchd_plist_permission_association_if_needed();
            let (state, id_key, host_ed_key) = ensure_initialized_state(&dir)?;
            let bind_port = port.unwrap_or(if state.local_port > 0 {
                state.local_port
            } else {
                8737
            });
            let bridge_sock = dir.join("remote-bridge.sock");
            let version = env!("CARGO_PKG_VERSION").to_string();
            let p2p_active = !no_p2p && state.p2p_enabled;
            let p2p_secret_key = if p2p_active {
                match corral_remote::config::load_or_create_p2p_key_in(&dir) {
                    Ok(k) => Some(k),
                    Err(e) => {
                        eprintln!("[corral-remote] warning: failed loading p2p.key: {e}");
                        None
                    }
                }
            } else {
                None
            };
            let p2p_endpoint_id = p2p_secret_key
                .as_ref()
                .map(corral_remote::p2p::endpoint_id_from_secret)
                .unwrap_or_default();
            let p2p_relay_spec = corral_remote::config::effective_p2p_relay_url(&state);

            println!(
                "corral-rs serve {} starting (host_id={}, ws={}:{}, relay={}, p2p={})",
                version,
                state.host_id,
                host,
                bind_port,
                if !no_relay && state.relay_enabled && !state.relay_url.is_empty() {
                    state.relay_url.as_str()
                } else {
                    "disabled"
                },
                if p2p_secret_key.is_some() {
                    p2p_endpoint_id.as_str()
                } else {
                    "disabled"
                }
            );

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let (sd_tx, sd_rx) = tokio::sync::watch::channel(false);
                let stop_flag = Arc::new(AtomicBool::new(false));

                // Start the background full-text search index & complete-catalog reconciler
                // off the interactive RPC path so `search.fulltext` and `sessions.list q=`
                // serve lock-free in-memory snapshots in milliseconds.
                corral_core::search_index::global_search_service()
                    .start_background(stop_flag.clone());

                // Heal enabled plugins' external dependencies (e.g. stale `subswap`) in the
                // background without delaying server readiness.
                corral_core::plugins::spawn_enabled_plugin_dependency_recovery();

                let status_tracker = corral_remote::status::RemoteStatusTracker::new();
                let push_engine = Arc::new(PushEngine::open(dir.clone()));
                let (push_tx, push_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                let (http_push_tx, http_push_rx) =
                    tokio::sync::mpsc::unbounded_channel::<corral_remote::http_push::HttpPushJob>();
                let (receipt_tx, mut receipt_rx) =
                    tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
                let http_push_task = corral_remote::http_push::spawn_http_push_worker(
                    http_push_rx,
                    receipt_tx.clone(),
                    sd_rx.clone(),
                );
                let push_bridge = RelayPushBridge {
                    outbound_rx: Arc::new(tokio::sync::Mutex::new(push_rx)),
                    receipt_tx,
                };
                let relay_ws_active =
                    !no_relay && state.relay_enabled && !state.relay_url.is_empty();
                let push_host_id = state.host_id.clone();

                let pe_receipt = push_engine.clone();
                let tracker_receipt = status_tracker.clone();
                let mut sd_rx_receipt = sd_rx.clone();
                let receipt_task = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            Some(val) = receipt_rx.recv() => {
                                if let Ok(r) = serde_json::from_value::<PushReceipt>(val) {
                                    tracker_receipt.record_push_receipt_outcome(
                                        r.ok,
                                        &r.code,
                                        &r.reason,
                                    );
                                    pe_receipt.on_push_receipt(&r, push_now_unix_f64());
                                }
                            }
                            _ = sd_rx_receipt.changed() => {
                                if *sd_rx_receipt.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                });

                // Register live quota snapshot observer so manual UI refreshes also evaluate
                // Subswap quota-recovery transitions immediately.
                {
                    let pe_q = push_engine.clone();
                    let dir_q = dir.clone();
                    let tx_q = push_tx.clone();
                    let http_tx_q = http_push_tx.clone();
                    let host_id_q = push_host_id.clone();
                    let tracker_q = status_tracker.clone();
                    corral_remote::rpc::plugins::set_quotas_snapshot_observer(Arc::new(move |payload| {
                        let st = load_state_from(&dir_q);
                        let devices: Vec<PushDevice> = st
                            .devices
                            .iter()
                            .map(|d| PushDevice {
                                id: d.id.clone(),
                                public_key: d.public_key.clone(),
                                push_token: d.push_token.clone(),
                                push_env: d.push_env.clone(),
                                push_gateway_url: d.push_gateway_url.clone(),
                                push_grant: d.push_grant.clone(),
                                notify_completed: d.notify_completed,
                                notify_aborted: d.notify_aborted,
                                notify_transient: d.notify_transient,
                                notify_quota_recovered: d.notify_quota_recovered,
                            })
                            .collect();
                        let (_, quota_events) = pe_q.on_quotas_snapshot(
                            payload,
                            &devices,
                            push_now_unix_f64(),
                            |dev, pt| {
                                corral_remote::http_push::seal_for_paired_device(
                                    &id_key,
                                    &dev.public_key,
                                    pt,
                                )
                                .inspect_err(|e| {
                                    tracker_q.record_push_seal_error(dev.device_key(), &e.to_string());
                                })
                            },
                            |frame| {
                                corral_remote::http_push::dispatch_push_payload(
                                    &frame.gateway_url,
                                    &frame.grant,
                                    &frame.token,
                                    &frame.env,
                                    &frame.payload,
                                    &frame.id,
                                    &host_id_q,
                                    relay_ws_active,
                                    &http_tx_q,
                                    &tx_q,
                                    || Ok(serde_json::to_vec(&frame)?),
                                )
                            },
                        );
                        for ev in quota_events {
                            let summary = serde_json::json!({
                                "key": ev.key,
                                "id": ev.key,
                                "runtime": ev.runtime,
                                "title": ev.title,
                                "cwd": "",
                                "status": "",
                                "live": false,
                                "mtime": ev.ts,
                                "last_agent": ev.body,
                                "completion_id": ev.completion_id,
                            });
                            corral_remote::push::broadcast_global_sessions_notification(
                                &ev.kind, summary,
                            );
                        }
                    }));
                }

                // Periodic Subswap quota-recovery monitor when the `subswap` plugin is enabled.
                {
                    let sf_q = stop_flag.clone();
                    let pe_q = push_engine.clone();
                    std::thread::spawn(move || {
                        let mut last_live_probe = 0.0f64;
                        while !sf_q.load(std::sync::atomic::Ordering::Relaxed) {
                            if corral_remote::plugin_rpc::global_plugin_rpc_manager()
                                .has_quotas_plugin()
                            {
                                let now = push_now_unix_f64();
                                let do_live = pe_q.needs_live_quota_refresh(now)
                                    && (now - last_live_probe) >= 60.0;
                                if do_live {
                                    last_live_probe = now;
                                }
                                let _ = corral_remote::rpc::plugins::fetch_quotas_snapshot(do_live);
                            }
                            for _ in 0..40 {
                                if sf_q.load(std::sync::atomic::Ordering::Relaxed) {
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(500));
                            }
                        }
                    });
                }

                let daemon_handle = if !no_daemon {
                    let sf = stop_flag.clone();
                    let pe = push_engine.clone();
                    let dir_push = dir.clone();
                    let tx_push = push_tx.clone();
                    let http_tx_push = http_push_tx.clone();
                    let host_id_push = push_host_id.clone();
                    let tracker_push = status_tracker.clone();
                    Some(std::thread::spawn(move || {
                        let planner_started_at = push_now_unix_f64();
                        let seen_planner_events =
                            std::sync::Mutex::new(std::collections::HashSet::<i64>::new());
                        let _ = run_loop_with_artifacts_hook(&DaemonConfig::default(), sf, move |artifacts| {
                            let snap = &artifacts.snapshot;
                            if artifacts.stats.snapshot_written
                                || artifacts.stats.attention_updated > 0
                            {
                                // Immediately push updated session list (red dots / live state)
                                // to all connected LAN + Relay clients without waiting for the
                                // 1-second SubscriptionHub poll timer.
                                corral_remote::push::notify_global_sessions_changed();
                                corral_core::search_index::global_search_service()
                                    .notify_snapshot_updated();
                            }
                            let st = load_state_from(&dir_push);
                            let devices: Vec<PushDevice> = st
                                .devices
                                .iter()
                                .filter(|d| !d.push_token.trim().is_empty())
                                .map(|d| PushDevice {
                                    id: d.id.clone(),
                                    public_key: d.public_key.clone(),
                                    push_token: d.push_token.clone(),
                                    push_env: d.push_env.clone(),
                                    push_gateway_url: d.push_gateway_url.clone(),
                                    push_grant: d.push_grant.clone(),
                                    notify_completed: d.notify_completed,
                                    notify_aborted: d.notify_aborted,
                                    notify_transient: d.notify_transient,
                                    notify_quota_recovered: d.notify_quota_recovered,
                                })
                                .collect();
                            let installed = detect_installed_runtimes();
                            let visible = |rt: &str| installed.get(rt) == Some(&true);
                            let filtered_snapshot = snap.sessions.keys().any(|rt| !visible(rt)).then(|| {
                                let mut filtered = snap.clone();
                                filtered.sessions.retain(|rt, _| visible(rt));
                                filtered
                            });
                            let now = push_now_unix_f64();
                            let (_, local_events) = pe.on_snapshot_with_attention(
                                filtered_snapshot.as_ref().unwrap_or(snap),
                                &artifacts.attention_map,
                                &devices,
                                now,
                                |dev, pt| {
                                    corral_remote::http_push::seal_for_paired_device(
                                        &id_key,
                                        &dev.public_key,
                                        pt,
                                    )
                                    .inspect_err(|e| {
                                        tracker_push
                                            .record_push_seal_error(dev.device_key(), &e.to_string());
                                    })
                                },
                                |frame| {
                                    corral_remote::http_push::dispatch_push_payload(
                                        &frame.gateway_url,
                                        &frame.grant,
                                        &frame.token,
                                        &frame.env,
                                        &frame.payload,
                                        &frame.id,
                                        &host_id_push,
                                        relay_ws_active,
                                        &http_tx_push,
                                        &tx_push,
                                        || Ok(serde_json::to_vec(&frame)?),
                                    )
                                },
                            );
                            for ev in local_events {
                                if let Some((rt, sid)) = ev.key.split_once(':') {
                                    if let Some(sess) = snap
                                        .sessions
                                        .get(rt)
                                        .and_then(|list| list.iter().find(|s| s.id == sid))
                                    {
                                        let summary =
                                            corral_remote::rpc::session_list::build_session_summary_payload_with(
                                                sess,
                                                &artifacts.active_runs,
                                                &artifacts.attention_map,
                                                now,
                                            );
                                        corral_remote::push::broadcast_global_sessions_notification(
                                            &ev.kind, summary,
                                        );
                                    }
                                }
                            }

                            let coco_events =
                                corral_daemon::coco_proactive_tick::run_coco_proactive_tick(
                                    snap,
                                    &artifacts.attention_map,
                                    (now * 1000.0) as i64,
                                );
                            for ev in coco_events {
                                let _ = pe.emit_coco_proactive(
                                    &ev,
                                    &devices,
                                    now,
                                    |dev, pt| {
                                        corral_remote::http_push::seal_for_paired_device(
                                            &id_key,
                                            &dev.public_key,
                                            pt,
                                        )
                                        .inspect_err(|e| {
                                            tracker_push.record_push_seal_error(
                                                dev.device_key(),
                                                &e.to_string(),
                                            );
                                        })
                                    },
                                    |frame| {
                                        corral_remote::http_push::dispatch_push_payload(
                                            &frame.gateway_url,
                                            &frame.grant,
                                            &frame.token,
                                            &frame.env,
                                            &frame.payload,
                                            &frame.id,
                                            &host_id_push,
                                            relay_ws_active,
                                            &http_tx_push,
                                            &tx_push,
                                            || Ok(serde_json::to_vec(&frame)?),
                                        )
                                    },
                                );
                                let summary = serde_json::json!({
                                    "key": ev.key,
                                    "id": ev.key,
                                    "runtime": ev.runtime,
                                    "title": ev.title,
                                    "cwd": ev.cwd,
                                    "status": "",
                                    "live": false,
                                    "mtime": ev.ts,
                                    "last_agent": ev.body,
                                    "completion_id": ev.completion_id,
                                });
                                corral_remote::push::broadcast_global_sessions_notification(
                                    &ev.kind, summary,
                                );
                            }

                            let planner_since = planner_started_at
                                .max(now - corral_core::notifications::NEW_SESSION_FRESHNESS_SECS);
                            let planner_events =
                                corral_planner::store::PlanStore::default_recent_events_readonly(
                                    planner_since,
                                );
                            for pev in planner_events {
                                let is_new = {
                                    let mut seen = seen_planner_events
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    seen.insert(pev.id)
                                };
                                if !is_new {
                                    continue;
                                }
                                let key = pev
                                    .initiator_session_ref
                                    .clone()
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| format!("planner:{}", pev.plan_id));
                                let runtime = key
                                    .split_once(':')
                                    .map(|(rt, _)| rt.to_string())
                                    .filter(|rt| !rt.is_empty())
                                    .unwrap_or_else(|| "planner".to_string());
                                let local_ev = corral_core::notifications::LocalNotificationEvent {
                                    key: key.clone(),
                                    title: pev.title.clone(),
                                    runtime: runtime.clone(),
                                    cwd: String::new(),
                                    body: pev.body.clone(),
                                    kind: pev.kind.clone(),
                                    completion_id: pev.dedupe_key.clone(),
                                    ts: pev.created_at,
                                };
                                let _ = pe.emit_planner_event(
                                    &local_ev,
                                    &devices,
                                    now,
                                    |dev, pt| {
                                        corral_remote::http_push::seal_for_paired_device(
                                            &id_key,
                                            &dev.public_key,
                                            pt,
                                        )
                                        .inspect_err(|e| {
                                            tracker_push.record_push_seal_error(
                                                dev.device_key(),
                                                &e.to_string(),
                                            );
                                        })
                                    },
                                    |frame| {
                                        corral_remote::http_push::dispatch_push_payload(
                                            &frame.gateway_url,
                                            &frame.grant,
                                            &frame.token,
                                            &frame.env,
                                            &frame.payload,
                                            &frame.id,
                                            &host_id_push,
                                            relay_ws_active,
                                            &http_tx_push,
                                            &tx_push,
                                            || Ok(serde_json::to_vec(&frame)?),
                                        )
                                    },
                                );
                                // Anchor Mac desktop notification on the real initiating session
                                // when present so sidebar fields stay authentic and tap opens it.
                                let matched_sess = pev.initiator_session_ref.as_deref().and_then(|pref| {
                                    snap.sessions.values().flatten().find(|s| {
                                        let skey = s.key();
                                        skey == pref
                                            || corral_core::corral_id::equivalent_session_refs(
                                                &skey, pref,
                                            )
                                    })
                                });
                                if let Some(sess) = matched_sess {
                                    let mut summary =
                                        corral_remote::rpc::session_list::build_session_summary_payload_with(
                                            sess,
                                            &artifacts.active_runs,
                                            &artifacts.attention_map,
                                            now,
                                        );
                                    if let Some(obj) = summary.as_object_mut() {
                                        obj.insert(
                                            "last_agent".into(),
                                            serde_json::json!(format!("{} — {}", pev.title, pev.body)),
                                        );
                                        obj.insert(
                                            "completion_id".into(),
                                            serde_json::json!(pev.dedupe_key),
                                        );
                                        obj.insert("mtime".into(), serde_json::json!(pev.created_at));
                                    }
                                    corral_remote::push::broadcast_global_sessions_notification(
                                        &pev.kind, summary,
                                    );
                                }
                            }
                        });
                    }))
                } else {
                    None
                };

                let discovery_pub_hex: String = corral_remote::crypto::public_key_bytes(&id_key)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let discovery_json = serde_json::json!({
                    "ok": true,
                    "version": version.clone(),
                    "host_id": state.host_id.clone(),
                    "host_name": state.host_name.clone(),
                    "public_key": discovery_pub_hex,
                    "relay_url": if !no_relay && state.relay_enabled { state.relay_url.as_str() } else { "" },
                    "p2p_enabled": p2p_secret_key.is_some(),
                    "p2p_endpoint_id": p2p_endpoint_id,
                    "local_port": bind_port,
                }).to_string();
                let gw_cfg = GatewayConfig {
                    listen_host: host,
                    local_port: bind_port,
                    bridge_socket: bridge_sock.clone(),
                    version: version.clone(),
                    worker_argv: Vec::new(),
                    worker_heartbeat_timeout_secs: 30,
                    discovery_json: Some(discovery_json),
                };
                let p2p_cfg = p2p_secret_key.map(|secret_key| P2pGatewayConfig {
                    secret_key,
                    relay_url: if p2p_relay_spec.is_empty() {
                        None
                    } else {
                        Some(p2p_relay_spec)
                    },
                    bind_addr: None,
                    status_tracker: Some(status_tracker.clone()),
                });
                let sd_rx_gw = sd_rx.clone();
                let gw_task = tokio::spawn(async move {
                    if let Err(e) = run_gateway_async_with_p2p(gw_cfg, p2p_cfg, sd_rx_gw).await {
                        eprintln!("[corral-gateway] error: {e}");
                    }
                });

                #[cfg(unix)]
                {
                    let broker_exe = std::env::current_exe()
                        .ok()
                        .map(|p| remote_cli::stable_corral_exe(&p));
                    corral_remote::acp_chat::configure_global_acp_broker_mode(broker_exe);
                }
                corral_remote::live_stream::start_global_live_stream_service();
                let allowed_device_keys = paired_device_public_keys(&state);
                let host_mldsa65_seed = match corral_remote::config::load_or_create_mldsa65_seed_in(&dir) {
                    Ok(seed) => Some(seed),
                    Err(e) => {
                        eprintln!("[corral-remote] warning: failed loading mldsa65.key: {e}");
                        None
                    }
                };
                let wk_cfg = WorkerConfig {
                    bridge_socket: bridge_sock,
                    heartbeat_interval: Duration::from_secs(10),
                    version: version.clone(),
                    host_static_private: Some(id_key),
                    allowed_device_keys: allowed_device_keys.clone(),
                    host_mldsa65_seed,
                    allowed_device_pq_keys: std::collections::HashMap::new(),
                    compress_responses: true,
                    status_tracker: Some(status_tracker.clone()),
                };
                let mut sd_rx_wk = sd_rx.clone();
                let wk_task = tokio::spawn(async move {
                    let mut backoff = Duration::from_millis(500);
                    let max_backoff = Duration::from_secs(5);
                    loop {
                        if *sd_rx_wk.borrow() {
                            break;
                        }
                        let started = std::time::Instant::now();
                        match run_worker_async(wk_cfg.clone(), sd_rx_wk.clone()).await {
                            Ok(()) if *sd_rx_wk.borrow() => break,
                            Ok(()) => {
                                eprintln!("[corral-worker] exited unexpectedly; restarting");
                            }
                            Err(e) => {
                                if *sd_rx_wk.borrow() {
                                    break;
                                }
                                eprintln!("[corral-worker] error: {e}; restarting");
                            }
                        }
                        if started.elapsed() >= Duration::from_secs(30) {
                            backoff = Duration::from_millis(500);
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = sd_rx_wk.changed() => {
                                if *sd_rx_wk.borrow() {
                                    break;
                                }
                            }
                        }
                        backoff = (backoff * 2).min(max_backoff);
                    }
                });

                let relay_task = if !no_relay && state.relay_enabled && !state.relay_url.is_empty()
                {
                    let rcfg = RelayClientConfig {
                        relay_ws_url: format!("{}/v2/host", state.relay_url.trim_end_matches('/')),
                        identity_private: id_key,
                        host_ed25519_seed: host_ed_key,
                        allowed_device_keys,
                        host_mldsa65_seed,
                        allowed_device_pq_keys: std::collections::HashMap::new(),
                        version: version.clone(),
                        compress_responses: true,
                        status_tracker: Some(status_tracker.clone()),
                        push_bridge: Some(push_bridge),
                    };
                    Some(tokio::spawn(run_relay_loop(rcfg, sd_rx.clone())))
                } else {
                    None
                };

                // Write remote.pid + periodic remote-status.json for Corral.app discovery
                let pid_path = dir.join("remote.pid");
                let status_path = dir.join("remote-status.json");
                let _ = std::fs::write(&pid_path, format!("{}\n", std::process::id()));

                // Keep `keepalive.tmux.conf` current, heal TrueColor, and recycle any idle
                // keepalive server whose tmux binary drifted after an out-of-band `tmux` upgrade.
                let _ = corral_tmux::ensure_keepalive_tmux_conf();
                let _ = corral_tmux::heal_keepalive_server_version_skew(None);
                let _ = corral_tmux::ensure_truecolor_on_socket(&corral_tmux::tmux_socket_name());

                // Advertise `_corral._tcp` via macOS native `dns-sd -R` (zero deps)
                let short_hid: String = state.host_id.chars().take(8).collect();
                let mdns_name = format!(
                    "Corral-{}",
                    if short_hid.is_empty() {
                        "dev"
                    } else {
                        &short_hid
                    }
                );
                let mut mdns_child = if state.local_enabled && cfg!(target_os = "macos") {
                    Command::new("/usr/bin/dns-sd")
                        .args([
                            "-R",
                            &mdns_name,
                            "_corral._tcp",
                            "local",
                            &bind_port.to_string(),
                            &format!("hid={}", state.host_id),
                            "v=2",
                        ])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .ok()
                } else {
                    None
                };
                let mdns_active = mdns_child.is_some();

                let status_path_bg = status_path.clone();
                let mut sd_rx_status = sd_rx.clone();
                let version_status = version.clone();
                let relay_enabled_status =
                    !no_relay && state.relay_enabled && !state.relay_url.is_empty();
                let tracker_status = status_tracker.clone();
                let watch_exe = if !remote_cli::is_custom_state_dir()
                    && std::env::var("CORRAL_REMOTE_NO_SELF_RESTART").ok().as_deref() != Some("1")
                {
                    std::env::current_exe()
                        .ok()
                        .map(|p| remote_cli::stable_corral_exe(&p))
                } else {
                    None
                };
                let initial_exe_fp = watch_exe.as_deref().and_then(binary_fingerprint);
                let status_task = tokio::spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_secs(3));
                    let mut tick_count: u64 = 0;
                    let mut handoff_triggered = false;
                    loop {
                        let payload = tracker_status.snapshot_json(
                            &version_status,
                            bind_port,
                            mdns_active,
                            relay_enabled_status,
                        );
                        let tmp = status_path_bg.with_extension("json.tmp");
                        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
                            if std::fs::write(&tmp, bytes).is_ok() {
                                let _ = std::fs::rename(&tmp, &status_path_bg);
                            }
                        }
                        // Detect out-of-band CLI upgrades (e.g. `brew upgrade corral` or `install.sh`)
                        // via a cheap stat/readlink every 15s and hand off cleanly to the new binary.
                        tick_count = tick_count.wrapping_add(1);
                        if !handoff_triggered && tick_count.is_multiple_of(5) {
                            if let (Some(ref exe), Some(ref initial_fp)) =
                                (&watch_exe, &initial_exe_fp)
                            {
                                if let Some(current_fp) = binary_fingerprint(exe) {
                                    if &current_fp != initial_fp {
                                        let exe_clone = exe.clone();
                                        let running_ver = version_status.clone();
                                        let new_ver = tokio::task::spawn_blocking(move || {
                                            probe_binary_version(&exe_clone)
                                        })
                                        .await
                                        .ok()
                                        .flatten();
                                        if let Some(new_ver) = new_ver {
                                            if new_ver != running_ver {
                                                handoff_triggered = true;
                                                let mut cmd = Command::new(exe);
                                                // Non-forced: `remote on` restarts only when the
                                                // plist or daemon version is stale, so the
                                                // self-update path and this watcher cannot
                                                // double-restart the service.
                                                cmd.args(["remote", "on", "--quiet"])
                                                    .stdin(std::process::Stdio::null())
                                                    .stdout(std::process::Stdio::null())
                                                    .stderr(std::process::Stdio::null());
                                                #[cfg(unix)]
                                                {
                                                    use std::os::unix::process::CommandExt;
                                                    cmd.process_group(0);
                                                }
                                                let _ = cmd.spawn();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // Periodically recycle an idle keepalive server if `tmux` was upgraded
                        // out-of-band (every ~5 minutes; never touches servers with live panes).
                        if tick_count.is_multiple_of(100) {
                            let _ = tokio::task::spawn_blocking(|| {
                                let _ = corral_tmux::heal_keepalive_server_version_skew(None);
                            })
                            .await;
                        }
                        tokio::select! {
                            _ = tick.tick() => {}
                            _ = sd_rx_status.changed() => {
                                if *sd_rx_status.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                });

                #[cfg(unix)]
                {
                    let mut sigterm =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .ok();
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = async {
                            if let Some(ref mut s) = sigterm {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {}
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
                stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = sd_tx.send(true);
                corral_remote::live_stream::stop_global_live_stream_service();
                if let Some(ref mut child) = mdns_child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = status_task.await;
                let _ = http_push_task.await;
                let _ = receipt_task.await;
                let _ = wk_task.await;
                let _ = gw_task.await;
                if let Some(rtask) = relay_task {
                    let _ = rtask.await;
                }
                if let Some(dh) = daemon_handle {
                    let _ = dh.join();
                }
                let _ = std::fs::remove_file(&pid_path);
            });
        }
        Commands::Tui { args } => {
            launch_tui(&args)?;
        }
        Commands::Claude { args } => {
            let raw = raw_direct_launch_args_from_env(&["claude"], args);
            let code = dispatch_direct_launch_with_prepare(
                "claude",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Codex { args } => {
            let raw = raw_direct_launch_args_from_env(&["codex"], args);
            let code = dispatch_direct_launch_with_prepare(
                "codex",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Opencode { args } => {
            let raw = raw_direct_launch_args_from_env(&["opencode"], args);
            let code = dispatch_direct_launch_with_prepare(
                "opencode",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Cursor { args } => {
            let raw = raw_direct_launch_args_from_env(&["cursor", "cursor-agent", "agent"], args);
            let code = dispatch_direct_launch_with_prepare(
                "cursor",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Pi { args } => {
            let raw = raw_direct_launch_args_from_env(&["pi"], args);
            let code = dispatch_direct_launch_with_prepare(
                "pi",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Agy { args } => {
            let raw = raw_direct_launch_args_from_env(&["agy", "antigravity"], args);
            let code = dispatch_direct_launch_with_prepare(
                "agy",
                &raw,
                Some(corral_tmux::prepare_keepalive_server),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Login {
            relay_url,
            json: as_json,
            compact,
        } => {
            handle_cli_result(cmd_login(relay_url, as_json, compact), as_json, compact);
        }
        Commands::Logout {
            json: as_json,
            compact,
        } => {
            handle_cli_result(cmd_logout(as_json, compact), as_json, compact);
        }
        Commands::Whoami {
            json: as_json,
            compact,
        } => {
            handle_cli_result(cmd_whoami(as_json, compact), as_json, compact);
        }
        Commands::Handoff {
            source,
            to,
            cwd,
            json: as_json,
            compact,
        } => {
            let plan = prepare_handoff(&source, &to, cwd.as_deref())?;
            let hosted = list_hosted_tmux_sessions();
            if let Some(h) = hosted.iter().find(|h| {
                format!("{}:{}", h.runtime, h.ident) == source
                    || source.ends_with(&format!(":{}", h.ident))
            }) {
                let _ = notify_handoff_source(&h.tmux_name, &to);
            }
            if as_json || compact {
                print_json(&ok_envelope(json!(plan), None), compact);
            } else {
                println!("Handoff package: {}", plan.package_path.display());
                println!("Target runtime : {}", plan.target_runtime);
                println!("Working dir    : {}", plan.cwd);
                println!("Launch argv    : {}", plan.argv.join(" "));
            }
        }
        Commands::Update {
            status,
            version,
            no_mac,
            json: as_json,
            compact,
        } => {
            run_update_command(status, version, no_mac, as_json, compact)?;
        }
        Commands::External(args) => {
            let Some(cmd) = args.first() else {
                return launch_tui(&[]);
            };
            if let Ok(Some(custom_rt)) =
                corral_core::custom_runtimes::find_custom_runtime(None, cmd)
            {
                let rest = args[1..].to_vec();
                let raw_args = raw_direct_launch_args_from_env(&[cmd.as_str()], rest);
                match dispatch_direct_launch_with_prepare(
                    &custom_rt.id,
                    &raw_args,
                    Some(corral_tmux::prepare_keepalive_server),
                ) {
                    Ok(code) => {
                        if code != 0 {
                            std::process::exit(code);
                        }
                    }
                    Err(e) => {
                        let json_out = raw_args.iter().any(|a| a == "--json" || a == "--compact");
                        handle_cli_result(Err(CliError::usage(e.to_string())), json_out, false);
                    }
                }
            } else if let Some((_name, entry)) = resolve_command_plugin(cmd) {
                let code = dispatch_plugin_cli(&entry, &args)?;
                if code != 0 {
                    std::process::exit(code);
                }
            } else if let Some(official) = official_hint_for_command(cmd)
                .filter(|name| corral_core::plugins::is_default_enabled_official_plugin(name))
                .filter(|_| resolve_disabled_command(cmd).is_none())
            {
                let _ = corral_core::plugins::ensure_default_plugins_installed();
                if let Some((_name, entry)) = resolve_command_plugin(cmd) {
                    let code = dispatch_plugin_cli(&entry, &args)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                } else {
                    let err = CliError::not_found(format!(
                        "command '{cmd}' requires official plugin '{official}', which is not installed"
                    ))
                    .with_hint(format!(
                        "Install it via `corral plugin install {official}`."
                    ))
                    .with_next(format!("corral plugin install {official}"));
                    let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                    handle_cli_result(Err(err), json_out, false);
                }
            } else if let Some(path_bin) = resolve_path_plugin(cmd) {
                let status = Command::new(path_bin).args(&args[1..]).status()?;
                if !status.success() {
                    std::process::exit(status.code().unwrap_or(1));
                }
            } else if let Some((pname, _entry)) = resolve_disabled_command(cmd) {
                let err = CliError::conflict(
                    "plugin_disabled",
                    format!("command '{cmd}' belongs to disabled plugin '{pname}'"),
                )
                .with_hint(format!("Run `corral plugin enable {pname}` to enable it."))
                .with_next(format!("corral plugin enable {pname}"));
                let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                handle_cli_result(Err(err), json_out, false);
            } else if let Some(official) = official_hint_for_command(cmd) {
                let err = CliError::not_found(format!(
                    "command '{cmd}' requires official plugin '{official}', which is not installed"
                ))
                .with_hint(format!(
                    "Install it via `corral plugin install {official}`."
                ))
                .with_next(format!("corral plugin install {official}"));
                let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                handle_cli_result(Err(err), json_out, false);
            } else {
                let err = CliError::usage(format!("unrecognized subcommand '{cmd}'"))
                    .with_hint("Run `corral describe` or `corral plugin list` to inspect available commands.")
                    .with_next("corral describe");
                let json_out = args.iter().any(|a| a == "--json" || a == "--compact");
                handle_cli_result(Err(err), json_out, false);
            }
        }
    }
    Ok(())
}

fn dispatch_models(sub: ModelsCommands) {
    use corral_core::model_profiles::{
        load_effective_profiles, remove_user_profile, resolve_target, upsert_user_profile,
        ModelProfile,
    };

    match sub {
        ModelsCommands::List {
            all,
            json: as_json,
            compact,
        } => {
            let res = load_effective_profiles(None, None, all)
                .map_err(|e| CliError::usage(format!("failed to load model profiles: {e}")));
            match res {
                Ok(profiles) => {
                    if as_json || compact {
                        print_json(&ok_envelope(json!({ "profiles": profiles }), None), compact);
                    } else if profiles.is_empty() {
                        println!("No available model profiles.");
                    } else {
                        for entry in profiles {
                            let p = &entry.profile;
                            let model = p.model.as_deref().unwrap_or("<default>");
                            let status = if !entry.installed {
                                "missing"
                            } else if !p.enabled {
                                "disabled"
                            } else {
                                "ready"
                            };
                            println!(
                                "{}  runtime={} model={} cost={} speed={} status={} source={}",
                                p.id,
                                p.runtime,
                                model,
                                p.cost_tier,
                                p.speed_tier,
                                status,
                                entry.source
                            );
                            if !p.strengths.is_empty() {
                                println!("  strengths: {}", p.strengths.join(", "));
                            }
                            if !p.avoid_for.is_empty() {
                                println!("  avoid_for: {}", p.avoid_for.join(", "));
                            }
                            if !p.preconditions.is_empty() {
                                println!("  preconditions: {}", p.preconditions.join("; "));
                            }
                        }
                    }
                }
                Err(err) => handle_cli_result(Err(err), as_json || compact, compact),
            }
        }
        ModelsCommands::Set {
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
            json: as_json,
            compact,
        } => {
            let prof = ModelProfile {
                id,
                runtime,
                model,
                effort,
                model_family: None,
                cost_tier,
                speed_tier,
                enabled: !disabled,
                scores: std::collections::BTreeMap::new(),
                domain_scores: std::collections::BTreeMap::new(),
                escalate_to: None,
                strengths,
                avoid_for,
                preconditions,
                notes,
            };
            match upsert_user_profile(None, prof) {
                Ok(saved) => {
                    if as_json || compact {
                        print_json(&ok_envelope(json!({ "profile": saved }), None), compact);
                    } else {
                        println!("Saved model profile '{}' ({})", saved.id, saved.runtime);
                    }
                }
                Err(e) => handle_cli_result(
                    Err(CliError::usage(e.to_string())),
                    as_json || compact,
                    compact,
                ),
            }
        }
        ModelsCommands::Remove {
            id,
            json: as_json,
            compact,
        } => match remove_user_profile(None, &id) {
            Ok(removed) => {
                if as_json || compact {
                    print_json(
                        &ok_envelope(json!({ "id": id, "removed": removed }), None),
                        compact,
                    );
                } else if removed {
                    println!("Removed model profile '{id}'");
                } else {
                    println!("No user profile named '{id}'");
                }
            }
            Err(e) => handle_cli_result(
                Err(CliError::usage(e.to_string())),
                as_json || compact,
                compact,
            ),
        },
        ModelsCommands::Resolve {
            hint,
            runtime,
            model,
            effort,
            json: as_json,
            compact,
        } => match load_effective_profiles(None, None, false) {
            Ok(profiles) => {
                let target = resolve_target(
                    runtime.as_deref(),
                    model.as_deref(),
                    effort.as_deref(),
                    Some(hint.as_str()),
                    None,
                    &profiles,
                );
                if as_json || compact {
                    print_json(&ok_envelope(json!({ "target": target }), None), compact);
                } else {
                    println!(
                        "runtime={} model={} effort={} ({})",
                        target.runtime,
                        target.model.as_deref().unwrap_or("<default>"),
                        target.effort.as_deref().unwrap_or("<default>"),
                        target.reason
                    );
                }
            }
            Err(e) => handle_cli_result(
                Err(CliError::usage(e.to_string())),
                as_json || compact,
                compact,
            ),
        },
    }
}

fn save_custom_runtime_cmd(
    item: corral_core::custom_runtimes::CustomRuntime,
    allow_overwrite: bool,
    dry_run: bool,
    as_json: bool,
    compact: bool,
) {
    use corral_core::custom_runtimes::{
        upsert_custom_runtime, validate_custom_runtime, CustomRuntimeConflictError,
    };
    if dry_run {
        match validate_custom_runtime(&item, true) {
            Ok(norm) => {
                let preview = corral_core::control::build_create_argv(&norm.base_runtime, ".").map(
                    |base_argv| {
                        let flags = if norm.base_runtime == "opencode" {
                            vec!["--model".to_string(), norm.model.clone()]
                        } else {
                            corral_core::model_switch::build_resume_extra_argv(
                                &norm.base_runtime,
                                Some(&norm.model),
                                norm.effort.as_deref(),
                            )
                        };
                        let mut argv = corral_core::model_switch::apply_switch_argv_to_plan(
                            &norm.base_runtime,
                            base_argv,
                            &flags,
                        );
                        argv.extend(norm.extra_args.iter().cloned());
                        argv
                    },
                );
                if as_json || compact {
                    print_json(
                        &ok_envelope(
                            json!({
                                "dry_run": true,
                                "custom_runtime": norm,
                                "argv": preview,
                            }),
                            None,
                        ),
                        compact,
                    );
                } else {
                    println!(
                        "[dry-run] {} -> {} (model={})",
                        norm.id, norm.base_runtime, norm.model
                    );
                }
            }
            Err(e) => handle_cli_result(
                Err(CliError::usage(e.to_string())),
                as_json || compact,
                compact,
            ),
        }
        return;
    }
    match upsert_custom_runtime(None, item, allow_overwrite) {
        Ok(saved) => {
            if as_json || compact {
                print_json(
                    &ok_envelope(json!({ "custom_runtime": saved }), None),
                    compact,
                );
            } else {
                println!(
                    "Saved custom runtime '{}' -> {} (model={})",
                    saved.id, saved.base_runtime, saved.model
                );
            }
        }
        Err(e) => {
            let err = if e.downcast_ref::<CustomRuntimeConflictError>().is_some() {
                CliError::conflict("custom_runtime_exists", e.to_string())
                    .with_hint("Pass --force or use `corral runtime set`.")
            } else {
                CliError::usage(e.to_string())
            };
            handle_cli_result(Err(err), as_json || compact, compact);
        }
    }
}

fn dispatch_runtime(sub: RuntimeCommands) {
    use corral_core::custom_runtimes::{
        find_custom_runtime, load_effective_custom_runtimes, plan_runtime_create,
        remove_custom_runtime, CustomRuntime,
    };

    match sub {
        RuntimeCommands::List {
            all,
            format,
            json: as_json,
            compact,
        } => {
            let err_json = crate::envelope::json_errors(format.as_deref(), as_json, compact);
            let fmt = match crate::envelope::resolve_format(
                format.as_deref(),
                as_json,
                compact,
                &["tsv", "text"],
            ) {
                Ok(f) => f,
                Err(e) => {
                    handle_cli_result(Err(e), err_json, compact);
                    return;
                }
            };
            let customs = match load_effective_custom_runtimes(None, None, all) {
                Ok(list) => list,
                Err(e) => {
                    handle_cli_result(
                        Err(CliError::usage(format!(
                            "failed to load custom runtimes: {e}"
                        ))),
                        fmt.is_json(),
                        compact,
                    );
                    return;
                }
            };
            let builtins = if all {
                corral_core::control::list_runtime_descriptors()
            } else {
                Vec::new()
            };
            if fmt.is_json() {
                let payload = if all {
                    json!({ "custom_runtimes": customs, "builtin_runtimes": builtins })
                } else {
                    json!({ "custom_runtimes": customs })
                };
                print_json(&ok_envelope(payload, None), compact);
            } else if fmt == crate::envelope::OutFmt::Tsv {
                for entry in &customs {
                    let rt = &entry.runtime;
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        crate::envelope::tsv_cell(&rt.id),
                        crate::envelope::tsv_cell(&rt.base_runtime),
                        crate::envelope::tsv_cell(&rt.model),
                        crate::envelope::tsv_cell(rt.effort.as_deref().unwrap_or("")),
                        if entry.available && rt.enabled {
                            "ready"
                        } else if !rt.enabled {
                            "disabled"
                        } else {
                            "missing"
                        }
                    );
                }
            } else if customs.is_empty() && builtins.is_empty() {
                println!(
                    "No custom runtimes configured. Add one with: corral runtime add <id> --base <runtime> --model <model>"
                );
            } else {
                for entry in &customs {
                    let rt = &entry.runtime;
                    let status = if !rt.enabled {
                        "disabled"
                    } else if !entry.available {
                        "missing"
                    } else {
                        "ready"
                    };
                    let effort = rt
                        .effort
                        .as_deref()
                        .map(|e| format!(" effort={e}"))
                        .unwrap_or_default();
                    let label = rt
                        .name
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default();
                    println!(
                        "{}{label}  base={} model={}{effort} status={status}",
                        rt.id, rt.base_runtime, rt.model
                    );
                    if !rt.extra_args.is_empty() {
                        println!("  extra_args: {}", rt.extra_args.join(" "));
                    }
                }
                if all && !builtins.is_empty() {
                    println!("Built-in active runtimes:");
                    for b in &builtins {
                        println!(
                            "  {:<12} {}  status={}",
                            b.id,
                            b.name,
                            if b.available { "ready" } else { "missing" }
                        );
                    }
                }
            }
        }
        RuntimeCommands::Add {
            id,
            base,
            model,
            name,
            effort,
            args,
            disabled,
            force,
            dry_run,
            json: as_json,
            compact,
            extra_args,
        } => {
            let mut merged_args = args;
            merged_args.extend(extra_args);
            let item = CustomRuntime {
                id,
                name,
                base_runtime: base,
                model,
                effort,
                extra_args: merged_args,
                enabled: !disabled,
            };
            save_custom_runtime_cmd(item, force, dry_run, as_json, compact);
        }
        RuntimeCommands::Set {
            id,
            base,
            model,
            name,
            effort,
            args,
            disabled,
            dry_run,
            json: as_json,
            compact,
            extra_args,
        } => {
            let mut merged_args = args;
            merged_args.extend(extra_args);
            let item = CustomRuntime {
                id,
                name,
                base_runtime: base,
                model,
                effort,
                extra_args: merged_args,
                enabled: !disabled,
            };
            save_custom_runtime_cmd(item, true, dry_run, as_json, compact);
        }
        RuntimeCommands::Show {
            id,
            cwd,
            json: as_json,
            compact,
        } => match find_custom_runtime(None, &id) {
            Ok(Some(rt)) => {
                let cwd_abs = {
                    let p = PathBuf::from(&cwd);
                    if p.is_absolute() {
                        p
                    } else {
                        std::env::current_dir()
                            .unwrap_or_else(|_| PathBuf::from("."))
                            .join(p)
                    }
                };
                let preview = if rt.enabled {
                    plan_runtime_create(None, &rt.id, &cwd_abs.to_string_lossy(), None, None, &[])
                        .ok()
                        .map(|p| p.argv)
                } else {
                    None
                };
                if as_json || compact {
                    print_json(
                        &ok_envelope(json!({ "custom_runtime": rt, "argv": preview }), None),
                        compact,
                    );
                } else {
                    println!(
                        "{} ({})  base={} model={}",
                        rt.id,
                        rt.display_name(),
                        rt.base_runtime,
                        rt.model
                    );
                    if let Some(ref e) = rt.effort {
                        println!("  effort    : {e}");
                    }
                    if !rt.extra_args.is_empty() {
                        println!("  extra_args: {}", rt.extra_args.join(" "));
                    }
                    println!("  enabled   : {}", rt.enabled);
                    if let Some(argv) = preview {
                        println!("  argv      : {}", argv.join(" "));
                    }
                }
            }
            Ok(None) => handle_cli_result(
                Err(
                    CliError::not_found(format!("custom runtime '{id}' not found")).with_hint(
                        "Run `corral runtime list` to inspect configured custom runtimes.",
                    ),
                ),
                as_json || compact,
                compact,
            ),
            Err(e) => handle_cli_result(
                Err(CliError::usage(e.to_string())),
                as_json || compact,
                compact,
            ),
        },
        RuntimeCommands::Remove {
            id,
            json: as_json,
            compact,
        } => match remove_custom_runtime(None, &id) {
            Ok(removed) => {
                if as_json || compact {
                    print_json(
                        &ok_envelope(json!({ "id": id, "removed": removed }), None),
                        compact,
                    );
                } else if removed {
                    println!("Removed custom runtime '{id}'");
                } else {
                    println!("No custom runtime named '{id}'");
                }
            }
            Err(e) => handle_cli_result(
                Err(CliError::usage(e.to_string())),
                as_json || compact,
                compact,
            ),
        },
    }
}
