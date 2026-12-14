//! Pure-Rust UDS bridge worker for `corral-remote`.
//!
//! Connects to `corral-rs gateway`'s Unix Domain Socket (`remote-bridge.sock`),
//! announces `OP_READY`, maintains `OP_PING`/`OP_PONG` heartbeats, performs
//! X25519 4-DH `FRAME_HELLO` handshakes (when `host_static_private` is set),
//! decrypts/encrypts ChaCha20-Poly1305 `FRAME_DATA` payloads with `CR` raw
//! DEFLATE negotiation, pushes Server Push events (`sessions`, `session:<key>`,
//! `layout`, `term:<key>`, `plugins`, `capabilities`, plugin channels), and
//! delegates RPC routing to `crate::rpc`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};

use crate::config::{
    remote_dir, resolve_live_device_access, resolve_pinned_device_pq_pubkey, DeviceAccessState,
};
use crate::crypto::{Handshake, SecureChannel};
use crate::pq_crypto::{
    decode_v3_device_finish, decode_v3_device_init, encode_v3_host_ack, encode_v3_host_hello,
    MlDsa65Identity, PqHostHandshake, V3_DEVICE_FINISH_LEN, V3_DEVICE_INIT_LEN, V3_HELLO_TAG,
};
use crate::protocol::{
    decode_frame, encode_frame, err_response, ok_response, pack, unpack, ChannelId, CHANNEL_ID_LEN,
    FRAME_DATA, FRAME_HELLO, MAX_UDS_BODY_BYTES, OP_CLOSE, OP_FRAME, OP_OPEN, OP_PING, OP_PONG,
    OP_READY,
};
use crate::push::SubscriptionHub;
use crate::status::RemoteStatusTracker;

pub use crate::rpc::{
    build_messages_page, build_sessions_list_payload, dispatch_rpc, dispatch_rpc_with_context,
    dispatch_rpc_with_context_and_delivery, find_hosted_pane_for_key, layout_wire_payload,
    resolve_session_generation,
};

#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub bridge_socket: PathBuf,
    pub heartbeat_interval: Duration,
    pub version: String,
    /// When `Some`, every channel must complete an X25519 4-DH `FRAME_HELLO`
    /// handshake and exchange ChaCha20-Poly1305 encrypted `FRAME_DATA` frames.
    /// When `None`, runs in loopback plaintext mode (useful for local tooling/tests).
    pub host_static_private: Option<[u8; 32]>,
    /// Paired device X25519 static public keys authorized to establish encrypted
    /// channels. Fail-closed: when `host_static_private` is `Some`, any device
    /// public key not in this set is rejected during `FRAME_HELLO`.
    pub allowed_device_keys: HashSet<[u8; 32]>,
    /// Optional 32-byte FIPS 204 ML-DSA-65 seed enabling `corral/remote/v3`
    /// X-Wing + ML-DSA-65 post-quantum `FRAME_HELLO` handshakes.
    pub host_mldsa65_seed: Option<[u8; 32]>,
    /// Optional static pinned device ML-DSA-65 public keys (1952 B) keyed by
    /// the device's 32-byte routing/access key.
    pub allowed_device_pq_keys: HashMap<[u8; 32], Vec<u8>>,
    pub compress_responses: bool,
    pub status_tracker: Option<RemoteStatusTracker>,
}

impl WorkerConfig {
    pub fn plaintext(
        bridge_socket: PathBuf,
        heartbeat_interval: Duration,
        version: String,
    ) -> Self {
        Self {
            bridge_socket,
            heartbeat_interval,
            version,
            host_static_private: None,
            allowed_device_keys: HashSet::new(),
            host_mldsa65_seed: None,
            allowed_device_pq_keys: HashMap::new(),
            compress_responses: false,
            status_tracker: None,
        }
    }
}

/// Optional per-channel execution context passed when dispatching RPCs from a live
/// transport (`worker.rs` or `relay_client.rs`).
#[derive(Clone)]
pub struct RpcContext {
    pub channel_id: ChannelId,
    pub hub: SubscriptionHub,
    pub status_tracker: Option<RemoteStatusTracker>,
    pub device_pubkey: Option<[u8; 32]>,
    pub paired: bool,
    pub readonly: bool,
}

struct PendingPqHandshake {
    handshake: PqHostHandshake,
    device_pubkey: [u8; 32],
    access: DeviceAccessState,
}

struct ChannelSession {
    secure: Option<SecureChannel>,
    pending_pq: Option<PendingPqHandshake>,
    compression_enabled: bool,
    device_pubkey: Option<[u8; 32]>,
    was_paired: bool,
    instance_id: String,
    is_data_plane: bool,
    transport: &'static str,
}

const MAX_CLIENT_INSTANCE_LEN: usize = 64;

pub(crate) fn extract_client_instance(msg: &Value) -> String {
    msg.get("ci")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_CLIENT_INSTANCE_LEN)
        .map(str::to_string)
        .unwrap_or_default()
}

/// Extracts the data-plane bind token from a `hello` request with `p.plane == "data"`.
/// Apple clients send `p.bind`; also accepts `p.data_bind` as a compatibility fallback.
pub(crate) fn extract_data_plane_bind(req: &Value) -> Option<&str> {
    if req.get("m").and_then(Value::as_str) != Some("hello") {
        return None;
    }
    if req.pointer("/p/plane").and_then(Value::as_str) != Some("data") {
        return None;
    }
    let tok = req
        .pointer("/p/bind")
        .and_then(Value::as_str)
        .or_else(|| req.pointer("/p/data_bind").and_then(Value::as_str))
        .unwrap_or("");
    Some(tok)
}

pub(crate) fn find_superseded_channels(
    channels: &[(ChannelId, Option<[u8; 32]>, &str, bool)],
    new_ch: ChannelId,
    new_pk: [u8; 32],
    new_ci: &str,
) -> Vec<ChannelId> {
    channels
        .iter()
        .filter(|(ch, pk, ci, is_data)| {
            !*is_data
                && *ch != new_ch
                && *pk == Some(new_pk)
                && (new_ci.is_empty() || ci.is_empty() || *ci == new_ci)
        })
        .map(|(ch, _, _, _)| *ch)
        .collect()
}

/// Checks whether an incoming RPC message requests deflate wire compression
/// (matching `service.py::_requests_compression`).
pub fn requests_deflate_compression(msg: &Value) -> bool {
    msg.get("caps")
        .and_then(|c| c.get("compression"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("deflate")))
}

async fn write_uds_msg<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    op: u8,
    channel_id: &ChannelId,
    payload: &[u8],
) -> std::io::Result<()> {
    let body_len = 1 + CHANNEL_ID_LEN + payload.len();
    let mut frame = Vec::with_capacity(4 + body_len);
    frame.extend_from_slice(&(body_len as u32).to_be_bytes());
    frame.push(op);
    frame.extend_from_slice(channel_id);
    if !payload.is_empty() {
        frame.extend_from_slice(payload);
    }
    writer.write_all(&frame).await?;
    writer.flush().await
}

async fn read_uds_msg<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(u8, ChannelId, Vec<u8>)>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let body_len = u32::from_be_bytes(len_buf) as usize;
    if !(1 + CHANNEL_ID_LEN..=MAX_UDS_BODY_BYTES).contains(&body_len) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid UDS message length",
        ));
    }
    let mut body = vec![0u8; body_len];
    reader.read_exact(&mut body).await?;
    let op = body[0];
    let mut channel_id = [0u8; CHANNEL_ID_LEN];
    channel_id.copy_from_slice(&body[1..1 + CHANNEL_ID_LEN]);
    Ok(Some((op, channel_id, body[1 + CHANNEL_ID_LEN..].to_vec())))
}

