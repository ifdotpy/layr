use anyhow::{Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{
    ChaCha20Poly1305, XChaCha20Poly1305,
    aead::{Aead, KeyInit, Payload},
};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

/// 32-byte symmetric key for encrypting a private Layer's blobs, trees, and commits.
#[derive(Clone, PartialEq, Eq)]
pub struct LayerKey(pub [u8; 32]);

impl std::fmt::Debug for LayerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LayerKey(id={})", self.key_id())
    }
}

/// Decode a strict base64 string into a fixed-size byte array of length `N`.
pub fn decode_b64_array<const N: usize>(s: &str, what: &str) -> Result<[u8; N]> {
    let raw = B64.decode(s).map_err(|e| anyhow!("invalid {what} base64: {e}"))?;
    raw.try_into().map_err(|v: Vec<u8>| anyhow!("invalid {what} length: {} (expected {N})", v.len()))
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SysRng.try_fill_bytes(&mut bytes).expect("OS CSPRNG");
    bytes
}

const ENVELOPE_V1: &[u8; 5] = b"LYRE1";
const ENVELOPE_V2: &[u8; 5] = b"LYRE2";
const AEAD_TAG_LEN: usize = 16;

/// True iff `bytes` carries a structurally valid Layr AEAD envelope header (`LYRE2` XChaCha20-Poly1305
/// or legacy `LYRE1` ChaCha20-Poly1305) with enough bytes for its nonce and 16-byte Poly1305 tag.
pub fn is_encrypted_envelope(bytes: &[u8]) -> bool {
    bytes.strip_prefix(ENVELOPE_V2).is_some_and(|rest| rest.len() >= 24 + AEAD_TAG_LEN)
        || bytes.strip_prefix(ENVELOPE_V1).is_some_and(|rest| rest.len() >= 12 + AEAD_TAG_LEN)
}

/// XChaCha20-Poly1305 encryption of `msg` bound to `aad`, under a fresh random 24-byte nonce.
fn seal_xchacha(key: &[u8; 32], aad: &str, msg: &[u8]) -> Option<([u8; 24], Vec<u8>)> {
    let nonce = random_bytes();
    let ct = XChaCha20Poly1305::new(key.into()).encrypt((&nonce).into(), Payload { msg, aad: aad.as_bytes() }).ok()?;
    Some((nonce, ct))
}

/// Reverse [`seal_xchacha`]. `None` for a wrong key, nonce or `aad`, or for tampered data.
fn unseal_xchacha(key: &[u8; 32], nonce: &[u8; 24], aad: &str, msg: &[u8]) -> Option<Vec<u8>> {
    XChaCha20Poly1305::new(key.into()).decrypt(nonce.into(), Payload { msg, aad: aad.as_bytes() }).ok()
}

/// ChaCha20-Poly1305 encryption of `msg` bound to `aad`, under a fresh random 12-byte nonce
/// (used with single-use ephemeral X25519 KEKs in [`wrap_layer_key`]).
fn seal(key: &[u8; 32], aad: &str, msg: &[u8]) -> Option<([u8; 12], Vec<u8>)> {
    let nonce = random_bytes();
    let ct = ChaCha20Poly1305::new(key.into()).encrypt((&nonce).into(), Payload { msg, aad: aad.as_bytes() }).ok()?;
    Some((nonce, ct))
}

/// Reverse [`seal`] (also used to decrypt legacy `LYRE1` envelopes). `None` for a wrong key,
/// nonce or `aad`, or for tampered data.
fn unseal(key: &[u8; 32], nonce: &[u8; 12], aad: &str, msg: &[u8]) -> Option<Vec<u8>> {
    ChaCha20Poly1305::new(key.into()).decrypt(nonce.into(), Payload { msg, aad: aad.as_bytes() }).ok()
}

