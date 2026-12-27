use super::handlers::*;
use super::spawn::*;
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn input_submit_key_steers_busy_antigravity_and_keeps_enter_elsewhere() {
    // Antigravity in default `queue` mode: steer with M-m unless answering a question.
    for attention in [Some("working"), Some("none"), Some("unread"), None] {
        assert_eq!(
            choose_input_submit_key("M-m", || attention.map(str::to_string)),
            "M-m",
            "attention {attention:?}"
        );
    }
    assert_eq!(
        choose_input_submit_key("M-m", || Some("waiting".into())),
        "Enter"
    );
    // `send-immediately` mode or any Enter-steering runtime never resolves attention.
    assert_eq!(
        choose_input_submit_key("Enter", || panic!("attention must stay lazy")),
        "Enter"
    );
    for rt in ["claude", "codex", "opencode", "cursor", "pi"] {
        assert_eq!(
            input_submit_key(rt, || panic!("attention must stay lazy for {rt}")),
            "Enter"
        );
    }
    assert_eq!(
        input_submit_key("antigravity", || Some("working".into())),
        seshctl_core::runtime::steering_submit_key("antigravity")
    );
}

/// Regression (Rust cutover dropped legacy `_submit_key_for_session`): a
/// chat-mode message to a busy Antigravity pane must steer into the
/// running turn instead of landing in agy's follow-up queue.
#[test]
fn chat_input_to_busy_antigravity_steers_instead_of_queueing_follow_up() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!("corral_agy_steer_{nanos}"));
    std::fs::create_dir_all(&root).expect("temp dir");
    let backend = seshctl_core::terminal::TmuxBackend::new(root.clone(), "agysteer", None);
    if !backend.available() {
        let _ = std::fs::remove_dir_all(root);
        return;
    }
    // Fake agy honoring the same `queuedMessages` mode the host machine has
    // configured: in `queue` mode Enter queues and ESC-m steers; in
    // `send-immediately` mode the keys swap.
    let mode = if seshctl_core::runtime::steering_submit_key("antigravity") == "M-m" {
        "queue"
    } else {
        "send-immediately"
    };
    let script = r#"
import sys, tty, termios, os
out, mode = sys.argv[1], sys.argv[2]
rule = "─" * 60
queued = []
def render(buf):
    sys.stdout.write("\x1b[2J\x1b[H")
    sys.stdout.write("Fake Antigravity\r\n⣾  Running command... 3s\r\n")
    for q in queued:
        sys.stdout.write(f"▸ {q} (alt+m to send immediately)\r\n")
    sys.stdout.write(f"{rule}\r\n> {buf}\r\n{rule}\r\nfake │ Gemini 4 Neon │ Medium │ 1k/1.0M\r\n")
    sys.stdout.flush()
def submit(buf, alternate):
    steer = alternate if mode == "queue" else not alternate
    if steer:
        kind = "STEERED"
    else:
        kind = "QUEUED"
        queued.append(buf)
    with open(out, "a") as fh:
        fh.write(f"{kind}:{buf}\n")
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
buf, pending = "", ""
render(buf)
try:
    while True:
        data = os.read(fd, 4096).decode("utf-8", "ignore")
        if not data:
            break
        data = (pending + data).replace("\x1b[200~", "").replace("\x1b[201~", "")
        pending = ""
        i = 0
        while i < len(data):
            c = data[i]
            if c == "\x1b":
                if i + 1 >= len(data):
                    pending = c
                    break
                if data[i + 1] == "m" and buf:
                    submit(buf, True)
                    buf = ""
                i += 2
                continue
            if c in ("\r", "\n"):
                if buf:
                    submit(buf, False)
                    buf = ""
            else:
                buf += c
            i += 1
        render(buf)
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#;
    let out = root.join("agy-out.txt");
    let (pane, _) = backend
        .host(
            "antigravity",
            &[
                "python3".into(),
                "-u".into(),
                "-c".into(),
                script.into(),
                out.to_string_lossy().into_owned(),
                mode.into(),
            ],
            Some("/tmp"),
            &std::collections::BTreeMap::new(),
            Some("eeee7777"),
        )
        .expect("host fake busy antigravity");

    submit_input_text(
        &backend,
        &pane,
        "改用 steering probe-9031",
        "antigravity",
        true,
        || Some("working".into()),
    )
    .expect("chat input delivery");

    let mut recorded = String::new();
    for _ in 0..40 {
        recorded = std::fs::read_to_string(&out).unwrap_or_default();
        if !recorded.trim().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = backend.close(&pane);
    backend.kill_server();
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(
        recorded.trim(),
        "STEERED:改用 steering probe-9031",
        "busy Antigravity chat input must steer, not queue a follow-up"
    );
}

