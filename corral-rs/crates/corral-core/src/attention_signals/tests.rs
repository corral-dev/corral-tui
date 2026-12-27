use super::*;
use std::time::SystemTime;

fn temp_file(name: &str, content: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("corral-sig-{nanos}-{name}"));
    std::fs::write(&path, content).unwrap();
    path
}

fn stub_session(source: &str, id: &str, path: &Path, live: bool) -> SnapshotSession {
    SnapshotSession {
        source: source.into(),
        id: id.into(),
        short_id: id.chars().take(8).collect(),
        keepalive_name: live.then(|| format!("corral-{source}-{id}")),
        path: path.to_string_lossy().to_string(),
        cwd: "/tmp".into(),
        cwd_display: "/tmp".into(),
        mtime: 1700000100.0,
        display_time: "just now".into(),
        time_source: "event".into(),
        event_time: Some(1700000100.0),
        file_mtime: 1700000100.0,
        size_bytes: 128,
        size_kb: 0.1,
        native_title: Some("Test".into()),
        fallback_title: "Test".into(),
        status_tag: String::new(),
        live,
        pid: None,
        pid_started_at: None,
        first_user_msg: "hi".into(),
        last_user_msg: "hi".into(),
        last_agent_msg: "ok".into(),
        last_msg_role: Some("assistant".into()),
        loop_count: Some(5),
        viewed_at: None,
        completion_id: String::new(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
    }
}

#[test]
fn pi_tool_loop_stays_working_without_mutating_activity_token() {
    let jsonl = concat!(
        "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":1700000010000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"round 1 done\"}]}}\n",
        "{\"type\":\"message\",\"id\":\"m2\",\"timestamp\":1700000020000,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"continue\"}]}}\n",
        "{\"type\":\"message\",\"id\":\"m3\",\"timestamp\":1700000030000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{\"type\":\"toolCall\",\"id\":\"tc1\",\"name\":\"bash\"}]}}\n",
    );
    let path = temp_file("pi.jsonl", jsonl);
    let s = stub_session("pi", "0866f01d", &path, true);
    let ev = inspect_pi(&s, &[]);
    assert_eq!(ev.phase, "working");
    // Activity token must still belong to round 1's `m1` stop, NOT `m3` toolUse!
    assert_eq!(ev.activity_token, make_token("pi", "assistant", "m1"));

    // Once round 2 finishes with `stop`, phase becomes idle and activity_token advances to m4.
    let jsonl2 = format!(
        "{jsonl}{{\"type\":\"message\",\"id\":\"m4\",\"timestamp\":1700000040000,\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{{\"type\":\"text\",\"text\":\"round 2 done\"}}]}}}}\n"
    );
    std::fs::write(&path, jsonl2).unwrap();
    let ev2 = inspect_pi(&s, &[]);
    assert_eq!(ev2.phase, "idle");
    assert_eq!(ev2.activity_token, make_token("pi", "assistant", "m4"));
    assert_ne!(ev2.activity_token, ev.activity_token);
    let _ = std::fs::remove_file(path);
}

#[test]
fn claude_ask_user_question_waiting_and_stop_idle() {
    let jsonl = "{\"type\":\"assistant\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-05T10:00:00Z\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"call_q1\",\"name\":\"AskUserQuestion\"}]}}\n";
    let path = temp_file("claude.jsonl", jsonl);
    let s = stub_session("claude", "c1", &path, true);
    let ev = inspect_claude(&s);
    assert_eq!(ev.phase, "waiting");
    assert_eq!(
        ev.question_token,
        make_token("claude", "question", "call_q1")
    );

    let jsonl2 = format!(
        "{jsonl}{{\"type\":\"user\",\"uuid\":\"u2\",\"timestamp\":\"2026-12-05T10:00:05Z\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"call_q1\"}}]}}}}\n{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"u3\",\"timestamp\":\"2026-12-05T10:00:10Z\"}}\n"
    );
    std::fs::write(&path, jsonl2).unwrap();
    let ev2 = inspect_claude(&s);
    assert_eq!(ev2.phase, "idle");
    assert_eq!(ev2.question_token, None);
    assert_eq!(ev2.activity_token, make_token("claude", "stop", "u3"));
    let _ = std::fs::remove_file(path);
}

#[test]
fn codex_request_user_input_and_task_complete() {
    let jsonl = concat!(
        "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-05T10:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n",
        "{\"type\":\"response_item\",\"timestamp\":\"2026-12-05T10:00:02Z\",\"payload\":{\"type\":\"function_call\",\"name\":\"request_user_input\",\"call_id\":\"q99\"}}\n"
    );
    let path = temp_file("codex.jsonl", jsonl);
    let s = stub_session("codex", "x1", &path, true);
    let ev = inspect_codex(&s);
    assert_eq!(ev.phase, "waiting");
    assert_eq!(ev.question_token, make_token("codex", "question", "q99"));

    let jsonl2 = format!(
        "{jsonl}{{\"type\":\"event_msg\",\"timestamp\":\"2026-12-05T10:00:10Z\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t1\"}}}}\n"
    );
    std::fs::write(&path, jsonl2).unwrap();
    let ev2 = inspect_codex(&s);
    assert_eq!(ev2.phase, "idle");
    assert_eq!(ev2.question_token, None);
    assert_eq!(ev2.activity_token, make_token("codex", "complete", "t1"));
    let _ = std::fs::remove_file(path);
}

#[test]
fn antigravity_ask_question_and_done() {
    let jsonl = concat!(
        "{\"type\":\"USER_INPUT\",\"step_index\":1,\"created_at\":\"2026-12-05T10:00:00Z\"}\n",
        "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":2,\"created_at\":\"2026-12-05T10:00:02Z\",\"tool_calls\":[{\"name\":\"ask_question\"}]}\n"
    );
    let path = temp_file("agy.jsonl", jsonl);
    let s = stub_session("antigravity", "cid-1", &path, true);
    let ev = inspect_antigravity(&s);
    assert_eq!(ev.phase, "waiting");
    assert_eq!(
        ev.question_token,
        make_token("antigravity", "question", "cid-1:2")
    );

    let jsonl2 = format!(
        "{jsonl}{{\"type\":\"PLANNER_RESPONSE\",\"step_index\":3,\"status\":\"DONE\",\"created_at\":\"2026-12-05T10:00:10Z\",\"tool_calls\":[]}}\n"
    );
    std::fs::write(&path, jsonl2).unwrap();
    let ev2 = inspect_antigravity(&s);
    assert_eq!(ev2.phase, "idle");
    assert_eq!(ev2.question_token, None);
    assert_eq!(ev2.activity_token, make_token("antigravity", "done", "3"));
    let _ = std::fs::remove_file(path);
}

#[test]
fn antigravity_compact_checkpoint_and_summary_step_count_settle_idle_without_regressing_midturn_compaction(
) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("corral-sig-agy-compact-{nanos}"));
    let logs = root
        .join("brain")
        .join("cid-compact")
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let transcript = logs.join("transcript_full.jsonl");

    // 1) Manual /compact followed by CHECKPOINT (DONE), with NO summary DB yet:
    //    must settle idle without minting a brand-new unread activity token.
    let compact_jsonl = concat!(
        "{\"step_index\":1173,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T03:58:51Z\",\"content\":\"Done\"}\n",
        "{\"step_index\":1174,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:01Z\",\"content\":\"<USER_REQUEST>\\n/compact\\n</USER_REQUEST>\"}\n",
        "{\"step_index\":1175,\"source\":\"SYSTEM\",\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:05Z\",\"content\":\"# Resuming from a compaction\"}\n"
    );
    std::fs::write(&transcript, compact_jsonl).unwrap();
    let s = stub_session("antigravity", "cid-compact", &transcript, true);
    let ev_no_db = inspect_antigravity(&s);
    assert_eq!(ev_no_db.phase, "idle");
    assert_eq!(
        ev_no_db.activity_token,
        make_token("antigravity", "user", "1174")
    );

    // 2) With conversation_summaries.db updated to CASCADE_RUN_STATUS_IDLE and
    //    step_count=1176, even though last_modified_time stayed at USER_INPUT (04:00:01):
    let db_path = root.join("conversation_summaries.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            step_count INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT '',
            not_fully_idle INTEGER NOT NULL DEFAULT 0,
            killed INTEGER NOT NULL DEFAULT 0,
            last_modified_time TEXT NOT NULL DEFAULT ''
         );
         INSERT INTO conversation_summaries VALUES (
            'cid-compact', 1176, 'CASCADE_RUN_STATUS_IDLE', 0, 0, '2026-12-14 04:00:01.786427+00:00'
         );",
    )
    .unwrap();
    let ev_with_db = inspect_antigravity(&s);
    assert_eq!(ev_with_db.phase, "idle");

    // 3) Even if a non-/compact system step is appended without bumping last_modified_time,
    //    step_count covering the tail step lets CASCADE_RUN_STATUS_IDLE win;
    //    whereas if step_count is behind (1175 < 1176) on a new normal user prompt,
    //    db_lagging still protects the fresher working state.
    let normal_prompt_jsonl = concat!(
        "{\"step_index\":1173,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T03:58:51Z\",\"content\":\"Done\"}\n",
        "{\"step_index\":1174,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:01Z\",\"content\":\"<USER_REQUEST>\\n/compact\\n</USER_REQUEST>\"}\n",
        "{\"step_index\":1175,\"source\":\"SYSTEM\",\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:05Z\",\"content\":\"# Resuming from a compaction\"}\n",
        "{\"step_index\":1176,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-14T04:00:10Z\",\"content\":\"<USER_REQUEST>\\nnext task\\n</USER_REQUEST>\"}\n"
    );
    std::fs::write(&transcript, normal_prompt_jsonl).unwrap();
    let ev_next_prompt = inspect_antigravity(&s);
    assert_eq!(ev_next_prompt.phase, "working");

    // 4) Mid-turn automatic compaction (GENERIC DONE -> CHECKPOINT DONE while DB is RUNNING):
    //    must remain working.
    let midturn_jsonl = concat!(
        "{\"step_index\":564,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-13T13:21:50Z\",\"tool_calls\":[{\"name\":\"run_command\"}]}\n",
        "{\"step_index\":565,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-13T13:21:56Z\",\"content\":\"ok\"}\n",
        "{\"step_index\":566,\"source\":\"SYSTEM\",\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-12-13T13:21:59Z\",\"content\":\"# Resuming from a compaction\"}\n"
    );
    std::fs::write(&transcript, midturn_jsonl).unwrap();
    conn.execute(
        "UPDATE conversation_summaries SET step_count = 567, status = 'CASCADE_RUN_STATUS_RUNNING', last_modified_time = '2026-12-13 13:21:56+00:00' WHERE conversation_id = 'cid-compact'",
        [],
    )
    .unwrap();
    let ev_midturn = inspect_antigravity(&s);
    assert_eq!(ev_midturn.phase, "working");

    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn opencode_v1_question_waiting_and_stop_idle() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("corral-sig-oc-{nanos}.db"));
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY);
         CREATE TABLE message (id TEXT, session_id TEXT, time_created REAL, time_updated REAL, data TEXT);
         CREATE TABLE part (id TEXT, message_id TEXT, session_id TEXT, time_created REAL, time_updated REAL, data TEXT);
         INSERT INTO session VALUES ('ses_1');
         INSERT INTO message VALUES ('m1', 'ses_1', 1700000100000, 1700000100000, '{\"role\":\"assistant\"}');
         INSERT INTO part VALUES ('p1', 'm1', 'ses_1', 1700000100000, 1700000100000, '{\"type\":\"tool\",\"tool\":\"question\",\"callID\":\"q_oc1\",\"state\":{\"status\":\"running\"}}');",
    )
    .unwrap();
    let s = stub_session("opencode", "ses_1", &db_path, true);
    let ev = inspect_opencode(&s);
    assert_eq!(ev.phase, "waiting");
    assert_eq!(
        ev.question_token,
        make_token("opencode", "question", "q_oc1")
    );

    conn.execute(
        "UPDATE part SET data = '{\"type\":\"tool\",\"tool\":\"question\",\"callID\":\"q_oc1\",\"state\":{\"status\":\"completed\"}}' WHERE id = 'p1'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE message SET data = '{\"role\":\"assistant\",\"finish\":\"stop\"}' WHERE id = 'm1'",
        [],
    )
    .unwrap();
    let ev2 = inspect_opencode(&s);
    assert_eq!(ev2.phase, "idle");
    assert_eq!(ev2.question_token, None);
    assert_eq!(
        ev2.activity_token,
        make_token("opencode", "assistant", "m1")
    );
    drop(conn);
    let _ = std::fs::remove_file(db_path);
}

