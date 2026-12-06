//! End-to-end encrypted channel (X25519 + HKDF-SHA256 + ChaCha20-Poly1305)
//! and Ed25519 relay host authentication, byte-for-byte compatible with
//! `corral.remote.crypto` (Python) and Apple CryptoKit (`Corral/apple` Swift).

use anyhow::{bail, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use data_encoding::BASE32_NOPAD;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::digest::{digest as sha256_digest, SHA256};
use ring::hkdf::{Salt, HKDF_SHA256};
use ring::signature::{Ed25519KeyPair, KeyPair};
use x25519_dalek::{PublicKey, StaticSecret};

const INFO_D2H: &[u8] = b"corral/remote/v2 d2h";
const INFO_H2D: &[u8] = b"corral/remote/v2 h2d";
const INFO_PUSH: &[u8] = b"corral/remote/v2 push";
const ROUTE_CONTEXT: &[u8] = b"corral/relay/v2 route";
const AUTH_CONTEXT: &[u8] = b"corral/relay/v2 host-auth";
const ATTACH_CONTEXT: &[u8] = b"corral/relay/v2 host-lane-attach";

struct KeyLen32;
impl ring::hkdf::KeyType for KeyLen32 {
    fn len(&self) -> usize {
        32
    }
}

fn fill_random(buf: &mut [u8]) -> Result<()> {
    getrandom::getrandom(buf).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))
}

pub fn generate_private_key_bytes() -> Result<[u8; 32]> {
    let mut raw = [0u8; 32];
    fill_random(&mut raw)?;
    Ok(raw)
}

pub fn public_key_bytes(private_key: &[u8; 32]) -> [u8; 32] {
    let secret = StaticSecret::from(*private_key);
    *PublicKey::from(&secret).as_bytes()
}

fn dh(private_key: &[u8; 32], peer_public: &[u8; 32]) -> Result<[u8; 32]> {
    let secret = StaticSecret::from(*private_key);
    let peer = PublicKey::from(*peer_public);
    let shared = secret.diffie_hellman(&peer);
    if !shared.was_contributory() {
        bail!("X25519 peer public key produced non-contributory shared secret");
    }
    Ok(*shared.as_bytes())
}

fn hkdf_sha256_32(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<[u8; 32]> {
    let prk = Salt::new(HKDF_SHA256, salt).extract(ikm);
    let info_slice = [info];
    let okm = prk
        .expand(&info_slice, KeyLen32)
        .map_err(|_| anyhow::anyhow!("HKDF expand failed"))?;
    let mut out = [0u8; 32];
    okm.fill(&mut out)
        .map_err(|_| anyhow::anyhow!("HKDF fill failed"))?;
    Ok(out)
}

/// An established bidirectional ChaCha20-Poly1305 encrypted channel.
pub struct SecureChannel {
    send_key: LessSafeKey,
    recv_key: LessSafeKey,
    send_counter: u64,
    recv_counter: u64,
    pub peer_static_public: [u8; 32],
}

impl SecureChannel {
    pub fn new(
        send_key: &[u8; 32],
        recv_key: &[u8; 32],
        peer_static_public: [u8; 32],
    ) -> Result<Self> {
        let s = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, send_key)
                .map_err(|_| anyhow::anyhow!("invalid send key"))?,
        );
        let r = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, recv_key)
                .map_err(|_| anyhow::anyhow!("invalid recv key"))?,
        );
        Ok(Self {
            send_key: s,
            recv_key: r,
            send_counter: 0,
            recv_counter: 0,
            peer_static_public,
        })
    }

    fn make_nonce(counter: u64) -> Nonce {
        let mut bytes = [0u8; 12];
        bytes[4..12].copy_from_slice(&counter.to_be_bytes());
        Nonce::assume_unique_for_key(bytes)
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        if self.send_counter == u64::MAX {
            bail!("encrypted channel nonce counter exhausted");
        }
        let counter = self.send_counter;
        self.send_counter += 1;

        let mut in_out = plaintext.to_vec();
        self.send_key
            .seal_in_place_append_tag(Self::make_nonce(counter), Aad::empty(), &mut in_out)
            .map_err(|_| anyhow::anyhow!("ChaCha20-Poly1305 seal failed"))?;

        let mut frame = Vec::with_capacity(8 + in_out.len());
        frame.extend_from_slice(&counter.to_be_bytes());
        frame.extend_from_slice(&in_out);
        Ok(frame)
    }

    pub fn decrypt(&mut self, frame: &[u8]) -> Result<Vec<u8>> {
        if frame.len() < 8 + 16 {
            bail!("ciphertext frame too short");
        }
        let mut ctr_bytes = [0u8; 8];
        ctr_bytes.copy_from_slice(&frame[..8]);
        let counter = u64::from_be_bytes(ctr_bytes);
        if counter != self.recv_counter {
            bail!("encrypted frame sequence mismatch");
        }
        if self.recv_counter == u64::MAX {
            bail!("encrypted channel recv counter exhausted");
        }

        let mut buf = frame[8..].to_vec();
        let plain = self
            .recv_key
            .open_in_place(Self::make_nonce(counter), Aad::empty(), &mut buf)
            .map_err(|_| anyhow::anyhow!("ChaCha20-Poly1305 authentication failed"))?;
        self.recv_counter += 1;
        Ok(plain.to_vec())
    }
}

