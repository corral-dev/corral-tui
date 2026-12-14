//! Zero-config P2P NAT traversal transport backed by `iroh` (QUIC UDP hole punching
//! + stateless relay fallback).
//!
//! Wire framing over each bidirectional QUIC stream (`ALPN = corral/v2`):
//! `[u32 BE frame_len][raw corral.v2 frame]`
//!
//! Every stream is bridged 1:1 to a `ChannelId` in `gateway.rs` and carries Corral's
//! own `corral/remote/v2` (X25519 + ChaCha20-Poly1305) or post-quantum `v3` (X-Wing +
//! ML-DSA-65) end-to-end encryption inside QUIC TLS 1.3.

use std::str::FromStr;

use anyhow::{bail, Context, Result};
use iroh::endpoint::{presets, RecvStream, SendStream};
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey};

use crate::protocol::{CHANNEL_ID_LEN, MAX_FRAME_BYTES};

/// QUIC ALPN negotiated between Corral hosts and Apple clients over `iroh`.
pub const P2P_ALPN: &[u8] = b"corral/v2";

/// 4-byte stream-open preamble sent by the client immediately after `open_bi()`.
/// QUIC streams are lazy and do not materialize on `accept_bi()` until the opener
/// transmits at least one byte; this preamble wakes `accept_bi()` and version-tags
/// the stream framing.
pub const P2P_STREAM_PREAMBLE: &[u8; 4] = b"CRQ2";

/// Minimum valid `corral.v2` frame length (2-byte header + 16-byte channel ID).
const MIN_FRAME_BYTES: usize = 2 + CHANNEL_ID_LEN;

/// Derives the canonical 64-char lowercase hex `iroh::EndpointId` from a 32-byte
/// Ed25519 secret seed (`p2p.key`).
pub fn endpoint_id_from_secret(secret: &[u8; 32]) -> String {
    SecretKey::from_bytes(secret).public().to_string()
}

/// Resolves `iroh::RelayMode` from an optional comma-separated specification:
/// - `None` or empty: `RelayMode::Default` (upstream free n0 stateless relays)
/// - `"disabled"` / `"none"` / `"off"`: `RelayMode::Disabled` (direct LAN/UDP only)
/// - Custom HTTPS relay URLs (e.g. `"https://iroh.example.com"`): custom-only `RelayMap`
/// - Mixed (e.g. `"https://iroh.example.com,default"`): custom relay(s) merged with
///   upstream default n0 relays so latency probing & automatic failover cover both.
pub fn parse_relay_mode(spec: Option<&str>) -> Result<RelayMode> {
    let raw = spec.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(RelayMode::Default);
    }
    if raw.eq_ignore_ascii_case("disabled")
        || raw.eq_ignore_ascii_case("none")
        || raw.eq_ignore_ascii_case("off")
    {
        return Ok(RelayMode::Disabled);
    }

    let mut urls: Vec<RelayUrl> = Vec::new();
    let mut include_default = false;
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if token.eq_ignore_ascii_case("default")
            || token.eq_ignore_ascii_case("n0")
            || token.eq_ignore_ascii_case("public")
        {
            include_default = true;
            continue;
        }
        if !(token.starts_with("https://") || token.starts_with("http://")) {
            bail!("invalid P2P relay URL '{token}': must start with https:// (or http://)");
        }
        let parsed = RelayUrl::from_str(token)
            .with_context(|| format!("invalid P2P relay URL '{token}'"))?;
        urls.push(parsed);
    }

    if include_default {
        for url in iroh::defaults::prod::default_relay_map().urls::<Vec<_>>() {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    if urls.is_empty() {
        return Ok(RelayMode::Default);
    }
    Ok(RelayMode::Custom(RelayMap::from_iter(urls)))
}

/// Validates a user-supplied `--p2p-relay-url` string without binding any sockets.
pub fn validate_relay_spec(spec: &str) -> Result<()> {
    let _ = parse_relay_mode(Some(spec))?;
    Ok(())
}

/// Binds a host `iroh::Endpoint` listening for `P2P_ALPN` with the given persistent
/// Ed25519 secret key, optional custom relay specification, and optional explicit UDP bind address.
pub async fn bind_host_endpoint(
    secret: [u8; 32],
    custom_relay_spec: Option<&str>,
    bind_addr: Option<std::net::SocketAddr>,
) -> Result<Endpoint> {
    let relay_mode = parse_relay_mode(custom_relay_spec)?;
    let use_minimal = matches!(relay_mode, RelayMode::Disabled);
    let mut builder = if use_minimal {
        Endpoint::builder(presets::Minimal)
    } else {
        Endpoint::builder(presets::N0)
    };
    builder = builder
        .secret_key(SecretKey::from_bytes(&secret))
        .alpns(vec![P2P_ALPN.to_vec()])
        .relay_mode(relay_mode);
    if let Some(addr) = bind_addr {
        builder = builder
            .bind_addr(addr)
            .with_context(|| format!("invalid P2P bind_addr {addr}"))?;
    }
    let endpoint = builder
        .bind()
        .await
        .context("failed binding iroh P2P endpoint")?;
    Ok(endpoint)
}

/// Writes one length-prefixed `corral.v2` binary frame onto a QUIC `SendStream`
/// in a single contiguous buffer (`[u32 BE len][raw frame]`).
pub async fn write_framed(send: &mut SendStream, raw: &[u8]) -> std::io::Result<()> {
    if raw.len() < MIN_FRAME_BYTES || raw.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid corral.v2 frame length: {}", raw.len()),
        ));
    }
    let mut buf = Vec::with_capacity(4 + raw.len());
    buf.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    buf.extend_from_slice(raw);
    send.write_all(&buf)
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string()))
}