pub async fn run_worker_async(
    cfg: WorkerConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let stream = connect_with_retry(&cfg.bridge_socket, &mut shutdown_rx).await?;
    let (mut reader, mut writer) = stream.into_split();

    write_uds_msg(&mut writer, OP_READY, &[0u8; CHANNEL_ID_LEN], &[]).await?;

    let mut channels: HashMap<ChannelId, ChannelSession> = HashMap::new();
    let (rpc_tx, mut rpc_rx) = mpsc::unbounded_channel::<(ChannelId, Value, bool)>();
    let hub = SubscriptionHub::new();
    crate::plugin_rpc::global_plugin_rpc_manager().attach_hub(hub.clone());
    let watcher_task = hub.spawn_watcher_loop(shutdown_rx.clone());
    crate::model_switch::warm_model_catalogs();
    let mut hb = tokio::time::interval(cfg.heartbeat_interval);
    hb.tick().await;

    // Dedicated sequential reader task so `read_uds_msg` (`read_exact`) is NEVER
    // cancelled mid-frame by `tokio::select!` when `rpc_rx` or `hb` fires.
    let (uds_tx, mut uds_rx) =
        mpsc::channel::<std::io::Result<Option<(u8, ChannelId, Vec<u8>)>>>(256);
    let reader_task = tokio::spawn(async move {
        loop {
            match read_uds_msg(&mut reader).await {
                Ok(Some(msg)) => {
                    if uds_tx.send(Ok(Some(msg))).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = uds_tx.send(Ok(None)).await;
                    break;
                }
                Err(e) => {
                    let _ = uds_tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    let mut run_result: std::io::Result<()> = Ok(());
    loop {
        tokio::select! {
            Some((ch, mut resp, wants_deflate)) = rpc_rx.recv() => {
                let Some(sess) = channels.get_mut(&ch) else {
                    continue;
                };
                // Negotiate wire compression on the first uncompressed response (matching Python service.py)
                let negotiate = !sess.compression_enabled && wants_deflate && cfg.compress_responses;
                if negotiate {
                    if let Some(obj) = resp.as_object_mut() {
                        obj.insert("wire".to_string(), json!({"version": 1, "compression": "deflate"}));
                    }
                }
                let compress_this_frame = sess.compression_enabled;
                if let Ok(packed) = pack(&resp, compress_this_frame) {
                    let wire_payload = if let Some(ref mut sec) = sess.secure {
                        match sec.encrypt(&packed) {
                            Ok(ct) => ct,
                            Err(_) => {
                                let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                hub.remove_channel(&ch);
                                if let Some(ref tracker) = cfg.status_tracker {
                                    tracker.mark_channel_disconnected(&ch);
                                }
                                channels.remove(&ch);
                                continue;
                            }
                        }
                    } else {
                        packed
                    };
                    let frame = encode_frame(FRAME_DATA, &ch, &wire_payload);
                    if let Err(e) = write_uds_msg(&mut writer, OP_FRAME, &ch, &frame).await {
                        run_result = Err(e);
                        break;
                    }
                    if negotiate {
                        sess.compression_enabled = true;
                    }
                }
            }
            incoming = uds_rx.recv() => {
                let incoming_msg = match incoming {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        run_result = Err(e);
                        break;
                    }
                    None => break,
                };
                match incoming_msg {
                    Some((OP_OPEN, ch, peer_meta)) => {
                        let transport = if peer_meta.starts_with(b"p2p:") {
                            "p2p"
                        } else {
                            "local"
                        };
                        channels.insert(
                            ch,
                            ChannelSession {
                                secure: None,
                                pending_pq: None,
                                compression_enabled: false,
                                device_pubkey: None,
                                was_paired: false,
                                instance_id: String::new(),
                                is_data_plane: false,
                                transport,
                            },
                        );
                        let (ch_push_tx, mut ch_push_rx) = mpsc::unbounded_channel::<Value>();
                        let forward_tx = rpc_tx.clone();
                        tokio::spawn(async move {
                            while let Some(evt) = ch_push_rx.recv().await {
                                if forward_tx.send((ch, evt, false)).is_err() {
                                    break;
                                }
                            }
                        });
                        hub.register_channel_with_direct(ch, ch_push_tx, rpc_tx.clone());
                        if cfg.host_static_private.is_none() {
                            if let Some(ref tracker) = cfg.status_tracker {
                                tracker.mark_channel_connected(&ch, transport, None);
                            }
                        }
                    }
                    Some((OP_CLOSE, ch, _)) => {
                        hub.remove_channel(&ch);
                        if let Some(ref tracker) = cfg.status_tracker {
                            tracker.mark_channel_disconnected(&ch);
                        }
                        channels.remove(&ch);
                    }
                    Some((OP_PONG, _, _)) => {}
                    Some((OP_PING, _, _)) => {
                        write_uds_msg(&mut writer, OP_PONG, &[0u8; CHANNEL_ID_LEN], &[]).await?;
                    }
                    Some((OP_FRAME, ch, raw)) => {
                        let Ok((frame_type, _, payload)) = decode_frame(&raw) else {
                            continue;
                        };
                        match frame_type {
                            FRAME_HELLO => {
                                let Some(host_priv) = cfg.host_static_private else {
                                    continue;
                                };
                                // v3 Post-Quantum Msg 1: [0x03 || dev_static(32) || device_nonce(32)]
                                if payload.len() == V3_DEVICE_INIT_LEN && payload[0] == V3_HELLO_TAG {
                                    let Some(host_pq_seed) = cfg.host_mldsa65_seed else {
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    };
                                    let Ok((dev_static, device_nonce)) = decode_v3_device_init(payload) else {
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    };
                                    let access = resolve_live_device_access(
                                        &remote_dir(),
                                        &host_priv,
                                        &dev_static,
                                        &cfg.allowed_device_keys,
                                        true,
                                    );
                                    if access == DeviceAccessState::Rejected {
                                        eprintln!("[corral-worker] rejected unauthorized device key during v3 FRAME_HELLO");
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    }
                                    let initiated = MlDsa65Identity::from_seed(&host_pq_seed)
                                        .and_then(|id| PqHostHandshake::initiate(&id, device_nonce));
                                    match initiated {
                                        Ok((pq_hs, host_xwing_pk, host_sig)) => {
                                            if let Ok(hello_body) = encode_v3_host_hello(&host_xwing_pk, &host_sig) {
                                                if let Some(sess) = channels.get_mut(&ch) {
                                                    sess.pending_pq = Some(PendingPqHandshake {
                                                        handshake: pq_hs,
                                                        device_pubkey: dev_static,
                                                        access,
                                                    });
                                                }
                                                let reply = encode_frame(FRAME_HELLO, &ch, &hello_body);
                                                write_uds_msg(&mut writer, OP_FRAME, &ch, &reply).await?;
                                            } else {
                                                let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                                hub.remove_channel(&ch);
                                                channels.remove(&ch);
                                            }
                                        }
                                        Err(_) => {
                                            let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                            hub.remove_channel(&ch);
                                            channels.remove(&ch);
                                        }
                                    }
                                    continue;
                                }
                                // v3 Post-Quantum Msg 3: [0x03 || dev_mldsa65_pk(1952) || xwing_ct(1120) || dev_sig(3309)]
                                if payload.len() == V3_DEVICE_FINISH_LEN && payload[0] == V3_HELLO_TAG {
                                    let pending = channels.get_mut(&ch).and_then(|s| s.pending_pq.take());
                                    let (Some(pending), Ok((dev_mldsa_pk, xwing_ct, dev_sig))) =
                                        (pending, decode_v3_device_finish(payload))
                                    else {
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    };
                                    // Fail-closed: v3 handshakes require a previously pinned ML-DSA-65 public key
                                    // (auto-pinned over an authenticated v2 channel or statically configured).
                                    // Accepting an unpinned self-asserted PQ key here would bypass X25519 possession proof.
                                    let Some(pinned_pk) = resolve_pinned_device_pq_pubkey(
                                        &remote_dir(),
                                        &pending.device_pubkey,
                                        &cfg.allowed_device_pq_keys,
                                    ) else {
                                        eprintln!("[corral-worker] rejected v3 FRAME_HELLO for device without pinned ML-DSA-65 public key");
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    };
                                    if pinned_pk.as_slice() != dev_mldsa_pk {
                                        eprintln!("[corral-worker] rejected mismatched device ML-DSA-65 public key");
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    }
                                    match pending.handshake.finalize(dev_mldsa_pk, xwing_ct, dev_sig) {
                                        Ok(sec) => {
                                            if let Some(sess) = channels.get_mut(&ch) {
                                                sess.secure = Some(sec);
                                                sess.device_pubkey = Some(pending.device_pubkey);
                                                sess.was_paired = matches!(pending.access, DeviceAccessState::Paired { .. });
                                            }
                                            let transport = channels
                                                .get(&ch)
                                                .map(|s| s.transport)
                                                .unwrap_or("local");
                                            if let Some(ref tracker) = cfg.status_tracker {
                                                tracker.mark_channel_connected(
                                                    &ch,
                                                    transport,
                                                    Some(&pending.device_pubkey),
                                                );
                                            }
                                            let ack = encode_v3_host_ack();
                                            let reply = encode_frame(FRAME_HELLO, &ch, &ack);
                                            write_uds_msg(&mut writer, OP_FRAME, &ch, &reply).await?;
                                        }
                                        Err(_) => {
                                            let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                            hub.remove_channel(&ch);
                                            channels.remove(&ch);
                                        }
                                    }
                                    continue;
                                }
                                // v2 X25519 4-DH compatibility path (64 bytes)
                                if payload.len() != 64 {
                                    let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                    hub.remove_channel(&ch);
                                    channels.remove(&ch);
                                    continue;
                                }
                                let mut dev_static = [0u8; 32];
                                let mut dev_eph = [0u8; 32];
                                dev_static.copy_from_slice(&payload[..32]);
                                dev_eph.copy_from_slice(&payload[32..64]);
                                let access = resolve_live_device_access(
                                    &remote_dir(),
                                    &host_priv,
                                    &dev_static,
                                    &cfg.allowed_device_keys,
                                    true,
                                );
                                if access == DeviceAccessState::Rejected {
                                    eprintln!("[corral-worker] rejected unauthorized device key during FRAME_HELLO");
                                    let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                    hub.remove_channel(&ch);
                                    channels.remove(&ch);
                                    continue;
                                }
                                let Ok(hs) = Handshake::new(host_priv) else {
                                    let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                    hub.remove_channel(&ch);
                                    channels.remove(&ch);
                                    continue;
                                };
                                match hs.accept(&dev_static, &dev_eph) {
                                    Ok(sec) => {
                                        if let Some(sess) = channels.get_mut(&ch) {
                                            sess.secure = Some(sec);
                                            sess.device_pubkey = Some(dev_static);
                                            sess.was_paired = matches!(access, DeviceAccessState::Paired { .. });
                                        }
                                        let transport = channels
                                            .get(&ch)
                                            .map(|s| s.transport)
                                            .unwrap_or("local");
                                        if let Some(ref tracker) = cfg.status_tracker {
                                            tracker.mark_channel_connected(
                                                &ch,
                                                transport,
                                                Some(&dev_static),
                                            );
                                        }
                                        let reply = encode_frame(FRAME_HELLO, &ch, &hs.ephemeral_public);
                                        write_uds_msg(&mut writer, OP_FRAME, &ch, &reply).await?;
                                    }
                                    Err(_) => {
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                    }
                                }
                            }
                            FRAME_DATA => {
                                let Some(sess) = channels.get_mut(&ch) else {
                                    let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                    continue;
                                };
                                let dev_pk = sess.device_pubkey;
                                let (paired, readonly) = match (cfg.host_static_private, dev_pk) {
                                    (Some(host_priv), Some(pk)) => {
                                        match resolve_live_device_access(
                                            &remote_dir(),
                                            &host_priv,
                                            &pk,
                                            &cfg.allowed_device_keys,
                                            !sess.was_paired,
                                        ) {
                                            DeviceAccessState::Paired { readonly } => {
                                                sess.was_paired = true;
                                                (true, readonly)
                                            }
                                            DeviceAccessState::PairingAllowed => (false, false),
                                            DeviceAccessState::Rejected => {
                                                eprintln!("[corral-worker] revoking unpaired device channel");
                                                let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                                hub.remove_channel(&ch);
                                                if let Some(ref tracker) = cfg.status_tracker {
                                                    tracker.mark_channel_disconnected(&ch);
                                                }
                                                channels.remove(&ch);
                                                continue;
                                            }
                                        }
                                    }
                                    _ => (true, false),
                                };
                                let plain_bytes = if cfg.host_static_private.is_some() {
                                    let Some(ref mut sec) = sess.secure else {
                                        let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                        hub.remove_channel(&ch);
                                        channels.remove(&ch);
                                        continue;
                                    };
                                    match sec.decrypt(payload) {
                                        Ok(p) => p,
                                        Err(_) => {
                                            let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                            hub.remove_channel(&ch);
                                            if let Some(ref tracker) = cfg.status_tracker {
                                                tracker.mark_channel_disconnected(&ch);
                                            }
                                            channels.remove(&ch);
                                            continue;
                                        }
                                    }
                                } else {
                                    payload.to_vec()
                                };

                                match unpack(&plain_bytes) {
                                    Ok(req) => {
                                    let ci = extract_client_instance(&req);
                                    if let Some(tok) = extract_data_plane_bind(&req) {
                                        let bound_ctrl = if cfg.host_static_private.is_some() {
                                            dev_pk.and_then(|pk| {
                                                crate::rpc::consume_data_bind_token_with_control(
                                                    tok, pk,
                                                )
                                            })
                                        } else {
                                            Some(None)
                                        };
                                        if let Some(ctrl_opt) = bound_ctrl {
                                            if let Some(sess_mut) = channels.get_mut(&ch) {
                                                sess_mut.is_data_plane = true;
                                            }
                                            if let Some(ctrl_ch) = ctrl_opt {
                                                hub.bind_data_plane(&ch, ctrl_ch);
                                            }
                                        } else {
                                            eprintln!("[corral-worker] rejected invalid data-plane bind token");
                                            let _ = write_uds_msg(&mut writer, OP_CLOSE, &ch, &[]).await;
                                            hub.remove_channel(&ch);
                                            if let Some(ref tracker) = cfg.status_tracker {
                                                tracker.mark_channel_disconnected(&ch);
                                            }
                                            channels.remove(&ch);
                                            continue;
                                        }
                                    }
                                    if let Some(sess_mut) = channels.get_mut(&ch) {
                                        if sess_mut.instance_id.is_empty() && !ci.is_empty() {
                                            sess_mut.instance_id = ci.clone();
                                        }
                                    }
                                    let is_data_plane = channels
                                        .get(&ch)
                                        .is_some_and(|s| s.is_data_plane);
                                    if paired && !is_data_plane {
                                        if let Some(pk) = dev_pk {
                                            let cur_ci = channels
                                                .get(&ch)
                                                .map(|s| s.instance_id.as_str())
                                                .unwrap_or("");
                                            let snapshot: Vec<(ChannelId, Option<[u8; 32]>, &str, bool)> = channels
                                                .iter()
                                                .filter(|(_, s)| s.was_paired)
                                                .map(|(id, s)| (*id, s.device_pubkey, s.instance_id.as_str(), s.is_data_plane))
                                                .collect();
                                            let stale = find_superseded_channels(&snapshot, ch, pk, cur_ci);
                                            for old_ch in stale {
                                                let _ = write_uds_msg(&mut writer, OP_CLOSE, &old_ch, &[]).await;
                                                hub.remove_channel(&old_ch);
                                                if let Some(ref tracker) = cfg.status_tracker {
                                                    tracker.mark_channel_disconnected(&old_ch);
                                                }
                                                channels.remove(&old_ch);
                                            }
                                        }
                                    }
                                    let wants_deflate = requests_deflate_compression(&req);
                                    // Zero-hop inline hot path for attached `terminal.input`:
                                    // avoids `spawn_blocking` thread-pool wakeup jitter on
                                    // 60-120 Hz trackpad wheel scrolling.
                                    if paired && !readonly && req.get("m").and_then(Value::as_str) == Some("terminal.input") {
                                        if let (Some(key), Some(b64)) = (
                                            req.get("p").and_then(|p| p.get("key")).and_then(Value::as_str),
                                            req.get("p").and_then(|p| p.get("data")).and_then(Value::as_str),
                                        ) {
                                            if let Ok(bytes) = BASE64_STD.decode(b64) {
                                                let passive = req
                                                    .get("p")
                                                    .and_then(|p| p.get("passive"))
                                                    .and_then(Value::as_bool)
                                                    == Some(true);
                                                if !passive && !bytes.is_empty() {
                                                    crate::rpc::terminal::cancel_prompt_nav_for_channel(ch, key);
                                                }
                                                if let Some(res) = hub.terminals().send_input(&ch, key, &bytes, passive) {
                                                    let req_id = req.get("id").cloned().unwrap_or(Value::Null);
                                                    let resp = match res {
                                                        Ok(pane) => ok_response(req_id, json!({ "ok": true, "pane": pane })),
                                                        Err(e) => err_response(req_id, "unavailable", &e),
                                                    };
                                                    let _ = rpc_tx.send((ch, resp, wants_deflate));
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                    let ver = cfg.version.clone();
                                    let tx = rpc_tx.clone();
                                    let ctx = RpcContext {
                                        channel_id: ch,
                                        hub: hub.clone(),
                                        status_tracker: cfg.status_tracker.clone(),
                                        device_pubkey: dev_pk,
                                        paired,
                                        readonly,
                                    };
                                    tokio::task::spawn_blocking(move || {
                                        if let Some(resp) = dispatch_rpc_with_context_and_delivery(
                                            &req,
                                            &ver,
                                            Some(&ctx),
                                            wants_deflate,
                                        ) {
                                            let _ = tx.send((ch, resp, wants_deflate));
                                        }
                                    });
                                    }
                                    Err(e) => {
                                        eprintln!("[corral-worker] failed to unpack FRAME_DATA: {e}");
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            _ = hb.tick() => {
                if let Err(e) = write_uds_msg(&mut writer, OP_PING, &[0u8; CHANNEL_ID_LEN], &[]).await {
                    run_result = Err(e);
                    break;
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    reader_task.abort();
    watcher_task.abort();
    for ch in channels.keys() {
        hub.remove_channel(ch);
        if let Some(ref tracker) = cfg.status_tracker {
            tracker.mark_channel_disconnected(ch);
        }
    }
    run_result
}

async fn connect_with_retry(
    socket: &Path,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> std::io::Result<UnixStream> {
    let mut backoff = Duration::from_millis(50);
    loop {
        match UnixStream::connect(socket).await {
            Ok(s) => return Ok(s),
            Err(e) => {
                if *shutdown_rx.borrow() {
                    return Err(e);
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            return Err(e);
                        }
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

pub fn run_worker_blocking(cfg: WorkerConfig) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .thread_name("corral-worker")
        .build()
        .map_err(|e| format!("failed to build worker runtime: {e}"))?;

    rt.block_on(async move {
        let (sd_tx, sd_rx) = watch::channel(false);
        let sig_tx = sd_tx.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = sig_tx.send(true);
        });
        run_worker_async(cfg, sd_rx)
            .await
            .map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{generate_private_key_bytes, public_key_bytes};
    use crate::gateway::{run_gateway_async, GatewayConfig};
    use crate::protocol::{FRAME_DEVICE_OPEN, FRAME_PING, FRAME_PONG};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn client_instance_supersede_matches_same_ci_and_preserves_distinct_instances() {
        let pk = [0x55u8; 32];
        let ch1 = [1u8; 16];
        let ch2 = [2u8; 16];
        let ch_data = [3u8; 16];
        let active = vec![
            (ch1, Some(pk), "inst-A", false),
            (ch2, Some(pk), "inst-B", false),
            (ch_data, Some(pk), "inst-A", true),
        ];
        // Same ci supersedes only ch1 (not inst-B, not data plane)
        assert_eq!(
            find_superseded_channels(&active, [4u8; 16], pk, "inst-A"),
            vec![ch1]
        );
        // Empty ci supersedes both control planes for the key
        assert_eq!(
            find_superseded_channels(&active, [4u8; 16], pk, ""),
            vec![ch1, ch2]
        );
    }

    #[tokio::test]
    async fn gateway_and_rust_worker_encrypted_e2e_handshake_and_rpc() {
        let dir = std::env::temp_dir().join(format!("corral-e2e-enc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("bridge.sock");

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let host_priv = generate_private_key_bytes().unwrap();
        let host_pub = public_key_bytes(&host_priv);
        let dev_priv = generate_private_key_bytes().unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let gw_cfg = GatewayConfig {
            listen_host: "127.0.0.1".into(),
            local_port: port,
            bridge_socket: sock.clone(),
            version: "0.1.0-enc".into(),
            worker_argv: Vec::new(),
            worker_heartbeat_timeout_secs: 10,
            discovery_json: None,
        };
        let gw = tokio::spawn(run_gateway_async(gw_cfg, sd_rx.clone()));
        tokio::time::sleep(Duration::from_millis(80)).await;

        let dev_pub = public_key_bytes(&dev_priv);
        let tracker = RemoteStatusTracker::new();
        let wk_cfg = WorkerConfig {
            bridge_socket: sock.clone(),
            heartbeat_interval: Duration::from_secs(5),
            version: "0.1.0-enc".into(),
            host_static_private: Some(host_priv),
            allowed_device_keys: HashSet::from([dev_pub]),
            host_mldsa65_seed: None,
            allowed_device_pq_keys: HashMap::new(),
            compress_responses: true,
            status_tracker: Some(tracker.clone()),
        };
        let wk = tokio::spawn(run_worker_async(wk_cfg, sd_rx.clone()));
        tokio::time::sleep(Duration::from_millis(120)).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
            .await
            .expect("ws connect");

        // 1. Receive FRAME_DEVICE_OPEN with assigned 16-byte channel_id
        let Message::Binary(open_raw) = ws.next().await.unwrap().unwrap() else {
            panic!("expected binary FRAME_DEVICE_OPEN");
        };
        let (ft, ch_id, _) = decode_frame(&open_raw).unwrap();
        assert_eq!(ft, FRAME_DEVICE_OPEN);

        // 2. Gateway-level <1ms FRAME_PING -> FRAME_PONG
        ws.send(Message::Binary(encode_frame(FRAME_PING, &ch_id, &[])))
            .await
            .unwrap();
        let Message::Binary(pong_raw) = ws.next().await.unwrap().unwrap() else {
            panic!("expected binary FRAME_PONG");
        };
        assert_eq!(decode_frame(&pong_raw).unwrap().0, FRAME_PONG);

        // 3. X25519 4-DH FRAME_HELLO handshake
        let dev_hs = Handshake::new(dev_priv).unwrap();
        let mut hello_payload = Vec::with_capacity(64);
        hello_payload.extend_from_slice(&dev_hs.static_public);
        hello_payload.extend_from_slice(&dev_hs.ephemeral_public);
        ws.send(Message::Binary(encode_frame(
            FRAME_HELLO,
            &ch_id,
            &hello_payload,
        )))
        .await
        .unwrap();

        let Message::Binary(hello_reply) = ws.next().await.unwrap().unwrap() else {
            panic!("expected binary FRAME_HELLO reply");
        };
        let (hft, _, hpayload) = decode_frame(&hello_reply).unwrap();
        assert_eq!(hft, FRAME_HELLO);
        let mut host_eph = [0u8; 32];
        host_eph.copy_from_slice(hpayload);
        let mut dev_sec = dev_hs.complete(&host_pub, &host_eph).unwrap();

        // Status tracker must now show 1 online device
        assert_eq!(tracker.online_count(), 1);

        // 4. Encrypted ChaCha20-Poly1305 RPC: hello (with deflate negotiation)
        let req_bytes = pack(
            &json!({"t": "req", "id": 77, "m": "hello", "p": {"name": "Test Mac"}, "caps": {"compression": ["deflate"]}}),
            false,
        )
        .unwrap();
        let ct = dev_sec.encrypt(&req_bytes).unwrap();
        ws.send(Message::Binary(encode_frame(FRAME_DATA, &ch_id, &ct)))
            .await
            .unwrap();

        let Message::Binary(rpc_raw) = ws.next().await.unwrap().unwrap() else {
            panic!("expected binary FRAME_DATA response");
        };
        let (rft, _, rct) = decode_frame(&rpc_raw).unwrap();
        assert_eq!(rft, FRAME_DATA);
        let rplain = dev_sec.decrypt(rct).unwrap();
        assert_ne!(&rplain[..2], b"CR");
        let resp = unpack(&rplain).unwrap();
        assert_eq!(resp["id"], 77);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["wire"]["compression"], "deflate");
        assert_eq!(resp["d"]["protocol"], 2);
        assert_eq!(resp["d"]["paired"], true);

        // Verify kimi is filtered out of hello.runtimes
        let rts = resp["d"]["runtimes"].as_array().unwrap();
        assert!(rts.iter().all(|r| r["id"] != "kimi"));

        // 5. Server Push test: shell.open + terminal.attach -> receive snapshot + live output event frames
        let open_req = pack(
            &json!({"t": "req", "id": 79, "m": "shell.open", "p": {"cwd": "/tmp"}}),
            false,
        )
        .unwrap();
        ws.send(Message::Binary(encode_frame(
            FRAME_DATA,
            &ch_id,
            &dev_sec.encrypt(&open_req).unwrap(),
        )))
        .await
        .unwrap();
        let Message::Binary(open_resp_raw) = ws.next().await.unwrap().unwrap() else {
            panic!("expected shell.open response");
        };
        let open_resp = unpack(
            &dev_sec
                .decrypt(decode_frame(&open_resp_raw).unwrap().2)
                .unwrap(),
        )
        .unwrap();
        if open_resp["ok"] == true {
            let shell_key = open_resp["d"]["shell"]["key"].as_str().unwrap().to_string();
            let attach_req = pack(
                &json!({"t": "req", "id": 80, "m": "terminal.attach", "p": {"key": shell_key, "cols": 80, "rows": 24}}),
                false,
            )
            .unwrap();
            ws.send(Message::Binary(encode_frame(
                FRAME_DATA,
                &ch_id,
                &dev_sec.encrypt(&attach_req).unwrap(),
            )))
            .await
            .unwrap();

            // Receive both the RPC response and the Server Push snapshot event on `term:<shell_key>`
            let mut got_snapshot_evt = false;
            let mut got_attach_res = false;
            for _ in 0..4 {
                let Ok(Some(Ok(Message::Binary(frame_raw)))) =
                    tokio::time::timeout(Duration::from_secs(2), ws.next()).await
                else {
                    break;
                };
                let plain = dev_sec
                    .decrypt(decode_frame(&frame_raw).unwrap().2)
                    .unwrap();
                let msg = unpack(&plain).unwrap();
                if msg["t"] == "res" && msg["id"] == 80 {
                    got_attach_res = true;
                } else if msg["t"] == "evt"
                    && msg["c"] == format!("term:{shell_key}")
                    && msg["d"]["kind"] == "snapshot"
                {
                    got_snapshot_evt = true;
                }
                if got_snapshot_evt && got_attach_res {
                    break;
                }
            }
            assert!(got_attach_res, "expected terminal.attach RPC response");
            assert!(
                got_snapshot_evt,
                "expected Server Push snapshot event on term:<key>"
            );

            // Send raw terminal input (`echo PUSH_LIVE_99\r`) and verify live `output` push event!
            let input_req = pack(
                &json!({
                    "t": "req",
                    "id": 81,
                    "m": "terminal.input",
                    "p": {"key": shell_key, "data": BASE64_STD.encode(b"echo PUSH_LIVE_99\r")}
                }),
                false,
            )
            .unwrap();
            ws.send(Message::Binary(encode_frame(
                FRAME_DATA,
                &ch_id,
                &dev_sec.encrypt(&input_req).unwrap(),
            )))
            .await
            .unwrap();

            let mut got_live_output = false;
            for _ in 0..20 {
                let Ok(Some(Ok(Message::Binary(frame_raw)))) =
                    tokio::time::timeout(Duration::from_millis(800), ws.next()).await
                else {
                    break;
                };
                let plain = dev_sec
                    .decrypt(decode_frame(&frame_raw).unwrap().2)
                    .unwrap();
                let msg = unpack(&plain).unwrap();
                if msg["t"] == "evt"
                    && msg["c"] == format!("term:{shell_key}")
                    && msg["d"]["kind"] == "output"
                {
                    if let Some(b64) = msg["d"]["data"].as_str() {
                        if let Ok(bytes) = BASE64_STD.decode(b64) {
                            if String::from_utf8_lossy(&bytes).contains("PUSH_LIVE_99") {
                                got_live_output = true;
                                break;
                            }
                        }
                    }
                }
            }
            assert!(
                got_live_output,
                "expected live tmux -C output push containing PUSH_LIVE_99"
            );

            // Clean up shell
            let close_req = pack(
                &json!({"t": "req", "id": 82, "m": "shell.close", "p": {"key": shell_key}}),
                false,
            )
            .unwrap();
            ws.send(Message::Binary(encode_frame(
                FRAME_DATA,
                &ch_id,
                &dev_sec.encrypt(&close_req).unwrap(),
            )))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let _ = sd_tx.send(true);
        let _ = wk.await;
        let _ = gw.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn data_plane_bind_coexists_with_control_plane_and_op_close_closes_ws() {
        use crate::crypto::{generate_private_key_bytes, public_key_bytes, Handshake};
        use crate::gateway::{run_gateway_async, GatewayConfig};
        use crate::protocol::{FRAME_DEVICE_OPEN, FRAME_HELLO};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let dir = std::env::temp_dir().join(format!("corral-dp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("bridge.sock");

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let host_priv = generate_private_key_bytes().unwrap();
        let host_pub = public_key_bytes(&host_priv);
        let dev_priv = generate_private_key_bytes().unwrap();
        let dev_pub = public_key_bytes(&dev_priv);

        let mut allowed = HashSet::new();
        allowed.insert(dev_pub);

        let (sd_tx, sd_rx) = watch::channel(false);
        let gw_cfg = GatewayConfig {
            listen_host: "127.0.0.1".to_string(),
            local_port: port,
            bridge_socket: sock.clone(),
            version: "1.0.19-test".to_string(),
            worker_argv: Vec::new(),
            worker_heartbeat_timeout_secs: 10,
            discovery_json: None,
        };
        let wk_cfg = WorkerConfig {
            bridge_socket: sock.clone(),
            heartbeat_interval: Duration::from_millis(25),
            version: "1.0.19-test".to_string(),
            host_static_private: Some(host_priv),
            allowed_device_keys: allowed,
            host_mldsa65_seed: None,
            allowed_device_pq_keys: HashMap::new(),
            compress_responses: true,
            status_tracker: None,
        };

        let gw = tokio::spawn(run_gateway_async(gw_cfg, sd_rx.clone()));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let wk = tokio::spawn(run_worker_async(wk_cfg, sd_rx.clone()));
        tokio::time::sleep(Duration::from_millis(120)).await;

        async fn open_encrypted_ws(
            port: u16,
            dev_priv: [u8; 32],
            dev_pub: [u8; 32],
            host_pub: [u8; 32],
        ) -> (
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            ChannelId,
            SecureChannel,
        ) {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
                .await
                .unwrap();
            let Message::Binary(open_raw) = ws.next().await.unwrap().unwrap() else {
                panic!("expected FRAME_DEVICE_OPEN");
            };
            let (ft, ch_id, _) = decode_frame(&open_raw).unwrap();
            assert_eq!(ft, FRAME_DEVICE_OPEN);

            let hs = Handshake::new(dev_priv).unwrap();
            let mut hello_payload = Vec::with_capacity(64);
            hello_payload.extend_from_slice(&dev_pub);
            hello_payload.extend_from_slice(&hs.ephemeral_public);
            ws.send(Message::Binary(encode_frame(
                FRAME_HELLO,
                &ch_id,
                &hello_payload,
            )))
            .await
            .unwrap();

            let Message::Binary(reply_raw) = ws.next().await.unwrap().unwrap() else {
                panic!("expected FRAME_HELLO reply");
            };
            let (ft2, _, host_eph) = decode_frame(&reply_raw).unwrap();
            assert_eq!(ft2, FRAME_HELLO);
            let mut eph = [0u8; 32];
            eph.copy_from_slice(host_eph);
            let sec = hs.complete(&host_pub, &eph).unwrap();
            (ws, ch_id, sec)
        }

        // 1. Control plane connects and requests a data_bind token
        let (mut ws_ctrl, ctrl_ch, mut ctrl_sec) =
            open_encrypted_ws(port, dev_priv, dev_pub, host_pub).await;
        let ctrl_hello = pack(
            &json!({
                "t": "req",
                "id": 1,
                "m": "hello",
                "ci": "mac-inst-1",
                "p": { "name": "Mac", "want_data_plane": true },
                "caps": { "compression": ["deflate"] }
            }),
            false,
        )
        .unwrap();
        ws_ctrl
            .send(Message::Binary(encode_frame(
                FRAME_DATA,
                &ctrl_ch,
                &ctrl_sec.encrypt(&ctrl_hello).unwrap(),
            )))
            .await
            .unwrap();
        let Message::Binary(raw) = tokio::time::timeout(Duration::from_secs(2), ws_ctrl.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            panic!("expected control hello response");
        };
        let resp = unpack(&ctrl_sec.decrypt(decode_frame(&raw).unwrap().2).unwrap()).unwrap();
        assert_eq!(resp["ok"], true);
        let bind_token = resp["d"]["data_bind"]
            .as_str()
            .expect("expected data_bind token")
            .to_string();

        // 2. Data plane connects using Apple's wire key `p.bind` (NOT `p.data_bind`)
        let (mut ws_data, data_ch, mut data_sec) =
            open_encrypted_ws(port, dev_priv, dev_pub, host_pub).await;
        let data_hello = pack(
            &json!({
                "t": "req",
                "id": 2,
                "m": "hello",
                "ci": "mac-inst-1",
                "p": { "plane": "data", "bind": bind_token, "name": "Mac" }
            }),
            false,
        )
        .unwrap();
        ws_data
            .send(Message::Binary(encode_frame(
                FRAME_DATA,
                &data_ch,
                &data_sec.encrypt(&data_hello).unwrap(),
            )))
            .await
            .unwrap();
        let Message::Binary(raw) = tokio::time::timeout(Duration::from_secs(2), ws_data.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            panic!("expected data hello response");
        };
        let data_resp = unpack(&data_sec.decrypt(decode_frame(&raw).unwrap().2).unwrap()).unwrap();
        assert_eq!(data_resp["ok"], true);

        // 3. Control plane MUST remain alive and answer burst RPCs concurrently (tests both
        //    non-eviction and cancellation-safe UDS framing under rapid 25ms heartbeats).
        let burst_count: u64 = 20;
        for i in 0..burst_count {
            let req = pack(
                &json!({
                    "t": "req",
                    "id": 100 + i,
                    "m": "runtimes.list",
                    "ci": "mac-inst-1",
                    "p": {}
                }),
                false,
            )
            .unwrap();
            ws_ctrl
                .send(Message::Binary(encode_frame(
                    FRAME_DATA,
                    &ctrl_ch,
                    &ctrl_sec.encrypt(&req).unwrap(),
                )))
                .await
                .unwrap();
        }
        let mut seen_ids = HashSet::new();
        for _ in 0..burst_count {
            let Message::Binary(raw) = tokio::time::timeout(Duration::from_secs(3), ws_ctrl.next())
                .await
                .expect("control plane timed out after data plane attached")
                .unwrap()
                .unwrap()
            else {
                panic!("expected binary RPC response on control plane");
            };
            let r = unpack(&ctrl_sec.decrypt(decode_frame(&raw).unwrap().2).unwrap()).unwrap();
            assert_eq!(r["ok"], true);
            seen_ids.insert(r["id"].as_u64().unwrap());
        }
        assert_eq!(seen_ids.len(), burst_count as usize);

        // 4. Invalid data-plane bind token MUST close ONLY the bogus data-plane WebSocket
        //    (proving gateway `OP_CLOSE` drops the socket) and NEVER evict the control plane.
        let (mut ws_bad, bad_ch, mut bad_sec) =
            open_encrypted_ws(port, dev_priv, dev_pub, host_pub).await;
        let bad_hello = pack(
            &json!({
                "t": "req",
                "id": 3,
                "m": "hello",
                "ci": "mac-inst-1",
                "p": { "plane": "data", "bind": "invalid-expired-token", "name": "Mac" }
            }),
            false,
        )
        .unwrap();
        ws_bad
            .send(Message::Binary(encode_frame(
                FRAME_DATA,
                &bad_ch,
                &bad_sec.encrypt(&bad_hello).unwrap(),
            )))
            .await
            .unwrap();
        let closed_cleanly = tokio::time::timeout(Duration::from_secs(2), ws_bad.next())
            .await
            .expect("gateway OP_CLOSE left invalid data-plane WebSocket open as a zombie");
        assert!(
            matches!(
                closed_cleanly,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "expected close/EOF on rejected data-plane WS, got {closed_cleanly:?}"
        );

        // Control plane must STILL answer after rejected data plane!
        let check_req = pack(
            &json!({ "t": "req", "id": 999, "m": "runtimes.list", "ci": "mac-inst-1", "p": {} }),
            false,
        )
        .unwrap();
        ws_ctrl
            .send(Message::Binary(encode_frame(
                FRAME_DATA,
                &ctrl_ch,
                &ctrl_sec.encrypt(&check_req).unwrap(),
            )))
            .await
            .unwrap();
        let Message::Binary(raw) = tokio::time::timeout(Duration::from_secs(2), ws_ctrl.next())
            .await
            .expect("control plane was evicted by invalid data-plane bind")
            .unwrap()
            .unwrap()
        else {
            panic!("expected control plane response");
        };
        let check_resp = unpack(&ctrl_sec.decrypt(decode_frame(&raw).unwrap().2).unwrap()).unwrap();
        assert_eq!(check_resp["id"], 999);
        assert_eq!(check_resp["ok"], true);

        // 5. A new control plane with the same `ci` supersedes the old one and closes its WS.
        let (mut ws_ctrl2, ctrl2_ch, mut ctrl2_sec) =
            open_encrypted_ws(port, dev_priv, dev_pub, host_pub).await;
        let ctrl2_hello = pack(
            &json!({
                "t": "req",
                "id": 1000,
                "m": "hello",
                "ci": "mac-inst-1",
                "p": { "name": "Mac" }
            }),
            false,
        )
        .unwrap();
        ws_ctrl2
            .send(Message::Binary(encode_frame(
                FRAME_DATA,
                &ctrl2_ch,
                &ctrl2_sec.encrypt(&ctrl2_hello).unwrap(),
            )))
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), ws_ctrl2.next())
            .await
            .unwrap();
        let superseded_close = tokio::time::timeout(Duration::from_secs(2), ws_ctrl.next())
            .await
            .expect("superseded control plane WebSocket was NOT closed by gateway");
        assert!(
            matches!(
                superseded_close,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "expected close/EOF on superseded control WS, got {superseded_close:?}"
        );

        let _ = sd_tx.send(true);
        let _ = wk.await;
        let _ = gw.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gateway_and_rust_worker_v3_pq_xwing_mldsa65_handshake_and_rpc() {
        use crate::crypto::{generate_private_key_bytes, public_key_bytes};
        use crate::gateway::{run_gateway_async, GatewayConfig};
        use crate::pq_crypto::{
            decode_v3_host_hello, encode_v3_device_finish, encode_v3_device_init, is_v3_host_ack,
            pq_device_respond, MlDsa65Identity,
        };
        use crate::protocol::{FRAME_DEVICE_OPEN, FRAME_HELLO, SUBPROTOCOL};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        use tokio_tungstenite::tungstenite::Message;

        let dir = std::env::temp_dir().join(format!(
            "corral-rs-pq-v3-e2e-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bridge.sock");

        let host_priv = generate_private_key_bytes().unwrap();
        let dev_priv = generate_private_key_bytes().unwrap();
        let dev_pub = public_key_bytes(&dev_priv);

        let host_pq_seed = [0x33u8; 32];
        let host_pq_id = MlDsa65Identity::from_seed(&host_pq_seed).unwrap();
        let dev_pq_id = MlDsa65Identity::generate().unwrap();
        let mut pinned_pq = HashMap::new();
        pinned_pq.insert(dev_pub, dev_pq_id.public_key_bytes());

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (sd_tx, sd_rx) = watch::channel(false);
        let gw_cfg = GatewayConfig {
            listen_host: "127.0.0.1".into(),
            local_port: port,
            bridge_socket: sock.clone(),
            version: "1.0.21-test".into(),
            worker_argv: Vec::new(),
            worker_heartbeat_timeout_secs: 10,
            discovery_json: None,
        };
        let gw = tokio::spawn(run_gateway_async(gw_cfg, sd_rx.clone()));
        tokio::time::sleep(Duration::from_millis(80)).await;

        let wk_cfg = WorkerConfig {
            bridge_socket: sock.clone(),
            heartbeat_interval: Duration::from_secs(5),
            version: "1.0.21-test".into(),
            host_static_private: Some(host_priv),
            allowed_device_keys: HashSet::from([dev_pub]),
            host_mldsa65_seed: Some(host_pq_seed),
            allowed_device_pq_keys: pinned_pq,
            compress_responses: true,
            status_tracker: None,
        };
        let wk_sd = sd_rx.clone();
        let wk = tokio::spawn(async move {
            let _ = run_worker_async(wk_cfg, wk_sd).await;
        });

        // The gateway waits for worker registration during the upgrade. Wait
        // for its listener instead of assuming launch completes in 80 ms.
        let (mut ws, _) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut req = format!("ws://127.0.0.1:{port}/ws")
                    .into_client_request()
                    .unwrap();
                req.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    HeaderValue::from_static(SUBPROTOCOL),
                );
                match tokio_tungstenite::connect_async(req).await {
                    Err(tokio_tungstenite::tungstenite::Error::Io(e))
                        if e.kind() == std::io::ErrorKind::ConnectionRefused =>
                    {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    result => break result.unwrap(),
                }
            }
        })
        .await
        .expect("gateway did not accept the v3 WebSocket upgrade");

        let Some(Ok(Message::Binary(open_raw))) = ws.next().await else {
            panic!("expected FRAME_DEVICE_OPEN");
        };
        let (open_ft, ch_id, _) = decode_frame(&open_raw).unwrap();
        assert_eq!(open_ft, FRAME_DEVICE_OPEN);

        // Msg 1: Device -> Host v3 init
        let device_nonce = [0x5Au8; 32];
        let init_body = encode_v3_device_init(&dev_pub, &device_nonce);
        ws.send(Message::Binary(encode_frame(
            FRAME_HELLO,
            &ch_id,
            &init_body,
        )))
        .await
        .unwrap();

        // Msg 2: Host -> Device v3 host hello (X-Wing pk + ML-DSA-65 sig)
        let Some(Ok(Message::Binary(hello_raw))) = ws.next().await else {
            panic!("expected v3 host FRAME_HELLO");
        };
        let (hft, _, hpayload) = decode_frame(&hello_raw).unwrap();
        assert_eq!(hft, FRAME_HELLO);
        let (host_xwing_pk, host_sig) = decode_v3_host_hello(hpayload).unwrap();

        // Msg 3: Device verifies host, encapsulates X-Wing, signs, sends finish
        let (xwing_ct, dev_sig, mut dev_sec) = pq_device_respond(
            &dev_pq_id,
            &host_pq_id.public_key_bytes(),
            host_xwing_pk,
            host_sig,
            device_nonce,
        )
        .unwrap();
        let finish_body =
            encode_v3_device_finish(&dev_pq_id.public_key_bytes(), &xwing_ct, &dev_sig).unwrap();
        ws.send(Message::Binary(encode_frame(
            FRAME_HELLO,
            &ch_id,
            &finish_body,
        )))
        .await
        .unwrap();

        // Msg 4: Host -> Device v3 ACK
        let Some(Ok(Message::Binary(ack_raw))) = ws.next().await else {
            panic!("expected v3 host ACK");
        };
        let (aft, _, apayload) = decode_frame(&ack_raw).unwrap();
        assert_eq!(aft, FRAME_HELLO);
        assert!(is_v3_host_ack(apayload));

        // Encrypted RPC over the v3 post-quantum SecureChannel!
        let rpc_req = pack(
            &json!({
                "t": "req",
                "id": "pq-1",
                "m": "hello",
                "p": { "name": "PQ-Device" }
            }),
            false,
        )
        .unwrap();
        let ct = dev_sec.encrypt(&rpc_req).unwrap();
        ws.send(Message::Binary(encode_frame(FRAME_DATA, &ch_id, &ct)))
            .await
            .unwrap();

        let Some(Ok(Message::Binary(resp_raw))) = ws.next().await else {
            panic!("expected encrypted FRAME_DATA response");
        };
        let (rft, _, rpayload) = decode_frame(&resp_raw).unwrap();
        assert_eq!(rft, FRAME_DATA);
        let pt = dev_sec.decrypt(rpayload).unwrap();
        let val = unpack(&pt).unwrap();
        assert_eq!(val["t"], "res");
        assert_eq!(val["id"], "pq-1");
        assert_eq!(val["ok"], true);

        let _ = sd_tx.send(true);
        let _ = wk.await;
        let _ = gw.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gateway_and_rust_worker_v3_pq_rejects_unpinned_device() {
        use crate::crypto::{generate_private_key_bytes, public_key_bytes};
        use crate::gateway::{run_gateway_async, GatewayConfig};
        use crate::pq_crypto::{
            decode_v3_host_hello, encode_v3_device_finish, encode_v3_device_init,
            pq_device_respond, MlDsa65Identity,
        };
        use crate::protocol::{FRAME_DEVICE_OPEN, FRAME_HELLO, SUBPROTOCOL};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        use tokio_tungstenite::tungstenite::Message;

        let dir = std::env::temp_dir().join(format!(
            "cr-pq-unpin-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bridge.sock");

        let host_priv = generate_private_key_bytes().unwrap();
        let dev_priv = generate_private_key_bytes().unwrap();
        let dev_pub = public_key_bytes(&dev_priv);

        let host_pq_seed = [0x44u8; 32];
        let host_pq_id = MlDsa65Identity::from_seed(&host_pq_seed).unwrap();
        // Attacker generates their own ML-DSA-65 identity while claiming paired dev_pub in Msg 1.
        let attacker_pq_id = MlDsa65Identity::generate().unwrap();

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (sd_tx, sd_rx) = watch::channel(false);
        let gw_cfg = GatewayConfig {
            listen_host: "127.0.0.1".into(),
            local_port: port,
            bridge_socket: sock.clone(),
            version: "1.0.24-test".into(),
            worker_argv: Vec::new(),
            worker_heartbeat_timeout_secs: 10,
            discovery_json: None,
        };
        let gw = tokio::spawn(run_gateway_async(gw_cfg, sd_rx.clone()));
        tokio::time::sleep(Duration::from_millis(80)).await;

        let wk_cfg = WorkerConfig {
            bridge_socket: sock.clone(),
            heartbeat_interval: Duration::from_secs(5),
            version: "1.0.24-test".into(),
            host_static_private: Some(host_priv),
            allowed_device_keys: HashSet::from([dev_pub]),
            host_mldsa65_seed: Some(host_pq_seed),
            // No pinned PQ key for dev_pub: v3 MUST fail-closed.
            allowed_device_pq_keys: HashMap::new(),
            compress_responses: true,
            status_tracker: None,
        };
        let wk_sd = sd_rx.clone();
        let wk = tokio::spawn(async move {
            let _ = run_worker_async(wk_cfg, wk_sd).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        let mut ws_opt = None;
        for _ in 0..30 {
            let mut req = format!("ws://127.0.0.1:{port}/ws")
                .into_client_request()
                .unwrap();
            req.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(SUBPROTOCOL),
            );
            if let Ok((ws, _)) = tokio_tungstenite::connect_async(req).await {
                ws_opt = Some(ws);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut ws = ws_opt.expect("connect to local gateway ws");

        let Some(Ok(Message::Binary(open_raw))) = ws.next().await else {
            panic!("expected FRAME_DEVICE_OPEN");
        };
        let (open_ft, ch_id, _) = decode_frame(&open_raw).unwrap();
        assert_eq!(open_ft, FRAME_DEVICE_OPEN);

        let device_nonce = [0x6Bu8; 32];
        let init_body = encode_v3_device_init(&dev_pub, &device_nonce);
        ws.send(Message::Binary(encode_frame(
            FRAME_HELLO,
            &ch_id,
            &init_body,
        )))
        .await
        .unwrap();

        let Some(Ok(Message::Binary(hello_raw))) = ws.next().await else {
            panic!("expected v3 host FRAME_HELLO");
        };
        let (hft, _, hpayload) = decode_frame(&hello_raw).unwrap();
        assert_eq!(hft, FRAME_HELLO);
        let (host_xwing_pk, host_sig) = decode_v3_host_hello(hpayload).unwrap();

        let (xwing_ct, dev_sig, _dev_sec) = pq_device_respond(
            &attacker_pq_id,
            &host_pq_id.public_key_bytes(),
            host_xwing_pk,
            host_sig,
            device_nonce,
        )
        .unwrap();
        let finish_body =
            encode_v3_device_finish(&attacker_pq_id.public_key_bytes(), &xwing_ct, &dev_sig)
                .unwrap();
        ws.send(Message::Binary(encode_frame(
            FRAME_HELLO,
            &ch_id,
            &finish_body,
        )))
        .await
        .unwrap();

        // Host must reject and close the channel instead of returning a v3 ACK.
        let next = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
        if let Ok(Some(Ok(Message::Binary(raw)))) = next {
            let (ft, _, payload) = decode_frame(&raw).unwrap();
            assert_ne!(
                ft,
                FRAME_HELLO,
                "unpinned device must not receive v3 FRAME_HELLO ACK (payload len={})",
                payload.len()
            );
        }

        let _ = sd_tx.send(true);
        let _ = wk.await;
        let _ = gw.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