/// Per-connection X25519 4-DH handshake state (implicit mutual authentication + PFS).
pub struct Handshake {
    static_private: [u8; 32],
    pub static_public: [u8; 32],
    ephemeral_private: [u8; 32],
    pub ephemeral_public: [u8; 32],
}

impl Drop for Handshake {
    fn drop(&mut self) {
        for b in &mut self.static_private {
            // SAFETY: volatile zeroization of secret key bytes on drop.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        for b in &mut self.ephemeral_private {
            // SAFETY: volatile zeroization of secret key bytes on drop.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl Handshake {
    pub fn new(static_private: [u8; 32]) -> Result<Self> {
        let ephemeral_private = generate_private_key_bytes()?;
        Ok(Self::with_ephemeral(static_private, ephemeral_private))
    }

    pub fn with_ephemeral(static_private: [u8; 32], ephemeral_private: [u8; 32]) -> Self {
        let static_public = public_key_bytes(&static_private);
        let ephemeral_public = public_key_bytes(&ephemeral_private);
        Self {
            static_private,
            static_public,
            ephemeral_private,
            ephemeral_public,
        }
    }

    /// Host side: accepts 32-byte `device_static` and 32-byte `device_eph`.
    pub fn accept(&self, device_static: &[u8; 32], device_eph: &[u8; 32]) -> Result<SecureChannel> {
        let mut ikm = [0u8; 128];
        ikm[0..32].copy_from_slice(&dh(&self.ephemeral_private, device_eph)?);
        ikm[32..64].copy_from_slice(&dh(&self.static_private, device_static)?);
        ikm[64..96].copy_from_slice(&dh(&self.static_private, device_eph)?);
        ikm[96..128].copy_from_slice(&dh(&self.ephemeral_private, device_static)?);

        let mut salt = [0u8; 64];
        salt[0..32].copy_from_slice(device_eph);
        salt[32..64].copy_from_slice(&self.ephemeral_public);

        let d2h = hkdf_sha256_32(&ikm, &salt, INFO_D2H)?;
        let h2d = hkdf_sha256_32(&ikm, &salt, INFO_H2D)?;
        SecureChannel::new(&h2d, &d2h, *device_static)
    }

    /// Device side: completes handshake with `host_static` and `host_eph`.
    pub fn complete(&self, host_static: &[u8; 32], host_eph: &[u8; 32]) -> Result<SecureChannel> {
        let mut ikm = [0u8; 128];
        ikm[0..32].copy_from_slice(&dh(&self.ephemeral_private, host_eph)?);
        ikm[32..64].copy_from_slice(&dh(&self.static_private, host_static)?);
        ikm[64..96].copy_from_slice(&dh(&self.ephemeral_private, host_static)?);
        ikm[96..128].copy_from_slice(&dh(&self.static_private, host_eph)?);

        let mut salt = [0u8; 64];
        salt[0..32].copy_from_slice(&self.ephemeral_public);
        salt[32..64].copy_from_slice(host_eph);

        let d2h = hkdf_sha256_32(&ikm, &salt, INFO_D2H)?;
        let h2d = hkdf_sha256_32(&ikm, &salt, INFO_H2D)?;
        SecureChannel::new(&d2h, &h2d, *host_static)
    }
}

/// One-shot sealed push notification payload (salt 16B || nonce 12B || ciphertext+tag).
pub fn seal_for_device(
    static_private: &[u8; 32],
    device_public: &[u8; 32],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let mut salt = [0u8; 16];
    let mut nonce_bytes = [0u8; 12];
    fill_random(&mut salt)?;
    fill_random(&mut nonce_bytes)?;
    let shared = dh(static_private, device_public)?;
    let key_bytes = hkdf_sha256_32(&shared, &salt, INFO_PUSH)?;
    let key = LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
            .map_err(|_| anyhow::anyhow!("invalid push key"))?,
    );
    let mut buf = plaintext.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::empty(),
        &mut buf,
    )
    .map_err(|_| anyhow::anyhow!("push seal failed"))?;
    let mut out = Vec::with_capacity(28 + buf.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&buf);
    Ok(out)
}

