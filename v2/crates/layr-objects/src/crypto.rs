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
        let raw = B64.decode(s.trim()).map_err(|e| anyhow!("invalid layer key base64: {e}"))?;
        if raw.len() != 32 {
            bail!("invalid layer key length: {}", raw.len());
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(&raw);
        Ok(Self(out))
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
        if envelope.len() < 5 + 12 + 16 || &envelope[..5] != b"LYRE1" {
            bail!("invalid encrypted layer object header");
        }
        let nonce_arr: [u8; 12] = envelope[5..17].try_into().unwrap();
        let nonce: &Nonce = (&nonce_arr).into();
        let ct = &envelope[17..];
        let aad = format!("layr:v2:{layer_name}:{object_kind}");
        let cipher = ChaCha20Poly1305::new((&self.0).into());
        cipher
            .decrypt(nonce, Payload { msg: ct, aad: aad.as_bytes() })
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
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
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
    let eph_raw = B64.decode(&wrapped.ephemeral_pub)?;
    let nonce_raw = B64.decode(&wrapped.nonce)?;
    let ct_raw = B64.decode(&wrapped.ciphertext)?;
    if eph_raw.len() != 32 || nonce_raw.len() != 12 {
        bail!("malformed wrapped layer key");
    }
    let mut eph_arr = [0u8; 32];
    eph_arr.copy_from_slice(&eph_raw);
    let secret = X25519Secret::from(*my_x25519_secret);
    let shared = secret.diffie_hellman(&X25519Public::from(eph_arr));
    let kek = derive_wrap_key(shared.as_bytes(), layer_name, &wrapped.peer_id);

    let cipher = ChaCha20Poly1305::new((&kek).into());
    let aad = format!("layr:v2:wrap:{layer_name}:{}", wrapped.peer_id);
    let nonce_arr: [u8; 12] = nonce_raw.try_into().unwrap();
    let pt = cipher
        .decrypt(
            (&nonce_arr).into(),
            Payload { msg: &ct_raw, aad: aad.as_bytes() },
        )
        .map_err(|_| anyhow!("failed to unwrap layer key for '{layer_name}'"))?;
    if pt.len() != 32 {
        bail!("unwrapped key has invalid length {}", pt.len());
    }
    let mut key_bytes = [0u8; 32];
    key_bytes.copy_from_slice(&pt);
    Ok(LayerKey(key_bytes))
}
