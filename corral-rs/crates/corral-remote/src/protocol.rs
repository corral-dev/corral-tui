//! Wire protocol definitions for `corral.v2` (binary relay/WS framing +
//! `CR` raw-DEFLATE compressed payloads + JSON application envelopes matching
//! `corral.remote.protocol`).

use std::io::{Read, Write};

use anyhow::{bail, Result};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use flate2::write::DeflateEncoder;
use flate2::Compression;
use serde_json::{json, Value};

pub const SUBPROTOCOL: &str = "corral.v2";
pub const FRAME_VERSION: u8 = 2;
pub const CHANNEL_ID_LEN: usize = 16;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_UDS_BODY_BYTES: usize = 9 * 1024 * 1024;
pub const MAX_UNCOMPRESSED_BYTES: usize = 4 * 1024 * 1024;

const PAYLOAD_MAGIC: &[u8; 2] = b"CR";
const PAYLOAD_VERSION: u8 = 1;
const PAYLOAD_HEADER_BYTES: usize = 8;
const CODEC_NONE: u8 = 0;
const CODEC_DEFLATE: u8 = 1;
const COMPRESSION_THRESHOLD: usize = 1024;

// Binary v2 frame types
pub const FRAME_DEVICE_OPEN: u8 = 0x01;
pub const FRAME_DEVICE_CLOSE: u8 = 0x02;
pub const FRAME_HELLO: u8 = 0x03;
pub const FRAME_PING: u8 = 0x04;
pub const FRAME_PONG: u8 = 0x05;
pub const FRAME_PUSH: u8 = 0x06;
pub const FRAME_REGISTERED: u8 = 0x07;
pub const FRAME_LANE_ATTACHED: u8 = 0x08;
pub const FRAME_PUSH_RECEIPT: u8 = 0x09;
pub const FRAME_DATA: u8 = 0x10;

// UDS bridge opcodes: [u32 BE body_len][u8 op][16B channel_id][payload]
pub const OP_OPEN: u8 = 0x01;
pub const OP_CLOSE: u8 = 0x02;
pub const OP_FRAME: u8 = 0x03;
pub const OP_PING: u8 = 0x04;
pub const OP_PONG: u8 = 0x05;
pub const OP_READY: u8 = 0x06;

pub type ChannelId = [u8; CHANNEL_ID_LEN];

pub fn encode_frame(frame_type: u8, channel_id: &ChannelId, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + CHANNEL_ID_LEN + payload.len());
    out.push(FRAME_VERSION);
    out.push(frame_type);
    out.extend_from_slice(channel_id);
    out.extend_from_slice(payload);
    out
}

pub fn decode_frame(raw: &[u8]) -> Result<(u8, ChannelId, &[u8]), &'static str> {
    if raw.len() < 2 + CHANNEL_ID_LEN {
        return Err("frame too short");
    }
    if raw.len() > MAX_FRAME_BYTES {
        return Err("frame too large");
    }
    if raw[0] != FRAME_VERSION {
        return Err("unsupported frame version");
    }
    let mut channel_id = [0u8; CHANNEL_ID_LEN];
    channel_id.copy_from_slice(&raw[2..2 + CHANNEL_ID_LEN]);
    Ok((raw[1], channel_id, &raw[2 + CHANNEL_ID_LEN..]))
}

/// Packs an application JSON object, optionally applying raw DEFLATE (RFC 1951)
/// with the `CR` header when `compress == true` and size >= 1024 bytes.
pub fn pack(message: &Value, compress: bool) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(message)?;
    if raw.len() > MAX_UNCOMPRESSED_BYTES {
        bail!("uncompressed payload exceeds limit");
    }
    if !compress || raw.len() < COMPRESSION_THRESHOLD {
        return Ok(raw);
    }
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&raw)?;
    let encoded = enc.finish()?;
    if encoded.len() + PAYLOAD_HEADER_BYTES >= raw.len() {
        return Ok(raw);
    }
    let mut out = Vec::with_capacity(PAYLOAD_HEADER_BYTES + encoded.len());
    out.extend_from_slice(PAYLOAD_MAGIC);
    out.push(PAYLOAD_VERSION);
    out.push(CODEC_DEFLATE);
    out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    out.extend_from_slice(&encoded);
    Ok(out)
}

