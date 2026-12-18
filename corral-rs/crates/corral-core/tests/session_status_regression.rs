//! Comprehensive end-to-end regression suite for session status & attention dots
//! (yellow `waiting`, green `working`/`recent`, red `unread`, idle `none`) across
//! all 6 active runtimes (`claude`, `codex`, `opencode`, `cursor`, `pi`, `antigravity`),
//! A2A delegated runs, dead-session sweeping, and provisional->canonical migration.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use corral_core::a2a::build_a2a_ledger;
use corral_core::attention::{
    load_attention_map, load_views_map, lookup_attention_row, mark_session_read,
    mark_turn_submitted, migrate_session, resolve_session_attention, sync_from_snapshot,
    sync_from_snapshot_with_pi_claims, AttentionRow,
};
use corral_core::attention_signals::{
    antigravity_pending_async, evidence_cache_sig, inspect_codex, inspect_session,
    parse_timestamp_value,
};
use corral_core::control::{load_active_runs_from, DelegatedRunInfo};
use corral_core::identity::PiClaim;
use corral_core::snapshot::{SidebarSnapshot, SnapshotSession, SNAPSHOT_SCHEMA_VERSION};
use rusqlite::Connection;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("corral-status-reg-{tag}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_session(
    source: &str,
    id: &str,
    path: &Path,
    live: bool,
    status_tag: &str,
    mtime: f64,
) -> SnapshotSession {
    SnapshotSession {
        source: source.into(),
        id: id.into(),
        short_id: id.chars().take(8).collect(),
        keepalive_name: live.then(|| format!("corral-{source}-{}", &id[..id.len().min(8)])),
        path: path.display().to_string(),
        cwd: "/tmp/proj".into(),
        cwd_display: "/tmp/proj".into(),
        mtime,
        display_time: "just now".into(),
        time_source: "event".into(),
        event_time: Some(mtime),
        file_mtime: mtime,
        size_bytes: 512,
        size_kb: 0.5,
        native_title: Some(format!("{source} session")),
        fallback_title: format!("{source} session"),
        status_tag: status_tag.into(),
        completion_id: String::new(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        live,
        pid: live.then_some(std::process::id()),
        pid_started_at: None,
        first_user_msg: "start".into(),
        last_user_msg: "start".into(),
        last_agent_msg: "reply".into(),
        last_msg_role: Some("assistant".into()),
        loop_count: Some(1),
        viewed_at: None,
    }
}

fn make_snapshot(sessions: Vec<SnapshotSession>) -> SidebarSnapshot {
    let mut map: BTreeMap<String, Vec<SnapshotSession>> = BTreeMap::new();
    let mut order = Vec::new();
    for s in sessions {
        order.push(s.key());
        map.entry(s.source.clone()).or_default().push(s);
    }
    SidebarSnapshot {
        version: SNAPSHOT_SCHEMA_VERSION,
        order,
        sessions: map,
    }
}

#[test]
fn claude_end_turn_without_turn_duration_and_api_error_settle_idle_not_working() {
    let dir = temp_dir("claude-2-1");
    let db = dir.join("session-attention.sqlite3");
    let now = 1_796_533_600.0;

    // 1. Real Claude 2.1+ transcript ending with stop_reason="end_turn" and NO turn_duration row.
    let p_done = dir.join("claude-end-turn.jsonl");
    fs::write(
        &p_done,
        concat!(
            r#"{"type":"user","timestamp":"2026-12-06T05:00:00Z","message":{"role":"user","content":"Check tests"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:00:10Z","message":{"id":"msg_1","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"All 42 tests passed."}]}}"#, "\n",
        ),
    )
    .unwrap();

    // 2. Claude API error message (`isApiErrorMessage: true`).
    let p_err = dir.join("claude-api-err.jsonl");
    fs::write(
        &p_err,
        concat!(
            r#"{"type":"user","timestamp":"2026-12-06T05:00:00Z","message":{"role":"user","content":"Run build"}}"#, "\n",
            r#"{"type":"assistant","isApiErrorMessage":true,"timestamp":"2026-12-06T05:00:05Z","message":{"id":"msg_err","role":"assistant","content":[{"type":"text","text":"API Error: 529 overloaded"}]}}"#, "\n",
        ),
    )
    .unwrap();

    // 3. Claude waiting on AskUserQuestion.
    let p_wait = dir.join("claude-wait.jsonl");
    fs::write(
        &p_wait,
        concat!(
            r#"{"type":"user","timestamp":"2026-12-06T05:00:00Z","message":{"role":"user","content":"Deploy?"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:00:05Z","message":{"id":"msg_q","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"tu_q1","name":"AskUserQuestion","input":{"questions":[{"question":"Proceed?"}]}}]}}"#, "\n",
        ),
    )
    .unwrap();

    let s_done = make_session("claude", "c-done", &p_done, true, "✅已完成", now - 600.0);
    let s_err = make_session("claude", "c-err", &p_err, true, "⚠️已中断", now - 600.0);
    let s_wait = make_session("claude", "c-wait", &p_wait, true, "", now - 10.0);

    let ev_done = inspect_session(&s_done, &[]);
    assert_eq!(
        ev_done.phase, "idle",
        "Claude end_turn without turn_duration must settle idle, not working"
    );

    let ev_err = inspect_session(&s_err, &[]);
    assert_eq!(
        ev_err.phase, "idle",
        "Claude isApiErrorMessage must settle idle, not working"
    );

    let ev_wait = inspect_session(&s_wait, &[]);
    assert_eq!(ev_wait.phase, "waiting");
    assert!(ev_wait.question_token.is_some());

    // Baseline sync: idle sessions become seen (no false red dot), waiting shows yellow.
    let snap = make_snapshot(vec![s_done.clone(), s_err.clone(), s_wait.clone()]);
    sync_from_snapshot(&db, &snap, &HashMap::new(), now).unwrap();
    let att = load_attention_map(&db);

    assert_eq!(
        resolve_session_attention(&s_done, att.get("claude:c-done"), None, now).attention,
        "none"
    );
    assert_eq!(
        resolve_session_attention(&s_err, att.get("claude:c-err"), None, now).attention,
        "none"
    );
    assert_eq!(
        resolve_session_attention(&s_wait, att.get("claude:c-wait"), None, now).attention,
        "waiting"
    );

    // Post-baseline turn on c-done: user prompt -> working (green), then end_turn -> unread (red), then mark_read -> none.
    fs::write(
        &p_done,
        concat!(
            r#"{"type":"user","timestamp":"2026-12-06T05:00:00Z","message":{"role":"user","content":"Check tests"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:00:10Z","message":{"id":"msg_1","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"All 42 tests passed."}]}}"#, "\n",
            r#"{"type":"user","timestamp":"2026-12-06T05:06:50Z","message":{"role":"user","content":"Now lint"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:06:51Z","message":{"id":"msg_2a","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"tu_lint","name":"Bash","input":{"command":"cargo clippy"}}]}}"#, "\n",
        ),
    )
    .unwrap();
    let s_done_work = make_session("claude", "c-done", &p_done, true, "", now + 10.0);
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s_done_work.clone()]),
        &HashMap::new(),
        now + 10.0,
    )
    .unwrap();
    let att = load_attention_map(&db);
    assert_eq!(
        resolve_session_attention(&s_done_work, att.get("claude:c-done"), None, now + 10.0)
            .attention,
        "working"
    );

    fs::write(
        &p_done,
        concat!(
            r#"{"type":"user","timestamp":"2026-12-06T05:00:00Z","message":{"role":"user","content":"Check tests"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:00:10Z","message":{"id":"msg_1","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"All 42 tests passed."}]}}"#, "\n",
            r#"{"type":"user","timestamp":"2026-12-06T05:06:50Z","message":{"role":"user","content":"Now lint"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:06:51Z","message":{"id":"msg_2a","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"tu_lint","name":"Bash","input":{"command":"cargo clippy"}}]}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T05:07:05Z","message":{"id":"msg_2","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Lint clean."}]}}"#, "\n",
        ),
    )
    .unwrap();
    let s_done_r2 = make_session("claude", "c-done", &p_done, true, "✅已完成", now + 20.0);
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s_done_r2.clone()]),
        &HashMap::new(),
        now + 20.0,
    )
    .unwrap();
    let att = load_attention_map(&db);
    assert_eq!(
        resolve_session_attention(&s_done_r2, att.get("claude:c-done"), None, now + 20.0).attention,
        "unread"
    );

    mark_session_read(&db, "claude", "c-done", now + 25.0).unwrap();
    let att = load_attention_map(&db);
    assert_eq!(
        resolve_session_attention(&s_done_r2, att.get("claude:c-done"), None, now + 25.0).attention,
        "none"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn codex_partial_vs_full_question_reply_and_large_incremental_rollout() {
    let dir = temp_dir("codex-inc");
    let now = 1_796_500_000.0;
    let path = dir.join("rollout-codex-big.jsonl");

    // Seed >550 KB prefix so tail-only scan would miss early context; verifies incremental reader.
    let mut content = String::new();
    content.push_str(
        r#"{"type":"event_msg","timestamp":"2026-12-06T04:00:00Z","payload":{"type":"task_started","turn_id":"turn-0"}}"#,
    );
    content.push('\n');
    let pad = "x".repeat(4000);
    for i in 0..150 {
        content.push_str(&format!(
            r#"{{"type":"response_item","timestamp":"2026-12-06T04:00:01Z","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"step {i} {pad}"}}]}}}}"#
        ));
        content.push('\n');
    }
    content.push_str(
        r#"{"type":"event_msg","timestamp":"2026-12-06T04:05:00Z","payload":{"type":"task_complete","turn_id":"turn-0"}}"#,
    );
    content.push('\n');
    // Turn 1: asks 2 questions via request_user_input_async
    content.push_str(
        r#"{"type":"event_msg","timestamp":"2026-12-06T05:00:00Z","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
    );
    content.push('\n');
    content.push_str(
        r#"{"type":"response_item","timestamp":"2026-12-06T05:00:02Z","payload":{"type":"function_call","call_id":"call_q","name":"request_user_input_async","arguments":"{\"questions\":[{\"question\":\"Q1?\"},{\"question\":\"Q2?\"}]}"}}"#,
    );
    content.push('\n');
    fs::write(&path, &content).unwrap();

    let sess = make_session("codex", "codex-big", &path, true, "", now);
    let ev1 = inspect_session(&sess, &[]);
    assert_eq!(ev1.phase, "waiting");
    assert!(ev1.question_token.is_some());

    // Reply to question 0 only -> MUST remain waiting!
    content.push_str(
        r#"{"type":"event_msg","timestamp":"2026-12-06T05:00:10Z","payload":{"type":"user_message","message":"<send_user_message_question_reply>{\"call_id\":\"call_q\",\"question_index\":0,\"answer\":\"Yes\"}</send_user_message_question_reply>"}}"#,
    );
    content.push('\n');
    fs::write(&path, &content).unwrap();
    let ev2 = inspect_session(&sess, &[]);
    assert_eq!(
        ev2.phase, "waiting",
        "answering 1 of 2 questions must remain waiting"
    );

    // Reply to question 1 -> all questions answered -> transitions to working!
    content.push_str(
        r#"{"type":"event_msg","timestamp":"2026-12-06T05:00:20Z","payload":{"type":"user_message","message":"<send_user_message_question_reply>{\"call_id\":\"call_q\",\"question_index\":1,\"answer\":\"Ship it\"}</send_user_message_question_reply>"}}"#,
    );
    content.push('\n');
    fs::write(&path, &content).unwrap();
    let ev3 = inspect_session(&sess, &[]);
    assert_eq!(
        ev3.phase, "working",
        "answering all questions must resume working"
    );

    // Assistant final_answer settles idle!
    content.push_str(
        r#"{"type":"response_item","timestamp":"2026-12-06T05:00:30Z","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Shipped!"}]}}"#,
    );
    content.push('\n');
    fs::write(&path, &content).unwrap();
    let ev4 = inspect_session(&sess, &[]);
    assert_eq!(ev4.phase, "idle", "phase=final_answer must settle idle");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn opencode_v2_outcome_failed_settles_idle_and_does_not_poison_future_turn() {
    let dir = temp_dir("opencode-v2");
    let db_path = dir.join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            type TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        INSERT INTO session_message VALUES('m1', 'oc_1', 1, 'user', 1796500001000, 1796500001000, '{\"text\":\"run\"}');
        INSERT INTO session_message VALUES('m2', 'oc_1', 2, 'assistant', 1796500003000, 1796500003000, '{\"finish\":\"tool-calls\",\"content\":[{\"type\":\"tool\",\"name\":\"bash\"}]}');
        INSERT INTO session_message VALUES('m3', 'oc_1', 3, 'idle', 1796500005000, 1796500005000, '{\"outcome\":\"failed\"}');",
    )
    .unwrap();

    let now = 1_796_500_020.0;
    let sess = make_session("opencode", "oc_1", &db_path, true, "⚠️已中断", now);
    let ev_failed = inspect_session(&sess, &[]);
    assert_eq!(
        ev_failed.phase, "idle",
        "OpenCode v2 idle row with outcome=failed after tool-calls must settle idle"
    );

    // User starts a NEW turn and assistant emits tool-calls after the old failed idle row
    // -> MUST be working (old failed row must not poison!)
    conn.execute(
        "INSERT INTO session_message VALUES('m4', 'oc_1', 4, 'user', 1796500025000, 1796500025000, '{\"text\":\"retry\"}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message VALUES('m5', 'oc_1', 5, 'assistant', 1796500027000, 1796500027000, '{\"finish\":\"tool-calls\",\"content\":[{\"type\":\"tool\",\"name\":\"bash\"}]}')",
        [],
    )
    .unwrap();
    let sess_new = make_session("opencode", "oc_1", &db_path, true, "", now + 10.0);
    let ev_new = inspect_session(&sess_new, &[]);
    assert_eq!(
        ev_new.phase, "working",
        "New assistant turn after old idle(failed) must transition to working"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn antigravity_pending_async_background_only_space_timestamp_and_wal_cache_sig() {
    // Space-separated ISO timestamp from Antigravity SQLite DB
    let ts_val = serde_json::json!("2026-12-06 05:33:46.576518+00:00");
    let ts = parse_timestamp_value(Some(&ts_val));
    assert!(
        ts.is_some_and(|v| v > 1_796_000_000.0),
        "space-separated ISO timestamp must parse cleanly"
    );

    let dir = temp_dir("ag-signals");
    let conv_dir = dir.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    let cid = "ag-test-1234";
    let pb_path = conv_dir.join(format!("{cid}.pb"));
    fs::write(&pb_path, b"stub-pb").unwrap();

    // Create companion conversation DB with a pending async subagent task
    let conv_db = conv_dir.join(format!("{cid}.db"));
    let conn = Connection::open(&conv_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE steps (step_index INTEGER PRIMARY KEY, step_type TEXT, payload TEXT, created_at TEXT);
         INSERT INTO steps VALUES(0, 'CORTEX_STEP_TYPE_USER_INPUT', '{\"userInput\":{\"userResponse\":\"run task\"}}', '2026-12-06 05:33:40.000000+00:00');
         INSERT INTO steps VALUES(1, 'CORTEX_STEP_TYPE_RUN_COMMAND', '{\"runCommand\":{\"commandLine\":\"cargo test\",\"waitMsBeforeAsync\":5000},\"status\":\"CORTEX_STEP_STATUS_RUNNING\"}', '2026-12-06 05:33:42.000000+00:00');",
    )
    .unwrap();
    drop(conn);

    // WAL and companion DB must be included in evidence_cache_sig
    let s_ag = make_session("antigravity", cid, &pb_path, true, "", 1_796_500_000.0);
    let sig1 = evidence_cache_sig(&s_ag);
    let wal_path = conv_dir.join(format!("{cid}.db-wal"));
    fs::write(&wal_path, b"wal-bytes-v1").unwrap();
    let sig2 = evidence_cache_sig(&s_ag);
    assert_ne!(
        sig1, sig2,
        "evidence_cache_sig for Antigravity must change when companion .db-wal changes"
    );

    // Verify antigravity_pending_async runs cleanly against companion DB
    let _pending = antigravity_pending_async(&s_ag);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a2a_orphaned_queued_and_dead_supervisor_runs_never_poison_attention_or_ledger() {
    let dir = temp_dir("a2a-runs");
    let control_root = dir.join("control");
    let db = dir.join("session-attention.sqlite3");
    fs::create_dir_all(&control_root).unwrap();
    let now = corral_core::attention::now_unix_f64();

    let runs_db = control_root.join("runs.sqlite3");
    let conn = Connection::open(&runs_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE runs (
            id TEXT PRIMARY KEY,
            actor TEXT NOT NULL,
            request_key TEXT NOT NULL,
            digest TEXT NOT NULL,
            spec TEXT NOT NULL,
            data TEXT NOT NULL,
            created_at REAL NOT NULL,
            UNIQUE(request_key)
        );
        CREATE TABLE supervisors (
            run_id TEXT PRIMARY KEY,
            pid INTEGER NOT NULL,
            started_at REAL NOT NULL,
            heartbeat_at REAL NOT NULL
        );",
    )
    .unwrap();

    let live_pid = std::process::id() as i64;
    // 1. Orphaned queued run (exact live Mac bug: antigravity:a0d7c6da)
    conn.execute(
        "INSERT INTO runs VALUES(?1, 'peer-agent', ?1, 'd1', '{}', ?2, ?3)",
        rusqlite::params![
            "run_orphaned_q",
            serde_json::json!({
                "run_id": "run_orphaned_q",
                "session_ref": "antigravity:a0d7c6da",
                "execution": "queued",
                "delivery": "accepted",
                "actor": "peer-agent",
                "created_at": now - 5.0,
            })
            .to_string(),
            now - 5.0,
        ],
    )
    .unwrap();

    // 2. Weeks-old unsupervised running run (exact live Mac bug: codex:01a1ca1f)
    conn.execute(
        "INSERT INTO runs VALUES(?1, 'peer-agent', ?1, 'd2', '{}', ?2, ?3)",
        rusqlite::params![
            "run_ancient_dead",
            serde_json::json!({
                "run_id": "run_ancient_dead",
                "session_ref": "codex:01a1ca1f",
                "execution": "running",
                "delivery": "accepted",
                "actor": "peer-agent",
                "created_at": now - 86400.0 * 7.0,
            })
            .to_string(),
            now - 86400.0 * 7.0,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO supervisors VALUES('run_ancient_dead', 99999999, ?1, ?1)",
        rusqlite::params![now - 86400.0 * 7.0],
    )
    .unwrap();

    // 3. Actively supervised running run (live PID) -> MUST show working!
    conn.execute(
        "INSERT INTO runs VALUES(?1, 'peer-agent', ?1, 'd3', '{}', ?2, ?3)",
        rusqlite::params![
            "run_live_work",
            serde_json::json!({
                "run_id": "run_live_work",
                "session_ref": "claude:live-work",
                "execution": "running",
                "delivery": "delivered",
                "actor": "peer-agent",
                "created_at": now - 20.0,
            })
            .to_string(),
            now - 20.0,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO supervisors VALUES('run_live_work', ?1, ?2, ?2)",
        rusqlite::params![live_pid, now - 5.0],
    )
    .unwrap();

    // 4. Actively supervised waiting_input run (live PID) -> MUST show waiting!
    conn.execute(
        "INSERT INTO runs VALUES(?1, 'peer-agent', ?1, 'd4', '{}', ?2, ?3)",
        rusqlite::params![
            "run_live_wait",
            serde_json::json!({
                "run_id": "run_live_wait",
                "session_ref": "claude:live-wait",
                "execution": "waiting_input",
                "delivery": "delivered",
                "questions": [{"question": "Approve?"}],
                "actor": "peer-agent",
                "created_at": now - 15.0,
            })
            .to_string(),
            now - 15.0,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO supervisors VALUES('run_live_wait', ?1, ?2, ?2)",
        rusqlite::params![live_pid, now - 5.0],
    )
    .unwrap();
    drop(conn);

    // Verify load_active_runs_from filters ancient dead supervisor run and marks live vs queued accurately
    let active_runs = load_active_runs_from(&control_root);
    assert!(
        !active_runs.contains_key("codex:01a1ca1f"),
        "weeks-old unsupervised run must be dropped"
    );
    if let Some(q) = active_runs.get("antigravity:a0d7c6da") {
        assert!(
            !q.is_actively_executing(),
            "queued run must NEVER report is_actively_executing() == true"
        );
    }
    assert!(active_runs
        .get("claude:live-work")
        .is_some_and(DelegatedRunInfo::is_actively_executing));
    assert!(active_runs
        .get("claude:live-wait")
        .is_some_and(DelegatedRunInfo::is_actively_executing));

    // Verify build_a2a_ledger queries the real runs schema (`data`, `created_at`) cleanly
    let ledger = build_a2a_ledger(&control_root, 24);
    assert_eq!(ledger["ok"], true);
    assert!(
        ledger["data"]["total_runs"]
            .as_u64()
            .is_some_and(|n| n >= 3),
        "build_a2a_ledger must read real runs.sqlite3 schema without error: {ledger}"
    );

    // Sync snapshot with all 4 sessions
    let s_ag = make_session(
        "antigravity",
        "a0d7c6da",
        &dir.join("missing-ag.pb"),
        true,
        "✅已完成",
        now - 600.0,
    );
    let s_codex = make_session(
        "codex",
        "01a1ca1f",
        &dir.join("missing-cx.jsonl"),
        true,
        "✅已完成",
        now - 600.0,
    );
    let s_work = make_session(
        "claude",
        "live-work",
        &dir.join("missing-cw.jsonl"),
        true,
        "",
        now - 600.0,
    );
    let s_wait = make_session(
        "claude",
        "live-wait",
        &dir.join("missing-cq.jsonl"),
        true,
        "",
        now - 600.0,
    );

    let snap = make_snapshot(vec![
        s_ag.clone(),
        s_codex.clone(),
        s_work.clone(),
        s_wait.clone(),
    ]);
    sync_from_snapshot(&db, &snap, &active_runs, now).unwrap();
    let att = load_attention_map(&db);

    assert_eq!(
        resolve_session_attention(
            &s_ag,
            att.get("antigravity:a0d7c6da"),
            active_runs.get("antigravity:a0d7c6da"),
            now
        )
        .attention,
        "none",
        "orphaned queued A2A run must NOT make idle Antigravity session green"
    );
    assert_eq!(
        resolve_session_attention(
            &s_codex,
            att.get("codex:01a1ca1f"),
            active_runs.get("codex:01a1ca1f"),
            now
        )
        .attention,
        "none",
        "ancient dead-supervisor A2A run must NOT make idle Codex session green"
    );
    assert_eq!(
        resolve_session_attention(
            &s_work,
            att.get("claude:live-work"),
            active_runs.get("claude:live-work"),
            now
        )
        .attention,
        "working",
        "actively supervised running A2A run must show green working dot"
    );
    assert_eq!(
        resolve_session_attention(
            &s_wait,
            att.get("claude:live-wait"),
            active_runs.get("claude:live-wait"),
            now
        )
        .attention,
        "waiting",
        "actively supervised waiting_input A2A run must show yellow waiting dot"
    );

    // Once supervised run settles (empty active_runs), next tick releases observer working back to idle!
    let s_work_done = make_session(
        "claude",
        "live-work",
        &dir.join("missing-cw.jsonl"),
        true,
        "✅已完成",
        now + 10.0,
    );
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s_work_done.clone()]),
        &HashMap::new(),
        now + 10.0,
    )
    .unwrap();
    let att_after = load_attention_map(&db);
    assert_ne!(
        resolve_session_attention(
            &s_work_done,
            att_after.get("claude:live-work"),
            None,
            now + 10.0
        )
        .attention,
        "working",
        "settled A2A run must release observer working phase"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn stale_dead_rows_swept_mark_turn_submitted_and_migrate_session_preserve_views() {
    let dir = temp_dir("sweep-migrate");
    let db = dir.join("session-attention.sqlite3");
    let now = 1_796_533_600.0;

    // Seed initial baseline + stale working/waiting rows for absent dead sessions
    let p_live = dir.join("pi-live.jsonl");
    fs::write(
        &p_live,
        r#"{"type":"message","timestamp":"2026-12-06T05:00:00Z","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"ready"}]}}"#,
    )
    .unwrap();
    let s_pi = make_session("pi", "prov1234", &p_live, true, "✅已完成", now - 600.0);
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s_pi.clone()]),
        &HashMap::new(),
        now,
    )
    .unwrap();

    // Inject ancient zombie working/waiting rows for dead sessions in the scanned runtime `pi`
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "INSERT INTO session_attention VALUES('pi','zombie-work','working','tok1',NULL,NULL,100.0,'observer',100.0);
         INSERT INTO session_attention VALUES('pi','zombie-wait','waiting',NULL,'q1',NULL,100.0,'history',100.0);",
    )
    .unwrap();
    drop(conn);

    // Resyncing `pi` must sweep absent dead zombie rows to `idle`!
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s_pi.clone()]),
        &HashMap::new(),
        now + 5.0,
    )
    .unwrap();
    let att = load_attention_map(&db);
    assert_eq!(att.get("pi:zombie-work").unwrap().phase, "idle");
    assert_eq!(att.get("pi:zombie-wait").unwrap().phase, "idle");

    // Mark session read, then migrate provisional `prov1234` -> canonical `canon-uuid-5678`
    mark_session_read(&db, "pi", "prov1234", now + 10.0).unwrap();
    migrate_session(&db, "pi", "prov1234", "canon-uuid-5678").unwrap();
    let att_m = load_attention_map(&db);
    let views_m = load_views_map(&db);
    assert!(!att_m.contains_key("pi:prov1234"));
    assert!(att_m.contains_key("pi:canon-uuid-5678"));
    assert_eq!(views_m.get("pi:canon-uuid-5678").copied(), Some(now + 10.0));

    // Submitting a turn via input.text marks canonical session `working` immediately
    mark_turn_submitted(&db, "pi", "canon-uuid-5678", now + 20.0).unwrap();
    let att_sub = load_attention_map(&db);
    assert_eq!(att_sub.get("pi:canon-uuid-5678").unwrap().phase, "working");

    // Pi claim overlay: working claim shows green, settled claim releases to idle
    let s_canon = make_session(
        "pi",
        "canon-uuid-5678",
        &p_live,
        true,
        "✅已完成",
        now + 25.0,
    );
    let mut claims = vec![PiClaim {
        instance_id: "inst-1".into(),
        session_id: "canon-uuid-5678".into(),
        session_file: p_live.display().to_string(),
        cwd: "/tmp/proj".into(),
        state: Some("active".into()),
        agent_phase: Some("working".into()),
        agent_phase_event: Some("agent_start".into()),
        agent_phase_at: Some(serde_json::json!(now + 25.0)),
        updated_at: Some(serde_json::json!(now + 25.0)),
        pid: Some(std::process::id()),
        model_provider: None,
        model_id: None,
        thinking_level: None,
    }];
    sync_from_snapshot_with_pi_claims(
        &db,
        &make_snapshot(vec![s_canon.clone()]),
        &HashMap::new(),
        &claims,
        now + 25.0,
    )
    .unwrap();
    let att_c = load_attention_map(&db);
    assert_eq!(
        resolve_session_attention(&s_canon, att_c.get("pi:canon-uuid-5678"), None, now + 25.0)
            .attention,
        "working"
    );

    // Claim transitions to agent_settled -> releases green working dot back to idle
    claims[0].agent_phase = Some("idle".into());
    claims[0].agent_phase_event = Some("agent_settled".into());
    claims[0].agent_phase_at = Some(serde_json::json!(now + 30.0));
    claims[0].updated_at = Some(serde_json::json!(now + 30.0));
    sync_from_snapshot_with_pi_claims(
        &db,
        &make_snapshot(vec![s_canon.clone()]),
        &HashMap::new(),
        &claims,
        now + 30.0,
    )
    .unwrap();
    let att_s = load_attention_map(&db);
    assert_ne!(
        resolve_session_attention(&s_canon, att_s.get("pi:canon-uuid-5678"), None, now + 30.0)
            .attention,
        "working"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cursor_weak_done_never_shows_recent_and_non_live_never_shows_working_or_waiting() {
    let now = 1_796_500_000.0;
    let dir = temp_dir("cursor-nonlive");

    // Non-Cursor completed session (or Cursor with strong completion_id) suppresses `recent` green dot.
    let s_codex_done = make_session(
        "codex",
        "cx-1",
        &dir.join("cx.jsonl"),
        true,
        "✅已完成",
        now - 5.0,
    );
    let res_cx = resolve_session_attention(&s_codex_done, None, None, now);
    assert_eq!(res_cx.attention, "none");
    assert_eq!(
        res_cx.marker, "",
        "completed Codex session must not show recent green dot"
    );

    let mut s_cur_strong = make_session(
        "cursor",
        "cur-strong",
        &dir.join("store.db"),
        true,
        "✅已完成",
        now - 5.0,
    );
    s_cur_strong.completion_id = "cursor:done:strong".into();
    assert_eq!(
        resolve_session_attention(&s_cur_strong, None, None, now).marker,
        ""
    );

    // Cursor heuristic weak-DONE (empty completion_id) hosted within 180s also gets no green dot:
    // green dot only appears while an agent is actively running (`working`), never from `recent`.
    let mut s_cur_weak = make_session(
        "cursor",
        "cur-weak",
        &dir.join("store.db"),
        true,
        "✅已完成",
        now - 5.0,
    );
    s_cur_weak.completion_id = String::new();
    assert_eq!(
        resolve_session_attention(&s_cur_weak, None, None, now).marker,
        ""
    );

    // Aborted Cursor session suppresses `recent` green dot.
    let s_cur_abort = make_session(
        "cursor",
        "cur-abort",
        &dir.join("store.db"),
        true,
        "⚠️已中断",
        now - 5.0,
    );
    assert_eq!(
        resolve_session_attention(&s_cur_abort, None, None, now).marker,
        ""
    );

    // Dead session with stale working/waiting row in DB must NEVER resolve to working/waiting
    let s_dead = make_session(
        "codex",
        "dead-1",
        &dir.join("d.jsonl"),
        false,
        "✅已完成",
        now - 600.0,
    );
    let stale_working = corral_core::attention::AttentionRow {
        phase: "working".into(),
        activity_token: Some("aaaabbbbccccddddeeeeffff".into()),
        question_token: None,
        seen_token: Some("aaaabbbbccccddddeeeeffff".into()),
        observed_at: now - 10.0,
        updated_at: now - 10.0,
    };
    let stale_waiting = corral_core::attention::AttentionRow {
        phase: "waiting".into(),
        question_token: Some("q:1".into()),
        ..stale_working.clone()
    };
    assert_eq!(
        resolve_session_attention(&s_dead, Some(&stale_working), None, now).attention,
        "none"
    );
    assert_eq!(
        resolve_session_attention(&s_dead, Some(&stale_waiting), None, now).attention,
        "none"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn codex_live_missing_or_empty_path_repeated_ticks_never_panics() {
    let dir = temp_dir("codex-lru-no-panic");
    let empty_sess = make_session(
        "codex",
        "cx-empty",
        Path::new(""),
        true,
        "",
        1_796_600_000.0,
    );
    let missing_path = dir.join("does-not-exist.jsonl");
    let missing_sess = make_session(
        "codex",
        "cx-missing",
        &missing_path,
        true,
        "",
        1_796_600_000.0,
    );

    // Exceed LRU capacity (32) with repeated failures to verify VecDeque/HashMap stay in sync.
    for _ in 0..50 {
        assert_eq!(inspect_codex(&empty_sess).phase, "unknown");
        assert_eq!(inspect_codex(&missing_sess).phase, "unknown");
    }

    let real_path = dir.join("real-codex.jsonl");
    fs::write(
        &real_path,
        "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-07T04:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n",
    )
    .unwrap();
    let real_sess = make_session("codex", "cx-real", &real_path, true, "", 1_796_600_010.0);
    assert_eq!(inspect_codex(&real_sess).phase, "working");

    fs::write(
        &real_path,
        "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-07T04:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n\
         {\"type\":\"event_msg\",\"timestamp\":\"2026-12-07T04:00:05Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t1\"}}\n",
    )
    .unwrap();
    assert_eq!(inspect_codex(&real_sess).phase, "idle");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn input_text_submit_grace_window_prevents_premature_idle_and_false_red_dot() {
    let dir = temp_dir("submit-grace");
    let db = dir.join("session-attention.sqlite3");
    let pi_path = dir.join("submit-pi.jsonl");
    let t0 = 1_796_600_000.0;

    fs::write(
        &pi_path,
        "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1796600000000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"round 1\"}]}}\n",
    )
    .unwrap();
    let s1 = make_session("pi", "sub1", &pi_path, true, "✅已完成", t0);
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s1.clone()]),
        &HashMap::new(),
        t0 + 1.0,
    )
    .unwrap();
    mark_session_read(&db, "pi", "sub1", t0 + 2.0).unwrap();

    // User submits turn via `input.text` at t0 + 100.0; history still has old m1 (t0).
    let submit_ts = t0 + 100.0;
    mark_turn_submitted(&db, "pi", "sub1", submit_ts).unwrap();

    // Sync at submit_ts + 2s (< 15s grace window): stale history must NOT extinguish working!
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s1.clone()]),
        &HashMap::new(),
        submit_ts + 2.0,
    )
    .unwrap();
    let att_mid = load_attention_map(&db);
    assert_eq!(att_mid["pi:sub1"].phase, "working");
    assert_eq!(
        resolve_session_attention(&s1, att_mid.get("pi:sub1"), None, submit_ts + 2.0).attention,
        "working"
    );

    // Sync at submit_ts + 20s (> 15s grace window) with NO new history: releases to idle WITHOUT false unread!
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s1.clone()]),
        &HashMap::new(),
        submit_ts + 20.0,
    )
    .unwrap();
    let att_expired = load_attention_map(&db);
    assert_eq!(att_expired["pi:sub1"].phase, "idle");
    assert_eq!(
        resolve_session_attention(&s1, att_expired.get("pi:sub1"), None, submit_ts + 20.0)
            .attention,
        "none",
        "expired submit grace with no new history must not flash a synthetic unread red dot"
    );

    // Second submission where agent DOES produce a new reply at submit2 + 3s -> immediate unread red dot!
    let submit2_ts = submit_ts + 30.0;
    mark_turn_submitted(&db, "pi", "sub1", submit2_ts).unwrap();
    let reply2_ms = ((submit2_ts + 3.0) * 1000.0) as u64;
    fs::write(
        &pi_path,
        format!(
            "{{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1796600000000,\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"round 1\"}}]}}}}\n\
             {{\"type\":\"message\",\"id\":\"m2\",\"timestamp\":{reply2_ms},\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"round 2\"}}]}}}}\n"
        ),
    )
    .unwrap();
    let s2 = make_session("pi", "sub1", &pi_path, true, "✅已完成", submit2_ts + 3.0);
    sync_from_snapshot(
        &db,
        &make_snapshot(vec![s2.clone()]),
        &HashMap::new(),
        submit2_ts + 4.0,
    )
    .unwrap();
    let att_done2 = load_attention_map(&db);
    assert_eq!(att_done2["pi:sub1"].phase, "idle");
    assert_eq!(
        resolve_session_attention(&s2, att_done2.get("pi:sub1"), None, submit2_ts + 4.0).attention,
        "unread"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn pi_agent_settled_overrides_interrupted_tool_use_working_tail() {
    let dir = temp_dir("pi-settled-tooluse");
    let db = dir.join("session-attention.sqlite3");
    let pi_path = dir.join("pi-int.jsonl");
    let t0 = 1_796_600_000.0;
    let t0_ms = (t0 * 1000.0) as u64;

    fs::write(
        &pi_path,
        format!(
            "{{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":{t0_ms},\"message\":{{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"tc1\",\"name\":\"bash\"}}]}}}}\n"
        ),
    )
    .unwrap();
    let sess = make_session("pi", "pi-int", &pi_path, true, "", t0);

    let settled_claim = PiClaim {
        instance_id: "inst-int".into(),
        session_id: "pi-int".into(),
        session_file: pi_path.display().to_string(),
        cwd: "/tmp".into(),
        state: Some("active".into()),
        agent_phase: Some("idle".into()),
        agent_phase_event: Some("agent_settled".into()),
        agent_phase_at: Some(serde_json::json!(t0 + 5.0)),
        updated_at: Some(serde_json::json!(t0 + 5.0)),
        pid: Some(std::process::id()),
        model_provider: None,
        model_id: None,
        thinking_level: None,
    };

    let ev = inspect_session(&sess, std::slice::from_ref(&settled_claim));
    assert_eq!(ev.phase, "idle");

    sync_from_snapshot_with_pi_claims(
        &db,
        &make_snapshot(vec![sess.clone()]),
        &HashMap::new(),
        &[settled_claim],
        t0 + 6.0,
    )
    .unwrap();
    let att = load_attention_map(&db);
    assert_eq!(att["pi:pi-int"].phase, "idle");
    assert_ne!(
        resolve_session_attention(&sess, att.get("pi:pi-int"), None, t0 + 6.0).attention,
        "working"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn claude_max_tokens_and_refusal_settle_idle_without_turn_duration() {
    let dir = temp_dir("claude-stop-reasons");
    for reason in ["max_tokens", "stop_sequence", "refusal"] {
        let p = dir.join(format!("claude-{reason}.jsonl"));
        fs::write(
            &p,
            format!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-07T04:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n\
                 {{\"type\":\"assistant\",\"uuid\":\"a1\",\"timestamp\":\"2026-12-07T04:00:05Z\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"{reason}\",\"content\":[{{\"type\":\"text\",\"text\":\"done\"}}]}}}}\n"
            ),
        )
        .unwrap();
        let sess = make_session(
            "claude",
            &format!("cl-{reason}"),
            &p,
            true,
            "",
            1_796_600_005.0,
        );
        let ev = inspect_session(&sess, &[]);
        assert_eq!(
            ev.phase, "idle",
            "Claude stop_reason={reason} without turn_duration must settle idle"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn provisional_alias_lookup_preserves_working_before_migration() {
    let mut sess = make_session(
        "antigravity",
        "0d115df1-724a-4d49-85b3-735cabf8d79a",
        Path::new("/tmp/missing-agy.jsonl"),
        true,
        "",
        1_796_600_000.0,
    );
    sess.keepalive_name = Some("corral-antigravity-a2e02f55".into());

    let mut map = HashMap::new();
    map.insert(
        "antigravity:a2e02f55".to_string(),
        AttentionRow {
            phase: "working".into(),
            activity_token: None,
            question_token: None,
            seen_token: None,
            observed_at: 1_796_600_000.0,
            updated_at: 1_796_600_000.0,
        },
    );

    let row =
        lookup_attention_row(&map, &sess).expect("must resolve provisional row via keepalive_name");
    assert_eq!(row.phase, "working");
    assert_eq!(
        resolve_session_attention(&sess, Some(row), None, 1_796_600_005.0).attention,
        "working"
    );
}

#[test]
fn antigravity_orphaned_pre_restart_bg_task_never_sticks_working_after_restart() {
    let dir = temp_dir("ag-pre-birth-async");
    let cid = "1da3b92d-7903-4994-abce-2665a85a6211";
    let logs = dir.join("brain").join(cid).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let tf = logs.join("transcript_full.jsonl");

    let jsonl = concat!(
        r#"{"step_index":155,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-07T09:59:32Z","content":"Created At: 2026-12-07T17:59:32+08:00\nTool is running as a background task with task id: 1da3b92d-7903-4994-abce-2665a85a6211/task-155"}"#,
        "\n",
        r#"{"step_index":157,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-07T11:19:22Z","content":"<USER_REQUEST>status?</USER_REQUEST>"}"#,
        "\n",
        r#"{"step_index":180,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-07T11:27:38Z","content":"All done.","tool_calls":[]}"#,
        "\n"
    );
    fs::write(&tf, jsonl).unwrap();

    let sum_db = dir.join("conversation_summaries.db");
    let conn = Connection::open(&sum_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            status TEXT,
            not_fully_idle INTEGER,
            killed INTEGER,
            last_modified_time TEXT
        );
        INSERT INTO conversation_summaries VALUES(
            '1da3b92d-7903-4994-abce-2665a85a6211',
            'CASCADE_RUN_STATUS_IDLE',
            0,
            0,
            '2026-12-07 11:21:45.190201+00:00'
        );",
    )
    .unwrap();
    drop(conn);

    // Live restarted process born at 2026-12-07T11:19:03Z (1796642343).
    let mut s = make_session("antigravity", cid, &tf, true, "⏳待回复", 1_796_642_866.0);
    s.pid = Some(6317);
    s.pid_started_at = Some(1_796_642_343);

    assert!(
        antigravity_pending_async(&s).is_empty(),
        "pre-restart orphaned task-155 must be pruned from antigravity_pending_async"
    );
    let ev = inspect_session(&s, &[]);
    assert_eq!(
        ev.phase, "idle",
        "restarted session with only pre-restart orphaned bg task must be idle"
    );
    assert!(!ev.background_only);

    // By contrast, if the process was born BEFORE task-155 (09:50:00Z = 1796637000),
    // the background task could still be running and must remain working.
    let mut s_same_proc = s.clone();
    s_same_proc.pid_started_at = Some(1_796_637_000);
    assert!(antigravity_pending_async(&s_same_proc)
        .contains("1da3b92d-7903-4994-abce-2665a85a6211/task-155"));
    let ev_same = inspect_session(&s_same_proc, &[]);
    assert_eq!(ev_same.phase, "working");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn resumed_process_born_after_unclosed_turn_never_shows_phantom_working_or_unread() {
    let dir = temp_dir("pre-birth-generic");
    let claude_path = dir.join("claude-resumed.jsonl");
    fs::write(
        &claude_path,
        concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-06T07:32:40Z","message":{"role":"user","content":"fix it"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-12-06T07:32:45Z","message":{"id":"msg_t1","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            "\n"
        ),
    )
    .unwrap();

    // Resumed 33 hours later as a brand-new idle process born at 1796660614.
    let mut s = make_session(
        "claude",
        "c-resumed",
        &claude_path,
        true,
        "⏳待回复",
        1_796_542_365.0,
    );
    s.pid = Some(75654);
    s.pid_started_at = Some(1_796_660_614);

    let ev = inspect_session(&s, &[]);
    assert_eq!(ev.phase, "idle");
    assert!(ev.stale_pre_birth);

    // If the process was born BEFORE the user prompt (1796542000), it is genuinely working.
    let mut s_active = s.clone();
    s_active.pid_started_at = Some(1_796_542_000);
    let ev_active = inspect_session(&s_active, &[]);
    assert_eq!(ev_active.phase, "working");
    assert!(!ev_active.stale_pre_birth);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn fresh_history_idle_clears_stale_history_working_even_when_step_ts_precedes_file_mtime() {
    let dir = temp_dir("stale-history-working-ts");
    let db = dir.join("session-attention.sqlite3");
    let cid = "fd249faa-4c86-43d5-8f16-940fb1224578";
    let logs = dir.join("brain").join(cid).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let tf = logs.join("transcript_full.jsonl");

    // Step 370 launched a bg task 33h ago; step 371 ended at 07:32:56Z (1796542376).
    let jsonl = concat!(
        r#"{"step_index":370,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-06T07:32:45Z","content":"Tool is running as a background task with task id: fd249faa-4c86-43d5-8f16-940fb1224578/task-370"}"#,
        "\n",
        r#"{"step_index":371,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-06T07:32:56Z","content":"Done.","tool_calls":[]}"#,
        "\n"
    );
    fs::write(&tf, jsonl).unwrap();

    // Seed session_attention with a stale `history` `working` row whose observed_at was file_mtime
    // (1796542386.368 > step 371 created_at 1796542376.0).
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS attention_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT OR REPLACE INTO attention_meta VALUES('baseline_complete', '1');
         INSERT OR REPLACE INTO attention_meta VALUES('created_at', '1796000000.0');
         CREATE TABLE IF NOT EXISTS session_attention (
             runtime_id TEXT NOT NULL, session_id TEXT NOT NULL, phase TEXT NOT NULL,
             activity_token TEXT, question_token TEXT, seen_token TEXT,
             observed_at REAL NOT NULL, source TEXT NOT NULL, updated_at REAL NOT NULL,
             PRIMARY KEY(runtime_id, session_id)
         );
         INSERT INTO session_attention VALUES(
             'antigravity', 'fd249faa-4c86-43d5-8f16-940fb1224578', 'working',
             'tok-old', NULL, 'tok-old', 1796542386.368455, 'history', 1796661459.0
         );",
    )
    .unwrap();
    drop(conn);

    // Resumed live process born 33h later at 1796660614.
    let mut s = make_session("antigravity", cid, &tf, true, "⏳待回复", 1_796_542_386.466);
    s.pid = Some(75654);
    s.pid_started_at = Some(1_796_660_614);

    let snap = make_snapshot(vec![s.clone()]);
    sync_from_snapshot_with_pi_claims(&db, &snap, &HashMap::new(), &[], 1_796_662_000.0).unwrap();

    let rows = load_attention_map(&db);
    let row = rows.get(&s.key()).expect("row must exist");
    assert_eq!(
        row.phase, "idle",
        "fresh history/idle must clear stale history/working even when step created_at < stored file_mtime"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn explicitly_idle_hosted_session_never_flashes_recent_green_dot() {
    let now = 1_796_662_000.0;
    let mut s = make_session(
        "antigravity",
        "idle-recent-check",
        Path::new("/tmp/missing.jsonl"),
        true,
        "⏳待回复",
        now - 10.0,
    );
    s.keepalive_name = Some("corral-antigravity-idle-rec".into());

    // Even without an attention row (freshly launched/idle hosted session), never emit a fake
    // `recent` green dot; Focus membership (`needs_attention`) stays true via the 30-min window.
    let res_no_row = resolve_session_attention(&s, None, None, now);
    assert_eq!(res_no_row.attention, "none");
    assert_eq!(res_no_row.marker, "");
    assert!(res_no_row.needs_attention);

    // Once attention explicitly observes `idle` (and it's read), never show a fake `recent` green dot.
    let idle_row = corral_core::attention::AttentionRow {
        phase: "idle".into(),
        activity_token: Some("tok1".into()),
        question_token: None,
        seen_token: Some("tok1".into()),
        observed_at: now - 10.0,
        updated_at: now - 5.0,
    };
    let res_idle = resolve_session_attention(&s, Some(&idle_row), None, now);
    assert_eq!(res_idle.attention, "none");
    assert_eq!(
        res_idle.marker, "",
        "explicitly idle hosted session must not show a 3-minute recent green dot"
    );
}

#[test]
fn resumed_stale_pi_session_with_unclosed_tool_use_never_shows_green_dot_even_before_claim() {
    let dir = temp_dir("pi-stale-resume-birth");
    let db_path = dir.join("session-attention.sqlite3");
    let pi_path = dir.join("stale-pi.jsonl");
    let old_ts = 1_796_500_000.0;
    let resume_ts = old_ts + 86_400.0;

    // Historical Pi JSONL that ended mid-toolCall yesterday (crashed/killed before final stop).
    fs::write(
        &pi_path,
        concat!(
            r#"{"type":"message","id":"u1","timestamp":1796499990000,"message":{"role":"user","content":[{"type":"text","text":"old prompt"}]}}"#,
            "\n",
            r#"{"type":"message","id":"a1","timestamp":1796500000000,"message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":"c1","name":"bash"}]}}"#,
            "\n",
        ),
    )
    .unwrap();

    // Start from a non-live stale Pi session in the cached snapshot (no pid, no pid_started_at).
    let stale_pi = make_session("pi", "stale001", &pi_path, false, "⏳待回复", old_ts);
    let mut snap = make_snapshot(vec![stale_pi]);

    // User clicks open the stale Pi session -> fresh tmux pane spawns at `resume_ts`,
    // BEFORE Pi's identity extension finishes booting and BEFORE SeshKit OS PID matches.
    let hosted = vec![corral_core::scanner::HostedTmuxSession {
        tmux_name: "corral-pi-stale001".into(),
        runtime: "pi".into(),
        ident: "stale001".into(),
        cwd: "/tmp".into(),
        created_ts: resume_ts,
        activity_ts: resume_ts,
        pane_pid: Some(42424),
    }];
    corral_core::scanner::reconcile_live_hosted_overlay(&mut snap, &hosted, resume_ts);

    let attached = &snap.sessions["pi"][0];
    assert!(attached.live);
    assert_eq!(
        attached.keepalive_name.as_deref(),
        Some("corral-pi-stale001")
    );
    assert_eq!(
        attached.pid_started_at,
        Some(resume_ts as u64),
        "hosted tmux attachment must stamp pid_started_at from created_ts when OS liveness has not matched yet"
    );

    sync_from_snapshot_with_pi_claims(&db_path, &snap, &HashMap::new(), &[], resume_ts).unwrap();
    let att_map = load_attention_map(&db_path);
    let row = att_map.get("pi:stale001").expect("attention row written");
    assert_eq!(
        row.phase, "idle",
        "pre-birth unclosed Pi toolUse must be pruned immediately on resume"
    );
    let resolved = resolve_session_attention(attached, Some(row), None, resume_ts);
    assert_eq!(resolved.attention, "none");
    assert_eq!(
        resolved.marker, "",
        "resuming a stale Pi session must never pop up a green or red dot"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn opencode_v1_orphaned_running_tool_in_older_message_never_marks_newer_user_turn_working() {
    let dir = temp_dir("oc-v1-old-tool");
    let db_path = dir.join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY);
         CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created REAL, time_updated REAL, data TEXT);
         CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created REAL, time_updated REAL, data TEXT);
         INSERT INTO session VALUES ('oc1');
         INSERT INTO message VALUES ('m1', 'oc1', 1796500000, 1796500005, '{\"role\":\"assistant\"}');
         INSERT INTO part VALUES ('p1', 'm1', 'oc1', 1796500001, 1796500002, '{\"type\":\"tool\",\"tool\":\"bash\",\"callID\":\"c1\",\"state\":{\"status\":\"running\"}}');
         INSERT INTO message VALUES ('m2', 'oc1', 1796500100, 1796500100, '{\"role\":\"user\"}');",
    )
    .unwrap();
    drop(conn);

    let s = make_session(
        "opencode",
        "oc1",
        &db_path,
        true,
        "⏳待回复",
        1_796_500_100.0,
    );
    let ev = inspect_session(&s, &[]);
    assert_eq!(
        ev.phase, "idle",
        "orphaned running tool in older message m1 must not mark newer user message m2 working"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn antigravity_evidence_cache_sig_scopes_summary_invalidation_per_session() {
    let dir = temp_dir("ag-sig-scoped");
    let cid_a = "aaaa1111-1111-4111-8111-111111111111";
    let cid_b = "bbbb2222-2222-4222-8222-222222222222";
    let logs_a = dir.join("brain").join(cid_a).join(".system_generated/logs");
    let logs_b = dir.join("brain").join(cid_b).join(".system_generated/logs");
    fs::create_dir_all(&logs_a).unwrap();
    fs::create_dir_all(&logs_b).unwrap();
    let tf_a = logs_a.join("transcript_full.jsonl");
    let tf_b = logs_b.join("transcript_full.jsonl");
    fs::write(&tf_a, "{}\n").unwrap();
    fs::write(&tf_b, "{}\n").unwrap();

    let sum_db = dir.join("conversation_summaries.db");
    let conn = Connection::open(&sum_db).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            status TEXT,
            not_fully_idle INTEGER,
            killed INTEGER,
            last_modified_time TEXT,
            step_count INTEGER
         );
         INSERT INTO conversation_summaries VALUES
            ('{cid_a}', 'CASCADE_RUN_STATUS_IDLE', 0, 0, '2026-12-15 10:00:00+00:00', 4),
            ('{cid_b}', 'CASCADE_RUN_STATUS_RUNNING', 1, 0, '2026-12-15 10:00:05+00:00', 2);"
    ))
    .unwrap();

    let s_a = make_session(
        "antigravity",
        cid_a,
        &tf_a,
        false,
        "✅已完成",
        1_797_300_000.0,
    );
    let s_b = make_session(
        "antigravity",
        cid_b,
        &tf_b,
        false,
        "⏳待回复",
        1_797_300_005.0,
    );

    let sig_a_1 = evidence_cache_sig(&s_a);
    let sig_b_1 = evidence_cache_sig(&s_b);

    // Mutate ONLY session B in the shared conversation_summaries.db.
    std::thread::sleep(std::time::Duration::from_millis(20));
    conn.execute(
        "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', not_fully_idle=0, step_count=5 WHERE conversation_id=?1",
        [cid_b],
    )
    .unwrap();

    let sig_a_2 = evidence_cache_sig(&s_a);
    let sig_b_2 = evidence_cache_sig(&s_b);

    assert_eq!(
        sig_a_1, sig_a_2,
        "updating unrelated session B in conversation_summaries.db must not invalidate cold session A"
    );
    assert_ne!(
        sig_b_1, sig_b_2,
        "updating session B in conversation_summaries.db must invalidate session B immediately"
    );

    drop(conn);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cold_cursor_unknown_evidence_is_cached_without_rewriting_idle_shm() {
    let dir = temp_dir("cursor-neg-cache");
    let store_dir = dir.join("chat1");
    fs::create_dir_all(&store_dir).unwrap();
    let store_db = store_dir.join("store.db");
    let conn = Connection::open(&store_db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    drop(conn);
    // Simulate leftover 0-byte -wal and 32K -shm from an old Cursor session.
    fs::write(store_dir.join("store.db-wal"), b"").unwrap();
    let shm_path = store_dir.join("store.db-shm");
    fs::write(&shm_path, vec![0u8; 32768]).unwrap();

    let att_db = dir.join("session-attention.sqlite3");
    let s = make_session("cursor", "chat1", &store_db, false, "", 1_796_000_000.0);
    let snap = make_snapshot(vec![s]);
    let now = 1_797_300_000.0;

    // First sync inspects the empty store.db (via immutable=1 since -wal is 0 bytes) and caches `unknown`.
    let _ = sync_from_snapshot(&att_db, &snap, &HashMap::new(), now).unwrap();
    let shm_mtime_1 = fs::metadata(&shm_path).unwrap().modified().unwrap();

    // Verify negative result was persisted in attention_evidence_cache.
    let check_conn = Connection::open(&att_db).unwrap();
    let cached_cnt: i64 = check_conn
        .query_row(
            "SELECT COUNT(*) FROM attention_evidence_cache WHERE runtime_id='cursor' AND session_id='chat1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cached_cnt, 1, "cold unknown Cursor evidence must be cached");
    drop(check_conn);

    // Second sync must hit cache and never touch store.db-shm or perform any write.
    std::thread::sleep(std::time::Duration::from_millis(25));
    let updated2 = sync_from_snapshot(&att_db, &snap, &HashMap::new(), now + 5.0).unwrap();
    assert_eq!(updated2, 0);
    let shm_mtime_2 = fs::metadata(&shm_path).unwrap().modified().unwrap();
    assert_eq!(
        shm_mtime_1, shm_mtime_2,
        "idle Cursor store.db-shm must never be rewritten"
    );

    let _ = fs::remove_dir_all(dir);
}
