//! Parsed state, line, and object identifiers.
#![forbid(unsafe_code)]

use std::fmt;
use uuid::Uuid;

macro_rules! record_id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
        pub struct $name(Uuid);
        impl $name {
            pub fn parse(text: &str) -> Result<Self, uuid::Error> {
                Uuid::parse_str(text).map(Self)
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}
record_id!(RecordId);
record_id!(ProjectId);
record_id!(MachineId);

/// An exact line UUID, distinct from a line name or state identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LineId(Uuid);

impl LineId {
    pub fn parse(text: &str) -> Result<Self, uuid::Error> {
        Uuid::parse_str(text).map(Self)
    }
}

impl fmt::Display for LineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A full state UUID, stored in canonical form for borrowed catalog lookups.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct StateId([u8; 36]);

impl StateId {
    pub fn parse(text: &str) -> Result<Self, uuid::Error> {
        let id = Uuid::parse_str(text)?;
        let mut canonical = [0; 36];
        id.hyphenated().encode_lower(&mut canonical);
        Ok(Self(canonical))
    }
    pub fn as_str(&self) -> &str {
        // Only parse constructs this private array, using UUID's ASCII formatter.
        std::str::from_utf8(&self.0).expect("UUID formatting produces ASCII")
    }
    #[must_use]
    pub fn short(&self) -> StatePrefix {
        // parse stores Uuid's canonical 36-byte ASCII form; these are digits 0..7
        // of its final 12-digit group, the existing permuted display prefix.
        StatePrefix(self.as_str()[24..31].to_owned())
    }
}

macro_rules! digest_id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub struct $name([u8; 64]);
        impl $name {
            pub fn parse(text: &str) -> Result<Self, &'static str> {
                if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                    return Err("expected 64 lowercase hexadecimal digits");
                }
                let mut canonical = [0; 64];
                canonical.copy_from_slice(text.as_bytes());
                Ok(Self(canonical))
            }
            pub fn as_str(&self) -> &str {
                // parse accepts exactly 64 lowercase ASCII hex digits; the field is private.
                std::str::from_utf8(&self.0).expect("parsed digest is ASCII")
            }
        }
    };
}
digest_id!(TreeId);
digest_id!(ViewId);

/// The exact version of a tool, as one of its probes printed it (`1.100.1`, `1.101.0-beta.4`, `12.16.1`): 1 to 64
/// bytes of ASCII letters, digits, `.`, `+` and `-`, starting with a digit. Never a range.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct ToolVersion(String);

impl ToolVersion {
    /// The version in the first line of `program`'s version output: the line itself when it is one word (one leading
    /// `v` dropped: `v26.13.1`), or the word after the program's name (`cargo 1.100.1 (3acc79c0c 2026-10-01)`).
    pub fn of(program: &str, output: &str) -> Option<ToolVersion> {
        let mut words = output.lines().next()?.split_whitespace();
        let word = match (words.next()?, words.next()) {
            (only, None) => only.strip_prefix('v').unwrap_or(only),
            (name, Some(version)) if name == program => version,
            _ => return None,
        };
        ToolVersion::try_from(word.to_owned()).ok()
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    /// The release number: exactly three decimal numbers (`1.100.1`). A pre-release (`1.101.0-beta.4`) or any other
    /// form is none.
    pub fn release(&self) -> Option<Release> {
        let mut parts = self.0.split('.').map(|n| n.bytes().all(|b| b.is_ascii_digit()).then(|| n.parse().ok()).flatten());
        let release = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(release)
    }
}

/// A release number of a tool (`[1, 100, 1]`), ordered as numbers.
pub type Release = [u32; 3];

impl TryFrom<String> for ToolVersion {
    type Error = &'static str;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        let b = text.as_bytes();
        let ok = (1..=64).contains(&b.len())
            && b[0].is_ascii_digit()
            && b.iter().all(|c| c.is_ascii_alphanumeric() || b".+-".contains(c));
        ok.then_some(ToolVersion(text)).ok_or("expected an exact tool version")
    }
}