#[test]
fn assert_cwd_allowed_enforces_known_projects_and_whitelist() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("corral-cwd-check-{nanos}"));
    let known = root.join("KnownRepo");
    let known_sub = known.join("subdir");
    let whitelisted = root.join("AlphaForge");
    let unlisted = root.join("SecretDir");
    std::fs::create_dir_all(&known_sub).unwrap();
    std::fs::create_dir_all(&whitelisted).unwrap();
    std::fs::create_dir_all(&unlisted).unwrap();

    let known_list = vec![known.to_string_lossy().into_owned()];
    let whitelist = vec![whitelisted.to_string_lossy().into_owned()];

    assert!(assert_cwd_allowed(known.to_str().unwrap(), &known_list, &whitelist).is_ok());
    assert!(assert_cwd_allowed(known_sub.to_str().unwrap(), &known_list, &whitelist).is_ok());
    assert!(assert_cwd_allowed(whitelisted.to_str().unwrap(), &known_list, &whitelist).is_ok());
    assert!(assert_cwd_allowed(unlisted.to_str().unwrap(), &known_list, &whitelist).is_err());
    assert!(assert_cwd_allowed(
        root.join("missing").to_str().unwrap(),
        &known_list,
        &whitelist
    )
    .is_err());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cursor_clone_session_dir_duplicates_and_updates_meta() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("corral-cursor-clone-{nanos}"));
    let src_dir = root.join("11111111-1111-4111-8111-111111111111");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("meta.json"), r#"{"title":"Original Chat"}"#).unwrap();
    {
        let conn = rusqlite::Connection::open(src_dir.join("store.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
        conn.execute("INSERT INTO meta (key, value) VALUES ('0', '7b7d')", [])
            .unwrap();
    }

    let (new_id, dst_dir) = clone_cursor_session_dir(src_dir.to_str().unwrap()).unwrap();
    assert_ne!(new_id, "11111111-1111-4111-8111-111111111111");
    assert!(dst_dir.join("store.db").is_file());
    let meta: Value =
        serde_json::from_str(&std::fs::read_to_string(dst_dir.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["title"], "Original Chat (copy)");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn coco_main_interrupt_and_mark_read_and_messages_work() {
    let _lock = crate::rpc::coco_timeline::COCO_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("CORRAL_COCO_ENABLED");
    struct RestoreEnv(Option<std::ffi::OsString>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("CORRAL_COCO_ENABLED", v),
                None => std::env::remove_var("CORRAL_COCO_ENABLED"),
            }
        }
    }
    let _guard = RestoreEnv(prev);

    // Disabled by default -> returns feature_disabled
    std::env::set_var("CORRAL_COCO_ENABLED", "0");
    let disabled = handle_session_action_rpc(
        json!(9),
        "session.interrupt",
        &json!({ "key": "coco:main" }),
        None,
    );
    assert_eq!(disabled["ok"], false);
    assert_eq!(disabled["e"]["code"], "feature_disabled");

    // Enabled -> interrupt and markRead succeed
    std::env::set_var("CORRAL_COCO_ENABLED", "1");
    let cancel = corral_core::coco_frontoffice::CocoTurnRegistry::global()
        .begin(corral_core::coco_timeline::DEFAULT_THREAD_ID);
    let resp = handle_session_action_rpc(
        json!(10),
        "session.interrupt",
        &json!({ "key": "coco:main" }),
        None,
    );
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["d"]["status"], "interrupted");
    assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    corral_core::coco_frontoffice::CocoTurnRegistry::global()
        .finish(corral_core::coco_timeline::DEFAULT_THREAD_ID, &cancel);

    let mr = crate::rpc::sessions::handle_sessions_rpc(
        json!(11),
        "session.markRead",
        &json!({ "key": "coco:main" }),
        None,
    );
    assert_eq!(mr["ok"], true);
    assert_eq!(mr["d"]["key"], "coco:main");
}