pub fn open_from_host(
    static_private: &[u8; 32],
    host_public: &[u8; 32],
    sealed: &[u8],
) -> Result<Vec<u8>> {
    if sealed.len() < 16 + 12 + 16 {
        bail!("sealed push payload too short");
    }
    let salt = &sealed[0..16];
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&sealed[16..28]);
    let shared = dh(static_private, host_public)?;
    let key_bytes = hkdf_sha256_32(&shared, salt, INFO_PUSH)?;
    let key = LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
            .map_err(|_| anyhow::anyhow!("invalid push key"))?,
    );
    let mut buf = sealed[28..].to_vec();
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            &mut buf,
        )
        .map_err(|_| anyhow::anyhow!("push authentication failed"))?;
    Ok(plain.to_vec())
}

/// Derives the lowercase unpadded base32 routing ID from the host's X25519 public key.
pub fn routing_id_from_x25519(public_key: &[u8; 32]) -> String {
    let mut input = Vec::with_capacity(ROUTE_CONTEXT.len() + 32);
    input.extend_from_slice(ROUTE_CONTEXT);
    input.extend_from_slice(public_key);
    let hash = sha256_digest(&SHA256, &input);
    BASE32_NOPAD.encode(&hash.as_ref()[..16]).to_lowercase()
}

pub fn generate_host_key_bytes() -> Result<[u8; 32]> {
    let mut seed = [0u8; 32];
    fill_random(&mut seed)?;
    Ok(seed)
}

pub fn host_public_key_bytes(seed: &[u8; 32]) -> Result<[u8; 32]> {
    let kp = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 seed"))?;
    let mut out = [0u8; 32];
    out.copy_from_slice(kp.public_key().as_ref());
    Ok(out)
}

