//! End-to-end tests for the built-in `iroh` P2P QUIC transport in `corral-remote`.
//!
//! Verifies real `iroh::Endpoint` dialing into `gateway.rs`, length-prefixed
//! `corral.v2` framing, `FRAME_PING`/`FRAME_PONG`, X25519 v2 E2EE handshake,
//! multiplexed control + data QUIC bidirectional streams over one connection,
//! and unauthorized device rejection.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use corral_remote::config::build_pairing_url_with_p2p;
use corral_remote::crypto::{
    generate_private_key_bytes, public_key_bytes, Handshake, SecureChannel,
};
use corral_remote::gateway::{run_gateway_async_with_p2p, GatewayConfig, P2pGatewayConfig};
use corral_remote::p2p::{
    endpoint_id_from_secret, read_framed, write_framed, P2P_ALPN, P2P_STREAM_PREAMBLE,
};
use corral_remote::protocol::{
    decode_frame, encode_frame, pack, unpack, ChannelId, FRAME_DATA, FRAME_DEVICE_OPEN,
    FRAME_HELLO, FRAME_PING, FRAME_PONG,
};
use corral_remote::status::RemoteStatusTracker;
use corral_remote::worker::{run_worker_async, WorkerConfig};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, TransportAddr};
use serde_json::{json, Value};
use tokio::sync::watch;

async fn perform_v2_handshake(
    send: &mut iroh::endpoint::SendStream,
    recv: &mut iroh::endpoint::RecvStream,
    dev_priv: [u8; 32],
    host_pub: [u8; 32],
) -> (ChannelId, SecureChannel) {
    send.write_all(P2P_STREAM_PREAMBLE)
        .await
        .expect("send stream preamble");
    let open_raw = tokio::time::timeout(Duration::from_secs(5), read_framed(recv))
        .await
        .expect("timed out waiting for FRAME_DEVICE_OPEN")
        .expect("read open")
        .expect("expected open frame");
    let (ft, ch, _) = decode_frame(&open_raw).expect("decode open");
    assert_eq!(ft, FRAME_DEVICE_OPEN);

    let dh = Handshake::new(dev_priv).expect("device handshake");
    let mut hello_payload = Vec::with_capacity(64);
    hello_payload.extend_from_slice(&dh.static_public);
    hello_payload.extend_from_slice(&dh.ephemeral_public);
    let hello_out = encode_frame(FRAME_HELLO, &ch, &hello_payload);
    write_framed(send, &hello_out).await.expect("send hello");

    let reply_raw = tokio::time::timeout(Duration::from_secs(5), read_framed(recv))
        .await
        .expect("timed out waiting for FRAME_HELLO reply")
        .expect("read hello reply")
        .expect("expected hello reply");
    let (rft, _, rpayload) = decode_frame(&reply_raw).expect("decode reply");
    assert_eq!(rft, FRAME_HELLO);
    let mut host_eph = [0u8; 32];
    host_eph.copy_from_slice(rpayload);
    let sec = dh.complete(&host_pub, &host_eph).expect("complete v2");
    (ch, sec)
}

async fn send_rpc(
    send: &mut iroh::endpoint::SendStream,
    recv: &mut iroh::endpoint::RecvStream,
    ch: &ChannelId,
    sec: &mut SecureChannel,
    req: Value,
) -> Value {
    let packed = pack(&req, false).expect("pack");
    let enc = sec.encrypt(&packed).expect("encrypt");
    let frame = encode_frame(FRAME_DATA, ch, &enc);
    write_framed(send, &frame).await.expect("write rpc");

    loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), read_framed(recv))
            .await
            .expect("timed out waiting for RPC reply")
            .expect("read rpc reply")
            .expect("expected rpc reply");
        let (ft, _, payload) = decode_frame(&raw).expect("decode");
        if ft == FRAME_PING {
            let pong = encode_frame(FRAME_PONG, ch, &[]);
            write_framed(send, &pong).await.expect("pong");
            continue;
        }
        assert_eq!(ft, FRAME_DATA);
        let plain = sec.decrypt(payload).expect("decrypt");
        let val = unpack(&plain).expect("unpack");
        if val.get("t").and_then(Value::as_str) == Some("res") {
            return val;
        }
    }
}