#[test]
fn session_stop_requires_confirm_true() {
    let resp = handle_session_action_rpc(
        json!(1),
        "session.stop",
        &json!({ "key": "codex:abc" }),
        None,
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["e"]["code"], "usage_error");
}

#[test]
fn input_text_unhosted_shell_returns_not_found_and_fails_receipt() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let cmd_id = format!("test-shell-unhosted-{nanos}");
    let resp = handle_session_action_rpc(
        json!(1),
        "input.text",
        &json!({
            "key": "shell:nonexistent-pane",
            "text": "hello",
            "command_id": cmd_id,
        }),
        None,
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["e"]["code"], "not_found");
    assert_eq!(
        crate::command_receipts::global_receipts().status(&cmd_id)["status"],
        "rejected"
    );
}

#[test]
fn input_text_unhosted_dormant_runtime_rejects_and_fails_receipt() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let cmd_id = format!("test-dormant-unhosted-{nanos}");
    let resp = handle_session_action_rpc(
        json!(2),
        "input.text",
        &json!({
            "key": "kimi:deadbeef",
            "text": "hello",
            "command_id": cmd_id,
        }),
        None,
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["e"]["code"], "usage_error");
    assert_eq!(
        crate::command_receipts::global_receipts().status(&cmd_id)["status"],
        "rejected"
    );
}

#[test]
fn wait_for_resumed_pane_ready_waits_for_startup_and_fails_on_early_exit() {
    if std::process::Command::new(tmux_bin())
        .arg("-V")
        .output()
        .is_err()
    {
        return;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-test-settle-{nanos}");
    let pane_ok = "pane-settle-ok";
    let pane_dead = "pane-settle-dead";

    // 1. Pane that prints startup output, updates after 150ms, then settles.
    let status = std::process::Command::new(tmux_bin())
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            pane_ok,
            "sh",
            "-c",
            "echo booting; sleep 0.15; echo ready-prompt; sleep 5",
        ])
        .status()
        .expect("spawn tmux ok pane");
    assert!(status.success());

    let settled = wait_for_resumed_pane_ready_on_socket(
        &socket,
        pane_ok,
        Duration::from_secs(5),
        Duration::from_millis(80),
    );
    assert!(settled.is_ok(), "expected settled ok, got {settled:?}");
    let cap = std::process::Command::new(tmux_bin())
        .args(["-L", &socket, "capture-pane", "-p", "-t", pane_ok])
        .output()
        .expect("capture ok pane");
    let screen = String::from_utf8_lossy(&cap.stdout);
    assert!(
        screen.contains("ready-prompt"),
        "expected ready-prompt before settling, got: {screen:?}"
    );

    // 2. Pane that exits immediately with non-zero status.
    let status = std::process::Command::new(tmux_bin())
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            pane_dead,
            "sh",
            "-c",
            "exit 1",
        ])
        .status()
        .expect("spawn tmux dead pane");
    assert!(status.success());
    let _ = std::process::Command::new(tmux_bin())
        .args([
            "-L",
            &socket,
            "set-option",
            "-p",
            "-t",
            pane_dead,
            "remain-on-exit",
            "on",
        ])
        .status();
    std::thread::sleep(Duration::from_millis(120));

    let err = wait_for_resumed_pane_ready_on_socket(
        &socket,
        pane_dead,
        Duration::from_secs(2),
        Duration::from_millis(50),
    );
    assert!(err.is_err(), "expected error on dead pane, got {err:?}");

    let _ = std::process::Command::new(tmux_bin())
        .args(["-L", &socket, "kill-server"])
        .status();
}