/// Generates `X-Corral-Auth: v2.<rid>.<ts>.<nonce>.<sig>` identical to Python.
pub fn sign_host_assertion(
    seed: &[u8; 32],
    routing_id: &str,
    unix_ts: i64,
    nonce: &[u8; 16],
) -> Result<String> {
    let kp = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 seed"))?;
    let mut msg = Vec::new();
    msg.extend_from_slice(AUTH_CONTEXT);
    msg.push(b'\n');
    msg.extend_from_slice(routing_id.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(unix_ts.to_string().as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(nonce);
    let sig = kp.sign(&msg);
    Ok(format!(
        "v2.{routing_id}.{unix_ts}.{}.{}",
        URL_SAFE_NO_PAD.encode(nonce),
        URL_SAFE_NO_PAD.encode(sig.as_ref())
    ))
}

/// Generates `X-Corral-Lane-Attach: v2attach.<rid>.<node>.<gen>.<lane>.<ts>.<nonce>.<sig>`.
pub fn sign_host_lane_attach(
    seed: &[u8; 32],
    routing_id: &str,
    node_id: &str,
    generation: u64,
    lane: &str,
    unix_ts: i64,
    nonce: &[u8; 16],
) -> Result<String> {
    if node_id.is_empty() || generation == 0 {
        bail!("lane attach requires non-empty node_id and generation > 0");
    }
    let kp = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 seed"))?;
    let mut msg = Vec::new();
    msg.extend_from_slice(ATTACH_CONTEXT);
    msg.push(b'\n');
    msg.extend_from_slice(routing_id.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(node_id.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(generation.to_string().as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(lane.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(unix_ts.to_string().as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(nonce);
    let sig = kp.sign(&msg);
    Ok(format!(
        "v2attach.{routing_id}.{node_id}.{generation}.{lane}.{unix_ts}.{}.{}",
        URL_SAFE_NO_PAD.encode(nonce),
        URL_SAFE_NO_PAD.encode(sig.as_ref())
    ))
}

fn normalize_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn new_pairing_code() -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 16];
    fill_random(&mut bytes)?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect())
}

pub fn codes_equal(a: &str, b: &str) -> bool {
    let left = normalize_code(a);
    let right = normalize_code(b);
    if left.is_empty() || right.is_empty() || left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in left.bytes().zip(right.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x25519_4dh_handshake_encrypt_decrypt_and_replay_rejection() {
        let host_priv = generate_private_key_bytes().unwrap();
        let dev_priv = generate_private_key_bytes().unwrap();

        let host_hs = Handshake::new(host_priv).unwrap();
        let dev_hs = Handshake::new(dev_priv).unwrap();

        let mut host_ch = host_hs
            .accept(&dev_hs.static_public, &dev_hs.ephemeral_public)
            .unwrap();
        let mut dev_ch = dev_hs
            .complete(&host_hs.static_public, &host_hs.ephemeral_public)
            .unwrap();

        let ct1 = dev_ch.encrypt(b"hello host").unwrap();
        assert_eq!(host_ch.decrypt(&ct1).unwrap(), b"hello host");
        // Replay must be rejected
        assert!(host_ch.decrypt(&ct1).is_err());

        let ct2 = host_ch.encrypt(b"hello device").unwrap();
        assert_eq!(dev_ch.decrypt(&ct2).unwrap(), b"hello device");
    }

    #[test]
    fn push_seal_and_open_roundtrip() {
        let host_priv = generate_private_key_bytes().unwrap();
        let dev_priv = generate_private_key_bytes().unwrap();
        let host_pub = public_key_bytes(&host_priv);
        let dev_pub = public_key_bytes(&dev_priv);

        let sealed = seal_for_device(&host_priv, &dev_pub, b"turn finished").unwrap();
        let opened = open_from_host(&dev_priv, &host_pub, &sealed).unwrap();
        assert_eq!(opened, b"turn finished");
    }

    #[test]
    fn pairing_codes_normalize_and_reject_empty() {
        assert!(codes_equal("ABCD-2345", "abcd 2345"));
        assert!(!codes_equal("", ""));
        assert!(!codes_equal("ABCD", "ABCE"));
    }

    #[test]
    fn routing_id_and_ed25519_assertions_format_cleanly() {
        let pubkey = [0x42u8; 32];
        let rid = routing_id_from_x25519(&pubkey);
        assert_eq!(rid.len(), 26);
        assert!(rid
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));

        let seed = [0x11u8; 32];
        let nonce = [0x22u8; 16];
        let auth = sign_host_assertion(&seed, &rid, 1_700_000_000, &nonce).unwrap();
        assert!(auth.starts_with(&format!("v2.{rid}.1700000000.")));
        assert_eq!(auth.split('.').count(), 5);

        let attach =
            sign_host_lane_attach(&seed, &rid, "node1", 3, "bulk", 1_700_000_000, &nonce).unwrap();
        assert!(attach.starts_with(&format!("v2attach.{rid}.node1.3.bulk.1700000000.")));
        assert_eq!(attach.split('.').count(), 8);
    }
}
