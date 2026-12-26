use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use rand::{rngs::SysRng, TryRng};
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

impl LayerKey {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        SysRng.try_fill_bytes(&mut bytes).expect("OS CSPRNG");
        Self(bytes)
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

    /// AEAD encrypt plaintext bound to `(layer_name, object_kind)` via AAD.
    /// Output format: `b"LYRE1" (5) || nonce (12) || ciphertext_with_tag`.
    pub fn encrypt(&self, layer_name: &str, object_kind: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
        let cipher = ChaCha20Poly1305::new((&self.0).into());
        let mut nonce_bytes = [0u8; 12];
        SysRng.try_fill_bytes(&mut nonce_bytes).expect("OS CSPRNG");
        let nonce: &Nonce = (&nonce_bytes).into();
        let aad = format!("layr:v2:{layer_name}:{object_kind}");
        let ct = cipher
            .encrypt(nonce, Payload { msg: plaintext, aad: aad.as_bytes() })
            .map_err(|_| anyhow!("AEAD encryption failed"))?;
        let mut out = Vec::with_capacity(5 + 12 + ct.len());
        out.extend_from_slice(b"LYRE1");
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// AEAD decrypt verifying `(layer_name, object_kind)` AAD binding.
    pub fn decrypt(&self, layer_name: &str, object_kind: &str, envelope: &[u8]) -> Result<Vec<u8>> {
        let Some((nonce_arr, ct)) = envelope
            .strip_prefix(b"LYRE1")
            .and_then(|rest| rest.split_first_chunk::<12>())
        else {
            bail!("invalid encrypted layer object header");
        };
        let aad = format!("layr:v2:{layer_name}:{object_kind}");
        let cipher = ChaCha20Poly1305::new((&self.0).into());
        cipher
            .decrypt(nonce_arr.into(), Payload { msg: ct, aad: aad.as_bytes() })
            .map_err(|_| anyhow!("AEAD decryption failed for layer '{layer_name}' (wrong key or tampered data)"))
    }
}

fn is_zero_u64(v: &u64) -> bool { *v == 0 }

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
            self.key_epoch, paths.join("\0"), self.peer_id, self.ephemeral_pub, self.nonce, self.ciphertext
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
    let mut eph_bytes = [0u8; 32];
    SysRng.try_fill_bytes(&mut eph_bytes).expect("OS CSPRNG");
    let eph_secret = X25519Secret::from(eph_bytes);
    let eph_pub = X25519Public::from(&eph_secret);
    let peer_pub = X25519Public::from(*peer_x25519_pub);
    let shared = eph_secret.diffie_hellman(&peer_pub);
    let kek = derive_wrap_key(shared.as_bytes(), layer_name, peer_id);

    let mut nonce_bytes = [0u8; 12];
    SysRng.try_fill_bytes(&mut nonce_bytes).expect("OS CSPRNG");
    let cipher = ChaCha20Poly1305::new((&kek).into());
    let aad = format!("layr:v2:wrap:{layer_name}:{peer_id}");
    let ct = cipher
        .encrypt(
            (&nonce_bytes).into(),
            Payload { msg: &layer_key.0, aad: aad.as_bytes() },
        )
        .map_err(|_| anyhow!("layer key wrap failed"))?;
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

pub fn unwrap_layer_key(
    wrapped: &WrappedLayerKey,
    layer_name: &str,
    my_x25519_secret: &[u8; 32],
) -> Result<LayerKey> {
    let eph_arr = decode_b64_array::<32>(&wrapped.ephemeral_pub, "wrapped layer key ephemeral_pub")?;
    let nonce_arr = decode_b64_array::<12>(&wrapped.nonce, "wrapped layer key nonce")?;
    let ct_raw = B64.decode(&wrapped.ciphertext)?;
    let secret = X25519Secret::from(*my_x25519_secret);
    let shared = secret.diffie_hellman(&X25519Public::from(eph_arr));
    let kek = derive_wrap_key(shared.as_bytes(), layer_name, &wrapped.peer_id);

    let cipher = ChaCha20Poly1305::new((&kek).into());
    let aad = format!("layr:v2:wrap:{layer_name}:{}", wrapped.peer_id);
    let pt = cipher
        .decrypt(
            (&nonce_arr).into(),
            Payload { msg: &ct_raw, aad: aad.as_bytes() },
        )
        .map_err(|_| anyhow!("failed to unwrap layer key for '{layer_name}'"))?;
    let key_bytes: [u8; 32] = pt
        .try_into()
        .map_err(|v: Vec<u8>| anyhow!("unwrapped key has invalid length {}", v.len()))?;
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

        // Decrypt handles empty plaintext and rejects malformed/truncated headers cleanly.
        let enc_empty = key.encrypt("priv", "blob", b"").unwrap();
        assert_eq!(key.decrypt("priv", "blob", &enc_empty).unwrap(), b"");
        assert!(key.decrypt("priv", "blob", b"LYRE1short").is_err());
        assert!(key.decrypt("priv", "blob", &[b"LYRE1".as_slice(), &[0u8; 12], &[0u8; 15]].concat()).is_err());
        let mut bad_magic = enc_empty.clone();
        bad_magic[0] = b'X';
        assert!(key.decrypt("priv", "blob", &bad_magic).is_err());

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
