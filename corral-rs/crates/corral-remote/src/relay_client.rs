//! Outbound WebSocket client connecting a Corral host directly to `Corral/relay` (Go).
//!
//! Authenticates with `X-Corral-Auth: v2.<rid>.<ts>.<nonce>.<sig>` (Ed25519)
//! and `Sec-WebSocket-Protocol: corral.v2`, multiplexes encrypted `SecureChannel`
//! client sessions over a single relay connection, pushes Server Push events,
//! and dispatches RPCs directly through `worker::dispatch_rpc_with_context`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, watch, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

use crate::config::{
    remote_dir, resolve_live_device_access, resolve_pinned_device_pq_pubkey, DeviceAccessState,
};
use crate::crypto::{
    public_key_bytes, routing_id_from_x25519, sign_host_assertion, sign_host_lane_attach,
    Handshake, SecureChannel,
};
use crate::pq_crypto::{
    decode_v3_device_finish, decode_v3_device_init, encode_v3_host_ack, encode_v3_host_hello,
    MlDsa65Identity, PqHostHandshake, V3_DEVICE_FINISH_LEN, V3_DEVICE_INIT_LEN, V3_HELLO_TAG,
};
use crate::protocol::{
    decode_frame, encode_frame, pack, unpack, ChannelId, FRAME_DATA, FRAME_DEVICE_CLOSE,
    FRAME_DEVICE_OPEN, FRAME_HELLO, FRAME_LANE_ATTACHED, FRAME_PING, FRAME_PONG, FRAME_PUSH,
    FRAME_PUSH_RECEIPT, FRAME_REGISTERED, SUBPROTOCOL,
};
use crate::push::SubscriptionHub;
use crate::status::RemoteStatusTracker;
use crate::worker::{
    extract_client_instance, find_superseded_channels, requests_deflate_compression, RpcContext,
};

/// Optional channel bridge for outbound `FRAME_PUSH` (`0x06`) and inbound `FRAME_PUSH_RECEIPT` (`0x09`).
#[derive(Clone, Debug)]
pub struct RelayPushBridge {
    pub outbound_rx: Arc<Mutex<mpsc::UnboundedReceiver<Vec<u8>>>>,
    pub receipt_tx: mpsc::UnboundedSender<Value>,
}

#[derive(Clone, Debug)]
pub struct RelayClientConfig {
    pub relay_ws_url: String,
    pub identity_private: [u8; 32],
    pub host_ed25519_seed: [u8; 32],
    /// Paired device X25519 static public keys authorized to connect over the relay.
    /// Fail-closed: any device public key not in this set is rejected during `FRAME_HELLO`.
    pub allowed_device_keys: HashSet<[u8; 32]>,
    pub host_mldsa65_seed: Option<[u8; 32]>,
    pub allowed_device_pq_keys: HashMap<[u8; 32], Vec<u8>>,
    pub version: String,
    pub compress_responses: bool,
    pub status_tracker: Option<RemoteStatusTracker>,
    pub push_bridge: Option<RelayPushBridge>,
}

struct RelayChannelState {
    secure: SecureChannel,
    compression_enabled: bool,
    device_pubkey: [u8; 32],
    was_paired: bool,
    instance_id: String,
    is_data_plane: bool,
    pinned_to_bulk: bool,
}

pub(crate) fn derive_attach_url(relay_ws_url: &str) -> String {
    let trimmed = relay_ws_url.trim_end_matches('/');
    if trimmed.ends_with("/v2/host") || trimmed.ends_with("/host") {
        format!("{trimmed}/attach")
    } else {
        format!("{trimmed}/v2/host/attach")
    }
}

fn build_attach_request(
    cfg: &RelayClientConfig,
    attach_url: &str,
    node_id: &str,
    generation: u64,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    let rid = routing_id_from_x25519(&public_key_bytes(&cfg.identity_private));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;
    let auth = sign_host_lane_attach(
        &cfg.host_ed25519_seed,
        &rid,
        node_id,
        generation,
        "bulk",
        ts,
        &nonce,
    )?;
    let mut req = attach_url.into_client_request()?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(SUBPROTOCOL),
    );
    req.headers_mut()
        .insert("X-Corral-Lane-Attach", HeaderValue::from_str(&auth)?);
    Ok(req)
}