#[test]
fn opencode_v2_session_part_question_waiting_working_and_stop_idle() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("corral-sig-oc-v2-part-{nanos}.db"));
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_v2 (id TEXT PRIMARY KEY);
         CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, time_created REAL, time_updated REAL, data TEXT);
         CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created REAL, time_updated REAL, data TEXT, PRIMARY KEY(message_id, ordinal));
         INSERT INTO session_v2 VALUES ('ses_v2_p');
         INSERT INTO session_message VALUES ('m1', 'ses_v2_p', 1, 'user', 1798011000000, 1798011000000, '{\"text\":\"go\"}');
         INSERT INTO session_message VALUES ('m2', 'ses_v2_p', 2, 'assistant', 1798011001000, 1798011001000, '{\"content\":[]}');
         INSERT INTO session_part VALUES ('m2', 'ses_v2_p', 0, 'text', NULL, 1798011002000, 1798011002000, '{\"type\":\"text\",\"text\":\"Working on it\"}');",
    )
    .unwrap();
    let s = stub_session("opencode", "ses_v2_p", &db_path, true);
    let ev_work = inspect_opencode(&s);
    assert_eq!(ev_work.phase, "working");

    conn.execute(
        "INSERT INTO session_part VALUES ('m2', 'ses_v2_p', 1, 'tool', 'q_v2', 1798011003000, 1798011003000, '{\"type\":\"tool\",\"name\":\"question\",\"id\":\"q_v2\",\"state\":{\"status\":\"running\"}}')",
        [],
    )
    .unwrap();
    let ev_wait = inspect_opencode(&s);
    assert_eq!(ev_wait.phase, "waiting");
    assert_eq!(
        ev_wait.question_token,
        make_token("opencode", "question", "q_v2")
    );

    conn.execute(
        "UPDATE session_part SET data = '{\"type\":\"tool\",\"name\":\"question\",\"id\":\"q_v2\",\"state\":{\"status\":\"completed\",\"metadata\":{\"answers\":[[\"yes\"]]}}}' WHERE message_id = 'm2' AND ordinal = 1",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_message SET data = '{\"content\":[],\"finish\":\"stop\"}' WHERE id = 'm2'",
        [],
    )
    .unwrap();
    let ev_idle = inspect_opencode(&s);
    assert_eq!(ev_idle.phase, "idle");
    assert_eq!(ev_idle.question_token, None);

    drop(conn);
    let _ = std::fs::remove_file(db_path);
}

