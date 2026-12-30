use anyhow::{Result, anyhow};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

macro_rules! impl_hex_id {
    ($name:ident, $len:literal, $short:literal) => {
        impl $name {
            pub const LEN: usize = $len;
            pub const ZERO: Self = Self([0u8; $len]);
            pub fn to_hex(&self) -> String {
                hex::encode(self.0)
            }
            pub fn short(&self) -> String {
                self.to_hex()[..$short].to_string()
            }
            pub fn bucket(&self) -> String {
                format!("{:02x}", self.0[0])
            }
            pub fn from_hex(s: &str) -> Result<Self> {
                let s = s.trim();
                let mut out = [0u8; $len];
                if s.len() != $len * 2 {
                    anyhow::bail!(
                        "invalid {} hex length: expected {} hex chars ({} bytes), got {} ('{s}')",
                        stringify!($name),
                        $len * 2,
                        $len,
                        s.len()
                    );
                }
                hex::decode_to_slice(s, &mut out).map_err(|e| anyhow!("invalid {} hex '{s}': {e}", stringify!($name)))?;
                Ok(Self(out))
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), &self.to_hex()[..$short])
            }
        }
        impl FromStr for $name {
            type Err = anyhow::Error;
            fn from_str(s: &str) -> Result<Self> {
                Self::from_hex(s)
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                s.serialize_str(&self.to_hex())
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                Self::from_hex(&String::deserialize(d)?).map_err(serde::de::Error::custom)
            }
        }
    };
}

/// 32-byte BLAKE3 content-addressed identifier used for internal chunks, trees,
/// encrypted private layer objects, caches, and attachments.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(pub [u8; 32]);
impl_hex_id!(ObjectId, 32, 12);

impl ObjectId {
    pub fn hash_bytes(data: &[u8]) -> Self {
        Self(*blake3::hash(data).as_bytes())
    }

    pub fn hash_tagged(tag: &[u8], data: &[u8]) -> Self {
        crate::cost::add(crate::cost::Cost::ObjectBytesHashed, data.len() as u64);
        let mut hasher = blake3::Hasher::new();
        hasher.update(tag);
        hasher.update(&[0u8]);
        hasher.update(data);
        Self(*hasher.finalize().as_bytes())
    }
}

/// 20-byte canonical Git SHA-1 object ID used exclusively for `Layer("main")`
/// blobs, trees, and commits (1-to-1 with Git and GitHub).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitOid(pub [u8; 20]);
impl_hex_id!(GitOid, 20, 10);
