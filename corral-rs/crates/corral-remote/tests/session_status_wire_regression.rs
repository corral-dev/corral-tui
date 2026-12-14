//! Regression tests for `corral-remote` session-status wire payloads, `metadata` &
//! `notification` Server Push events, and `delegated_run` / `completion_id` projection.

use corral_core::snapshot::SnapshotSession;
use corral_remote::protocol::ChannelId;
use corral_remote::push::SubscriptionHub;
use corral_remote::rpc::session_list::build_session_summary_payload;
use serde_json::json;
use tokio::sync::mpsc;

fn stub_snapshot_session(source: &str, id: &str, live: bool, status_tag: &str) -> SnapshotSession {
    SnapshotSession {
        source: source.into(),
        id: id.into(),
        short_id: id.chars().take(8).collect(),
        keepalive_name: live.then(|| format!("corral-{source}-{}", &id[..id.len().min(8)])),
        path: format!("/tmp/{id}.jsonl"),
        cwd: "/tmp/proj".into(),
        cwd_display: "/tmp/proj".into(),
        mtime: 1_796_500_000.0,
        display_time: "just now".into(),
        time_source: "event".into(),
        event_time: Some(1_796_500_000.0),
        file_mtime: 1_796_500_000.0,
        size_bytes: 512,
        size_kb: 0.5,
        native_title: Some("Wire status test".into()),
        fallback_title: "Wire status test".into(),
        status_tag: status_tag.into(),
        completion_id: "codex:done:turn-99".into(),
        terminal_error_kind: Some("rate_limit".into()),
        terminal_error_retryable: Some(true),
        superseded_by: None,
        live,
        pid: live.then_some(12345),
        pid_started_at: None,
        first_user_msg: "hello".into(),
        last_user_msg: "hello".into(),
        last_agent_msg: "all done".into(),
        last_msg_role: Some("assistant".into()),
        loop_count: Some(3),
        viewed_at: None,
    }
}

#[test]
fn wire_payload_exposes_real_completion_id_and_terminal_error_fields() {
    let s = stub_snapshot_session("codex", "wire-12345678", true, "✅已完成");
    let payload = build_session_summary_payload(&s);
    assert_eq!(payload["completion_id"], "codex:done:turn-99");
    assert_eq!(payload["terminal_error_kind"], "rate_limit");
    assert_eq!(payload["terminal_error_retryable"], true);
    assert_eq!(payload["key"], "codex:wire-12345678");
    assert_eq!(payload["live"], true);
    assert_eq!(payload["hosted"], true);
}

#[test]
fn hub_broadcasts_sessions_notification_and_session_metadata_events() {
    let hub = SubscriptionHub::new();
    let ch: ChannelId = [7u8; 16];
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.register_channel(ch, tx);
    hub.watch_sessions(&ch, "v2:0:0:0".into());
    hub.watch_session(
        &ch,
        "codex:wire-12345678".into(),
        5,
        10,
        42,
        true,
        "working".into(),
        "working".into(),
    );

    let s = stub_snapshot_session("codex", "wire-12345678", true, "✅已完成");
    let summary = build_session_summary_payload(&s);

    // 1. `kind: "notification"` on `"sessions"` channel matches Apple HostSessionFeed schema.
    hub.broadcast_sessions_notification("completed", summary.clone());
    let notif_evt = rx.try_recv().expect("expected notification event");
    assert_eq!(notif_evt["t"], "evt");
    assert_eq!(notif_evt["c"], "sessions");
    assert_eq!(notif_evt["d"]["kind"], "notification");
    assert_eq!(notif_evt["d"]["notification_kind"], "completed");
    assert_eq!(notif_evt["d"]["notification"]["key"], "codex:wire-12345678");
    assert_eq!(
        notif_evt["d"]["notification"]["completion_id"],
        "codex:done:turn-99"
    );

    // 2. `kind: "metadata"` on `"session:<key>"` matches Apple ConversationStore schema.
    hub.push_session_metadata(&ch, "codex:wire-12345678", summary);
    let meta_evt = rx.try_recv().expect("expected metadata event");
    assert_eq!(meta_evt["t"], "evt");
    assert_eq!(meta_evt["c"], "session:codex:wire-12345678");
    assert_eq!(meta_evt["d"]["kind"], "metadata");
    assert_eq!(meta_evt["d"]["session"], "codex:wire-12345678");
    assert_eq!(meta_evt["d"]["summary"]["key"], "codex:wire-12345678");

    // 3. Unwatched channel receives nothing.
    hub.unwatch_sessions(&ch);
    hub.broadcast_sessions_notification("waiting", json!({"key": "codex:wire-12345678"}));
    assert!(rx.try_recv().is_err());
}
