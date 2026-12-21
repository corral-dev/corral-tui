use super::*;

#[test]
fn resume_extra_argv_per_runtime() {
    assert_eq!(
        build_resume_extra_argv_with_catalog("claude", Some("opus"), Some("high"), &[]),
        vec!["--model", "opus", "--effort", "high"]
    );
    assert_eq!(
        build_resume_extra_argv_with_catalog("codex", Some("gpt-6.2-sol"), Some("xhigh"), &[]),
        vec![
            "-m",
            "gpt-6.2-sol",
            "-c",
            "model_reasoning_effort=\"xhigh\""
        ]
    );
    assert_eq!(
        build_resume_extra_argv_with_catalog("pi", Some("m1"), Some("max"), &[]),
        vec!["--model", "m1", "--thinking", "max"]
    );
}

#[test]
fn codex_apply_switch_argv_places_flags_before_session_id() {
    let base = vec!["codex".into(), "resume".into(), "sess-123".into()];
    let extra = vec!["-m".into(), "gpt-6.2-sol".into()];
    assert_eq!(
        apply_switch_argv_to_plan("codex", base, &extra),
        vec!["codex", "resume", "-m", "gpt-6.2-sol", "sess-123"]
    );
}

#[test]
fn parses_antigravity_variants_and_builds_variant_slug() {
    let raw = "\
Fetching available models...
gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-low\tGemini 4 Neon (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
";
    let models = parse_antigravity_models_output(raw);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "gemini-4-neon");
    assert_eq!(models[0].label, "Gemini 4 Neon");
    assert_eq!(models[0].efforts, vec!["low", "medium", "high", "xhigh"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
    assert_eq!(models[1].id, "gemini-pro-orchestrator-neon");
    assert!(models[1].efforts.is_empty());

    assert_eq!(
        normalize_selection("antigravity", Some("Gemini 4 Neon Medium"), None, &models),
        (Some("gemini-4-neon".into()), Some("medium".into()))
    );
    assert_eq!(
        build_resume_extra_argv_with_catalog(
            "antigravity",
            Some("gemini-4-neon"),
            Some("xhigh"),
            &models
        ),
        vec!["--model", "gemini-4-neon-xhigh"]
    );
}

#[test]
fn parses_codex_models_cache_with_per_model_efforts() {
    let raw = r#"{
            "models": [
                {
                    "slug": "gpt-6.2-sol",
                    "display_name": "GPT-6.2 Sol",
                    "visibility": "list",
                    "default_reasoning_level": "low",
                    "supported_reasoning_levels": [{"effort": "ultra"}, {"effort": "low"}, {"effort": "high"}]
                },
                {
                    "slug": "hidden-model",
                    "visibility": "hidden"
                }
            ]
        }"#;
    let models = parse_codex_models_cache(raw);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "gpt-6.2-sol");
    assert_eq!(models[0].efforts, vec!["low", "high", "ultra"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("low"));
}

#[test]
fn validates_model_strings() {
    assert!(validate_switch_value(Some("--evil"), "model").is_err());
    assert!(validate_switch_value(Some("bad\nline"), "model").is_err());
    assert_eq!(
        validate_switch_value(Some(" claude-opus "), "model").unwrap(),
        Some("claude-opus".into())
    );
}

#[test]
fn discover_models_matches_apple_wire_shape() {
    let v = discover_runtime_models("claude", Some("claude-sonnet-5-5"), Some("high"), false);
    assert_eq!(v["can_switch_model"], true);
    assert_eq!(v["can_switch_effort"], true);
    assert_eq!(v["requires_idle"], false);
    assert_eq!(v["current_model"], "claude-sonnet-5-5");
    assert_eq!(v["current_effort"], "high");
    assert!(v["models"].as_array().unwrap().len() >= 7);

    let oc = discover_runtime_models("opencode", None, None, false);
    assert_eq!(oc["can_switch_model"], false);
    assert_eq!(oc["can_switch_effort"], false);
}

#[test]
fn parses_claude_model_and_effort_pickers_and_receipts() {
    let model_screen = "\
Select model
❯ 1. Opus ✔   Opus 4.6 · Most capable
  2. Sonnet   Sonnet 4.6 · Daily driver
Enter to confirm · s to use this session only";
    let mp = parse_claude_picker(model_screen, "model").unwrap();
    assert_eq!(mp.selected, 0);
    assert_eq!(mp.choices.len(), 2);
    assert!(mp.choices[1].contains(&"sonnet 4.6".to_string()));

    let effort_screen = "\
Effort
        ▲
  low  medium  high
Enter to confirm · s to use this session only";
    let ep = parse_claude_picker(effort_screen, "effort").unwrap();
    assert_eq!(ep.selected, 1);
    assert_eq!(ep.choices, vec![vec!["low"], vec!["medium"], vec!["high"]]);

    let names = claude_target_names("model", "claude-sonnet-4-6");
    assert!(names.contains("sonnet 4.6"));
    assert_eq!(
        claude_receipt_count(
            "  ⎿ Set model to Sonnet 4.6 for this session only\n",
            "model",
            &names
        ),
        1
    );
}

#[test]
fn structured_model_sources_are_session_scoped() {
    let root = std::env::temp_dir().join(format!("corral-selection-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("events.jsonl");
    let overrides = root.join("overrides.json");
    let resolve = |rt: &str| {
        resolve_session_model_with_overrides_path(
            rt,
            "test-unknown",
            path.to_str().unwrap(),
            &overrides,
        )
    };
    fs::write(
        &path,
        r#"{"type":"user","model":"not-a-selection","payload":{"model":"fake"}}"#,
    )
    .unwrap();
    for rt in crate::scanner::ACTIVE_RUNTIMES {
        assert_eq!(resolve(rt), (None, None), "{rt} must not infer a selection");
    }
    for (rt, event, model) in [
        (
            "antigravity",
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","model":"gemini-4-neon-medium"}"#,
            "gemini-4-neon-medium",
        ),
        (
            "codex",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.4","effort":"high"}}"#,
            "gpt-5.4",
        ),
        (
            "claude",
            r#"{"type":"assistant","message":{"model":"claude-opus-4-6"}}"#,
            "claude-opus-4-6",
        ),
        (
            "pi",
            r#"{"type":"model_change","provider":"local","modelId":"new"}"#,
            "local/new",
        ),
    ] {
        fs::write(
            &path,
            format!(
                "{event}\n{{\"type\":\"user\",\"model\":\"fake\",\"text\":\"{}\"}}\n",
                "a".repeat(82000)
            ),
        )
        .unwrap();
        assert_eq!(resolve(rt).0.as_deref(), Some(model), "{rt}");
    }
    let cursor = root.join("test-unknown");
    fs::create_dir_all(&cursor).unwrap();
    fs::write(cursor.join("meta.json"), r#"{"modelId":"cursor-test"}"#).unwrap();
    assert_eq!(
        session_store::selection("cursor", "test-unknown", cursor.to_str().unwrap()),
        Some(("cursor-test".into(), None))
    );
    assert_eq!(
        session_store::selection("cursor", "other", cursor.to_str().unwrap()),
        None
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pi_fresh_session_does_not_claim_a_global_default_as_active() {
    let dir = std::env::temp_dir().join(format!("corral-cold-pi-resolve-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let history = dir.join("session.jsonl");
    let overrides = dir.join("overrides.json");
    fs::write(&history, r#"{"type":"session","version":3,"id":"new-pi"}"#).unwrap();
    let active = || {
        resolve_session_model_with_overrides_path(
            "pi",
            "new-pi",
            history.to_str().unwrap(),
            &overrides,
        )
    };
    assert_eq!(active(), (None, None));
    fs::write(&history, concat!(
        "{\"type\":\"session\",\"version\":3,\"id\":\"new-pi\"}\n",
        "{\"type\":\"model_change\",\"provider\":\"subswap-codex\",\"modelId\":\"gpt-6.3-astra\"}\n",
        "{\"type\":\"thinking_level_change\",\"thinkingLevel\":\"high\"}\n",
    )).unwrap();
    assert_eq!(
        active(),
        (
            Some("subswap-codex/gpt-6.3-astra".into()),
            Some("high".into())
        )
    );
    let _ = fs::remove_file(&history);
    let _ = fs::remove_dir(&dir);
}

#[test]
fn resolves_pi_provider_model_and_thinking_level_past_tail_window() {
    let dir = std::env::temp_dir().join(format!("corral-pi-model-resolve-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("pi-session.jsonl");
    let mut lines = vec![
        r#"{"type":"session","version":3,"id":"test"}"#.to_string(),
        r#"{"type":"model_change","provider":"subswap-codex","modelId":"gpt-6.2-sol"}"#.to_string(),
        r#"{"type":"thinking_level_change","thinkingLevel":"high"}"#.to_string(),
    ];
    for i in 0..120 {
        lines.push(format!(
            r#"{{"type":"custom","customType":"cc-thinking-timing","id":"n{i}"}}"#
        ));
    }
    lines.push(
            r#"{"type":"message","message":{"role":"assistant","provider":"subswap-codex","model":"gpt-6.2-sol"}}"#
                .to_string(),
        );
    fs::write(&path, lines.join("\n")).unwrap();

    let (m, e) = resolve_session_model_from_history("pi", path.to_str().unwrap(), None, None);
    assert_eq!(m.as_deref(), Some("subswap-codex/gpt-6.2-sol"));
    assert_eq!(e.as_deref(), Some("high"));

    // Do not transfer the previous model’s thinking level across a switch.
    let (m2, e2) = resolve_session_model_from_history(
        "pi",
        path.to_str().unwrap(),
        Some("subswap-codex/gpt-6.1-sol".into()),
        None,
    );
    assert_eq!(m2.as_deref(), Some("subswap-codex/gpt-6.1-sol"));
    assert_eq!(e2, None);

    let _ = fs::remove_file(&path);
    let _ = fs::remove_dir(&dir);
}

#[test]
fn resolves_runtime_default_models_from_local_configs() {
    let dir = std::env::temp_dir().join(format!(
        "corral-default-model-resolve-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".gemini/antigravity-cli")).unwrap();
    fs::create_dir_all(dir.join(".pi/agent")).unwrap();
    fs::create_dir_all(dir.join(".codex")).unwrap();
    fs::create_dir_all(dir.join(".claude")).unwrap();
    fs::create_dir_all(dir.join(".cursor")).unwrap();

    fs::write(
        dir.join(".gemini/antigravity-cli/settings.json"),
        r#"{"model": "Gemini 4 Neon (Medium)"}"#,
    )
    .unwrap();
    assert_eq!(
        resolve_runtime_default_model_from("antigravity", &dir),
        (Some("Gemini 4 Neon".into()), Some("medium".into()))
    );

    fs::write(
        dir.join(".pi/agent/settings.json"),
        r#"{
                "defaultProvider": "llm-gateway",
                "defaultModel": "gemini-4-hydrogen",
                "defaultThinkingLevel": "xhigh",
                "modelThinkingLevels": {
                    "llm-gateway/gemini-4-hydrogen": "high"
                }
            }"#,
    )
    .unwrap();
    assert_eq!(
        resolve_runtime_default_model_from("pi", &dir),
        (
            Some("llm-gateway/gemini-4-hydrogen".into()),
            Some("high".into())
        )
    );

    // When enabledModels excludes defaultProvider/defaultModel, match Pi's fallback.
    fs::write(
        dir.join(".pi/agent/settings.json"),
        r#"{
                "defaultProvider": "llm-gateway",
                "defaultModel": "gemini-4-hydrogen",
                "defaultThinkingLevel": "medium",
                "enabledModels": ["subswap-codex/gpt-6.2-sol", "subswap-codex/gpt-6.1-terra"],
                "modelThinkingLevels": {
                    "subswap-codex/gpt-6.2-sol": "xhigh",
                    "llm-gateway/gemini-4-hydrogen": "high"
                }
            }"#,
    )
    .unwrap();
    assert_eq!(
        resolve_runtime_default_model_from("pi", &dir),
        (
            Some("subswap-codex/gpt-6.2-sol".into()),
            Some("xhigh".into())
        )
    );

    fs::write(
            dir.join(".codex/config.toml"),
            "model = \"gpt-6.2-sol\"\nmodel_reasoning_effort = \"xhigh\"\n[projects.\"/tmp\"]\nmodel = \"ignored\"\n",
        )
        .unwrap();
    assert_eq!(
        resolve_runtime_default_model_from("codex", &dir),
        (Some("gpt-6.2-sol".into()), Some("xhigh".into()))
    );

    fs::write(
        dir.join(".claude/settings.json"),
        r#"{"model": "opus", "env": {"CLAUDE_CODE_EFFORT_LEVEL": "max"}}"#,
    )
    .unwrap();
    assert_eq!(
        resolve_runtime_default_model_from("claude", &dir),
        (Some("opus".into()), Some("max".into()))
    );

    fs::write(
        dir.join(".cursor/cli-config.json"),
        r#"{"model": {"displayModelId": "auto", "modelId": "default"}}"#,
    )
    .unwrap();
    assert_eq!(
        resolve_runtime_default_model_from("cursor", &dir),
        (Some("auto".into()), None)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remembers_per_runtime_default_model_and_effort_roundtrip() {
    let dir = std::env::temp_dir().join(format!(
        "corral-runtime-defaults-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("model-runtime-defaults.json");

    assert_eq!(load_runtime_default_from(&path, "pi"), (None, None));
    record_runtime_default_to(
        &path,
        "pi",
        Some("subswap-codex/gpt-6.2-sol"),
        Some("xhigh"),
    );
    assert_eq!(
        load_runtime_default_from(&path, "pi"),
        (
            Some("subswap-codex/gpt-6.2-sol".into()),
            Some("xhigh".into())
        )
    );
    // Switching to a model with no effort clears the stale effort cleanly.
    record_runtime_default_to(&path, "pi", Some("subswap-codex/non-reasoning"), None);
    assert_eq!(
        load_runtime_default_from(&path, "pi"),
        (Some("subswap-codex/non-reasoning".into()), None)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pending_switch_store_roundtrip() {
    let dir =
        std::env::temp_dir().join(format!("corral-pending-switch-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("model-pending-switches.json");

    assert_eq!(load_pending_switch_from(&path, "codex", "abc123"), None);
    record_pending_switch_to(&path, "codex", "abc123", Some("gpt-6.2-sol"), Some("high"));
    assert_eq!(
        load_pending_switch_from(&path, "codex", "abc123"),
        Some((Some("gpt-6.2-sol".into()), Some("high".into())))
    );
    clear_pending_switch_from(&path, "codex", "abc123");
    assert_eq!(load_pending_switch_from(&path, "codex", "abc123"), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_pending_switch_writes_do_not_lose_updates() {
    let dir = std::env::temp_dir().join(format!(
        "corral-pending-switch-concurrent-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let path = std::sync::Arc::new(dir.join("model-pending-switches.json"));

    let mut handles = Vec::new();
    for idx in 0..12 {
        let p = std::sync::Arc::clone(&path);
        handles.push(std::thread::spawn(move || {
            record_pending_switch_to(
                &p,
                "codex",
                &format!("sess-{idx}"),
                Some("gpt-6.2-sol"),
                Some("high"),
            );
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    for idx in 0..12 {
        assert_eq!(
            load_pending_switch_from(&path, "codex", &format!("sess-{idx}")),
            Some((Some("gpt-6.2-sol".into()), Some("high".into())))
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn set_session_model_defers_while_working_and_converges_when_idle() {
    // Backup any existing user state files so the test never pollutes host defaults.
    let orig_overrides = fs::read(overrides_path()).ok();
    let orig_defaults = fs::read(runtime_defaults_path()).ok();
    let orig_pending = fs::read(pending_switches_path()).ok();

    let sid = format!("offline-first-test-{}", std::process::id());
    let key = format!("codex:{sid}");
    let mut sess = SwitchSession {
        key: key.clone(),
        runtime: "codex".into(),
        id: sid.clone(),
        path: String::new(),
        pane: Some(format!("corral-codex-{sid}")),
        attention: "working".into(),
    };
    let restarted = std::sync::atomic::AtomicUsize::new(0);
    let restart_fn = |extra: &[String]| -> Result<(), String> {
        assert!(extra.contains(&"-m".to_string()));
        assert!(extra.contains(&"gpt-6.2-sol".to_string()));
        restarted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };

    // While working: must NOT return busy error; defers cleanly without restarting.
    let deferred = set_session_model(&sess, Some("gpt-6.2-sol"), Some("xhigh"), &restart_fn)
        .expect("working session must accept deferred model switch");
    assert_eq!(deferred["ok"], true);
    assert_eq!(deferred["applied"], "deferred");
    assert_eq!(deferred["model"], "gpt-6.2-sol");
    assert_eq!(deferred["reasoning_level"], "xhigh");
    assert_eq!(restarted.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(has_pending_switch(&key));
    assert_eq!(
        load_pending_switch("codex", &sid),
        Some((Some("gpt-6.2-sol".into()), Some("xhigh".into())))
    );
    assert_eq!(resolve_session_model("codex", &sid, ""), (None, None));

    // Once idle: applies immediately via restart and clears pending switch.
    sess.attention = "none".into();
    let applied = set_session_model(&sess, Some("gpt-6.2-sol"), Some("xhigh"), &restart_fn)
        .expect("idle session must apply switch immediately");
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["applied"], "immediate");
    assert_eq!(restarted.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!has_pending_switch(&key));

    // Unsupported runtime still rejects immediately even while working.
    let oc_sess = SwitchSession {
        key: format!("opencode:{sid}"),
        runtime: "opencode".into(),
        id: sid,
        path: String::new(),
        pane: None,
        attention: "working".into(),
    };
    let err = set_session_model(&oc_sess, Some("any-model"), None, &|_| Ok(()))
        .expect_err("unsupported runtime must still reject");
    assert_eq!(err.0, "unavailable");

    // Restore original user state files cleanly.
    match orig_overrides {
        Some(bytes) => {
            let _ = fs::write(overrides_path(), bytes);
        }
        None => {
            let _ = fs::remove_file(overrides_path());
        }
    }
    match orig_defaults {
        Some(bytes) => {
            let _ = fs::write(runtime_defaults_path(), bytes);
        }
        None => {
            let _ = fs::remove_file(runtime_defaults_path());
        }
    }
    match orig_pending {
        Some(bytes) => {
            let _ = fs::write(pending_switches_path(), bytes);
        }
        None => {
            let _ = fs::remove_file(pending_switches_path());
        }
    }
}

#[test]
fn newer_history_file_supersedes_stale_override_while_fresh_override_wins() {
    let dir = std::env::temp_dir().join(format!(
        "corral-model-override-mtime-{}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    let overrides_file = dir.join("model-overrides.json");
    let history_file = dir.join("session.jsonl");
    let sid = "sess-tui-switch-1";

    // Write a stale override timestamped 120 seconds in the past.
    let stale_ts = now_unix_secs() - 120.0;
    let stale_json = serde_json::json!({
        format!("codex:{sid}"): {
            "model": "gpt-5.1",
            "effort": "low",
            "updated_at": stale_ts,
        }
    });
    fs::write(
        &overrides_file,
        serde_json::to_string_pretty(&stale_json).unwrap(),
    )
    .unwrap();

    // Write a fresh Codex history JSONL where the user switched to gpt-5.4 / high in TUI.
    fs::write(
        &history_file,
        "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\",\"effort\":\"high\"}}\n",
    )
    .unwrap();

    // History mtime is newer than stale_ts -> history wins.
    assert_eq!(
        resolve_session_model_with_overrides_path(
            "codex",
            sid,
            history_file.to_str().unwrap(),
            &overrides_file,
        ),
        (Some("gpt-5.4".into()), Some("high".into()))
    );

    // Now record a fresh Corral override after the history write -> fresh override wins.
    record_switch_override_to(
        &overrides_file,
        "codex",
        sid,
        Some("gpt-5.4-mini"),
        Some("medium"),
    );
    assert_eq!(
        resolve_session_model_with_overrides_path(
            "codex",
            sid,
            history_file.to_str().unwrap(),
            &overrides_file,
        ),
        (Some("gpt-5.4-mini".into()), Some("medium".into()))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resolve_session_model_skips_claude_synthetic_placeholder() {
    let dir = std::env::temp_dir().join(format!(
        "corral-ms-synth-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    let history_file = dir.join("claude.jsonl");
    let overrides_file = dir.join("overrides.json");
    fs::write(
        &history_file,
        concat!(
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-6\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\"}}\n",
        ),
    )
    .unwrap();
    let (m, _) = resolve_session_model_with_overrides_path(
        "claude",
        "synth-test",
        history_file.to_str().unwrap(),
        &overrides_file,
    );
    assert_eq!(m.as_deref(), Some("claude-opus-4-6"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn normalize_selection_strips_pi_colon_effort() {
    let catalog = vec![ModelOption {
        id: "subswap-opencode-go/deepseek-v4.1-flash".into(),
        label: "deepseek-v4.1-flash".into(),
        efforts: vec!["off".into(), "high".into(), "max".into()],
        ..Default::default()
    }];
    assert_eq!(
        normalize_selection(
            "pi",
            Some("subswap-opencode-go/deepseek-v4.1-flash:max"),
            None,
            &catalog
        ),
        (
            Some("subswap-opencode-go/deepseek-v4.1-flash".into()),
            Some("max".into())
        )
    );
    assert_eq!(
        normalize_selection(
            "pi",
            Some("deepseek-v4.1-flash:high"),
            Some("max"),
            &catalog
        ),
        (
            Some("subswap-opencode-go/deepseek-v4.1-flash".into()),
            Some("max".into())
        )
    );
}

#[test]
fn resolve_session_model_state_returns_normalized_antigravity_model_and_effort() {
    let dir = std::env::temp_dir().join(format!(
        "corral-ms-agy-norm-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    let history_file = dir.join("agy.jsonl");
    fs::write(
        &history_file,
        "{\"type\":\"assistant\",\"model\":\"Gemini 4 Neon High\",\"thinkingLevel\":\"high\"}\n",
    )
    .unwrap();
    let (model, effort, catalog) = resolve_session_model_state(
        "antigravity",
        "agy-norm-test",
        history_file.to_str().unwrap(),
        false,
    );
    let m = model.expect("resolved model");
    assert!(
        !m.to_ascii_lowercase().ends_with(" high"),
        "expected normalized antigravity model without trailing effort, got {m:?}"
    );
    assert_eq!(effort.as_deref(), Some("high"));
    assert_eq!(
        catalog.get("current_model").and_then(Value::as_str),
        Some(m.as_str())
    );
    assert_eq!(
        catalog.get("current_effort").and_then(Value::as_str),
        Some("high")
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn normalize_selection_clears_stale_effort_for_effortless_orchestrator_model() {
    let catalog = vec![
        ModelOption {
            id: "gemini-pro-orchestrator-neon".into(),
            label: "Orchestrator (Neon)".into(),
            efforts: vec![],
            provider: None,
            default_effort: None,
            variant_ids: std::collections::BTreeMap::new(),
            cacheable: Some(true),
        },
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini Neon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            provider: None,
            default_effort: Some("medium".into()),
            variant_ids: std::collections::BTreeMap::from([(
                "high".into(),
                "gemini-4-neon-high".into(),
            )]),
            cacheable: Some(true),
        },
    ];
    assert_eq!(
        normalize_selection(
            "antigravity",
            Some("Orchestrator (Neon)"),
            Some("high"),
            &catalog
        ),
        (Some("gemini-pro-orchestrator-neon".into()), None)
    );
    assert_eq!(
        normalize_selection(
            "antigravity",
            Some("gemini-pro-orchestrator-neon"),
            Some("medium"),
            &catalog
        ),
        (Some("gemini-pro-orchestrator-neon".into()), None)
    );
    assert_eq!(
        normalize_selection("antigravity", Some("gemini-4-neon-high"), None, &catalog),
        (Some("gemini-4-neon".into()), Some("high".into()))
    );
}