#[test]
fn cursor_working_tool_and_idle_assistant_reply() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("corral-sig-cur-{nanos}.db"));
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE blobs (data BLOB);
         INSERT INTO blobs VALUES (CAST('{\"role\":\"assistant\",\"content\":[{\"type\":\"tool-call\",\"toolName\":\"Shell\",\"toolCallId\":\"tc1\"}]}' AS BLOB));",
    )
    .unwrap();
    let s = stub_session("cursor", "cur_1", &db_path, true);
    let ev = inspect_cursor(&s);
    assert_eq!(ev.phase, "working");

    conn.execute(
        "INSERT INTO blobs VALUES (CAST('{\"role\":\"tool\",\"content\":[{\"type\":\"tool-result\",\"toolName\":\"Shell\",\"toolCallId\":\"tc1\"}]}' AS BLOB))",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blobs VALUES (CAST('{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"All done\"}]}' AS BLOB))",
        [],
    )
    .unwrap();
    let ev2 = inspect_cursor(&s);
    assert_eq!(ev2.phase, "idle");
    assert_eq!(ev2.activity_token, make_token("cursor", "terminal", "3"));
    drop(conn);
    let _ = std::fs::remove_file(db_path);
}

fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn pb_field_varint(field: u64, v: u64, out: &mut Vec<u8>) {
    pb_varint(field << 3, out);
    pb_varint(v, out);
}

