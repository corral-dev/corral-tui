//! W5 comprehensive wire-protocol, E2EE crypto, push-sealing, and full RPC contract regressions.

use corral_remote::crypto::{
    generate_private_key_bytes, open_from_host, public_key_bytes, seal_for_device, Handshake,
};
use corral_remote::protocol::{
    decode_frame, encode_frame, pack, unpack, FRAME_DATA, FRAME_HELLO, FRAME_PING, FRAME_PONG,
    FRAME_PUSH,
};
use corral_remote::worker::dispatch_rpc;
use serde_json::{json, Value};

fn rpc(method: &str, params: Value) -> Value {
    dispatch_rpc(
        &json!({
            "t": "req",
            "id": 1,
            "m": method,
            "p": params,
        }),
        "1.0.18",
    )
}

#[test]
fn w5_01_e2ee_4dh_handshake_deflate_and_anti_replay_tamper_protection() {
    let host_priv = generate_private_key_bytes().unwrap();
    let host_pub = public_key_bytes(&host_priv);
    let dev_priv = generate_private_key_bytes().unwrap();
    let dev_pub = public_key_bytes(&dev_priv);

    let host_hs = Handshake::new(host_priv).unwrap();
    let dev_hs = Handshake::new(dev_priv).unwrap();

    let mut host_ch = host_hs.accept(&dev_pub, &dev_hs.ephemeral_public).unwrap();
    let mut dev_ch = dev_hs
        .complete(&host_pub, &host_hs.ephemeral_public)
        .unwrap();

    // Large JSON payload triggers raw DEFLATE (`CR` header) and round-trips through ChaCha20-Poly1305 + v2 framing.
    let big_body = "corral-wire-test-".repeat(200);
    let msg = json!({
        "t": "res",
        "id": 7,
        "ok": true,
        "d": { "text": big_body }
    });
    let packed = pack(&msg, true).unwrap();
    assert!(
        packed.starts_with(b"CR"),
        "payload >= 1KB must compress with CR header"
    );

    let ct = host_ch.encrypt(&packed).unwrap();
    let ch_id = [0x42u8; 16];
    let wire = encode_frame(FRAME_DATA, &ch_id, &ct);
    let (ftype, decoded_ch, payload) = decode_frame(&wire).unwrap();
    assert_eq!(ftype, FRAME_DATA);
    assert_eq!(decoded_ch, ch_id);

    // Tampered ciphertext must fail authentication without advancing recv counter.
    let mut tampered = payload.to_vec();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert!(dev_ch.decrypt(&tampered).is_err());

    // Authentic frame decrypts and unpacks identically.
    let pt = dev_ch.decrypt(payload).unwrap();
    assert_eq!(unpack(&pt).unwrap(), msg);

    // Replay of counter 0 must be rejected.
    assert!(dev_ch.decrypt(payload).is_err());

    // Control frame round-trips (HELLO / PING / PONG / PUSH).
    for ft in [FRAME_HELLO, FRAME_PING, FRAME_PONG, FRAME_PUSH] {
        let f = encode_frame(ft, &ch_id, b"ok");
        let (t2, c2, p2) = decode_frame(&f).unwrap();
        assert_eq!((t2, c2, p2), (ft, ch_id, b"ok".as_slice()));
    }
}

#[test]
fn w5_05_sealed_push_payload_roundtrip_and_wrong_device_rejection() {
    let host_priv = generate_private_key_bytes().unwrap();
    let host_pub = public_key_bytes(&host_priv);
    let dev_priv = generate_private_key_bytes().unwrap();
    let dev_pub = public_key_bytes(&dev_priv);
    let other_priv = generate_private_key_bytes().unwrap();

    let payload = serde_json::to_vec(&json!({
        "session_key": "antigravity:f938d3fc-5df3-4dd5-b02f-aab8a1439ce0",
        "title": "Done",
        "body": "All tests green",
        "completion_id": "cmp_123",
        "kind": "completed",
    }))
    .unwrap();

    let sealed = seal_for_device(&host_priv, &dev_pub, &payload).unwrap();
    // Zero-knowledge guarantee: plaintext session key must never appear in ciphertext.
    assert!(!sealed.windows(11).any(|w| w == b"antigravity"));

    // Intended device (iOS NSE) decrypts cleanly.
    let opened = open_from_host(&dev_priv, &host_pub, &sealed).unwrap();
    assert_eq!(opened, payload);

    // Wrong device key fails decryption.
    assert!(open_from_host(&other_priv, &host_pub, &sealed).is_err());
}

#[test]
fn w5_01_rpc_contracts_cover_kimi_hiding_screen_resize_refusal_and_unknown_methods() {
    // 1. Kimi dormant runtime is strictly refused on session.new and absent from hello/runtimes.list.
    let hello = rpc("hello", json!({ "name": "RegressionSuite" }));
    assert_eq!(hello["ok"], true);
    let rts = hello["d"]["runtimes"].as_array().unwrap();
    // `hello.runtimes` filters to host-installed active runtimes (0..=6) and never exposes dormant `kimi`.
    assert!(rts.len() <= 6);
    assert!(rts.iter().all(|r| {
        matches!(
            r["id"].as_str(),
            Some("claude" | "codex" | "opencode" | "cursor" | "pi" | "antigravity")
        )
    }));
    assert!(rts.iter().all(|r| r["id"] != "kimi"));

    let kimi_new = rpc("session.new", json!({ "runtime": "kimi", "cwd": "/tmp" }));
    assert_eq!(kimi_new["ok"], false);
    assert_eq!(kimi_new["e"]["code"], "usage_error");

    // 2. Mobile clients must NEVER be allowed to call `screen.resize`.
    let resize_resp = rpc(
        "screen.resize",
        json!({ "key": "codex:1", "cols": 80, "rows": 24 }),
    );
    assert_eq!(resize_resp["ok"], false);

    // 3. Unknown method returns structured `not_found` envelope (never panics).
    let unknown = rpc("definitely.nonexistent", json!({}));
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["e"]["code"], "not_found");

    // 4. Read-only / safe query endpoints return structured ok envelopes.
    for (method, params) in [
        ("runtimes.list", json!({})),
        ("projects.list", json!({})),
        ("sessions.list", json!({ "limit": 5 })),
        ("sessions.watch", json!({})),
        ("sessions.live", json!({})),
        ("layout.watch", json!({})),
        ("shell.list", json!({})),
        ("plugin.list", json!({})),
        ("plugin.doctor", json!({ "fix": false })),
        ("quotas.snapshot", json!({})),
        ("workflow.list", json!({})),
        ("search", json!({ "q": "corral", "limit": 3 })),
        ("search.fulltext", json!({ "q": "", "top": 2 })),
        ("screen.unwatch", json!({})),
        (
            "terminal.theme",
            json!({ "key": "codex:nonexistent", "background": "#111111", "foreground": "#eeeeee" }),
        ),
    ] {
        let resp = rpc(method, params);
        assert_eq!(
            resp["ok"],
            true,
            "RPC {method} must succeed: {}",
            serde_json::to_string_pretty(&resp).unwrap()
        );
    }
}
