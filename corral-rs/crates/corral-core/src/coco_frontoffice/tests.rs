use super::messages::*;
use super::projection::*;
use super::tools::*;
use super::turn::*;
use super::*;

use crate::llm_gateway::ToolCall;
use std::sync::atomic::AtomicUsize;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "corral-coco-frontoffice-test-{name}-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn fast_direct_reply_commits_user_and_assistant_atomically() {
    let dir = temp_dir("direct");
    let cancel = Arc::new(AtomicBool::new(false));
    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "你好",
        Some("cmd-1"),
        None,
        "test",
        "mock-fast",
        cancel,
        |_msgs, _tools| {
            Ok(GatewayChatResult {
                content: Some("你好 Max，有什么我可以帮你的？".into()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                model: Some("mock-fast".into()),
                finish_reason: None,
                usage: None,
            })
        },
        |_job_id| Ok(()),
    )
    .unwrap();

    assert!(!outcome.canceled);
    assert_eq!(outcome.reply, "你好 Max，有什么我可以帮你的？");
    assert!(outcome.spawned_job_ids.is_empty());
    let (items, latest_seq, _) = project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].role, "user");
    assert_eq!(items[1].role, "assistant");
    assert_eq!(latest_seq, outcome.assistant_event_seq);
    let snap = coco_summary_snapshot(&dir, false);
    assert!(!snap.unread);
    assert_eq!(snap.last_role, "assistant");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn async_task_spawns_background_job_and_replies_immediately() {
    let dir = temp_dir("spawn");
    let cancel = Arc::new(AtomicBool::new(false));
    let round = AtomicUsize::new(0);
    let spawned = Mutex::new(Vec::new());

    let outcome = run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "帮我检查那两个额度用完的 pi 会话，恢复后发继续",
            Some("cmd-2"),
            None,
            "test",
            "mock-fast",
            cancel,
            |msgs, tools| {
                let r = round.fetch_add(1, Ordering::SeqCst);
                if r == 0 {
                    assert!(!tools.is_empty());
                    Ok(GatewayChatResult {
                        content: None,
                    reasoning_content: None,
                        tool_calls: vec![ToolCall {
                            id: "tc_1".into(),
                            name: "spawn_background_job".into(),
                            arguments: json!({
                                "title": "监控 Pi 额度并续跑",
                                "prompt": "Check exhausted pi sessions and send continue when recovered."
                            })
                            .to_string(),
                        }],
                        model: Some("mock-fast".into()),
                    finish_reason: None,
                    usage: None,
                    })
                } else {
                    assert!(msgs.iter().any(|m| m.get("role").and_then(Value::as_str) == Some("tool")));
                    Ok(GatewayChatResult {
                        content: Some("好，我已经放到后台盯着那两个 Pi 会话了，额度恢复后发完继续再告诉你。".into()),
                    reasoning_content: None,
                        tool_calls: Vec::new(),
                        model: Some("mock-fast".into()),
                        finish_reason: None,
                    usage: None,
                    })
                }
            },
            |job_id| {
                spawned.lock().unwrap().push(job_id.to_string());
                Ok(())
            },
        )
        .unwrap();

    assert_eq!(outcome.spawned_job_ids.len(), 1);
    assert_eq!(spawned.lock().unwrap().len(), 1);
    assert!(outcome.reply.contains("后台"));

    let snap = coco_summary_snapshot(&dir, false);
    assert_eq!(snap.active_jobs_count, 1);

    // When worker finishes, outcome appears cleanly in canonical timeline.
    let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let job_id = outcome.spawned_job_ids[0].clone();
    tl.finish_job(&job_id, "completed", "已发送继续指令", "coco-worker")
        .unwrap();
    let (items, _, _) = project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[2].kind, "job_completed");
    assert!(items[2].text.contains("已发送继续指令"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn memory_matter_and_mute_tools_execute_locally() {
    let dir = temp_dir("tools");
    let mut spawned = Vec::new();
    let mut spawned_keys = HashMap::new();
    let mut noop = |_id: &str| Ok(());
    let r1 = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "remember_memory",
        &json!({"id":"user.name","kind":"profile","content":"Max"}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    assert!(r1.contains("\"ok\":true"));

    let r2 = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "add_matter",
        &json!({"kind":"reminder","title":"拍路由器照片","in_minutes":60}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    assert!(r2.contains("\"ok\":true"));

    let r3 = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "add_mute",
        &json!({"topic":"noisy build"}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    assert!(r3.contains("\"ok\":true"));

    // Duplicate spawn_background_job in the same turn must deduplicate.
    let job_args = json!({"title":"Check quotas","prompt":"Run corral quotas --json"});
    let j1 = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "spawn_background_job",
        &job_args,
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    let j2 = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "spawn_background_job",
        &job_args,
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    assert!(j1.contains("\"ok\":true"));
    assert!(j2.contains("\"deduplicated\":true"));
    assert_eq!(spawned.len(), 1);

    let mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
    assert_eq!(mem.search("Max", None, 5).unwrap().len(), 1);
    let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    assert_eq!(
        tl.list_matters(DEFAULT_THREAD_ID, Some("open"), 5)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(tl.list_mutes(DEFAULT_THREAD_ID).unwrap().len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn canceled_turn_skips_assistant_commit() {
    let dir = temp_dir("cancel");
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_in = Arc::clone(&cancel);
    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "Cancel me",
        Some("cmd-c"),
        None,
        "test",
        "mock-fast",
        cancel,
        move |_msgs, _tools| {
            cancel_in.store(true, Ordering::SeqCst);
            Ok(GatewayChatResult {
                content: Some("Should not commit".into()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                model: Some("mock-fast".into()),
                finish_reason: None,
                usage: None,
            })
        },
        |_job_id| Ok(()),
    )
    .unwrap();

    assert!(outcome.canceled);
    assert_eq!(outcome.assistant_event_seq, 0);
    let (items, _, _) = project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].role, "user");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn coco_settings_default_off_and_roundtrip() {
    let dir = temp_dir("settings");
    let path = dir.join("coco.json");
    assert!(!load_coco_settings_from(&path).enabled);
    let cfg = CocoSettings {
        enabled: true,
        model: Some("chat-fast".to_string()),
    };
    save_coco_settings_to(&path, &cfg).unwrap();
    let loaded = load_coco_settings_from(&path);
    assert!(loaded.enabled);
    assert_eq!(loaded.model.as_deref(), Some("chat-fast"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn anti_hallucination_triggers_correction_and_honest_fallback() {
    let dir = temp_dir("anti-hallucination");
    let cancel = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in = Arc::clone(&calls);

    // 1) Model lies twice -> replaced with honest fallback.
    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "帮我给 pi:abc 发一句继续",
        Some("cmd-lie"),
        None,
        "test",
        "mock-fast",
        cancel,
        move |msgs, _tools| {
            let n = calls_in.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                assert!(msgs.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("VERIFICATION FAILED"));
            }
            Ok(GatewayChatResult {
                content: Some("我现在就补发，发完把结果告诉你。".into()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                model: Some("mock-fast".into()),
                finish_reason: None,
                usage: None,
            })
        },
        |_job_id| Ok(()),
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.reply, HONEST_UNEXECUTED_FALLBACK);
    assert!(outcome.spawned_job_ids.is_empty());

    // 2) Model lies on draft 1, then calls spawn_background_job on corrective retry.
    let cancel2 = Arc::new(AtomicBool::new(false));
    let calls2 = Arc::new(AtomicUsize::new(0));
    let calls2_in = Arc::clone(&calls2);
    let spawned = Arc::new(Mutex::new(Vec::<String>::new()));
    let spawned_in = Arc::clone(&spawned);
    let outcome2 = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "帮我补发",
        Some("cmd-retry"),
        None,
        "test",
        "mock-fast",
        cancel2,
        move |_msgs, _tools| {
            let n = calls2_in.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Ok(GatewayChatResult {
                    content: Some("我现在就发。".into()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-fast".into()),
                    finish_reason: None,
                    usage: None,
                }),
                1 => Ok(GatewayChatResult {
                    content: None,
                    reasoning_content: None,
                    tool_calls: vec![ToolCall {
                        id: "call_fix".into(),
                        name: "spawn_background_job".into(),
                        arguments: json!({"title":"Send continue","prompt":"Send 继续 to pi:abc"})
                            .to_string(),
                    }],
                    model: Some("mock-fast".into()),
                    finish_reason: None,
                    usage: None,
                }),
                _ => Ok(GatewayChatResult {
                    content: Some("已在后台启动补发任务。".into()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-fast".into()),
                    finish_reason: None,
                    usage: None,
                }),
            }
        },
        move |job_id| {
            spawned_in.lock().unwrap().push(job_id.to_string());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcome2.spawned_job_ids.len(), 1);
    assert_eq!(spawned.lock().unwrap().len(), 1);
    assert_eq!(outcome2.reply, "已在后台启动补发任务。");
    assert!(claims_unexecuted_action("我现在就补发"));
    assert!(claims_unexecuted_action("I'll send that right away"));
    assert!(!claims_unexecuted_action("你好，有什么可以帮你的？"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn schedule_background_job_tool_creates_scheduled_job_matter() {
    let dir = temp_dir("schedule-tool");
    let cancel = Arc::new(AtomicBool::new(false));
    let step = Arc::new(AtomicUsize::new(0));
    let step_in = Arc::clone(&step);
    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "10分钟后帮我检查额度并发送继续",
        Some("cmd-sched"),
        None,
        "test",
        "mock-fast",
        cancel,
        move |_msgs, _tools| {
            let n = step_in.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(GatewayChatResult {
                    content: None,
                    reasoning_content: None,
                    tool_calls: vec![ToolCall {
                        id: "call_sched".into(),
                        name: "schedule_background_job".into(),
                        arguments: json!({
                            "title": "Quota recovery continue",
                            "prompt": "Check corral quotas --json and submit 继续",
                            "in_minutes": 10
                        })
                        .to_string(),
                    }],
                    model: Some("mock-fast".into()),
                    finish_reason: None,
                    usage: None,
                })
            } else {
                Ok(GatewayChatResult {
                    content: Some("已安排 10 分钟后的后台执行任务。".into()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-fast".into()),
                    finish_reason: None,
                    usage: None,
                })
            }
        },
        |_job_id| Ok(()),
    )
    .unwrap();
    assert_eq!(outcome.tool_calls_executed, vec!["schedule_background_job"]);
    let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let matters = tl
        .list_matters(DEFAULT_THREAD_ID, Some("open"), 10)
        .unwrap();
    assert_eq!(matters.len(), 1);
    assert_eq!(matters[0].kind, "scheduled_job");
    assert!(matters[0].body.contains("corral quotas"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn internal_lifecycle_events_stay_hidden_from_ui_and_unread_but_reach_system_prompt() {
    let dir = temp_dir("internal-ctx");
    let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "lifecycle",
            visibility: "internal",
            role: "system",
            text: "Coco 开关已关闭（关闭期间暂停主动提醒与后台定时触发）。",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "coco-settings",
        },
        1_798_019_100_000,
    )
    .unwrap();

    let (items, latest_seq, _) = project_coco_conversation(&dir, DEFAULT_THREAD_ID, 20).unwrap();
    assert!(items.is_empty());
    assert_eq!(latest_seq, 0);
    assert!(!coco_summary_snapshot(&dir, false).unread);

    let msgs = build_frontoffice_messages(&dir, DEFAULT_THREAD_ID, 1, "为什么晚了？").unwrap();
    let sys_prompt = msgs[0]["content"].as_str().unwrap();
    assert!(sys_prompt.contains("Recent System Context (Internal)"));
    assert!(sys_prompt.contains("Coco 开关已关闭"));
    assert!(sys_prompt.contains("FOCUS & LATENCY RULE"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn context_auto_recalls_unpinned_memory_merges_assistant_bursts_and_includes_snoozed_matters() {
    let dir = temp_dir("ctx-engineering");
    let mut mem = CocoMemoryStore::open_in_dir(&dir).unwrap();
    mem.upsert(MemoryUpsert {
        id: Some("user.name".into()),
        kind: crate::coco_memory::MemoryKind::Profile,
        pinned: Some(true),
        content: "User's name is Max".into(),
        tags: vec![],
        source: "test".into(),
        actor: "test".into(),
        expires_at: None,
        expected_revision: None,
    })
    .unwrap();
    mem.upsert(MemoryUpsert {
        id: Some("pref.coffee".into()),
        kind: crate::coco_memory::MemoryKind::Preference,
        pinned: Some(false),
        content: "Max prefers cold brew oolong tea over coffee".into(),
        tags: vec!["drink".into()],
        source: "sleep-consolidation".into(),
        actor: "coco-sleep".into(),
        expires_at: None,
        expected_revision: None,
    })
    .unwrap();

    let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let now = now_unix_ms();
    let m = tl
        .add_matter_at(
            NewCocoMatter {
                thread_id: DEFAULT_THREAD_ID,
                kind: "reminder",
                title: "买乌龙茶",
                body: "冷泡茶包",
                due_at_ms: Some(now + 3_600_000),
                window_minutes: None,
                watch_session_key: None,
                watch_cwd_contains: None,
                action_cwd: None,
                action_runtime: None,
                dedupe_key: None,
                actor: "test",
            },
            now,
        )
        .unwrap();
    tl.snooze_matter_at(&m.matter_id, now + 7_200_000, "test", now)
        .unwrap();
    tl.add_mute_at(
        DEFAULT_THREAD_ID,
        "expired-topic",
        None,
        Some(now - 10_000),
        "test",
        now,
    )
    .unwrap();
    tl.add_mute_at(
        DEFAULT_THREAD_ID,
        "active-topic",
        None,
        Some(now + 60_000),
        "test",
        now,
    )
    .unwrap();

    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "user_message",
            visibility: "user",
            role: "user",
            text: "早上好",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "test",
        },
        now - 120_000,
    )
    .unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "assistant_message",
            visibility: "user",
            role: "assistant",
            text: "Connection error.: ECONNRESET",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: Some("⚠️已中断:1"),
            actor: "daemon-ingest",
        },
        now - 110_000,
    )
    .unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "proactive_message",
            visibility: "user",
            role: "assistant",
            text: "任务 A 完成",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "daemon-auto",
        },
        now - 90_000,
    )
    .unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "proactive_message",
            visibility: "user",
            role: "assistant",
            text: "任务 B 完成",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "daemon-auto",
        },
        now - 60_000,
    )
    .unwrap();

    let (msgs, stats) = build_frontoffice_messages_with_stats(
        &dir,
        DEFAULT_THREAD_ID,
        999,
        "我想喝点 oolong tea",
        &[],
    )
    .unwrap();
    let sys = msgs[0]["content"].as_str().unwrap();
    assert!(sys.contains("Relevant Memory (Auto-Recalled)"));
    assert!(sys.contains("pref.coffee"));
    assert!(sys.contains("买乌龙茶"));
    assert!(sys.contains("[snoozed]"));
    assert!(sys.contains("active-topic"));
    assert!(!sys.contains("expired-topic"));
    assert_eq!(stats["recalled_memories"], 1);

    let roles: Vec<&str> = msgs
        .iter()
        .skip(1)
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "user"]);
    let merged_assistant = msgs[2]["content"].as_str().unwrap();
    assert!(merged_assistant.contains("任务 A 完成"));
    assert!(merged_assistant.contains("任务 B 完成"));
    assert!(!merged_assistant.contains("ECONNRESET"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_only_tool_does_not_bypass_anti_hallucination_and_persists_trace() {
    let dir = temp_dir("guardrail-readonly");
    let cancel = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in = Arc::clone(&calls);

    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "帮我查下额度并给 pi:abc 发继续",
        Some("cmd-ro"),
        None,
        "test",
        "mock-fast",
        cancel,
        move |_msgs, _tools| {
            let n = calls_in.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Ok(GatewayChatResult {
                    content: None,
                    reasoning_content: None,
                    tool_calls: vec![ToolCall {
                        id: "tc_ro".into(),
                        name: "read_quota_snapshot".into(),
                        arguments: "{}".into(),
                    }],
                    model: Some("mock-actual".into()),
                    finish_reason: None,
                    usage: Some(crate::llm_gateway::GatewayTokenUsage {
                        prompt_tokens: 100,
                        completion_tokens: 20,
                        total_tokens: 120,
                    }),
                }),
                _ => Ok(GatewayChatResult {
                    content: Some("我现在就补发给 pi:abc，发完把结果告诉你。".into()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-actual".into()),
                    finish_reason: None,
                    usage: Some(crate::llm_gateway::GatewayTokenUsage {
                        prompt_tokens: 150,
                        completion_tokens: 30,
                        total_tokens: 180,
                    }),
                }),
            }
        },
        |_job_id| Ok(()),
    )
    .unwrap();

    assert!(outcome.correction_triggered);
    assert_eq!(outcome.reply, HONEST_UNEXECUTED_FALLBACK);
    assert_eq!(outcome.model, "mock-actual");
    assert_eq!(outcome.total_tokens, 480);
    assert!(outcome.trace_id.is_some());

    let tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let traces = tl.list_traces(DEFAULT_THREAD_ID, 5).unwrap();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].model_actual, "mock-actual");
    assert!(traces[0].correction_triggered);
    assert!(traces[0].steps_json.contains("read_quota_snapshot"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn frontoffice_local_time_formats_virtual_clock_timestamp() {
    // 2027-06-15 00:00:00 UTC -> valid 2027-06-14/15 local calendar date in any timezone
    let formatted = format_local_time_from_unix_ms(1_813_017_600_000);
    assert!(
        formatted.starts_with("2027-06-1"),
        "unexpected formatted local time: {formatted}"
    );
}

#[test]
fn remember_memory_prevents_pin_creep_on_non_profile_records() {
    let dir = temp_dir("pin-creep");
    let mut spawned = Vec::new();
    let mut spawned_keys = HashMap::new();
    let mut noop = |_id: &str| Ok(());

    // 1) Ordinary preference must NOT be pinned even when model passes pinned: true.
    let r_pref = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "remember_memory",
        &json!({"id":"pref.editor","kind":"preference","content":"Helix","pinned":true}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    let v_pref: Value = serde_json::from_str(&r_pref).unwrap();
    assert_eq!(v_pref["ok"], true);
    assert_eq!(v_pref["pinned"], false);

    // 2) Profile record IS pinned by default.
    let r_prof = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "remember_memory",
        &json!({"id":"user.allergy","kind":"profile","content":"花生过敏"}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    let v_prof: Value = serde_json::from_str(&r_prof).unwrap();
    assert_eq!(v_prof["ok"], true);
    assert_eq!(v_prof["pinned"], true);

    // 3) Updating an already-pinned non-profile record preserves pinned=true.
    {
        let mut store = CocoMemoryStore::open_in_dir(&dir).unwrap();
        store
            .upsert(MemoryUpsert {
                id: Some("pref.style".into()),
                kind: crate::coco_memory::MemoryKind::Preference,
                pinned: Some(true),
                content: "回复极简".into(),
                tags: Vec::new(),
                source: "user".into(),
                actor: "user".into(),
                expected_revision: None,
                expires_at: None,
            })
            .unwrap();
    }
    let r_upd = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "remember_memory",
        &json!({"id":"pref.style","kind":"preference","content":"回复极简直接"}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    let v_upd: Value = serde_json::from_str(&r_upd).unwrap();
    assert_eq!(v_upd["ok"], true);
    assert_eq!(v_upd["pinned"], true);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn add_mute_honors_expires_in_hours() {
    let dir = temp_dir("mute-expiry");
    let mut spawned = Vec::new();
    let mut spawned_keys = HashMap::new();
    let mut noop = |_id: &str| Ok(());
    let before = now_unix_ms();
    let r = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "add_mute",
        &json!({"topic":"首页改版","reason":"deferred","expires_in_hours":12}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    let v: Value = serde_json::from_str(&r).unwrap();
    assert_eq!(v["ok"], true);
    let exp = v["expires_at_ms"].as_i64().expect("expires_at_ms");
    assert!(exp >= before + 11 * 3_600_000 && exp <= before + 13 * 3_600_000);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn select_frontoffice_tools_always_exposes_full_stable_schema() {
    let full_len = frontoffice_tools_schema().len();
    for prompt in [
        "今晚晚饭吃啥好？记得不吃香菜",
        "给我安排 CoCo 的改造，聊天窗口改成气泡式界面",
        "只用管trailore",
        "帮我看下当前 Claude 额度",
        "谢谢",
    ] {
        let tools = select_frontoffice_tools(prompt, &[], 0);
        assert_eq!(tools.len(), full_len, "prompt={prompt}");
        assert!(tools
            .iter()
            .any(|t| t["function"]["name"] == "spawn_background_job"));
    }
}

#[test]
fn tools_stay_stable_across_rounds_to_preserve_prefix_cache_and_prevent_dsml_leaks() {
    let dir = temp_dir("stable-tools-r2");
    let full_len = frontoffice_tools_schema().len();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in = Arc::clone(&calls);
    let tool_counts_seen = Arc::new(Mutex::new(Vec::<usize>::new()));
    let counts_in = Arc::clone(&tool_counts_seen);
    let cancel = Arc::new(AtomicBool::new(false));
    let outcome =
        run_frontoffice_turn_with_llm(
            &dir,
            DEFAULT_THREAD_ID,
            "记住我最近改喝乌龙茶了",
            Some("cmd-stable-tools-r2"),
            None,
            "test",
            "mock-model",
            cancel,
            move |_msgs, active_tools| {
                counts_in.lock().unwrap().push(active_tools.len());
                let n = calls_in.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(GatewayChatResult {
                        content: None,
                        reasoning_content: None,
                        tool_calls: vec![ToolCall {
                            id: "call-1".into(),
                            name: "remember_memory".into(),
                            arguments:
                                r#"{"id":"pref.tea","kind":"preference","content":"改喝乌龙茶"}"#
                                    .into(),
                        }],
                        model: Some("mock-model".into()),
                        finish_reason: Some("tool_calls".into()),
                        usage: None,
                    })
                } else {
                    Ok(GatewayChatResult {
                        content: Some("记下了，以后按乌龙茶来。".into()),
                        reasoning_content: None,
                        tool_calls: Vec::new(),
                        model: Some("mock-model".into()),
                        finish_reason: Some("stop".into()),
                        usage: None,
                    })
                }
            },
            |_job_id| Ok(()),
        )
        .unwrap();
    assert_eq!(outcome.reply, "记下了，以后按乌龙茶来。");
    let seen = tool_counts_seen.lock().unwrap().clone();
    assert_eq!(seen, vec![full_len, full_len]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn empty_reply_triggers_recovery_and_never_falls_back_to_shoudao() {
    let dir = temp_dir("empty-recovery");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in = Arc::clone(&calls);
    let cancel = Arc::new(AtomicBool::new(false));
    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "帮我看一下计划",
        Some("cmd-empty-rec"),
        None,
        "test",
        "mock-model",
        cancel,
        move |_msgs, _active_tools| {
            let n = calls_in.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(GatewayChatResult {
                    content: None,
                    reasoning_content: Some("deep thinking truncated".into()),
                    tool_calls: Vec::new(),
                    model: Some("mock-model".into()),
                    finish_reason: Some("length".into()),
                    usage: None,
                })
            } else {
                Ok(GatewayChatResult {
                    content: Some("这是整理好的 Trailore 下一步计划。".into()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-model".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
        },
        |_job_id| Ok(()),
    )
    .unwrap();
    assert_eq!(outcome.reply, "这是整理好的 Trailore 下一步计划。");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Even if recovery also returns empty, NEVER fall back to "收到。".
    let cancel2 = Arc::new(AtomicBool::new(false));
    let outcome2 = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "再来一次",
        Some("cmd-empty-double"),
        None,
        "test",
        "mock-model",
        cancel2,
        move |_msgs, _active_tools| {
            Ok(GatewayChatResult {
                content: None,
                reasoning_content: Some("still truncated".into()),
                tool_calls: Vec::new(),
                model: Some("mock-model".into()),
                finish_reason: Some("length".into()),
                usage: None,
            })
        },
        |_job_id| Ok(()),
    )
    .unwrap();
    assert_ne!(outcome2.reply, "收到。");
    assert!(outcome2.reply.contains("截断"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn leaked_dsml_markup_triggers_recovery_and_never_commits_raw_xml() {
    let dir = temp_dir("dsml-recovery");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in = Arc::clone(&calls);
    let cancel = Arc::new(AtomicBool::new(false));
    let outcome = run_frontoffice_turn_with_llm(
        &dir,
        DEFAULT_THREAD_ID,
        "把定时任务更新一下",
        Some("cmd-dsml-rec"),
        None,
        "test",
        "mock-model",
        cancel,
        move |_msgs, _active_tools| {
            let n = calls_in.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(GatewayChatResult {
                    content: Some(
                        "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"schedule_background_job\">"
                            .into(),
                    ),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-model".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            } else {
                Ok(GatewayChatResult {
                    content: Some("未能更新定时任务，目前旧任务未改动。".into()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    model: Some("mock-model".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
        },
        |_job_id| Ok(()),
    )
    .unwrap();
    assert!(!contains_leaked_tool_markup(&outcome.reply));
    assert_eq!(outcome.reply, "未能更新定时任务，目前旧任务未改动。");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stream_markup_guard_mutes_dsml_clears_prefix_and_strips_echoed_timestamp() {
    let mut guard = StreamMarkupGuard::new();
    let mut emitted = String::new();
    let mut cleared = 0usize;
    for chunk in [
        "[16:33] ",
        "好的，",
        "< | DS",
        "ML | calls>\n< | DSML | invoke name=\"x\">",
        "trailing",
    ] {
        let mut did_clear = false;
        guard.push(chunk, &mut |s| emitted.push_str(s), &mut || {
            did_clear = true;
        });
        if did_clear {
            cleared += 1;
            emitted.clear();
        }
    }
    guard.flush(&mut |s| emitted.push_str(s));
    assert_eq!(cleared, 1);
    assert!(emitted.is_empty());

    // Normal reply with echoed leading timestamp strips timestamp cleanly without clearing.
    guard.reset();
    let mut normal_out = String::new();
    let mut normal_cleared = 0usize;
    for chunk in ["[16:", "33] 这不是", "任务问题。"] {
        guard.push(chunk, &mut |s| normal_out.push_str(s), &mut || {
            normal_cleared += 1
        });
    }
    guard.flush(&mut |s| normal_out.push_str(s));
    assert_eq!(normal_cleared, 0);
    assert_eq!(normal_out, "这不是任务问题。");
}

#[test]
fn sanitize_assistant_reply_strips_echoed_timestamps_and_turn_meta() {
    assert_eq!(
        sanitize_assistant_reply("[16:33] 这不是任务本身需要准备。"),
        "这不是任务本身需要准备。"
    );
    assert_eq!(
        sanitize_assistant_reply(
            "[12-27 16:33] [16:33 · Proactive update] 好的\n(turn_meta: tools=add_matter)"
        ),
        "好的"
    );
    assert_eq!(sanitize_assistant_reply("【16:33】已处理。"), "已处理。");
    // Preserve ordinary bracketed text and Markdown links.
    assert_eq!(
        sanitize_assistant_reply("[说明] 请查看 [文档](https://example.com)"),
        "[说明] 请查看 [文档](https://example.com)"
    );
    assert!(contains_leaked_tool_markup(
        "</ | DSML | parameter> </ | DSML | invoke>"
    ));
    assert!(contains_leaked_tool_markup(
        "<｜DSML｜ invoke name=\"schedule_background_job\">"
    ));
}

#[test]
fn add_matter_rejects_scheduled_job_backdoor() {
    let dir = temp_dir("reject-sched-backdoor");
    let mut spawned = Vec::new();
    let mut spawned_keys = HashMap::new();
    let mut noop = |_id: &str| Ok(());
    let out = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "add_matter",
        &json!({"kind":"scheduled_job","title":"立即改造","in_minutes":1}),
        "test",
        &mut noop,
        &mut spawned,
        &mut spawned_keys,
    );
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["ok"], false);
    assert!(parsed["error"]
        .as_str()
        .unwrap()
        .contains("spawn_background_job"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn history_omits_assistant_timestamps_and_filters_dsml_and_gateway_errors() {
    let dir = temp_dir("clean-history");
    let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let now = now_unix_ms();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "user_message",
            visibility: "user",
            role: "user",
            text: "帮我看看进度",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "test",
        },
        now - 180_000,
    )
    .unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "assistant_message",
            visibility: "user",
            role: "assistant",
            text: "抱歉，刚才前台响应出错：Coco front-office LLM call failed: gateway HTTP 402: litellm.APIError",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "coco-frontoffice",
        },
        now - 150_000,
    )
    .unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "assistant_message",
            visibility: "user",
            role: "assistant",
            text: "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"schedule_background_job\">",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "coco-frontoffice",
        },
        now - 120_000,
    )
    .unwrap();
    tl.append_event_at(
        NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "assistant_message",
            visibility: "user",
            role: "assistant",
            text: "[16:33] 已完成核对。",
            payload_json: Some(r#"{"tools":["list_sessions_snapshot"]}"#),
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "coco-frontoffice",
        },
        now - 60_000,
    )
    .unwrap();

    let msgs = build_frontoffice_messages(&dir, DEFAULT_THREAD_ID, 999, "好的").unwrap();
    let assistant_msgs: Vec<&str> = msgs
        .iter()
        .filter(|m| m["role"] == "assistant")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(assistant_msgs, vec!["已完成核对。"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn summary_snapshot_ignores_system_job_spawned_for_unread() {
    let dir = temp_dir("phantom-unread");
    let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let ev_asst = tl
        .append_event(NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "assistant_message",
            visibility: "user",
            role: "assistant",
            text: "好，我这就开始处理。",
            payload_json: None,
            source_loop_id: None,
            source_job_id: None,
            source_turn_id: None,
            actor: "coco-frontoffice",
        })
        .unwrap();
    tl.mark_thread_read(DEFAULT_THREAD_ID, ev_asst.seq).unwrap();
    let _ev_sys = tl
        .append_event(NewCocoEvent {
            thread_id: DEFAULT_THREAD_ID,
            command_id: None,
            kind: "job_spawned",
            visibility: "user",
            role: "system",
            text: "后台任务已启动",
            payload_json: None,
            source_loop_id: None,
            source_job_id: Some("job_123"),
            source_turn_id: None,
            actor: "daemon",
        })
        .unwrap();
    let snap = coco_summary_snapshot(&dir, false);
    assert!(!snap.unread);
    assert_eq!(snap.last_role, "assistant");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn format_friendly_frontoffice_error_hides_raw_json_stack() {
    let msg = format_friendly_frontoffice_error(
        r#"Coco front-office LLM call failed: gateway HTTP 402: litellm.APIError: OpenrouterException {"user_id":"user_xyz"}"#,
    );
    assert!(msg.contains("额度不足"));
    assert!(!msg.contains("litellm"));
    assert!(!msg.contains("user_xyz"));
    assert!(format_friendly_frontoffice_error("HTTP 429 rate limit").contains("限流"));
    assert!(format_friendly_frontoffice_error("curl exit 28 timed out").contains("超时"));
}

#[test]
fn manage_matter_update_modifies_scheduled_job_in_place() {
    let dir = temp_dir("matter-update");
    let mut tl = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let created = tl
        .add_matter(NewCocoMatter {
            thread_id: DEFAULT_THREAD_ID,
            kind: "scheduled_job",
            title: "Trailore 02:30 巡检",
            body: "旧指令",
            due_at_ms: Some(1_800_000_000_000),
            window_minutes: None,
            watch_session_key: None,
            watch_cwd_contains: None,
            action_cwd: None,
            action_runtime: None,
            dedupe_key: None,
            actor: "test",
        })
        .unwrap();
    let matter_id = created.matter_id.clone();
    drop(tl);

    let mut spawned = Vec::new();
    let mut keys = HashMap::new();
    let out = execute_frontoffice_tool(
        &dir,
        DEFAULT_THREAD_ID,
        "manage_matter",
        &json!({
            "action": "update",
            "matter_id": matter_id,
            "title": "Trailore 02:20 冲刺",
            "body": "新指令：先优化俯仰长帧再推公开轨迹试点",
            "due_at_local": "2026-12-27 02:20",
        }),
        "test",
        &mut |_| Ok(()),
        &mut spawned,
        &mut keys,
    );
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["matter"]["title"], "Trailore 02:20 冲刺");
    assert_eq!(
        parsed["matter"]["body"],
        "新指令：先优化俯仰长帧再推公开轨迹试点"
    );
    let tl2 = CocoTimelineStore::open_in_dir(&dir).unwrap();
    let active = tl2.list_active_matters(DEFAULT_THREAD_ID, 10).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].matter_id, created.matter_id);
    assert_eq!(active[0].status, "open");
    let _ = fs::remove_dir_all(&dir);
}