impl LayerKey {
    pub fn generate() -> Self {
        Self(random_bytes())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Stable non-secret identifier for this key (first 16 hex chars of BLAKE3).
    pub fn key_id(&self) -> String {
        let h = blake3::hash(&self.0);
        hex::encode(&h.as_bytes()[..8])
    }

    pub fn to_base64(&self) -> String {
        B64.encode(self.0)
    }

    pub fn from_base64(s: &str) -> Result<Self> {
        Ok(Self(decode_b64_array(s.trim(), "layer key")?))
    }

    /// AEAD encrypt plaintext with XChaCha20-Poly1305 bound to `(layer_name, object_kind)` via AAD.
    /// Output format: `b"LYRE2" (5) || nonce (24) || ciphertext_with_tag`.
    pub fn encrypt(&self, layer_name: &str, object_kind: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
        let (nonce_bytes, ct) = seal_xchacha(&self.0, &format!("layr:v2:{layer_name}:{object_kind}"), plaintext)
            .ok_or_else(|| anyhow!("AEAD encryption failed"))?;
        let mut out = Vec::with_capacity(ENVELOPE_V2.len() + 24 + ct.len());
        out.extend_from_slice(ENVELOPE_V2);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// AEAD decrypt verifying `(layer_name, object_kind)` AAD binding.
    /// Supports current `LYRE2` (XChaCha20-Poly1305, 24-byte nonce) and legacy `LYRE1`
    /// (ChaCha20-Poly1305, 12-byte nonce) envelopes.
    pub fn decrypt(&self, layer_name: &str, object_kind: &str, envelope: &[u8]) -> Result<Vec<u8>> {
        let aad = format!("layr:v2:{layer_name}:{object_kind}");
        let plain = if let Some(rest) = envelope.strip_prefix(ENVELOPE_V2) {
            let Some((nonce_arr, ct)) = rest.split_first_chunk::<24>() else {
                bail!("invalid encrypted layer object header");
            };
            unseal_xchacha(&self.0, nonce_arr, &aad, ct)
        } else if let Some(rest) = envelope.strip_prefix(ENVELOPE_V1) {
            let Some((nonce_arr, ct)) = rest.split_first_chunk::<12>() else {
                bail!("invalid encrypted layer object header");
            };
            unseal(&self.0, nonce_arr, &aad, ct)
        } else {
            bail!("invalid encrypted layer object header");
        };
        plain.ok_or_else(|| anyhow!("AEAD decryption failed for layer '{layer_name}' (wrong key or tampered data)"))
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Layer symmetric key wrapped for a specific Peer's X25519 public key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WrappedLayerKey {
    pub peer_id: String,
    pub ephemeral_pub: String, // base64 32-byte X25519 public key
    pub nonce: String,         // base64 12-byte nonce
    pub ciphertext: String,    // base64 ChaCha20-Poly1305(32-byte layer key)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_b64: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub key_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_paths: Option<Vec<String>>,
}

impl WrappedLayerKey {
    /// True iff both signer identity and Ed25519 signature fields are populated.
    pub fn is_signed(&self) -> bool {
        self.signer_peer_id.is_some() && self.signature_b64.is_some()
    }

    /// Canonical byte payload signed by a trusted peer's Ed25519 key when creating/granting/rotating a layer key.
    /// Binds `project`, `layer_name`, `key_id`, monotonic `key_epoch`, `paths`, and the wrapped ciphertext.
    pub fn rotation_signature_payload(&self, project: &str, layer_name: &str, key_id: &str, paths: &[String]) -> String {
        format!(
            "layr:v2:keywrap-sig:{project}:{layer_name}:{key_id}:{}:{}:{}:{}:{}:{}",
            self.key_epoch,
            paths.join("\0"),
            self.peer_id,
            self.ephemeral_pub,
            self.nonce,
            self.ciphertext
        )
    }
}

fn derive_wrap_key(shared: &[u8; 32], layer_name: &str, peer_id: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"layr:v2:keywrap:");
    h.update(layer_name.as_bytes());
    h.update(b":");
    h.update(peer_id.as_bytes());
    h.update(b":");
    h.update(shared);
    h.finalize().into()
}

pub fn wrap_layer_key(
    layer_key: &LayerKey,
    layer_name: &str,
    peer_id: &str,
    peer_x25519_pub: &[u8; 32],
) -> Result<WrappedLayerKey> {
    let eph_secret = X25519Secret::from(random_bytes::<32>());
    let eph_pub = X25519Public::from(&eph_secret);
    let peer_pub = X25519Public::from(*peer_x25519_pub);
    let shared = eph_secret.diffie_hellman(&peer_pub);
    let kek = derive_wrap_key(shared.as_bytes(), layer_name, peer_id);

    let (nonce_bytes, ct) = seal(&kek, &format!("layr:v2:wrap:{layer_name}:{peer_id}"), &layer_key.0)
        .ok_or_else(|| anyhow!("layer key wrap failed"))?;
    Ok(WrappedLayerKey {
        peer_id: peer_id.to_string(),
        ephemeral_pub: B64.encode(eph_pub.as_bytes()),
        nonce: B64.encode(nonce_bytes),
        ciphertext: B64.encode(ct),
        signer_peer_id: None,
        signature_b64: None,
        key_epoch: 0,
        signed_paths: None,
    })
}

pub fn unwrap_layer_key(wrapped: &WrappedLayerKey, layer_name: &str, my_x25519_secret: &[u8; 32]) -> Result<LayerKey> {
    let eph_arr = decode_b64_array::<32>(&wrapped.ephemeral_pub, "wrapped layer key ephemeral_pub")?;
    let nonce_arr = decode_b64_array::<12>(&wrapped.nonce, "wrapped layer key nonce")?;
    let ct_raw = B64.decode(&wrapped.ciphertext)?;
    let secret = X25519Secret::from(*my_x25519_secret);
    let shared = secret.diffie_hellman(&X25519Public::from(eph_arr));
    let kek = derive_wrap_key(shared.as_bytes(), layer_name, &wrapped.peer_id);

    let pt = unseal(&kek, &nonce_arr, &format!("layr:v2:wrap:{layer_name}:{}", wrapped.peer_id), &ct_raw)
        .ok_or_else(|| anyhow!("failed to unwrap layer key for '{layer_name}'"))?;
    let key_bytes: [u8; 32] = pt.try_into().map_err(|v: Vec<u8>| anyhow!("unwrapped key has invalid length {}", v.len()))?;
    Ok(LayerKey(key_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_encoding_redaction_and_wire_payload_contract() {
        let key = LayerKey::from_bytes([7u8; 32]);
        let kid = key.key_id();
        assert_eq!(kid, hex::encode(&blake3::hash(&[7u8; 32]).as_bytes()[..8]));
        assert_ne!(kid, LayerKey::from_bytes([8u8; 32]).key_id());

        let b64 = key.to_base64();
        assert_eq!(b64, B64.encode([7u8; 32]));
        assert_eq!(LayerKey::from_base64(&format!(" {b64}\n")).unwrap(), key);
        assert!(LayerKey::from_base64(&B64.encode([7u8; 31])).is_err());
        assert!(LayerKey::from_base64(&B64.encode([7u8; 33])).is_err());

        let dbg = format!("{key:?}");
        assert_eq!(dbg, format!("LayerKey(id={kid})"));
        assert!(!dbg.contains(&b64));

        // Decrypt handles empty plaintext (LYRE2 XChaCha20-Poly1305) and rejects malformed/truncated headers cleanly.
        let enc_empty = key.encrypt("priv", "blob", b"").unwrap();
        assert!(enc_empty.starts_with(b"LYRE2"));
        assert_eq!(enc_empty.len(), 5 + 24 + 16);
        assert!(is_encrypted_envelope(&enc_empty));
        assert_eq!(key.decrypt("priv", "blob", &enc_empty).unwrap(), b"");
        assert!(key.decrypt("priv", "other", &enc_empty).is_err());
        assert!(key.decrypt("priv", "blob", b"LYRE2short").is_err());
        assert!(key.decrypt("priv", "blob", &[b"LYRE2".as_slice(), &[0u8; 24], &[0u8; 15]].concat()).is_err());
        assert!(!is_encrypted_envelope(&[b"LYRE2".as_slice(), &[0u8; 24], &[0u8; 15]].concat()));
        assert!(key.decrypt("priv", "blob", b"LYRE1short").is_err());
        assert!(key.decrypt("priv", "blob", &[b"LYRE1".as_slice(), &[0u8; 12], &[0u8; 15]].concat()).is_err());
        assert!(!is_encrypted_envelope(&[b"LYRE1".as_slice(), &[0u8; 12], &[0u8; 15]].concat()));
        let mut bad_magic = enc_empty.clone();
        bad_magic[0] = b'X';
        assert!(!is_encrypted_envelope(&bad_magic));
        assert!(key.decrypt("priv", "blob", &bad_magic).is_err());

        // Legacy LYRE1 (12-byte ChaCha20-Poly1305) envelopes remain decryptable for backward compatibility.
        let legacy_nonce = [0x55u8; 12];
        let legacy_ct = ChaCha20Poly1305::new((&key.0).into())
            .encrypt((&legacy_nonce).into(), Payload { msg: b"legacy-secret", aad: b"layr:v2:priv:blob" })
            .unwrap();
        let legacy_env = [b"LYRE1".as_slice(), &legacy_nonce, &legacy_ct].concat();
        assert!(is_encrypted_envelope(&legacy_env));
        assert_eq!(key.decrypt("priv", "blob", &legacy_env).unwrap(), b"legacy-secret");
        assert!(key.decrypt("priv", "commit", &legacy_env).is_err());

        // WrappedLayerKey: is_signed, canonical payload, and key_epoch wire omission/inclusion.
        let mut wk = WrappedLayerKey {
            peer_id: "p1".into(),
            ephemeral_pub: "eph".into(),
            nonce: "nn".into(),
            ciphertext: "ct".into(),
            signer_peer_id: None,
            signature_b64: None,
            key_epoch: 0,
            signed_paths: None,
        };
        assert!(!wk.is_signed());
        wk.signer_peer_id = Some("s1".into());
        assert!(!wk.is_signed());
        wk.signer_peer_id = None;
        wk.signature_b64 = Some("sig".into());
        assert!(!wk.is_signed());
        wk.signer_peer_id = Some("s1".into());
        assert!(wk.is_signed());

        let json0 = serde_json::to_string(&wk).unwrap();
        assert!(!json0.contains("key_epoch"), "zero key_epoch must be omitted: {json0}");
        wk.key_epoch = 2;
        let json2 = serde_json::to_string(&wk).unwrap();
        assert!(json2.contains("\"key_epoch\":2"), "nonzero key_epoch must serialize: {json2}");

        assert_eq!(
            wk.rotation_signature_payload("proj", "sec", &kid, &["a".into(), "b".into()]),
            format!("layr:v2:keywrap-sig:proj:sec:{kid}:2:a\0b:p1:eph:nn:ct"),
        );
    }

    #[test]
    fn key_wrap_known_answer_catches_broken_kdf_and_malformed_envelopes() {
        let layer_key = LayerKey::from_bytes([0xAB; 32]);
        let peer_sec = [0x22u8; 32];
        let peer_pub = *X25519Public::from(&X25519Secret::from(peer_sec)).as_bytes();
        let eph_sec = [0x11u8; 32];
        let eph_pub = *X25519Public::from(&X25519Secret::from(eph_sec)).as_bytes();
        let nonce = [0x33u8; 12];

        // Compute the expected KEK independently (cannot share a broken derive_wrap_key).
        let shared = X25519Secret::from(eph_sec).diffie_hellman(&X25519Public::from(peer_pub));
        let mut h = Sha256::new();
        h.update(b"layr:v2:keywrap:secrets:peer-a:");
        h.update(shared.as_bytes());
        let kek: [u8; 32] = h.finalize().into();
        let ct = ChaCha20Poly1305::new((&kek).into())
            .encrypt((&nonce).into(), Payload { msg: &layer_key.0, aad: b"layr:v2:wrap:secrets:peer-a" })
            .unwrap();
        let fixed = WrappedLayerKey {
            peer_id: "peer-a".into(),
            ephemeral_pub: B64.encode(eph_pub),
            nonce: B64.encode(nonce),
            ciphertext: B64.encode(&ct),
            signer_peer_id: None,
            signature_b64: None,
            key_epoch: 0,
            signed_paths: None,
        };
        assert_eq!(unwrap_layer_key(&fixed, "secrets", &peer_sec).unwrap(), layer_key);

        // Wrong recipient secret, wrong layer, wrong peer_id, and malformed field lengths all fail.
        let other_sec = [0x44u8; 32];
        assert!(unwrap_layer_key(&fixed, "secrets", &other_sec).is_err());
        assert!(unwrap_layer_key(&fixed, "other", &peer_sec).is_err());
        let mut wrong_peer = fixed.clone();
        wrong_peer.peer_id = "peer-b".into();
        assert!(unwrap_layer_key(&wrong_peer, "secrets", &peer_sec).is_err());

        let mut bad_eph = fixed.clone();
        bad_eph.ephemeral_pub = B64.encode([0u8; 31]);
        assert!(unwrap_layer_key(&bad_eph, "secrets", &peer_sec).is_err());

        let mut bad_nonce = fixed.clone();
        bad_nonce.nonce = B64.encode([0u8; 11]);
        assert!(unwrap_layer_key(&bad_nonce, "secrets", &peer_sec).is_err());

        // Plaintext length != 32 inside valid AEAD ciphertext is rejected.
        let short_ct = ChaCha20Poly1305::new((&kek).into())
            .encrypt((&nonce).into(), Payload { msg: &[0u8; 16], aad: b"layr:v2:wrap:secrets:peer-a" })
            .unwrap();
        let mut short_pt = fixed;
        short_pt.ciphertext = B64.encode(short_ct);
        assert!(unwrap_layer_key(&short_pt, "secrets", &peer_sec).is_err());

        // Live wrap_layer_key must also fail under a different recipient secret.
        let wrapped = wrap_layer_key(&layer_key, "secrets", "peer-a", &peer_pub).unwrap();
        assert_eq!(unwrap_layer_key(&wrapped, "secrets", &peer_sec).unwrap(), layer_key);
        assert!(unwrap_layer_key(&wrapped, "secrets", &other_sec).is_err());
    }
}
