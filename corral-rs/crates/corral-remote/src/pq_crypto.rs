//! Post-quantum end-to-end channel (`corral/remote/v3`):
//! - X-Wing hybrid KEM (`ML-KEM-768` + `X25519` + `SHA3-256`, draft-connolly-cfrg-xwing-kem)
//! - FIPS 204 `ML-DSA-65` mutual handshake authentication
//! - `HKDF-SHA256` + `ChaCha20-Poly1305` (reusing `SecureChannel`)
//!
//! Byte-for-byte compatible with Apple native `CryptoKit` (`XWingMLKEM768X25519` + `MLDSA65`).

use anyhow::{bail, Result};
use aws_lc_rs::digest::{digest as sha256_digest, SHA256};
use aws_lc_rs::hkdf::{Salt, HKDF_SHA256};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use aws_lc_rs::signature::{
    KeyPair, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING,
};
use sha3::{Digest, Sha3_256};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};

use crate::crypto::SecureChannel;

pub const XWING_PUBLIC_KEY_LEN: usize = 1184 + 32; // 1216 B
pub const XWING_CIPHERTEXT_LEN: usize = 1088 + 32; // 1120 B
pub const MLDSA65_PUBLIC_KEY_LEN: usize = 1952;
pub const MLDSA65_SIGNATURE_LEN: usize = 3309;
pub const MLDSA65_SEED_LEN: usize = 32;

const XWING_LABEL: [u8; 6] = [0x5c, 0x2e, 0x2f, 0x2f, 0x5e, 0x5c]; // "\.//^\"
const INFO_V3_D2H: &[u8] = b"corral/remote/v3 d2h";
const INFO_V3_H2D: &[u8] = b"corral/remote/v3 h2d";
const INFO_V3_HOST_AUTH: &[u8] = b"corral/remote/v3 host-auth";
const INFO_V3_DEV_AUTH: &[u8] = b"corral/remote/v3 dev-auth";

struct KeyLen32;
impl aws_lc_rs::hkdf::KeyType for KeyLen32 {
    fn len(&self) -> usize {
        32
    }
}

fn fill_random(buf: &mut [u8]) -> Result<()> {
    getrandom::getrandom(buf).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))
}

