//! W3 & W4 comprehensive local-state, concurrency, attention, and host-viewer regression tests.
//!
//! All tests run in isolated temp directories (never touching real user `~/.cache/corral`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use corral_core::attention::{
    load_attention_map, mark_session_read, resolve_session_attention, sync_from_snapshot,
    AttentionRow,
};
use corral_core::host_viewers::{
    record_viewer_at, release_all_for_viewer_at, release_viewer_at, MIN_HOST_HEIGHT, MIN_HOST_WIDTH,
};
use corral_core::layout::LayoutStore;
use corral_core::snapshot::{SidebarSnapshot, SnapshotSession, SNAPSHOT_SCHEMA_VERSION};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("corral-w3w4-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_session(
    source: &str,
    id: &str,
    live: bool,
    status_tag: &str,
    mtime: f64,
) -> SnapshotSession {
    SnapshotSession {
        source: source.into(),
        id: id.into(),
        short_id: id.chars().take(8).collect(),
        keepalive_name: live.then(|| format!("corral-{source}-{}", &id[..id.len().min(8)])),
        path: format!("/tmp/{id}.jsonl"),
        cwd: "/tmp/proj".into(),
        cwd_display: "/tmp/proj".into(),
        mtime,
        display_time: "just now".into(),
        time_source: "event".into(),
        event_time: Some(mtime),
        file_mtime: mtime,
        size_bytes: 512,
        size_kb: 0.5,
        native_title: Some("Sample".into()),
        fallback_title: "Sample".into(),
        status_tag: status_tag.into(),
        completion_id: String::new(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        live,
        pid: live.then_some(4242),
        pid_started_at: None,
        first_user_msg: "fix bug".into(),
        last_user_msg: "fix bug".into(),
        last_agent_msg: "done".into(),
        last_msg_role: Some("assistant".into()),
        loop_count: Some(2),
        viewed_at: None,
    }
}

#[test]
fn w3_01_layout_store_concurrent_writers_preserve_monotonic_revisions_and_no_lost_pins() {
    let dir = temp_dir("layout-stress");
    let db = dir.join("sidebar-layout.sqlite3");
    let store = Arc::new(LayoutStore::new(db));

    // Read-only before creation must not create the file.
    assert_eq!(store.read_snapshot().revision, 0);
    assert!(!store.path().exists());

    let mut handles = Vec::new();
    for worker in 0..6 {
        let s = Arc::clone(&store);
        handles.push(thread::spawn(move || {
            for i in 0..8 {
                let key = format!("codex:w{worker}-s{i}");
                let snap = s
                    .toggle_pin_session(&key)
                    .expect("pin must not hit SQLITE_BUSY");
                assert!(snap.revision >= 1);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let final_snap = store.read_snapshot();
    assert_eq!(
        final_snap.revision, 48,
        "every write must increment revision atomically"
    );
    assert_eq!(
        final_snap.pinned_sessions.len(),
        48,
        "concurrent writers must overlay pins without clobbering each other"
    );

    // Split group 3->2->1 transition clears group cleanly and updates focus_key.
    let g1 = store
        .set_split_group(
            "/tmp/proj",
            &["claude:a".into(), "codex:b".into(), "antigravity:c".into()],
            Some("claude:a"),
        )
        .unwrap();
    assert_eq!(g1.groups.len(), 1);
    assert_eq!(g1.groups[0].members.len(), 3);
    assert_eq!(g1.groups[0].focus_key.as_deref(), Some("claude:a"));

    let g2 = store.remove_session("claude:a").unwrap();
    assert_eq!(g2.groups.len(), 1);
    assert_eq!(g2.groups[0].members, vec!["codex:b", "antigravity:c"]);
    assert_eq!(
        g2.groups[0].focus_key.as_deref(),
        Some("codex:b"),
        "closing focused pane must move focus to surviving member"
    );

    let g3 = store.remove_session("codex:b").unwrap();
    assert!(
        g3.groups.is_empty(),
        "2->1 transition must dissolve split group"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn w3_01_sidebar_snapshot_atomic_write_concurrent_readers_never_observe_corrupt_json() {
    let dir = temp_dir("snapshot-atomic");
    let snap_path = dir.join("sidebar-snapshot.json");
    let snap_path_r = snap_path.clone();

    let writer = thread::spawn(move || {
        for i in 0..40u64 {
            let mut sessions = BTreeMap::new();
            let s = make_session(
                "antigravity",
                &format!("sess-{i:04}"),
                true,
                "",
                1700000000.0 + i as f64,
            );
            sessions.insert("antigravity".into(), vec![s]);
            let snap = SidebarSnapshot {
                version: SNAPSHOT_SCHEMA_VERSION,
                order: vec![format!("antigravity:sess-{i:04}")],
                sessions,
            };
            snap.write_atomic(&snap_path).unwrap();
        }
    });

    let reader = thread::spawn(move || {
        for _ in 0..120 {
            if snap_path_r.exists() {
                let parsed = SidebarSnapshot::read_from(&snap_path_r)
                    .expect("reader must never observe half-written JSON");
                assert_eq!(parsed.version, SNAPSHOT_SCHEMA_VERSION);
                assert_eq!(parsed.total_sessions(), 1);
            }
        }
    });

    writer.join().unwrap();
    reader.join().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn w3_02_attention_precedence_yellow_over_green_over_red_over_none_and_mark_read() {
    let dir = temp_dir("attention");
    let db = dir.join("session-attention.sqlite3");
    let now = 1_700_000_500.0;

    // 1. Waiting (yellow) beats everything.
    let s_wait = make_session("claude", "wait-1", true, "", now - 5.0);
    let wait_row = AttentionRow {
        phase: "waiting".into(),
        activity_token: Some("a1b2c3d4e5f6a1b2c3d4e5f6".into()),
        question_token: Some("q1b2c3d4e5f6a1b2c3d4e5f6".into()),
        seen_token: None,
        observed_at: now - 5.0,
        updated_at: now - 5.0,
    };
    let r_wait = resolve_session_attention(&s_wait, Some(&wait_row), None, now);
    assert_eq!(r_wait.attention, "waiting");
    assert!(r_wait.needs_attention);

    // 2. Working (green) beats unread (red).
    let s_work = make_session("antigravity", "work-1", true, "", now - 3.0);
    let work_row = AttentionRow {
        phase: "working".into(),
        activity_token: Some("b1b2c3d4e5f6a1b2c3d4e5f6".into()),
        question_token: None,
        seen_token: None,
        observed_at: now - 3.0,
        updated_at: now - 3.0,
    };
    let r_work = resolve_session_attention(&s_work, Some(&work_row), None, now);
    assert_eq!(r_work.attention, "working");
    assert_eq!(r_work.marker, "working");

    // 3. First sync establishes baseline (no mass-red storm); a new completed turn becomes
    // unread (red) and clears cleanly on `mark_session_read`.
    let codex_file = dir.join("done-1.jsonl");
    std::fs::write(
        &codex_file,
        concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T03:00:00Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"fix bug\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T03:00:05Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t1\",\"last_agent_message\":\"first\"}}\n"
        ),
    )
    .unwrap();
    let mut s_done = make_session("codex", "done-1", false, "✅已完成", now - 20.0);
    s_done.path = codex_file.to_string_lossy().to_string();
    let make_snap = |s: &SnapshotSession| {
        let mut sessions = BTreeMap::new();
        sessions.insert("codex".into(), vec![s.clone()]);
        SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: vec![s.key()],
            sessions,
        }
    };
    sync_from_snapshot(
        &db,
        &make_snap(&s_done),
        &std::collections::HashMap::new(),
        now - 10.0,
    )
    .unwrap();
    mark_session_read(&db, &s_done.source, &s_done.id, now - 9.0).unwrap();

    // Append a new completed turn -> triggers unread (red).
    std::fs::write(
        &codex_file,
        concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T03:00:00Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"fix bug\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T03:00:05Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t1\",\"last_agent_message\":\"first\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T03:00:15Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"follow up\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T03:00:20Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t2\",\"last_agent_message\":\"second\"}}\n"
        ),
    )
    .unwrap();
    s_done.mtime = now - 2.0;
    s_done.event_time = Some(now - 2.0);
    s_done.file_mtime = now - 2.0;
    s_done.size_bytes = std::fs::metadata(&codex_file).unwrap().len();
    sync_from_snapshot(
        &db,
        &make_snap(&s_done),
        &std::collections::HashMap::new(),
        now,
    )
    .unwrap();

    let before_map = load_attention_map(&db);
    let before_row = before_map.get(&s_done.key()).expect("synced attention row");
    let r_unread = resolve_session_attention(&s_done, Some(before_row), None, now);
    assert_eq!(r_unread.attention, "unread");
    assert!(r_unread.needs_attention);

    mark_session_read(&db, &s_done.source, &s_done.id, now + 1.0).unwrap();
    let after_map = load_attention_map(&db);
    let after_row = after_map.get(&s_done.key()).expect("row after mark_read");
    let r_read = resolve_session_attention(&s_done, Some(after_row), None, now + 2.0);
    assert_eq!(r_read.attention, "none");
    assert_eq!(
        r_read.marker, "",
        "red dot must clear immediately after mark_session_read"
    );
    // Focus retention keeps just-read sessions visible briefly, then drops once recent window passes.
    let r_aged = resolve_session_attention(&s_done, Some(after_row), None, now + 10_000.0);
    assert_eq!(r_aged.attention, "none");
    assert!(!r_aged.needs_attention);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn w4_02_host_viewers_multi_client_arbitration_background_renewal_and_withdrawal() {
    let dir = temp_dir("host-viewers");
    let db = dir.join("host-viewers.sqlite3");
    let pane = "corral-antigravity-704a47c3";
    let my_pid = std::process::id();

    // 1. TUI attaches actively at 120x36 -> wins.
    let w1 = record_viewer_at(&db, pane, "tui:1", 120, 36, my_pid, true);
    assert_eq!(w1, Some((120, 36)));

    thread::sleep(Duration::from_millis(5));
    // 2. Mac attaches actively later at 160x48 -> Mac wins.
    let w2 = record_viewer_at(&db, pane, "mac:1", 160, 48, my_pid, true);
    assert_eq!(w2, Some((160, 48)));

    thread::sleep(Duration::from_millis(5));
    // 3. TUI sends background lease renewal (bump_used_at=false) -> MUST NOT steal focus from Mac.
    let w3 = record_viewer_at(&db, pane, "tui:1", 120, 36, my_pid, false);
    assert_eq!(w3, Some((160, 48)));

    thread::sleep(Duration::from_millis(5));
    // 4. iPhone terminal activates at 50x30 -> iPhone wins.
    let w4 = record_viewer_at(&db, pane, "ios:1", 50, 30, my_pid, true);
    assert_eq!(w4, Some((50, 30)));

    // 5. Sub-minimum size (< 40x10) withdraws its own claim -> falls back to Mac (160x48).
    let w5 = record_viewer_at(
        &db,
        pane,
        "ios:1",
        MIN_HOST_WIDTH - 1,
        MIN_HOST_HEIGHT,
        my_pid,
        true,
    );
    assert_eq!(w5, Some((160, 48)));

    // 6. Mac detaches -> falls back immediately to TUI (120x36).
    let w6 = release_viewer_at(&db, pane, "mac:1");
    assert_eq!(w6, Some((120, 36)));

    // 7. Releasing all claims for last viewer returns empty map.
    let released = release_all_for_viewer_at(&db, "tui:1");
    assert!(released.is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn w3_05_delete_refuses_path_traversal_and_unowned_files() {
    let dir = temp_dir("delete-safety");
    let secret = dir.join("important.txt");
    std::fs::write(&secret, "do not delete").unwrap();

    assert!(
        corral_core::delete::delete_session_history(
            "claude",
            "x",
            secret.to_string_lossy().as_ref(),
        )
        .is_err(),
        "jsonl runtime must refuse non-jsonl files"
    );
    assert!(
        corral_core::delete::delete_session_history(
            "cursor",
            "x",
            secret.to_string_lossy().as_ref(),
        )
        .is_err(),
        "cursor runtime must refuse unrecognized files"
    );
    assert!(
        corral_core::delete::delete_session_history(
            "antigravity",
            "../escape",
            secret.to_string_lossy().as_ref(),
        )
        .is_err(),
        "antigravity must refuse path traversal session IDs"
    );
    assert!(secret.exists(), "rejected deletes must leave file intact");

    let _ = std::fs::remove_dir_all(dir);
}