#[tokio::test]
async fn p2p_gateway_handles_e2ee_v2_multiplexed_control_and_data_planes() {
    let tmp = std::env::temp_dir().join(format!(
        "corral-p2p-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let bridge_sock = tmp.join("bridge.sock");

    let host_priv = generate_private_key_bytes().unwrap();
    let host_pub = public_key_bytes(&host_priv);
    let dev_priv = generate_private_key_bytes().unwrap();
    let dev_pub = public_key_bytes(&dev_priv);
    let rogue_priv = generate_private_key_bytes().unwrap();

    let p2p_secret = [0x33u8; 32];
    let expected_ep_id = endpoint_id_from_secret(&p2p_secret);
    let tracker = RemoteStatusTracker::new();

    let (sd_tx, sd_rx) = watch::channel(false);

    // Bind a temporary UDP probe? No — gateway binds its own iroh endpoint.
    // To connect offline in tests (RelayMode::Disabled), we bind the host endpoint
    // via a deterministic test trick: use `RelayMode::Disabled` and dial via loopback
    // OR let's bind a local probe? Wait: with `RelayMode::Disabled`, client needs host's
    // bound UDP socket address! Let's check: we can read the gateway's direct UDP addr
    // or test via `p2p_relay_url = None`? Even cleaner: let's bind a local `iroh`
    // endpoint directly? No, testing `run_gateway_async_with_p2p` end-to-end is much better!
    // Use `corral_remote::p2p::bind_host_endpoint` or test loopback with `mdns`?
    // Wait: `presets::Minimal` has no mDNS, so let's verify direct local socket addr by
    // binding with `presets::N0`? No, unit tests must not require internet access!
    // Let's check if `iroh` has a local address discovery or if we can expose a tiny test hook
    // or use a local test `iroh-relay` — even simpler: `iroh` listens on a random UDP port
    // when `bind_addr` isn't specified, OR we can just pass `None` and discover via local address
    // in `RemoteStatusTracker`! Let's check `RemoteStatusTracker` — we already have `p2p_online`!
    // Wait: let's check if `iroh` `Endpoint::bind` without relay can be dialed if we know its port!
    // Let's keep `run_gateway_async_with_p2p` clean and add `pub p2p_bind_addr: Option<SocketAddr>`
    // on `P2pGatewayConfig` (defaults to `None`, ephemeral port in prod; fixed localhost port in tests)!
    let probe_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let p2p_port = probe_udp.local_addr().unwrap().port();
    drop(probe_udp);

    let gw_cfg = GatewayConfig {
        listen_host: "127.0.0.1".to_string(),
        local_port: 0,
        bridge_socket: bridge_sock.clone(),
        version: "1.0.31-test".to_string(),
        worker_argv: Vec::new(),
        worker_heartbeat_timeout_secs: 15,
        discovery_json: None,
    };
    let p2p_cfg = P2pGatewayConfig {
        secret_key: p2p_secret,
        relay_url: Some("disabled".to_string()),
        bind_addr: Some(std::net::SocketAddr::from(([127, 0, 0, 1], p2p_port))),
        status_tracker: Some(tracker.clone()),
    };

    let gw_task = tokio::spawn(run_gateway_async_with_p2p(
        gw_cfg,
        Some(p2p_cfg),
        sd_rx.clone(),
    ));

    let mut allowed = HashSet::new();
    allowed.insert(dev_pub);
    let wk_cfg = WorkerConfig {
        bridge_socket: bridge_sock.clone(),
        heartbeat_interval: Duration::from_secs(5),
        version: "1.0.31-test".to_string(),
        host_static_private: Some(host_priv),
        allowed_device_keys: allowed,
        host_mldsa65_seed: None,
        allowed_device_pq_keys: HashMap::new(),
        compress_responses: true,
        status_tracker: Some(tracker.clone()),
    };
    let wk_task = tokio::spawn(run_worker_async(wk_cfg, sd_rx.clone()));

    // Wait briefly for gateway UDS + iroh endpoint + worker ready
    tokio::time::sleep(Duration::from_millis(250)).await;

    let host_id = SecretKey::from_bytes(&p2p_secret).public();
    assert_eq!(host_id.to_string(), expected_ep_id);
    let host_addr = EndpointAddr::from_parts(
        host_id,
        [TransportAddr::Ip(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            p2p_port,
        )))],
    );

    let client = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("bind client endpoint");

    let conn = tokio::time::timeout(
        Duration::from_secs(5),
        client.connect(host_addr.clone(), P2P_ALPN),
    )
    .await
    .expect("connect timeout")
    .expect("connect p2p");

    // 1. Control plane on bidirectional QUIC stream #1
    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.expect("open control bi");
    let (ctrl_ch, mut ctrl_sec) =
        perform_v2_handshake(&mut ctrl_send, &mut ctrl_recv, dev_priv, host_pub).await;

    // Verify application-level FRAME_PING -> FRAME_PONG answered in gateway (<1ms)
    let ping = encode_frame(FRAME_PING, &ctrl_ch, &[]);
    write_framed(&mut ctrl_send, &ping)
        .await
        .expect("send ping");
    let pong_raw = tokio::time::timeout(Duration::from_secs(2), read_framed(&mut ctrl_recv))
        .await
        .expect("pong timeout")
        .expect("pong read")
        .expect("pong frame");
    let (pft, _, _) = decode_frame(&pong_raw).expect("decode pong");
    assert_eq!(pft, FRAME_PONG);

    // Send encrypted control hello requesting a data-plane bind token
    let hello_res = send_rpc(
        &mut ctrl_send,
        &mut ctrl_recv,
        &ctrl_ch,
        &mut ctrl_sec,
        json!({
            "t": "req",
            "id": 1,
            "m": "hello",
            "p": { "name": "iPhone Test", "want_data_plane": true }
        }),
    )
    .await;
    assert_eq!(hello_res["ok"], json!(true));
    assert_eq!(hello_res["d"]["paired"], json!(true));
    let bind_token = hello_res["d"]["data_bind"]
        .as_str()
        .expect("expected data_bind token")
        .to_string();
    assert!(!bind_token.is_empty());

    // Verify RemoteStatusTracker recorded transport == "p2p"
    let snap = tracker.snapshot_json("1.0.31-test", 0, false, false);
    assert_eq!(snap["p2p_online"], json!(true));
    assert_eq!(snap["p2p_endpoint_id"], json!(expected_ep_id));
    let online = snap["online"].as_array().unwrap();
    assert!(online.iter().any(|c| c["transport"] == json!("p2p")));

    // 2. Data plane multiplexed on bidirectional QUIC stream #2 over the SAME connection!
    let (mut data_send, mut data_recv) = conn.open_bi().await.expect("open data bi");
    let (data_ch, mut data_sec) =
        perform_v2_handshake(&mut data_send, &mut data_recv, dev_priv, host_pub).await;
    let data_res = send_rpc(
        &mut data_send,
        &mut data_recv,
        &data_ch,
        &mut data_sec,
        json!({
            "t": "req",
            "id": 2,
            "m": "hello",
            "p": { "plane": "data", "bind": bind_token, "name": "iPhone Test" }
        }),
    )
    .await;
    assert_eq!(data_res["ok"], json!(true));

    // 3. Unauthorized device key must be rejected during FRAME_HELLO
    let (mut rogue_send, mut rogue_recv) = conn.open_bi().await.expect("open rogue bi");
    rogue_send
        .write_all(P2P_STREAM_PREAMBLE)
        .await
        .expect("send rogue preamble");
    let open_raw = tokio::time::timeout(Duration::from_secs(5), read_framed(&mut rogue_recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (_, rogue_ch, _) = decode_frame(&open_raw).unwrap();
    let rogue_dh = Handshake::new(rogue_priv).unwrap();
    let mut rogue_payload = Vec::with_capacity(64);
    rogue_payload.extend_from_slice(&rogue_dh.static_public);
    rogue_payload.extend_from_slice(&rogue_dh.ephemeral_public);
    write_framed(
        &mut rogue_send,
        &encode_frame(FRAME_HELLO, &rogue_ch, &rogue_payload),
    )
    .await
    .unwrap();
    let rogue_reply = tokio::time::timeout(Duration::from_secs(3), read_framed(&mut rogue_recv))
        .await
        .expect("rogue reply timeout");
    assert!(
        matches!(rogue_reply, Ok(None) | Err(_)),
        "unauthorized device must be disconnected, got {rogue_reply:?}"
    );

    // 4. Pairing URL includes p= and pr= when p2p_enabled
    let state = corral_remote::config::RemoteState {
        host_name: "My Mac".to_string(),
        local_enabled: true,
        local_port: 8737,
        p2p_enabled: true,
        ..Default::default()
    };
    let pair_url = build_pairing_url_with_p2p(
        &state,
        "TESTCODE123",
        &host_pub,
        8737,
        &["192.0.2.5:8737".to_string()],
        Some(&expected_ep_id),
        Some("https://aps1-1.relay.n0.iroh.link/"),
    );
    assert!(pair_url.contains(&format!("&p={expected_ep_id}")));
    assert!(pair_url.contains("&pr=https%3A%2F%2Faps1-1.relay.n0.iroh.link%2F"));

    conn.close(0u32.into(), b"done");
    client.close().await;
    let _ = sd_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), gw_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), wk_task).await;
    let _ = std::fs::remove_dir_all(&tmp);
}