fn pb_field_bytes(field: u64, payload: &[u8], out: &mut Vec<u8>) {
    pb_varint((field << 3) | 2, out);
    pb_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

#[test]
fn antigravity_leaked_not_fully_idle_settles_idle_while_real_bg_task_stays_working() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("corral-sig-ag-nfi-{nanos}"));
    let cid = "04e17e26-308d-47da-8634-327318f9de9e";
    let logs = root.join("brain").join(cid).join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let transcript = logs.join("transcript_full.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            "{\"step_index\":413,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T06:16:41Z\",\"content\":\"<USER_REQUEST>\\n/repomem-sync\\n</USER_REQUEST>\"}\n",
            "{\"step_index\":442,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T06:18:33Z\",\"content\":\"Synced.\"}\n"
        ),
    )
    .unwrap();

    // Real bg task: field 21 (not_fully_idle)=1, field 26 (has_activity)=1, field 29 (bg_count)=1
    let mut raw_bg = Vec::new();
    pb_field_bytes(1, b"Investigate SQL approval", &mut raw_bg);
    pb_field_varint(5, 1, &mut raw_bg);
    pb_field_varint(21, 1, &mut raw_bg);
    pb_field_varint(26, 1, &mut raw_bg);
    pb_field_varint(29, 1, &mut raw_bg);

    // Leaked not_fully_idle: field 21=1, field 26=1, zero bg/children/subagents/waiting
    let mut raw_leaked = Vec::new();
    pb_field_bytes(1, b"Investigate SQL approval", &mut raw_leaked);
    pb_field_varint(5, 1, &mut raw_leaked);
    pb_field_varint(21, 1, &mut raw_leaked);
    pb_field_varint(26, 1, &mut raw_leaked);

    // Active subagent: field 30=1
    let mut raw_subagent = raw_leaked.clone();
    pb_field_varint(30, 1, &mut raw_subagent);

    let db_path = root.join("conversation_summaries.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            step_count INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT '',
            not_fully_idle INTEGER NOT NULL DEFAULT 0,
            killed INTEGER NOT NULL DEFAULT 0,
            last_modified_time TEXT NOT NULL DEFAULT '',
            has_waiting_steps INTEGER NOT NULL DEFAULT 0,
            raw_summary BLOB
         );",
    )
    .unwrap();

    // 1) Control: genuine background_task_count = 1 MUST stay working (background_only = true).
    conn.execute(
        "INSERT INTO conversation_summaries VALUES (?1, 443, 'CASCADE_RUN_STATUS_IDLE', 1, 0, '2026-12-26 06:18:43.106488+00:00', 0, ?2)",
        rusqlite::params![cid, &raw_bg],
    )
    .unwrap();
    let s = stub_session("antigravity", cid, &transcript, true);
    let sig_bg = evidence_cache_sig(&s).unwrap();
    let ev_bg = inspect_antigravity(&s);
    assert_eq!(ev_bg.phase, "working");
    assert!(ev_bg.background_only);

    // 2) Leaked not_fully_idle = 1 with zero concrete activity MUST invalidate cache sig and settle idle.
    conn.execute(
        "UPDATE conversation_summaries SET raw_summary = ?1 WHERE conversation_id = ?2",
        rusqlite::params![&raw_leaked, cid],
    )
    .unwrap();
    let sig_leaked = evidence_cache_sig(&s).unwrap();
    assert_ne!(
        sig_bg, sig_leaked,
        "evidence cache signature must change when background_task_count flips 1 -> 0"
    );
    let ev_leaked = inspect_antigravity(&s);
    assert_eq!(ev_leaked.phase, "idle");
    assert!(!ev_leaked.background_only);

    // 3) Active subagent (field 30 = 1) keeps working.
    conn.execute(
        "UPDATE conversation_summaries SET raw_summary = ?1 WHERE conversation_id = ?2",
        rusqlite::params![&raw_subagent, cid],
    )
    .unwrap();
    let ev_sub = inspect_antigravity(&s);
    assert_eq!(ev_sub.phase, "working");
    assert!(ev_sub.background_only);

    // 4) SQL has_waiting_steps = 1 keeps working even with leaked raw_summary.
    conn.execute(
        "UPDATE conversation_summaries SET has_waiting_steps = 1, raw_summary = ?1 WHERE conversation_id = ?2",
        rusqlite::params![&raw_leaked, cid],
    )
    .unwrap();
    let ev_wait = inspect_antigravity(&s);
    assert_eq!(ev_wait.phase, "working");

    // 5) Legacy NULL raw_summary conservatively keeps working.
    conn.execute(
        "UPDATE conversation_summaries SET has_waiting_steps = 0, raw_summary = NULL WHERE conversation_id = ?1",
        [cid],
    )
    .unwrap();
    let ev_legacy = inspect_antigravity(&s);
    assert_eq!(ev_legacy.phase, "working");

    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn antigravity_canceled_bg_task_in_companion_db_clears_pending_async_and_working() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("corral-sig-ag-bgdb-{nanos}"));
    let cid = "379c013c-cc0c-4058-a430-184cd000efe1";
    let logs = root.join("brain").join(cid).join(".system_generated/logs");
    let convs = root.join("conversations");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::create_dir_all(&convs).unwrap();

    let transcript = logs.join("transcript_full.jsonl");
    std::fs::write(
        &transcript,
        format!(
            concat!(
                "{{\"step_index\":249,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:05Z\",\"content\":\"<USER_REQUEST>\\nbuild ios\\n</USER_REQUEST>\"}}\n",
                "{{\"step_index\":250,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:10Z\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"xcodebuild\"}}}}]}}\n",
                "{{\"step_index\":251,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"RUNNING\",\"created_at\":\"2026-12-26T05:53:17Z\",\"content\":\"Created At: 2026-12-26T13:53:17+08:00\\nTool is running as a background task with task id: {cid}/task-251\"}}\n",
                "{{\"step_index\":252,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:28Z\",\"content\":\"Building IPA now.\"}}\n"
            ),
            cid = cid
        ),
    )
    .unwrap();

    let cdb = Connection::open(convs.join(format!("{cid}.db"))).unwrap();
    cdb.execute_batch(
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_payload BLOB);
         INSERT INTO steps VALUES (251, 132, 2, X''), (252, 15, 3, X'');",
    )
    .unwrap();

    let s = stub_session("antigravity", cid, &transcript, true);
    assert!(antigravity_pending_async(&s).contains(&format!("{cid}/task-251")));
    let ev_running = inspect_antigravity(&s);
    assert_eq!(ev_running.phase, "working");
    assert!(ev_running.background_only);

    // Companion DB cancels step 251 (status = 6) with NO new JSONL SYSTEM_MESSAGE:
    // both antigravity_pending_async and inspect_antigravity must immediately settle idle.
    cdb.execute("UPDATE steps SET status = 6 WHERE idx = 251", [])
        .unwrap();
    assert!(antigravity_pending_async(&s).is_empty());
    let ev_canceled = inspect_antigravity(&s);
    assert_eq!(ev_canceled.phase, "idle");
    assert!(!ev_canceled.background_only);
    assert_eq!(
        ev_canceled.activity_token,
        make_token("antigravity", "done", "252")
    );

    drop(cdb);
    let _ = std::fs::remove_dir_all(root);
}