async fn run_bulk_lane_once(
    cfg: RelayClientConfig,
    node_id: String,
    generation: u64,
    bulk_ready: Arc<AtomicBool>,
    mut bulk_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let attach_url = derive_attach_url(&cfg.relay_ws_url);
    let Ok(req) = build_attach_request(&cfg, &attach_url, &node_id, generation) else {
        return;
    };
    let Ok((ws_stream, _)) = tokio_tungstenite::connect_async(req).await else {
        return;
    };
    let (mut bulk_sink, mut bulk_source) = ws_stream.split();
    bulk_ready.store(true, Ordering::Release);
    let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
    ping_interval.tick().await;

    loop {
        tokio::select! {
            Some(frame) = bulk_rx.recv() => {
                if bulk_sink.send(Message::Binary(frame)).await.is_err() {
                    break;
                }
            }
            incoming = bulk_source.next() => {
                match incoming {
                    Some(Ok(Message::Binary(raw))) => {
                        if let Ok((ft, ch_id, _)) = decode_frame(&raw) {
                            match ft {
                                FRAME_LANE_ATTACHED => {
                                    bulk_ready.store(true, Ordering::Release);
                                }
                                FRAME_PING => {
                                    let pong = encode_frame(FRAME_PONG, &ch_id, &[]);
                                    if bulk_sink.send(Message::Binary(pong)).await.is_err() {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let pong = bulk_sink.send(Message::Pong(p)).await;
                        if pong.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            _ = ping_interval.tick() => {
                if bulk_sink.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    let _ = bulk_sink.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    }
    bulk_ready.store(false, Ordering::Release);
}

fn build_relay_request(
    cfg: &RelayClientConfig,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    let rid = routing_id_from_x25519(&public_key_bytes(&cfg.identity_private));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;
    let auth = sign_host_assertion(&cfg.host_ed25519_seed, &rid, ts, &nonce)?;

    let mut req = cfg.relay_ws_url.as_str().into_client_request()?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(SUBPROTOCOL),
    );
    req.headers_mut()
        .insert("X-Corral-Auth", HeaderValue::from_str(&auth)?);
    Ok(req)
}

/// Runs one relay connection session until EOF, error, or shutdown signal.
pub async fn run_relay_once(
    cfg: &RelayClientConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let req = build_relay_request(cfg)?;
    let (ws_stream, _) = tokio_tungstenite::connect_async(req).await?;
    let (mut sink, mut source) = ws_stream.split();

    let mut channels: HashMap<ChannelId, Option<RelayChannelState>> = HashMap::new();
    let mut pending_pq: HashMap<ChannelId, (PqHostHandshake, [u8; 32], DeviceAccessState)> =
        HashMap::new();
    let (rpc_tx, mut rpc_rx) = mpsc::unbounded_channel::<(ChannelId, Value, bool)>();
    let hub = SubscriptionHub::new();
    crate::plugin_rpc::global_plugin_rpc_manager().attach_hub(hub.clone());
    let watcher_task = hub.spawn_watcher_loop(shutdown_rx.clone());
    let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
    ping_interval.tick().await;

    let push_rx = cfg.push_bridge.as_ref().map(|b| b.outbound_rx.clone());
    let receipt_tx = cfg.push_bridge.as_ref().map(|b| b.receipt_tx.clone());
    let bulk_ready = Arc::new(AtomicBool::new(false));
    let mut bulk_tx: Option<mpsc::UnboundedSender<Vec<u8>>> = None;
    let mut bulk_stop_tx: Option<watch::Sender<bool>> = None;
    let mut bulk_task: Option<tokio::task::JoinHandle<()>> = None;

    let result: Result<()> = async {
        loop {
            tokio::select! {
                Some(push_body) = async {
                    match push_rx.as_ref() {
                        Some(rx) => rx.lock().await.recv().await,
                        None => std::future::pending::<Option<Vec<u8>>>().await,
                    }
                } => {
                    let frame = encode_frame(FRAME_PUSH, &[0u8; 16], &push_body);
                    sink.send(Message::Binary(frame)).await?;
                }
                Some((ch_id, mut resp, wants_deflate)) = rpc_rx.recv() => {
                    let Some(Some(state)) = channels.get_mut(&ch_id) else {
                        continue;
                    };
                    let negotiate = !state.compression_enabled && wants_deflate && cfg.compress_responses;
                    if negotiate {
                        if let Some(obj) = resp.as_object_mut() {
                            obj.insert("wire".to_string(), serde_json::json!({"version": 1, "compression": "deflate"}));
                        }
                    }
                    if let Ok(packed) = pack(&resp, state.compression_enabled) {
                        if let Ok(ct) = state.secure.encrypt(&packed) {
                            let frame = encode_frame(FRAME_DATA, &ch_id, &ct);
                            let use_bulk = state.pinned_to_bulk
                                || (state.is_data_plane && bulk_ready.load(Ordering::Acquire));
                            let mut sent_bulk = false;
                            if use_bulk {
                                if let Some(ref btx) = bulk_tx {
                                    if bulk_ready.load(Ordering::Acquire) && btx.send(frame.clone()).is_ok() {
                                        state.pinned_to_bulk = true;
                                        sent_bulk = true;
                                    } else if state.pinned_to_bulk {
                                        // Bulk lane dropped; close channel cleanly so client rebinds
                                        hub.remove_channel(&ch_id);
                                        if let Some(ref tracker) = cfg.status_tracker {
                                            tracker.mark_channel_disconnected(&ch_id);
                                        }
                                        channels.remove(&ch_id);
                                        let _ = sink
                                            .send(Message::Binary(encode_frame(
                                                FRAME_DEVICE_CLOSE,
                                                &ch_id,
                                                &[],
                                            )))
                                            .await;
                                        continue;
                                    }
                                }
                            }
                            if !sent_bulk {
                                sink.send(Message::Binary(frame)).await?;
                            }
                            if negotiate {
                                state.compression_enabled = true;
                            }
                        }
                    }
                }
                incoming = source.next() => {
                    match incoming {
                        Some(Ok(Message::Binary(raw))) => {
                            let Ok((frame_type, ch_id, payload)) = decode_frame(&raw) else {
                                continue;
                            };
                            match frame_type {
                                FRAME_REGISTERED => {
                                    eprintln!(
                                        "[corral-relay] registered with relay ({})",
                                        cfg.relay_ws_url
                                    );
                                    if let Some(ref tracker) = cfg.status_tracker {
                                        tracker.set_relay_online(true, "");
                                    }
                                    if let Ok(reg) = serde_json::from_slice::<Value>(payload) {
                                        let has_attach = reg
                                            .get("capabilities")
                                            .and_then(Value::as_array)
                                            .is_some_and(|arr| {
                                                arr.iter().any(|v| v.as_str() == Some("host_lane_attach"))
                                            });
                                        let gen = reg.get("generation").and_then(Value::as_u64).unwrap_or(0);
                                        let node = reg.get("node").and_then(Value::as_str).unwrap_or("");
                                        if has_attach && gen > 0 && !node.is_empty() && bulk_task.is_none() {
                                            let (btx, brx) = mpsc::unbounded_channel();
                                            let (bstop_tx, bstop_rx) = watch::channel(false);
                                            bulk_tx = Some(btx);
                                            bulk_stop_tx = Some(bstop_tx);
                                            bulk_task = Some(tokio::spawn(run_bulk_lane_once(
                                                cfg.clone(),
                                                node.to_string(),
                                                gen,
                                                bulk_ready.clone(),
                                                brx,
                                                bstop_rx,
                                            )));
                                        }
                                    }
                                }
                                FRAME_DEVICE_OPEN => {
                                    channels.insert(ch_id, None);
                                }
                                FRAME_DEVICE_CLOSE => {
                                    hub.remove_channel(&ch_id);
                                    if let Some(ref tracker) = cfg.status_tracker {
                                        tracker.mark_channel_disconnected(&ch_id);
                                    }
                                    channels.remove(&ch_id);
                                    pending_pq.remove(&ch_id);
                                }
                                FRAME_PING => {
                                    let pong = encode_frame(FRAME_PONG, &ch_id, &[]);
                                    sink.send(Message::Binary(pong)).await?;
                                }
                                FRAME_PONG => {}
                                FRAME_PUSH_RECEIPT => {
                                    if let Some(ref tx) = receipt_tx {
                                        if let Ok(val) = serde_json::from_slice::<Value>(payload) {
                                            let _ = tx.send(val);
                                        }
                                    }
                                }
                                FRAME_HELLO => {
                                    if payload.len() == V3_DEVICE_INIT_LEN && payload[0] == V3_HELLO_TAG {
                                        let Some(host_pq_seed) = cfg.host_mldsa65_seed else {
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        };
                                        let Ok((dev_static, device_nonce)) =
                                            decode_v3_device_init(payload)
                                        else {
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        };
                                        let access = resolve_live_device_access(
                                            &remote_dir(),
                                            &cfg.identity_private,
                                            &dev_static,
                                            &cfg.allowed_device_keys,
                                            true,
                                        );
                                        if access == DeviceAccessState::Rejected {
                                            eprintln!("[corral-relay] rejected unauthorized device key during v3 FRAME_HELLO");
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        }
                                        let initiated = MlDsa65Identity::from_seed(&host_pq_seed)
                                            .and_then(|id| {
                                                PqHostHandshake::initiate(&id, device_nonce)
                                            });
                                        if let Ok((pq_hs, host_xwing_pk, host_sig)) = initiated {
                                            if let Ok(hello_body) =
                                                encode_v3_host_hello(&host_xwing_pk, &host_sig)
                                            {
                                                pending_pq.insert(ch_id, (pq_hs, dev_static, access));
                                                let reply =
                                                    encode_frame(FRAME_HELLO, &ch_id, &hello_body);
                                                sink.send(Message::Binary(reply)).await?;
                                                continue;
                                            }
                                        }
                                        channels.remove(&ch_id);
                                        let _ = sink
                                            .send(Message::Binary(encode_frame(
                                                FRAME_DEVICE_CLOSE,
                                                &ch_id,
                                                &[],
                                            )))
                                            .await;
                                        continue;
                                    }
                                    if payload.len() == V3_DEVICE_FINISH_LEN && payload[0] == V3_HELLO_TAG {
                                        let (Some((pq_hs, dev_static, access)), Ok((dev_mldsa_pk, xwing_ct, dev_sig))) =
                                            (pending_pq.remove(&ch_id), decode_v3_device_finish(payload))
                                        else {
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        };
                                        // Fail-closed: v3 handshakes require a previously pinned ML-DSA-65 public key.
                                        let Some(pinned_pk) = resolve_pinned_device_pq_pubkey(
                                            &remote_dir(),
                                            &dev_static,
                                            &cfg.allowed_device_pq_keys,
                                        ) else {
                                            eprintln!("[corral-relay] rejected v3 FRAME_HELLO for device without pinned ML-DSA-65 public key");
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        };
                                        if pinned_pk.as_slice() != dev_mldsa_pk {
                                            eprintln!("[corral-relay] rejected mismatched device ML-DSA-65 public key");
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        }
                                        if let Ok(sec) = pq_hs.finalize(dev_mldsa_pk, xwing_ct, dev_sig) {
                                            channels.insert(
                                                ch_id,
                                                Some(RelayChannelState {
                                                    secure: sec,
                                                    compression_enabled: false,
                                                    device_pubkey: dev_static,
                                                    was_paired: matches!(access, DeviceAccessState::Paired { .. }),
                                                    instance_id: String::new(),
                                                    is_data_plane: false,
                                                    pinned_to_bulk: false,
                                                }),
                                            );
                                            let (ch_push_tx, mut ch_push_rx) =
                                                mpsc::unbounded_channel::<Value>();
                                            let forward_tx = rpc_tx.clone();
                                            tokio::spawn(async move {
                                                while let Some(evt) = ch_push_rx.recv().await {
                                                    if forward_tx.send((ch_id, evt, false)).is_err() {
                                                        break;
                                                    }
                                                }
                                            });
                                            hub.register_channel_with_direct(ch_id, ch_push_tx, rpc_tx.clone());
                                            if let Some(ref tracker) = cfg.status_tracker {
                                                tracker.mark_channel_connected(
                                                    &ch_id,
                                                    "relay",
                                                    Some(&dev_static),
                                                );
                                            }
                                            let ack = encode_v3_host_ack();
                                            let reply = encode_frame(FRAME_HELLO, &ch_id, &ack);
                                            sink.send(Message::Binary(reply)).await?;
                                        } else {
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                        }
                                        continue;
                                    }
                                    if payload.len() != 64 {
                                        channels.remove(&ch_id);
                                        let _ = sink
                                            .send(Message::Binary(encode_frame(
                                                FRAME_DEVICE_CLOSE,
                                                &ch_id,
                                                &[],
                                            )))
                                            .await;
                                        continue;
                                    }
                                    let mut dev_static = [0u8; 32];
                                    let mut dev_eph = [0u8; 32];
                                    dev_static.copy_from_slice(&payload[..32]);
                                    dev_eph.copy_from_slice(&payload[32..64]);
                                    let access = resolve_live_device_access(
                                        &remote_dir(),
                                        &cfg.identity_private,
                                        &dev_static,
                                        &cfg.allowed_device_keys,
                                        true,
                                    );
                                    if access == DeviceAccessState::Rejected {
                                        eprintln!("[corral-relay] rejected unauthorized device key during FRAME_HELLO");
                                        channels.remove(&ch_id);
                                        let _ = sink
                                            .send(Message::Binary(encode_frame(
                                                FRAME_DEVICE_CLOSE,
                                                &ch_id,
                                                &[],
                                            )))
                                            .await;
                                        continue;
                                    }
                                    let hs = Handshake::new(cfg.identity_private)?;
                                    if let Ok(sec) = hs.accept(&dev_static, &dev_eph) {
                                        channels.insert(
                                            ch_id,
                                            Some(RelayChannelState {
                                                secure: sec,
                                                compression_enabled: false,
                                                device_pubkey: dev_static,
                                                was_paired: matches!(access, DeviceAccessState::Paired { .. }),
                                                instance_id: String::new(),
                                                is_data_plane: false,
                                                pinned_to_bulk: false,
                                            }),
                                        );
                                        let (ch_push_tx, mut ch_push_rx) =
                                            mpsc::unbounded_channel::<Value>();
                                        let forward_tx = rpc_tx.clone();
                                        tokio::spawn(async move {
                                            while let Some(evt) = ch_push_rx.recv().await {
                                                if forward_tx.send((ch_id, evt, false)).is_err() {
                                                    break;
                                                }
                                            }
                                        });
                                        hub.register_channel_with_direct(ch_id, ch_push_tx, rpc_tx.clone());
                                        if let Some(ref tracker) = cfg.status_tracker {
                                            tracker.mark_channel_connected(
                                                &ch_id,
                                                "relay",
                                                Some(&dev_static),
                                            );
                                        }
                                        let reply = encode_frame(FRAME_HELLO, &ch_id, &hs.ephemeral_public);
                                        sink.send(Message::Binary(reply)).await?;
                                    } else {
                                        channels.remove(&ch_id);
                                        let _ = sink
                                            .send(Message::Binary(encode_frame(
                                                FRAME_DEVICE_CLOSE,
                                                &ch_id,
                                                &[],
                                            )))
                                            .await;
                                    }
                                }
                                FRAME_DATA => {
                                    let Some(Some(state)) = channels.get_mut(&ch_id) else {
                                        continue;
                                    };
                                    let dev_pk = state.device_pubkey;
                                    let (paired, readonly) = match resolve_live_device_access(
                                        &remote_dir(),
                                        &cfg.identity_private,
                                        &dev_pk,
                                        &cfg.allowed_device_keys,
                                        !state.was_paired,
                                    ) {
                                        DeviceAccessState::Paired { readonly } => {
                                            state.was_paired = true;
                                            (true, readonly)
                                        }
                                        DeviceAccessState::PairingAllowed => (false, false),
                                        DeviceAccessState::Rejected => {
                                            eprintln!("[corral-relay] revoking unpaired device channel");
                                            hub.remove_channel(&ch_id);
                                            if let Some(ref tracker) = cfg.status_tracker {
                                                tracker.mark_channel_disconnected(&ch_id);
                                            }
                                            channels.remove(&ch_id);
                                            let _ = sink
                                                .send(Message::Binary(encode_frame(
                                                    FRAME_DEVICE_CLOSE,
                                                    &ch_id,
                                                    &[],
                                                )))
                                                .await;
                                            continue;
                                        }
                                    };
                                    let Ok(plain) = state.secure.decrypt(payload) else {
                                        hub.remove_channel(&ch_id);
                                        if let Some(ref tracker) = cfg.status_tracker {
                                            tracker.mark_channel_disconnected(&ch_id);
                                        }
                                        channels.remove(&ch_id);
                                        continue;
                                    };
                                    match unpack(&plain) {
                                        Ok(req_msg) => {
                                        let ci = extract_client_instance(&req_msg);
                                        if let Some(tok) = crate::worker::extract_data_plane_bind(&req_msg) {
                                            if let Some(ctrl_opt) = crate::rpc::consume_data_bind_token_with_control(tok, dev_pk) {
                                                if let Some(Some(st_mut)) = channels.get_mut(&ch_id) {
                                                    st_mut.is_data_plane = true;
                                                }
                                                if let Some(ctrl_ch) = ctrl_opt {
                                                    hub.bind_data_plane(&ch_id, ctrl_ch);
                                                }
                                            } else {
                                                eprintln!("[corral-relay] rejected invalid data-plane bind token");
                                                hub.remove_channel(&ch_id);
                                                if let Some(ref tracker) = cfg.status_tracker {
                                                    tracker.mark_channel_disconnected(&ch_id);
                                                }
                                                channels.remove(&ch_id);
                                                let _ = sink
                                                    .send(Message::Binary(encode_frame(
                                                        FRAME_DEVICE_CLOSE,
                                                        &ch_id,
                                                        &[],
                                                    )))
                                                    .await;
                                                continue;
                                            }
                                        }
                                        if let Some(Some(st_mut)) = channels.get_mut(&ch_id) {
                                            if st_mut.instance_id.is_empty() && !ci.is_empty() {
                                                st_mut.instance_id = ci;
                                            }
                                        }
                                        let is_data_plane = channels
                                            .get(&ch_id)
                                            .and_then(|o| o.as_ref())
                                            .is_some_and(|s| s.is_data_plane);
                                        if paired && !is_data_plane {
                                            let cur_ci = channels
                                                .get(&ch_id)
                                                .and_then(|o| o.as_ref())
                                                .map(|s| s.instance_id.as_str())
                                                .unwrap_or("");
                                            let snapshot: Vec<(ChannelId, Option<[u8; 32]>, &str, bool)> = channels
                                                .iter()
                                                .filter_map(|(id, o)| {
                                                    let s = o.as_ref()?;
                                                    s.was_paired.then_some((*id, Some(s.device_pubkey), s.instance_id.as_str(), s.is_data_plane))
                                                })
                                                .collect();
                                            let stale = find_superseded_channels(&snapshot, ch_id, dev_pk, cur_ci);
                                            for old_ch in stale {
                                                hub.remove_channel(&old_ch);
                                                if let Some(ref tracker) = cfg.status_tracker {
                                                    tracker.mark_channel_disconnected(&old_ch);
                                                }
                                                channels.remove(&old_ch);
                                                let _ = sink
                                                    .send(Message::Binary(encode_frame(
                                                        FRAME_DEVICE_CLOSE,
                                                        &old_ch,
                                                        &[],
                                                    )))
                                                    .await;
                                            }
                                        }
                                        let wants_deflate = requests_deflate_compression(&req_msg);
                                        let ver = cfg.version.clone();
                                        let tx = rpc_tx.clone();
                                        let ctx = RpcContext {
                                            channel_id: ch_id,
                                            hub: hub.clone(),
                                            status_tracker: cfg.status_tracker.clone(),
                                            device_pubkey: Some(dev_pk),
                                            paired,
                                            readonly,
                                        };
                                        tokio::task::spawn_blocking(move || {
                                            if let Some(resp) =
                                                crate::rpc::dispatch_rpc_with_context_and_delivery(
                                                    &req_msg,
                                                    &ver,
                                                    Some(&ctx),
                                                    wants_deflate,
                                                )
                                            {
                                                let _ = tx.send((ch_id, resp, wants_deflate));
                                            }
                                        });
                                        }
                                        Err(e) => {
                                            eprintln!("[corral-relay] failed to unpack FRAME_DATA: {e}");
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            sink.send(Message::Pong(p)).await?;
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
                _ = ping_interval.tick() => {
                    sink.send(Message::Ping(Vec::new())).await?;
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    if let Some(st) = bulk_stop_tx {
        let _ = st.send(true);
    }
    if let Some(bt) = bulk_task {
        bt.abort();
    }
    watcher_task.abort();
    for ch in channels.keys() {
        hub.remove_channel(ch);
        if let Some(ref tracker) = cfg.status_tracker {
            tracker.mark_channel_disconnected(ch);
        }
    }
    result
}

/// Supervises the outbound relay connection with exponential backoff until shutdown.
pub async fn run_relay_loop(cfg: RelayClientConfig, mut shutdown_rx: watch::Receiver<bool>) {
    let mut backoff = Duration::from_millis(500);
    let max_backoff = Duration::from_secs(30);
    while !*shutdown_rx.borrow() {
        let started = std::time::Instant::now();
        match run_relay_once(&cfg, shutdown_rx.clone()).await {
            Ok(()) => {
                if let Some(ref tracker) = cfg.status_tracker {
                    tracker.set_relay_online(false, "disconnected");
                }
                if !*shutdown_rx.borrow() {
                    eprintln!("[corral-relay] connection closed cleanly, reconnecting");
                }
            }
            Err(err) => {
                let err_str = format!("{err:#}");
                if let Some(ref tracker) = cfg.status_tracker {
                    tracker.set_relay_online(false, &err_str);
                }
                eprintln!("[corral-relay] connection error: {err_str}");
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }
        if started.elapsed() > Duration::from_secs(30) {
            backoff = Duration::from_millis(500);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
        backoff = (backoff * 2).min(max_backoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{generate_host_key_bytes, generate_private_key_bytes};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    #[tokio::test]
    async fn relay_client_registers_authenticates_and_serves_encrypted_rpc() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let host_priv = generate_private_key_bytes().unwrap();
        let host_pub = public_key_bytes(&host_priv);
        let host_ed = generate_host_key_bytes().unwrap();
        let expected_rid = routing_id_from_x25519(&host_pub);
        let dev_priv = generate_private_key_bytes().unwrap();

        let dev_pub = public_key_bytes(&dev_priv);
        let tracker = RemoteStatusTracker::new();
        let (sd_tx, sd_rx) = watch::channel(false);
        let cfg = RelayClientConfig {
            relay_ws_url: format!("ws://127.0.0.1:{port}/host"),
            identity_private: host_priv,
            host_ed25519_seed: host_ed,
            allowed_device_keys: HashSet::from([dev_pub]),
            host_mldsa65_seed: None,
            allowed_device_pq_keys: HashMap::new(),
            version: "0.1.0-relay".into(),
            compress_responses: true,
            status_tracker: Some(tracker.clone()),
            push_bridge: None,
        };
        let client_task = tokio::spawn(run_relay_once_owned(cfg, sd_rx));

        let (stream, _) = listener.accept().await.unwrap();
        let mut saw_auth = String::new();
        let ws = tokio_tungstenite::accept_hdr_async(
            stream,
            |req: &Request, mut resp: Response| -> std::result::Result<Response, ErrorResponse> {
                if let Some(v) = req.headers().get("x-corral-auth") {
                    saw_auth = v.to_str().unwrap_or("").to_string();
                }
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static(SUBPROTOCOL),
                );
                Ok(resp)
            },
        )
        .await
        .unwrap();

        assert!(saw_auth.starts_with(&format!("v2.{expected_rid}.")));
        let (mut sink, mut source) = ws.split();

        let ch_id = [9u8; 16];
        sink.send(Message::Binary(encode_frame(
            FRAME_REGISTERED,
            &[0u8; 16],
            &[],
        )))
        .await
        .unwrap();
        sink.send(Message::Binary(encode_frame(
            FRAME_DEVICE_OPEN,
            &ch_id,
            &[],
        )))
        .await
        .unwrap();

        // Device performs X25519 4-DH handshake through the mock relay
        let dev_hs = Handshake::new(dev_priv).unwrap();
        let mut hello = Vec::with_capacity(64);
        hello.extend_from_slice(&dev_hs.static_public);
        hello.extend_from_slice(&dev_hs.ephemeral_public);
        sink.send(Message::Binary(encode_frame(FRAME_HELLO, &ch_id, &hello)))
            .await
            .unwrap();

        let Message::Binary(hreply) = source.next().await.unwrap().unwrap() else {
            panic!("expected FRAME_HELLO reply");
        };
        let (hft, _, heph) = decode_frame(&hreply).unwrap();
        assert_eq!(hft, FRAME_HELLO);
        let mut host_eph = [0u8; 32];
        host_eph.copy_from_slice(heph);
        let mut dev_sec = dev_hs.complete(&host_pub, &host_eph).unwrap();

        // Send encrypted hello RPC over mock relay
        let req = pack(&json!({"t": "req", "id": 101, "m": "hello"}), false).unwrap();
        let ct = dev_sec.encrypt(&req).unwrap();
        sink.send(Message::Binary(encode_frame(FRAME_DATA, &ch_id, &ct)))
            .await
            .unwrap();

        let Message::Binary(rframe) = source.next().await.unwrap().unwrap() else {
            panic!("expected FRAME_DATA response");
        };
        let (rft, _, rct) = decode_frame(&rframe).unwrap();
        assert_eq!(rft, FRAME_DATA);
        let plain = dev_sec.decrypt(rct).unwrap();
        let resp = unpack(&plain).unwrap();
        assert_eq!(resp["id"], 101);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["d"]["implementation"], "rust");
        assert_eq!(tracker.online_count(), 1);

        let _ = sd_tx.send(true);
        let _ = client_task.await;
    }

    #[tokio::test]
    async fn relay_client_sends_encrypted_frame_push_and_receives_receipt() {
        use crate::crypto::{open_from_host, seal_for_device};
        use base64::engine::general_purpose::STANDARD as BASE64_STD;
        use base64::Engine;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let host_priv = generate_private_key_bytes().unwrap();
        let host_pub = public_key_bytes(&host_priv);
        let host_ed = generate_host_key_bytes().unwrap();
        let dev_priv = generate_private_key_bytes().unwrap();
        let dev_pub = public_key_bytes(&dev_priv);

        let (push_tx, push_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (receipt_tx, mut receipt_rx) = mpsc::unbounded_channel::<Value>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let cfg = RelayClientConfig {
            relay_ws_url: format!("ws://127.0.0.1:{port}/host"),
            identity_private: host_priv,
            host_ed25519_seed: host_ed,
            allowed_device_keys: HashSet::from([dev_pub]),
            host_mldsa65_seed: None,
            allowed_device_pq_keys: HashMap::new(),
            version: "0.1.0-push".into(),
            compress_responses: true,
            status_tracker: None,
            push_bridge: Some(RelayPushBridge {
                outbound_rx: Arc::new(Mutex::new(push_rx)),
                receipt_tx,
            }),
        };
        let client_task = tokio::spawn(run_relay_once_owned(cfg, sd_rx));

        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_hdr_async(
            stream,
            |_req: &Request, mut resp: Response| -> std::result::Result<Response, ErrorResponse> {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static(SUBPROTOCOL),
                );
                Ok(resp)
            },
        )
        .await
        .unwrap();
        let (mut sink, mut source) = ws.split();

        // Seal a notification payload with host private key -> device public key
        let plain_msg = br#"{"key":"codex:s1","kind":"completed","body":"Done"}"#;
        let sealed = seal_for_device(&host_priv, &dev_pub, plain_msg).unwrap();
        let wire_body = serde_json::to_vec(&json!({
            "token": "apns-token-1",
            "env": "production",
            "payload": BASE64_STD.encode(&sealed),
            "id": "push-test-01",
        }))
        .unwrap();
        push_tx.send(wire_body).unwrap();

        // Mock relay receives FRAME_PUSH (0x06)
        let Message::Binary(pframe) = source.next().await.unwrap().unwrap() else {
            panic!("expected FRAME_PUSH");
        };
        let (ft, ch_id, payload) = decode_frame(&pframe).unwrap();
        assert_eq!(ft, FRAME_PUSH);
        assert_eq!(ch_id, [0u8; 16]);
        let parsed: Value = serde_json::from_slice(payload).unwrap();
        assert_eq!(parsed["id"], "push-test-01");
        assert_eq!(parsed["token"], "apns-token-1");

        // Device decrypts sealed push payload
        let sealed_bytes = BASE64_STD
            .decode(parsed["payload"].as_str().unwrap())
            .unwrap();
        let decrypted = open_from_host(&dev_priv, &host_pub, &sealed_bytes).unwrap();
        assert_eq!(decrypted, plain_msg);

        // Mock relay sends FRAME_PUSH_RECEIPT (0x09)
        let receipt_body = serde_json::to_vec(&json!({
            "id": "push-test-01",
            "ok": true,
            "code": "ok",
            "status": 200,
            "reason": "",
            "apns_id": "apns-xyz"
        }))
        .unwrap();
        sink.send(Message::Binary(encode_frame(
            FRAME_PUSH_RECEIPT,
            &[0u8; 16],
            &receipt_body,
        )))
        .await
        .unwrap();

        let got = tokio::time::timeout(Duration::from_secs(3), receipt_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got["id"], "push-test-01");
        assert_eq!(got["ok"], true);
        assert_eq!(got["apns_id"], "apns-xyz");

        let _ = sd_tx.send(true);
        let _ = client_task.await;
    }

    #[tokio::test]
    async fn relay_client_attaches_bulk_lane_on_host_lane_attach_capability() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let host_priv = generate_private_key_bytes().unwrap();
        let host_ed = generate_host_key_bytes().unwrap();
        let dev_priv = generate_private_key_bytes().unwrap();
        let dev_pub = public_key_bytes(&dev_priv);

        let (sd_tx, sd_rx) = watch::channel(false);
        let cfg = RelayClientConfig {
            relay_ws_url: format!("ws://127.0.0.1:{port}/v2/host"),
            identity_private: host_priv,
            host_ed25519_seed: host_ed,
            allowed_device_keys: HashSet::from([dev_pub]),
            host_mldsa65_seed: None,
            allowed_device_pq_keys: HashMap::new(),
            version: "1.0.18".into(),
            compress_responses: true,
            status_tracker: None,
            push_bridge: None,
        };
        let client_task = tokio::spawn(run_relay_once_owned(cfg, sd_rx));

        let (stream1, _) = listener.accept().await.unwrap();
        let ws1 = tokio_tungstenite::accept_hdr_async(
            stream1,
            |_req: &Request, mut resp: Response| -> std::result::Result<Response, ErrorResponse> {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static(SUBPROTOCOL),
                );
                Ok(resp)
            },
        )
        .await
        .unwrap();
        let (mut sink1, _source1) = ws1.split();
        let reg_payload = serde_json::to_vec(&serde_json::json!({
            "generation": 42,
            "node": "node-test-1",
            "capabilities": ["host_lane_attach"]
        }))
        .unwrap();
        sink1
            .send(Message::Binary(encode_frame(
                FRAME_REGISTERED,
                &[0u8; 16],
                &reg_payload,
            )))
            .await
            .unwrap();

        let (stream2, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut attach_path = String::new();
        let mut attach_hdr = String::new();
        let ws2 = tokio_tungstenite::accept_hdr_async(
            stream2,
            |req: &Request, mut resp: Response| -> std::result::Result<Response, ErrorResponse> {
                attach_path = req.uri().path().to_string();
                attach_hdr = req
                    .headers()
                    .get("x-corral-lane-attach")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static(SUBPROTOCOL),
                );
                Ok(resp)
            },
        )
        .await
        .unwrap();
        assert_eq!(attach_path, "/v2/host/attach");
        assert!(attach_hdr.starts_with("v2attach."));
        let (mut sink2, _source2) = ws2.split();
        sink2
            .send(Message::Binary(encode_frame(
                FRAME_LANE_ATTACHED,
                &[0u8; 16],
                br#"{"lane":"bulk","generation":42}"#,
            )))
            .await
            .unwrap();

        let _ = sd_tx.send(true);
        let _ = client_task.await;
    }

    async fn run_relay_once_owned(
        cfg: RelayClientConfig,
        sd_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        run_relay_once(&cfg, sd_rx).await
    }
}