/// Unpacks either a `CR`-prefixed compressed payload (raw DEFLATE or zlib) or legacy raw JSON.
pub fn unpack(raw: &[u8]) -> Result<Value> {
    if !raw.starts_with(PAYLOAD_MAGIC) {
        if raw.len() > MAX_UNCOMPRESSED_BYTES {
            bail!("uncompressed payload exceeds limit");
        }
        let val: Value = serde_json::from_slice(raw)?;
        if !val.is_object() {
            bail!("application message must be a JSON object");
        }
        return Ok(val);
    }
    if raw.len() < PAYLOAD_HEADER_BYTES {
        bail!("compressed payload header truncated");
    }
    let version = raw[2];
    let codec = raw[3];
    let expected = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    if version != PAYLOAD_VERSION {
        bail!("unsupported compressed payload version: {version}");
    }
    if expected > MAX_UNCOMPRESSED_BYTES {
        bail!("decompressed payload exceeds limit");
    }
    let body = &raw[PAYLOAD_HEADER_BYTES..];
    let decoded = match codec {
        CODEC_NONE => body.to_vec(),
        CODEC_DEFLATE => {
            let mut out = Vec::with_capacity(expected);
            let ok_raw = DeflateDecoder::new(body)
                .take((MAX_UNCOMPRESSED_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .is_ok()
                && out.len() == expected;
            if ok_raw {
                out
            } else {
                out.clear();
                ZlibDecoder::new(body)
                    .take((MAX_UNCOMPRESSED_BYTES + 1) as u64)
                    .read_to_end(&mut out)?;
                out
            }
        }
        other => bail!("unsupported payload codec: {other}"),
    };
    if decoded.len() != expected {
        bail!("decompressed length mismatch");
    }
    let val: Value = serde_json::from_slice(&decoded)?;
    if !val.is_object() {
        bail!("application message must be a JSON object");
    }
    Ok(val)
}

pub fn ok_response(req_id: Value, data: Value) -> Value {
    json!({ "t": "res", "id": req_id, "ok": true, "d": data })
}

pub fn err_response(req_id: Value, code: &str, message: &str) -> Value {
    json!({
        "t": "res",
        "id": req_id,
        "ok": false,
        "e": { "code": code, "message": message }
    })
}

pub fn err_response_with_hint(req_id: Value, code: &str, message: &str, hint: &str) -> Value {
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return err_response(req_id, code, message);
    }
    json!({
        "t": "res",
        "id": req_id,
        "ok": false,
        "e": { "code": code, "message": message, "hint": trimmed }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_frame_roundtrip_preserves_type_channel_and_payload() {
        let ch = [7u8; CHANNEL_ID_LEN];
        let encoded = encode_frame(FRAME_DATA, &ch, b"hello");
        let (ft, out_ch, payload) = decode_frame(&encoded).unwrap();
        assert_eq!(ft, FRAME_DATA);
        assert_eq!(out_ch, ch);
        assert_eq!(payload, b"hello");
    }

    #[test]
    fn cr_deflate_pack_and_unpack_roundtrip() {
        let large = json!({
            "t": "res",
            "id": 9,
            "ok": true,
            "d": { "text": "hello-corral-".repeat(200) }
        });
        let packed = pack(&large, true).unwrap();
        assert!(packed.starts_with(b"CR"));
        assert!(packed.len() < serde_json::to_vec(&large).unwrap().len());
        let unpacked = unpack(&packed).unwrap();
        assert_eq!(unpacked, large);
    }

    #[test]
    fn err_response_with_hint_includes_optional_hint() {
        let with_hint = err_response_with_hint(json!(5), "unavailable", "offline", "retry later");
        assert_eq!(with_hint["e"]["hint"], "retry later");
        let without_hint = err_response_with_hint(json!(6), "unavailable", "offline", "  ");
        assert!(without_hint["e"].get("hint").is_none());
    }
}
