//! End-to-end regression test for decoupled stateless HTTP Push delivery.
//!
//! Guards against the 2026-12-14 regression where `corral-cli/src/main.rs`
//! carried a duplicate hex-only `decode_pubkey_32` and silently skipped every
//! 43-char Base64URL device paired under Rust (`pair.claim`).
//!
//! Exercises the real production helpers (`seal_for_paired_device`,
//! `dispatch_push_payload`, `spawn_http_push_worker`, `PushEngine`) with BOTH
//! a 43-char Base64URL paired device and a legacy 64-char hex paired device in
//! pure-P2P mode (`relay_ws_active = false`), decrypts the ciphertext on the
//! receiving side with `open_from_host`, and verifies `push-sent.json` settlement.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use base64::Engine;
use corral_core::snapshot::{SidebarSnapshot, SnapshotSession};
use corral_daemon::push::{PushDevice, PushEngine, PushReceipt};
use corral_remote::crypto::{generate_private_key_bytes, open_from_host, public_key_bytes};
use corral_remote::http_push::{
    dispatch_push_payload, seal_for_paired_device, spawn_http_push_worker, HttpPushJob,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

fn make_snapshot(
    session_id: &str,
    status_tag: &str,
    last_msg: &str,
    completion_id: &str,
    mtime: f64,
) -> SidebarSnapshot {
    let sess = SnapshotSession {
        source: "codex".to_string(),
        id: session_id.to_string(),
        short_id: session_id.chars().take(8).collect(),
        keepalive_name: None,
        path: format!("/tmp/{session_id}.jsonl"),
        cwd: "/tmp/proj".to_string(),
        cwd_display: "/tmp/proj".to_string(),
        mtime,
        display_time: "now".to_string(),
        time_source: "event".to_string(),
        event_time: Some(mtime),
        file_mtime: mtime,
        size_bytes: 1024,
        size_kb: 1.0,
        native_title: Some("Regression push check".to_string()),
        fallback_title: "Regression push check".to_string(),
        status_tag: status_tag.to_string(),
        completion_id: completion_id.to_string(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        live: false,
        pid: None,
        pid_started_at: None,
        first_user_msg: "run tests".to_string(),
        last_user_msg: "run tests".to_string(),
        last_agent_msg: last_msg.to_string(),
        last_msg_role: Some("assistant".to_string()),
        loop_count: Some(1),
        viewed_at: None,
    };
    let key = sess.key();
    let mut sessions = BTreeMap::new();
    sessions.insert("codex".to_string(), vec![sess]);
    SidebarSnapshot {
        version: 2,
        order: vec![key],
        sessions,
    }
}

#[tokio::test]
async fn pure_p2p_http_push_delivers_and_decrypts_for_base64url_and_hex_paired_devices() {
    let host_priv = generate_private_key_bytes().expect("host priv");
    let host_pub = public_key_bytes(&host_priv);

    // Device 1: real Rust `pair.claim` format (43-char Base64URL without padding).
    let dev_b64_priv = generate_private_key_bytes().expect("b64 dev priv");
    let dev_b64_pub = public_key_bytes(&dev_b64_priv);
    let dev_b64_pub_str = URL_SAFE_NO_PAD.encode(dev_b64_pub);
    assert_eq!(dev_b64_pub_str.len(), 43);

    // Device 2: legacy 64-char hex format.
    let dev_hex_priv = generate_private_key_bytes().expect("hex dev priv");
    let dev_hex_pub = public_key_bytes(&dev_hex_priv);
    let dev_hex_pub_str: String = dev_hex_pub.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(dev_hex_pub_str.len(), 64);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway_url = format!("http://{addr}");

    let (captured_tx, mut captured_rx) = mpsc::unbounded_channel::<(String, Value)>();
    let server = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let header_text = String::from_utf8_lossy(&raw[..pos]).to_string();
                    let content_len = header_text
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    let body_start = pos + 4;
                    if raw.len() >= body_start + content_len {
                        let auth = header_text
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.eq_ignore_ascii_case("authorization") {
                                    Some(v.trim().to_string())
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_default();
                        let body: Value =
                            serde_json::from_slice(&raw[body_start..body_start + content_len])
                                .unwrap();
                        let push_id = body["id"].as_str().unwrap_or("").to_string();
                        captured_tx.send((auth, body)).unwrap();
                        let resp_body = format!(
                            r#"{{"id":"{push_id}","ok":true,"code":"ok","status":200,"reason":"","apns_id":"apns-{idx}"}}"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                        break;
                    }
                }
            }
        }
    });

    let tmp_dir = std::env::temp_dir().join(format!(
        "corral-http-push-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let engine = PushEngine::open(tmp_dir.clone());

    let (http_tx, http_rx) = mpsc::unbounded_channel::<HttpPushJob>();
    let (legacy_ws_tx, _legacy_ws_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (receipt_tx, mut receipt_rx) = mpsc::unbounded_channel::<Value>();
    let (sd_tx, sd_rx) = watch::channel(false);
    let worker = spawn_http_push_worker(http_rx, receipt_tx, sd_rx);

    let devices = vec![
        PushDevice {
            id: "dev-b64url".into(),
            public_key: dev_b64_pub_str,
            push_token: "11".repeat(32),
            push_env: "sandbox".into(),
            push_gateway_url: gateway_url.clone(),
            push_grant: "v1.grant.b64".into(),
            notify_completed: true,
            notify_aborted: true,
            notify_transient: false,
            notify_quota_recovered: false,
        },
        PushDevice {
            id: "dev-hex".into(),
            public_key: dev_hex_pub_str,
            push_token: "22".repeat(32),
            push_env: "production".into(),
            push_gateway_url: gateway_url,
            push_grant: "v1.grant.hex".into(),
            notify_completed: true,
            notify_aborted: true,
            notify_transient: false,
            notify_quota_recovered: false,
        },
    ];

    // Tick 0: baseline (active session, not yet completed).
    let snap0 = make_snapshot("sess-e2e-1", "", "working...", "", 1_800_000_000.0);
    let q0 = engine.on_snapshot(
        &snap0,
        &devices,
        1_800_000_000.0,
        |dev, pt| seal_for_paired_device(&host_priv, &dev.public_key, pt),
        |frame| {
            dispatch_push_payload(
                &frame.gateway_url,
                &frame.grant,
                &frame.token,
                &frame.env,
                &frame.payload,
                &frame.id,
                "host-e2e",
                false,
                &http_tx,
                &legacy_ws_tx,
                || Ok(serde_json::to_vec(&frame)?),
            )
        },
    );
    assert_eq!(q0, 0);

    // Tick 1: session transitions to completed -> BOTH devices must be sealed and dispatched.
    let snap1 = make_snapshot(
        "sess-e2e-1",
        "✅已完成",
        "All tests passed!",
        "turn-done-e2e-1",
        1_800_000_005.0,
    );
    let q1 = engine.on_snapshot(
        &snap1,
        &devices,
        1_800_000_005.0,
        |dev, pt| seal_for_paired_device(&host_priv, &dev.public_key, pt),
        |frame| {
            dispatch_push_payload(
                &frame.gateway_url,
                &frame.grant,
                &frame.token,
                &frame.env,
                &frame.payload,
                &frame.id,
                "host-e2e",
                false,
                &http_tx,
                &legacy_ws_tx,
                || Ok(serde_json::to_vec(&frame)?),
            )
        },
    );
    assert_eq!(
        q1, 2,
        "both Base64URL and hex paired devices must enqueue HTTP push"
    );

    let mut saw_b64 = false;
    let mut saw_hex = false;
    for _ in 0..2 {
        let (auth, body) = tokio::time::timeout(Duration::from_secs(5), captured_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let sealed = BASE64_STD
            .decode(body["payload"].as_str().unwrap())
            .unwrap();
        let tok = body["token"].as_str().unwrap();
        if tok == "11".repeat(32) {
            assert_eq!(auth, "Bearer v1.grant.b64");
            let pt = open_from_host(&dev_b64_priv, &host_pub, &sealed).unwrap();
            let msg: Value = serde_json::from_slice(&pt).unwrap();
            assert_eq!(msg["kind"], "completed");
            assert!(msg["body"].as_str().unwrap().contains("All tests passed!"));
            saw_b64 = true;
        } else if tok == "22".repeat(32) {
            assert_eq!(auth, "Bearer v1.grant.hex");
            let pt = open_from_host(&dev_hex_priv, &host_pub, &sealed).unwrap();
            let msg: Value = serde_json::from_slice(&pt).unwrap();
            assert_eq!(msg["kind"], "completed");
            saw_hex = true;
        } else {
            panic!("unexpected token {tok}");
        }
    }
    assert!(saw_b64 && saw_hex);

    for _ in 0..2 {
        let val = tokio::time::timeout(Duration::from_secs(5), receipt_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let receipt: PushReceipt = serde_json::from_value(val).unwrap();
        assert!(receipt.ok, "unexpected failed receipt: {receipt:?}");
        engine.on_push_receipt(&receipt, 1_800_000_006.0);
    }

    let sent_json: Value =
        serde_json::from_str(&std::fs::read_to_string(tmp_dir.join("push-sent.json")).unwrap())
            .unwrap();
    let sent_map = sent_json.as_object().unwrap();
    assert_eq!(
        sent_map.len(),
        2,
        "both devices must settle into push-sent.json"
    );
    assert!(sent_map.keys().any(|k| k.ends_with("dev-b64url")));
    assert!(sent_map.keys().any(|k| k.ends_with("dev-hex")));

    let _ = sd_tx.send(true);
    let _ = worker.await;
    let _ = server.await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