fn xwing_combiner(ss_m: &[u8], ss_x: &[u8; 32], ct_x: &[u8; 32], pk_x: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha3_256::new();
    hasher.update(ss_m);
    hasher.update(ss_x);
    hasher.update(ct_x);
    hasher.update(pk_x);
    hasher.update(XWING_LABEL);
    hasher.finalize().into()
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

/// Ephemeral or static X-Wing (`ML-KEM-768` + `X25519`) decapsulation key pair.
pub struct XWingKeyPair {
    mlkem_dk: DecapsulationKey,
    x25519_sk: [u8; 32],
    public_key: [u8; XWING_PUBLIC_KEY_LEN],
}

impl Drop for XWingKeyPair {
    fn drop(&mut self) {
        for b in &mut self.x25519_sk {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

impl XWingKeyPair {
    pub fn generate() -> Result<Self> {
        let mlkem_dk = DecapsulationKey::generate(&ML_KEM_768)
            .map_err(|_| anyhow::anyhow!("ML-KEM-768 keygen failed"))?;
        let mlkem_ek = mlkem_dk
            .encapsulation_key()
            .map_err(|_| anyhow::anyhow!("ML-KEM-768 encapsulation key failed"))?;
        let mlkem_pk_bytes = mlkem_ek
            .key_bytes()
            .map_err(|_| anyhow::anyhow!("ML-KEM-768 key_bytes failed"))?;

        let mut x25519_sk = [0u8; 32];
        fill_random(&mut x25519_sk)?;
        let x25519_pk = *X25519PublicKey::from(&X25519StaticSecret::from(x25519_sk)).as_bytes();

        let mut public_key = [0u8; XWING_PUBLIC_KEY_LEN];
        public_key[0..1184].copy_from_slice(mlkem_pk_bytes.as_ref());
        public_key[1184..1216].copy_from_slice(&x25519_pk);

        Ok(Self {
            mlkem_dk,
            x25519_sk,
            public_key,
        })
    }

    pub fn public_key_bytes(&self) -> &[u8; XWING_PUBLIC_KEY_LEN] {
        &self.public_key
    }

    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<[u8; 32]> {
        if ciphertext.len() != XWING_CIPHERTEXT_LEN {
            bail!(
                "invalid X-Wing ciphertext length {} (expected {})",
                ciphertext.len(),
                XWING_CIPHERTEXT_LEN
            );
        }
        let ct_m = &ciphertext[0..1088];
        let mut ct_x = [0u8; 32];
        ct_x.copy_from_slice(&ciphertext[1088..1120]);

        let ss_m = self
            .mlkem_dk
            .decapsulate(Ciphertext::from(ct_m))
            .map_err(|_| anyhow::anyhow!("ML-KEM-768 decapsulate failed"))?;

        let shared_x =
            X25519StaticSecret::from(self.x25519_sk).diffie_hellman(&X25519PublicKey::from(ct_x));
        if !shared_x.was_contributory() {
            bail!("X25519 peer ciphertext produced non-contributory shared secret");
        }
        let mut pk_x = [0u8; 32];
        pk_x.copy_from_slice(&self.public_key[1184..1216]);

        Ok(xwing_combiner(
            ss_m.as_ref(),
            shared_x.as_bytes(),
            &ct_x,
            &pk_x,
        ))
    }
}

/// Encapsulates a fresh shared secret to a 1216-byte X-Wing public key.
pub fn xwing_encapsulate(public_key: &[u8]) -> Result<([u8; XWING_CIPHERTEXT_LEN], [u8; 32])> {
    if public_key.len() != XWING_PUBLIC_KEY_LEN {
        bail!(
            "invalid X-Wing public key length {} (expected {})",
            public_key.len(),
            XWING_PUBLIC_KEY_LEN
        );
    }
    let ek = EncapsulationKey::new(&ML_KEM_768, &public_key[0..1184])
        .map_err(|_| anyhow::anyhow!("invalid ML-KEM-768 public key"))?;
    let (ct_m, ss_m) = ek
        .encapsulate()
        .map_err(|_| anyhow::anyhow!("ML-KEM-768 encapsulate failed"))?;

    let mut pk_x = [0u8; 32];
    pk_x.copy_from_slice(&public_key[1184..1216]);

    let mut eph_sk_bytes = [0u8; 32];
    fill_random(&mut eph_sk_bytes)?;
    let eph_sk = X25519StaticSecret::from(eph_sk_bytes);
    let ct_x = *X25519PublicKey::from(&eph_sk).as_bytes();
    let shared_x = eph_sk.diffie_hellman(&X25519PublicKey::from(pk_x));
    if !shared_x.was_contributory() {
        bail!("X25519 peer public key produced non-contributory shared secret");
    }

    let mut ct = [0u8; XWING_CIPHERTEXT_LEN];
    ct[0..1088].copy_from_slice(ct_m.as_ref());
    ct[1088..1120].copy_from_slice(&ct_x);

    let ss = xwing_combiner(ss_m.as_ref(), shared_x.as_bytes(), &ct_x, &pk_x);
    Ok((ct, ss))
}

/// Long-term FIPS 204 ML-DSA-65 identity key pair.
pub struct MlDsa65Identity {
    kp: PqdsaKeyPair,
}

impl MlDsa65Identity {
    pub fn generate() -> Result<Self> {
        let kp = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .map_err(|_| anyhow::anyhow!("ML-DSA-65 keygen failed"))?;
        Ok(Self { kp })
    }

    pub fn from_seed(seed: &[u8; MLDSA65_SEED_LEN]) -> Result<Self> {
        let kp = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed)
            .map_err(|_| anyhow::anyhow!("invalid ML-DSA-65 seed"))?;
        Ok(Self { kp })
    }

    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.kp.public_key().as_ref().to_vec()
    }

    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let mut sig = vec![0u8; MLDSA65_SIGNATURE_LEN];
        let n = self
            .kp
            .sign(msg, &mut sig)
            .map_err(|_| anyhow::anyhow!("ML-DSA-65 sign failed"))?;
        sig.truncate(n);
        Ok(sig)
    }
}

pub fn mldsa65_verify(public_key: &[u8], msg: &[u8], signature: &[u8]) -> Result<()> {
    if public_key.len() != MLDSA65_PUBLIC_KEY_LEN {
        bail!("invalid ML-DSA-65 public key length {}", public_key.len());
    }
    UnparsedPublicKey::new(&ML_DSA_65, public_key)
        .verify(msg, signature)
        .map_err(|_| anyhow::anyhow!("ML-DSA-65 signature verification failed"))
}

fn host_auth_transcript(host_xwing_pk: &[u8], device_nonce: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(INFO_V3_HOST_AUTH.len() + host_xwing_pk.len() + 32);
    out.extend_from_slice(INFO_V3_HOST_AUTH);
    out.extend_from_slice(host_xwing_pk);
    out.extend_from_slice(device_nonce);
    out
}

fn dev_auth_transcript(host_xwing_pk: &[u8], xwing_ct: &[u8], device_nonce: &[u8; 32]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(INFO_V3_DEV_AUTH.len() + host_xwing_pk.len() + xwing_ct.len() + 32);
    out.extend_from_slice(INFO_V3_DEV_AUTH);
    out.extend_from_slice(host_xwing_pk);
    out.extend_from_slice(xwing_ct);
    out.extend_from_slice(device_nonce);
    out
}

fn derive_v3_channel_keys(
    shared_secret: &[u8; 32],
    host_xwing_pk: &[u8],
    xwing_ct: &[u8],
    device_nonce: &[u8; 32],
) -> Result<([u8; 32], [u8; 32])> {
    let mut salt_in = Vec::with_capacity(host_xwing_pk.len() + xwing_ct.len() + 32);
    salt_in.extend_from_slice(host_xwing_pk);
    salt_in.extend_from_slice(xwing_ct);
    salt_in.extend_from_slice(device_nonce);
    let salt = sha256_digest(&SHA256, &salt_in);
    let d2h = hkdf_sha256_32(shared_secret, salt.as_ref(), INFO_V3_D2H)?;
    let h2d = hkdf_sha256_32(shared_secret, salt.as_ref(), INFO_V3_H2D)?;
    Ok((d2h, h2d))
}

fn peer_id_digest(mldsa_pk: &[u8]) -> [u8; 32] {
    let d = sha256_digest(&SHA256, mldsa_pk);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Host-side `corral/remote/v3` post-quantum handshake state.
pub struct PqHostHandshake {
    xwing: XWingKeyPair,
    device_nonce: [u8; 32],
}

impl PqHostHandshake {
    /// Step 1 (Host): generate ephemeral X-Wing key pair and sign `(host_xwing_pk || device_nonce)` with ML-DSA-65.
    pub fn initiate(
        host_identity: &MlDsa65Identity,
        device_nonce: [u8; 32],
    ) -> Result<(Self, [u8; XWING_PUBLIC_KEY_LEN], Vec<u8>)> {
        let xwing = XWingKeyPair::generate()?;
        let pk = *xwing.public_key_bytes();
        let transcript = host_auth_transcript(&pk, &device_nonce);
        let sig = host_identity.sign(&transcript)?;
        Ok((
            Self {
                xwing,
                device_nonce,
            },
            pk,
            sig,
        ))
    }

    /// Step 3 (Host): verify device's ML-DSA-65 signature over `(host_xwing_pk || ct || device_nonce)`,
    /// decapsulate X-Wing ciphertext, and derive bidirectional `SecureChannel`.
    pub fn finalize(
        self,
        peer_device_mldsa_pk: &[u8],
        xwing_ct: &[u8],
        device_sig: &[u8],
    ) -> Result<SecureChannel> {
        let transcript =
            dev_auth_transcript(self.xwing.public_key_bytes(), xwing_ct, &self.device_nonce);
        mldsa65_verify(peer_device_mldsa_pk, &transcript, device_sig)?;
        let ss = self.xwing.decapsulate(xwing_ct)?;
        let (d2h, h2d) = derive_v3_channel_keys(
            &ss,
            self.xwing.public_key_bytes(),
            xwing_ct,
            &self.device_nonce,
        )?;
        // Host transmits on h2d, receives on d2h
        SecureChannel::new(&h2d, &d2h, peer_id_digest(peer_device_mldsa_pk))
    }
}

/// Step 2 (Device): verify host's ML-DSA-65 signature, encapsulate X-Wing ciphertext, sign transcript,
/// and return `(xwing_ct, device_sig, SecureChannel)`.
pub fn pq_device_respond(
    device_identity: &MlDsa65Identity,
    peer_host_mldsa_pk: &[u8],
    host_xwing_pk: &[u8],
    host_sig: &[u8],
    device_nonce: [u8; 32],
) -> Result<([u8; XWING_CIPHERTEXT_LEN], Vec<u8>, SecureChannel)> {
    let h_transcript = host_auth_transcript(host_xwing_pk, &device_nonce);
    mldsa65_verify(peer_host_mldsa_pk, &h_transcript, host_sig)?;

    let (ct, ss) = xwing_encapsulate(host_xwing_pk)?;
    let d_transcript = dev_auth_transcript(host_xwing_pk, &ct, &device_nonce);
    let dev_sig = device_identity.sign(&d_transcript)?;

    let (d2h, h2d) = derive_v3_channel_keys(&ss, host_xwing_pk, &ct, &device_nonce)?;
    // Device transmits on d2h, receives on h2d
    let ch = SecureChannel::new(&d2h, &h2d, peer_id_digest(peer_host_mldsa_pk))?;
    Ok((ct, dev_sig, ch))
}

/// Version tag prefix for `corral/remote/v3` `FRAME_HELLO` payloads (disjoint from v2 64B/32B payloads).
pub const V3_HELLO_TAG: u8 = 0x03;
/// Msg 1 (Device -> Host): `[0x03] || dev_static_x25519(32) || device_nonce(32)`.
pub const V3_DEVICE_INIT_LEN: usize = 1 + 32 + 32;
/// Msg 2 (Host -> Device): `[0x03] || host_xwing_pk(1216) || host_mldsa65_sig(3309)`.
pub const V3_HOST_HELLO_LEN: usize = 1 + XWING_PUBLIC_KEY_LEN + MLDSA65_SIGNATURE_LEN;
/// Msg 3 (Device -> Host): `[0x03] || dev_mldsa65_pk(1952) || xwing_ct(1120) || dev_mldsa65_sig(3309)`.
pub const V3_DEVICE_FINISH_LEN: usize =
    1 + MLDSA65_PUBLIC_KEY_LEN + XWING_CIPHERTEXT_LEN + MLDSA65_SIGNATURE_LEN;
/// Msg 4 (Host -> Device): `[0x03]` explicit finalize ACK.
pub const V3_HOST_ACK_LEN: usize = 1;

pub fn encode_v3_device_init(dev_static_id: &[u8; 32], device_nonce: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(V3_DEVICE_INIT_LEN);
    out.push(V3_HELLO_TAG);
    out.extend_from_slice(dev_static_id);
    out.extend_from_slice(device_nonce);
    out
}

pub fn decode_v3_device_init(payload: &[u8]) -> Result<([u8; 32], [u8; 32])> {
    if payload.len() != V3_DEVICE_INIT_LEN || payload[0] != V3_HELLO_TAG {
        bail!("invalid v3 device init payload");
    }
    let mut dev_static = [0u8; 32];
    let mut nonce = [0u8; 32];
    dev_static.copy_from_slice(&payload[1..33]);
    nonce.copy_from_slice(&payload[33..65]);
    Ok((dev_static, nonce))
}

pub fn encode_v3_host_hello(host_xwing_pk: &[u8], host_sig: &[u8]) -> Result<Vec<u8>> {
    if host_xwing_pk.len() != XWING_PUBLIC_KEY_LEN {
        bail!("invalid host X-Wing public key length");
    }
    if host_sig.len() != MLDSA65_SIGNATURE_LEN {
        bail!("invalid host ML-DSA-65 signature length");
    }
    let mut out = Vec::with_capacity(V3_HOST_HELLO_LEN);
    out.push(V3_HELLO_TAG);
    out.extend_from_slice(host_xwing_pk);
    out.extend_from_slice(host_sig);
    Ok(out)
}

pub fn decode_v3_host_hello(payload: &[u8]) -> Result<(&[u8], &[u8])> {
    if payload.len() != V3_HOST_HELLO_LEN || payload[0] != V3_HELLO_TAG {
        bail!("invalid v3 host hello payload");
    }
    let pk_end = 1 + XWING_PUBLIC_KEY_LEN;
    Ok((&payload[1..pk_end], &payload[pk_end..]))
}

pub fn encode_v3_device_finish(
    dev_mldsa65_pk: &[u8],
    xwing_ct: &[u8],
    dev_sig: &[u8],
) -> Result<Vec<u8>> {
    if dev_mldsa65_pk.len() != MLDSA65_PUBLIC_KEY_LEN {
        bail!("invalid device ML-DSA-65 public key length");
    }
    if xwing_ct.len() != XWING_CIPHERTEXT_LEN {
        bail!("invalid X-Wing ciphertext length");
    }
    if dev_sig.len() != MLDSA65_SIGNATURE_LEN {
        bail!("invalid device ML-DSA-65 signature length");
    }
    let mut out = Vec::with_capacity(V3_DEVICE_FINISH_LEN);
    out.push(V3_HELLO_TAG);
    out.extend_from_slice(dev_mldsa65_pk);
    out.extend_from_slice(xwing_ct);
    out.extend_from_slice(dev_sig);
    Ok(out)
}

pub fn decode_v3_device_finish(payload: &[u8]) -> Result<(&[u8], &[u8], &[u8])> {
    if payload.len() != V3_DEVICE_FINISH_LEN || payload[0] != V3_HELLO_TAG {
        bail!("invalid v3 device finish payload");
    }
    let pk_end = 1 + MLDSA65_PUBLIC_KEY_LEN;
    let ct_end = pk_end + XWING_CIPHERTEXT_LEN;
    Ok((
        &payload[1..pk_end],
        &payload[pk_end..ct_end],
        &payload[ct_end..],
    ))
}

pub fn encode_v3_host_ack() -> [u8; V3_HOST_ACK_LEN] {
    [V3_HELLO_TAG]
}

pub fn is_v3_host_ack(payload: &[u8]) -> bool {
    payload.len() == V3_HOST_ACK_LEN && payload[0] == V3_HELLO_TAG
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xwing_and_mldsa65_v3_mutual_handshake_roundtrip_and_tamper_rejection() {
        let host_id = MlDsa65Identity::generate().unwrap();
        let dev_id = MlDsa65Identity::generate().unwrap();
        let nonce = [0x5Au8; 32];

        let (host_hs, host_pk, host_sig) = PqHostHandshake::initiate(&host_id, nonce).unwrap();
        assert_eq!(host_pk.len(), XWING_PUBLIC_KEY_LEN);
        assert_eq!(host_sig.len(), MLDSA65_SIGNATURE_LEN);

        // Tampered host signature must fail
        let mut bad_host_sig = host_sig.clone();
        bad_host_sig[0] ^= 0xFF;
        assert!(pq_device_respond(
            &dev_id,
            &host_id.public_key_bytes(),
            &host_pk,
            &bad_host_sig,
            nonce
        )
        .is_err());

        let (ct, dev_sig, mut dev_ch) = pq_device_respond(
            &dev_id,
            &host_id.public_key_bytes(),
            &host_pk,
            &host_sig,
            nonce,
        )
        .unwrap();
        assert_eq!(ct.len(), XWING_CIPHERTEXT_LEN);
        assert_eq!(dev_sig.len(), MLDSA65_SIGNATURE_LEN);

        let mut host_ch = host_hs
            .finalize(&dev_id.public_key_bytes(), &ct, &dev_sig)
            .unwrap();

        let msg1 = dev_ch.encrypt(b"post-quantum hello host").unwrap();
        assert_eq!(host_ch.decrypt(&msg1).unwrap(), b"post-quantum hello host");
        assert!(host_ch.decrypt(&msg1).is_err());

        let msg2 = host_ch.encrypt(b"post-quantum hello apple").unwrap();
        assert_eq!(dev_ch.decrypt(&msg2).unwrap(), b"post-quantum hello apple");
    }
}
