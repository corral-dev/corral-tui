use super::*;

struct ActiveAcpCleanup(String);

impl Drop for ActiveAcpCleanup {
    fn drop(&mut self) {
        corral_core::acp_mux::unregister_active_acp_key(&self.0);
    }
}

fn handover_test_session(key: &str, runtime: &str, id: &str) -> data::SessionItem {
    data::SessionItem {
        key: key.to_string(),
        runtime: runtime.to_string(),
        id: id.to_string(),
        path: String::new(),
        cwd: "/tmp".to_string(),
        project_label: "handover-test".to_string(),
        title: "Handover test".to_string(),
        mtime: 1_800_000_000.0,
        live: false,
        hosted_tmux_name: None,
        loop_count: None,
        first_user_msg: String::new(),
        last_user_msg: String::new(),
        last_agent_msg: String::new(),
        status_tag: String::new(),
        completion_id: String::new(),
        terminal_error_retryable: None,
        event_time: None,
        question_token: None,
        dot: data::AttentionDot::None,
        needs_attention: false,
        delegated_run: None,
    }
}

#[test]
fn busy_resume_session_refuses_handover_without_tmux_or_clearing_active_work() {
    let pid = std::process::id();
    let key = format!("opencode:tui-resume-busy-{pid}");
    let _cleanup = ActiveAcpCleanup(key.clone());
    corral_core::acp_mux::register_active_acp_key(&key);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
    let session = handover_test_session(&key, "opencode", &format!("tui-resume-busy-{pid}"));
    crate::effects::tui_resume_session_blocking(session, 120, 30, tx);

    match rx.try_recv().expect("busy resume must surface a toast") {
        Action::Toast(msg) => {
            assert!(
                msg.contains("currently finishing a turn over ACP"),
                "expected existing non-destructive busy error, got: {msg}"
            );
            assert!(msg.contains("opencode"), "error should name runtime: {msg}");
            assert!(
                msg.contains("opening Terminal"),
                "error should explain the refused Terminal handover: {msg}"
            );
        }
        other => panic!("unexpected action on busy resume: {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "busy resume must not emit HostedCreated or spawn tmux"
    );
    assert!(
        corral_core::acp_mux::is_active_acp_key(&key),
        "refusing handover must not clear/cancel the active ACP turn"
    );
}

#[test]
fn resume_session_handover_serializes_with_admission_before_refusing_busy() {
    let pid = std::process::id();
    let key = format!("opencode:tui-resume-race-{pid}");
    let _cleanup = ActiveAcpCleanup(key.clone());
    let session = handover_test_session(&key, "opencode", &format!("tui-resume-race-{pid}"));

    // Simulate an in-flight admission on the same canonical key (the lock used
    // by SendChatMessage/SwitchSessionModel) that turns the session busy before
    // it releases the lock.
    let session_lock = tmux::per_session_switch_lock(&key);
    let admission_guard = session_lock.lock().unwrap_or_else(|e| e.into_inner());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let _ = started_tx.send(());
        crate::effects::tui_resume_session_blocking(session, 120, 30, tx);
    });
    started_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("handover worker started");
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        rx.try_recv().is_err(),
        "handover must remain serialized behind the admission lock"
    );

    corral_core::acp_mux::register_active_acp_key(&key);
    drop(admission_guard);
    handle.join().expect("handover worker joined");

    match rx
        .try_recv()
        .expect("busy refusal toast after lock release")
    {
        Action::Toast(msg) => {
            assert!(
                msg.contains("currently finishing a turn over ACP"),
                "handover must observe busy state admitted before lock release, got: {msg}"
            );
        }
        other => panic!("unexpected action on serialized busy resume: {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "serialized busy resume must not emit HostedCreated or spawn tmux"
    );
    assert!(
        corral_core::acp_mux::is_active_acp_key(&key),
        "refusing handover must leave active/queued work untouched"
    );
}