#[test]
fn pane_input_busy_guard_protects_in_flight_and_post_submit_grace() {
    let pane_submitted = format!("corral-test-busy-submit-{}", std::process::id());
    let pane_failed = format!("corral-test-busy-fail-{}", std::process::id());

    assert!(!is_pane_input_busy(&pane_submitted));
    assert!(!is_pane_input_busy(&pane_failed));

    {
        let mut g = begin_pane_input_busy(&pane_submitted);
        assert!(is_pane_input_busy(&pane_submitted));
        g.mark_submitted();
    }
    // After successful submission, the post-submit grace window keeps the pane busy
    // so background idle model-switch flushes cannot kill it before attention catches up.
    assert!(is_pane_input_busy(&pane_submitted));

    {
        let _g = begin_pane_input_busy(&pane_failed);
        assert!(is_pane_input_busy(&pane_failed));
    }
    // Failed / unsubmitted delivery drops the busy mark immediately.
    assert!(!is_pane_input_busy(&pane_failed));
}

#[test]
fn tmux_input_formats_staged_acp_attachments_without_duplication() {
    use crate::acp_chat::StagedAttachment;
    let attachments = vec![
        StagedAttachment {
            path: "/tmp/shot.png".into(),
            is_image: true,
            staged_at: std::time::Instant::now(),
        },
        StagedAttachment {
            path: "/tmp/notes.txt".into(),
            is_image: false,
            staged_at: std::time::Instant::now(),
        },
    ];
    assert_eq!(
        format_tmux_input_with_attachments("check these", &attachments).as_deref(),
        Some("/tmp/shot.png /tmp/notes.txt check these")
    );
    assert_eq!(
        format_tmux_input_with_attachments("", &attachments).as_deref(),
        Some("/tmp/shot.png /tmp/notes.txt ")
    );
    assert_eq!(format_tmux_input_with_attachments("plain", &[]), None);
}

#[test]
fn staged_acp_attachments_survive_handover_and_are_consumed_once_on_tmux_path() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = format!("antigravity:handover-{nanos}");
    let image = format!("/tmp/corral-shot-{nanos}.png");
    let file = format!("/tmp/corral-notes-{nanos}.txt");
    let mgr = crate::acp_chat::global_acp_chat_manager();
    mgr.stage_attachment(&key, image.clone(), true);
    mgr.stage_attachment(&key, file.clone(), false);

    // A session becomes/exists hosted between upload and text (session.resume,
    // terminal.attach, or the input.text handover itself must not discard uploads).
    let meta = mgr
        .release_if_idle_for_terminal_with_meta(&key)
        .expect("idle ACP handover");
    assert!(meta.is_none());
    let _ = mgr.release_for_handover(&key);

    // input.text takes the staged batch exactly once before tmux fallback.
    let batch = mgr.take_staged_attachments(&key);
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].path, image);
    assert_eq!(batch[1].path, file);
    let delivered = format_tmux_input_with_attachments("look here", &batch).unwrap();
    assert_eq!(delivered, format!("{image} {file} look here"));
    assert_eq!(delivered.matches(&image).count(), 1);
    assert_eq!(delivered.matches(&file).count(), 1);
    assert!(
        mgr.take_staged_attachments(&key).is_empty(),
        "consumed attachments must not roll into a later prompt"
    );
}