/// The tools a command observed, by program name (`cargo`, `pnpm`): at a save they are the writer of its cache.
pub type Tools = std::collections::BTreeMap<String, ToolVersion>;

/// A display prefix, distinct from a full state identifier.
pub struct StatePrefix(String);

impl fmt::Display for StatePrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{LineId, StateId};

    #[test]
    fn a_tool_version_is_read_from_the_first_line_only() {
        use super::ToolVersion;
        let v = |p: &str, s: &str| ToolVersion::of(p, s).map(|v| v.as_str().to_owned());
        assert_eq!(v("rustc", "rustc 1.100.1 (3acc79c0c 2026-10-01)\nbinary: rustc").as_deref(), Some("1.100.1"));
        assert_eq!(v("cargo", "cargo 1.101.0-beta.4 (111443f3d 2026-11-10)").as_deref(), Some("1.101.0-beta.4"));
        assert_eq!(v("node", "v26.13.1\n").as_deref(), Some("26.13.1"));
        assert_eq!(v("pnpm", "12.16.1\n").as_deref(), Some("12.16.1"));
        // A diagnostic that holds a version is no version output.
        assert_eq!(v("pnpm", "warning: pnpm 12.16.1 is outdated\n12.23.0").as_deref(), None);
        assert_eq!(v("cargo", "rustc 1.100.1").as_deref(), None);
        assert!(ToolVersion::try_from("1.0/../x".to_owned()).is_err());
        let release = |s: &str| ToolVersion::try_from(s.to_owned()).ok().and_then(|v| v.release());
        assert_eq!(release("1.100.1"), Some([1, 100, 1]));
        assert_eq!([release("1.101.0-beta.4"), release("1.100"), release("1.100.1.2"), release("1.+1.0")], [None; 4]);
        assert!(serde_json::from_str::<ToolVersion>("\"x1\"").is_err());
        let v = serde_json::from_str::<ToolVersion>("\"1.100.1\"").map(|v| serde_json::to_string(&v).ok());
        assert_eq!(v.ok().flatten().as_deref(), Some("\"1.100.1\""), "a version is its string");
    }

    #[test]
    fn line_id_requires_a_full_uuid_and_canonicalizes_it() -> Result<(), uuid::Error> {
        assert!(LineId::parse("topic").is_err());
        assert!(LineId::parse("0011223").is_err());
        assert_eq!(LineId::parse("00112233445566778899AABBCCDDEEFF")?.to_string(), "00112233-4455-6677-8899-aabbccddeeff");
        Ok(())
    }

    #[test]
    fn short_accepts_historical_uuid_forms() -> Result<(), uuid::Error> {
        for s in [
            "00112233-4455-6677-8899-aabbccddeeff",
            "00112233445566778899AABBCCDDEEFF",
            "{00112233-4455-6677-8899-aabbccddeeff}",
            "URN:UUID:00112233-4455-6677-8899-aabbccddeeff",
        ] {
            assert_eq!(StateId::parse(s)?.short().to_string(), "aabbccd");
        }
        assert!(StateId::parse("not a uuid").is_err());
        Ok(())
    }
}

/// A 32-byte object id. Text form: 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(pub [u8; 32]);

impl ObjectId {
    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn parse(text: &str) -> Result<ObjectId, ParseObjectIdError> {
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(ParseObjectIdError(text.to_owned()));
        }
        let mut out = [0u8; 32];
        // The check above accepts exactly 32 pairs of hex digits.
        hex::decode_to_slice(text, &mut out).map_err(|_| ParseObjectIdError(text.to_owned()))?;
        Ok(ObjectId(out))
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Id({})", &self.hex()[..12])
    }
}

/// An object identifier outside the canonical lowercase hexadecimal form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseObjectIdError(String);

impl fmt::Display for ParseObjectIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "an object id has 64 lowercase hex digits: {}", self.0)
    }
}
impl std::error::Error for ParseObjectIdError {}
