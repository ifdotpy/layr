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

/// Canonical Git object hash algorithm (`extensions.objectFormat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHashAlgo {
    #[default]
    Sha1,
    Sha256,
}

impl GitHashAlgo {
    pub const fn byte_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    pub const fn hex_len(self) -> usize {
        self.byte_len() * 2
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    pub const fn zero(self) -> GitOid {
        match self {
            Self::Sha1 => GitOid::ZERO,
            Self::Sha256 => GitOid::ZERO_SHA256,
        }
    }
}

impl fmt::Display for GitHashAlgo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical Git object ID (20-byte SHA-1 or 32-byte SHA-256) used exclusively for
/// Git-backed layers (`Layer("main")` and `--visibility git` layers, 1-to-1 with Git and GitHub).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GitOid {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl GitOid {
    pub const ZERO: Self = Self::Sha1([0u8; 20]);
    pub const ZERO_SHA256: Self = Self::Sha256([0u8; 32]);

    pub const fn zero_for(algo: GitHashAlgo) -> Self {
        algo.zero()
    }

    pub const fn algo(&self) -> GitHashAlgo {
        match self {
            Self::Sha1(_) => GitHashAlgo::Sha1,
            Self::Sha256(_) => GitHashAlgo::Sha256,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Sha1(b) => b,
            Self::Sha256(b) => b,
        }
    }

    pub const fn byte_len(&self) -> usize {
        self.algo().byte_len()
    }

    pub fn is_zero(&self) -> bool {
        self.as_bytes().iter().all(|&b| b == 0)
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        match bytes.len() {
            20 => Ok(Self::Sha1(bytes.try_into().unwrap())),
            32 => Ok(Self::Sha256(bytes.try_into().unwrap())),
            n => anyhow::bail!("invalid GitOid byte length: expected 20 (SHA-1) or 32 (SHA-256), got {n}"),
        }
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.as_bytes())
    }

    pub fn short(&self) -> String {
        self.to_hex()[..10].to_string()
    }

    pub fn bucket(&self) -> String {
        format!("{:02x}", self.as_bytes()[0])
    }

    pub fn from_hex(s: &str) -> Result<Self> {
        let s = s.trim();
        match s.len() {
            40 => {
                let mut out = [0u8; 20];
                hex::decode_to_slice(s, &mut out).map_err(|e| anyhow!("invalid GitOid hex '{s}': {e}"))?;
                Ok(Self::Sha1(out))
            }
            64 => {
                let mut out = [0u8; 32];
                hex::decode_to_slice(s, &mut out).map_err(|e| anyhow!("invalid GitOid hex '{s}': {e}"))?;
                Ok(Self::Sha256(out))
            }
            n => anyhow::bail!("invalid GitOid hex length: expected 40 (SHA-1) or 64 (SHA-256) hex chars, got {n} ('{s}')"),
        }
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitOid({})", &self.to_hex()[..10])
    }
}

impl FromStr for GitOid {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::from_hex(s)
    }
}

impl Serialize for GitOid {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for GitOid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Self::from_hex(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}