/// Reads one length-prefixed `corral.v2` binary frame from a QUIC `RecvStream`.
///
/// Returns `Ok(None)` on clean FIN before any header bytes are read.
/// Must be driven from a dedicated sequential reader task (never inside `tokio::select!`)
/// so multi-step `read_exact` calls remain cancellation-safe.
pub async fn read_framed(recv: &mut RecvStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match recv.read(&mut len_buf[filled..]).await {
            Ok(Some(n)) => {
                filled += n;
            }
            Ok(None) => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated P2P frame length header",
                ));
            }
            Err(e) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    e.to_string(),
                ));
            }
        }
    }
    let frame_len = u32::from_be_bytes(len_buf) as usize;
    if !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&frame_len) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("P2P frame length out of bounds: {frame_len}"),
        ));
    }
    let mut body = vec![0u8; frame_len];
    recv.read_exact(&mut body)
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, e.to_string()))?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_id_is_deterministic_64_hex() {
        let seed = [0x42u8; 32];
        let a = endpoint_id_from_secret(&seed);
        let b = endpoint_id_from_secret(&seed);
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    }

    #[test]
    fn parse_relay_mode_handles_default_disabled_custom_and_merged() {
        assert!(matches!(
            parse_relay_mode(None).unwrap(),
            RelayMode::Default
        ));
        assert!(matches!(
            parse_relay_mode(Some("  ")).unwrap(),
            RelayMode::Default
        ));
        assert!(matches!(
            parse_relay_mode(Some("disabled")).unwrap(),
            RelayMode::Disabled
        ));
        let custom = parse_relay_mode(Some("https://iroh.example.com")).unwrap();
        match custom {
            RelayMode::Custom(map) => {
                let urls: Vec<String> = map
                    .urls::<Vec<_>>()
                    .into_iter()
                    .map(|u| u.to_string())
                    .collect();
                assert_eq!(urls.len(), 1);
                assert!(urls[0].starts_with("https://iroh.example.com"));
            }
            other => panic!("expected Custom, got {other:?}"),
        }
        let merged = parse_relay_mode(Some("https://iroh.example.com,default")).unwrap();
        match merged {
            RelayMode::Custom(map) => {
                let urls: Vec<String> = map
                    .urls::<Vec<_>>()
                    .into_iter()
                    .map(|u| u.to_string())
                    .collect();
                assert!(urls.len() > 1);
                assert!(urls
                    .iter()
                    .any(|u| u.starts_with("https://iroh.example.com")));
            }
            other => panic!("expected Custom merged map, got {other:?}"),
        }
        assert!(parse_relay_mode(Some("not-a-url")).is_err());
    }
}
