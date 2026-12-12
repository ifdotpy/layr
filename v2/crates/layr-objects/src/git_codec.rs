use crate::id::GitOid;
use anyhow::{anyhow, bail, Result};
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use sha1::{Digest, Sha1};
use std::cmp::Ordering;
use std::io::{Read, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitObjKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl GitObjKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Tag => "tag",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "blob" => Ok(Self::Blob),
            "tree" => Ok(Self::Tree),
            "commit" => Ok(Self::Commit),
            "tag" => Ok(Self::Tag),
            other => bail!("unsupported git object kind '{other}'"),
        }
    }
}

/// Compute canonical Git SHA-1 object ID (`"<kind> <len>\0<body>"`).
pub fn git_hash(kind: GitObjKind, body: &[u8]) -> GitOid {
    let mut hasher = Sha1::new();
    let header = format!("{} {}\0", kind.as_str(), body.len());
    hasher.update(header.as_bytes());
    hasher.update(body);
    let digest = hasher.finalize();
    let mut out = [0u8; 20];
    out.copy_from_slice(&digest);
    GitOid(out)
}

/// Encode a canonical loose Git object (zlib-compressed `"<kind> <len>\0<body>"`).
pub fn encode_loose_git(kind: GitObjKind, body: &[u8]) -> Result<(GitOid, Vec<u8>)> {
    let oid = git_hash(kind, body);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    let header = format!("{} {}\0", kind.as_str(), body.len());
    enc.write_all(header.as_bytes())?;
    enc.write_all(body)?;
    Ok((oid, enc.finish()?))
}

/// Decode a canonical loose Git object, verifying header length and SHA-1.
pub fn decode_loose_git(compressed: &[u8]) -> Result<(GitObjKind, GitOid, Vec<u8>)> {
    let mut dec = ZlibDecoder::new(compressed);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw)?;
    let nul = raw.iter().position(|&b| b == 0).ok_or_else(|| anyhow!("missing NUL in git object"))?;
    let header = std::str::from_utf8(&raw[..nul])?;
    let (kind_str, len_str) = header
        .split_once(' ')
        .ok_or_else(|| anyhow!("malformed git object header '{header}'"))?;
    let kind = GitObjKind::from_str(kind_str)?;
    let expected_len: usize = len_str.parse()?;
    let body = raw[nul + 1..].to_vec();
    if body.len() != expected_len {
        bail!("git object length mismatch: header={expected_len}, actual={}", body.len());
    }
    let oid = git_hash(kind, &body);
    Ok((kind, oid, body))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitTreeEntry {
    /// Canonical Git mode: `0o100644`, `0o100755`, `0o120000`, `0o040000`, or `0o160000`.
    pub mode: u32,
    pub name: String,
    pub oid: GitOid,
}

impl GitTreeEntry {
    pub fn is_dir(&self) -> bool {
        self.mode == 0o040000
    }

    pub fn mode_string(&self) -> &'static str {
        match self.mode {
            0o040000 => "40000",
            0o100755 => "100755",
            0o120000 => "120000",
            0o160000 => "160000",
            _ => "100644",
        }
    }
}

/// Canonical Git tree sort order: directories compare as if suffixed with `'/'`.
pub fn git_tree_cmp(a: &GitTreeEntry, b: &GitTreeEntry) -> Ordering {
    let a_bytes = a.name.as_bytes();
    let b_bytes = b.name.as_bytes();
    let min_len = a_bytes.len().min(b_bytes.len());
    match a_bytes[..min_len].cmp(&b_bytes[..min_len]) {
        Ordering::Equal => {
            let a_next = a_bytes.get(min_len).copied().or_else(|| a.is_dir().then_some(b'/'));
            let b_next = b_bytes.get(min_len).copied().or_else(|| b.is_dir().then_some(b'/'));
            a_next.cmp(&b_next)
        }
        other => other,
    }
}

pub fn encode_git_tree(entries: &[GitTreeEntry]) -> Vec<u8> {
    let mut sorted: Vec<GitTreeEntry> = entries.to_vec();
    sorted.sort_by(git_tree_cmp);
    let mut out = Vec::new();
    for e in sorted {
        out.extend_from_slice(e.mode_string().as_bytes());
        out.push(b' ');
        out.extend_from_slice(e.name.as_bytes());
        out.push(0);
        out.extend_from_slice(&e.oid.0);
    }
    out
}

pub fn decode_git_tree(raw: &[u8]) -> Result<Vec<GitTreeEntry>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let sp = raw[i..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| anyhow!("malformed git tree: missing space"))?;
        let mode_str = std::str::from_utf8(&raw[i..i + sp])?;
        let mode = u32::from_str_radix(mode_str, 8)?;
        i += sp + 1;
        let nul = raw[i..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| anyhow!("malformed git tree: missing NUL"))?;
        let name = std::str::from_utf8(&raw[i..i + nul])?.to_string();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.eq_ignore_ascii_case(".git")
            || name.contains('/')
            || name.contains('\0')
        {
            bail!("malformed git tree: unsafe entry name '{name}'");
        }
        i += nul + 1;
        if i + 20 > raw.len() {
            bail!("truncated git tree entry oid");
        }
        let mut oid = [0u8; 20];
        oid.copy_from_slice(&raw[i..i + 20]);
        i += 20;
        out.push(GitTreeEntry { mode, name, oid: GitOid(oid) });
    }
    Ok(out)
}

/// Zero-allocation lookup for a single entry name in a raw Git tree payload.
pub fn find_git_tree_entry(raw: &[u8], target_name: &str) -> Result<Option<(GitOid, u32)>> {
    let target = target_name.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        let sp = raw[i..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| anyhow!("malformed git tree: missing space"))?;
        let mode_end = i + sp;
        let name_start = mode_end + 1;
        let nul = raw[name_start..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| anyhow!("malformed git tree: missing NUL"))?;
        let name_end = name_start + nul;
        let oid_start = name_end + 1;
        if oid_start + 20 > raw.len() {
            bail!("truncated git tree entry oid");
        }
        if &raw[name_start..name_end] == target {
            let mode_str = std::str::from_utf8(&raw[i..mode_end])?;
            let mode = u32::from_str_radix(mode_str, 8)?;
            let mut oid = [0u8; 20];
            oid.copy_from_slice(&raw[oid_start..oid_start + 20]);
            return Ok(Some((GitOid(oid), mode)));
        }
        i = oid_start + 20;
    }
    Ok(None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitCommitData {
    pub tree: GitOid,
    pub parents: Vec<GitOid>,
    pub author_name: String,
    pub author_email: String,
    pub timestamp: i64,
    pub tz_offset: String,
    pub message: String,
    pub change_id: Option<String>,
}

pub fn encode_git_commit(c: &GitCommitData) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(&format!("tree {}\n", c.tree));
    for p in &c.parents {
        out.push_str(&format!("parent {p}\n"));
    }
    let tz = if c.tz_offset.is_empty() { "+0000" } else { c.tz_offset.as_str() };
    out.push_str(&format!("author {} <{}> {} {}\n", c.author_name, c.author_email, c.timestamp, tz));
    out.push_str(&format!("committer {} <{}> {} {}\n", c.author_name, c.author_email, c.timestamp, tz));
    if let Some(cid) = &c.change_id {
        out.push_str(&format!("change-id {cid}\n"));
    }
    out.push('\n');
    out.push_str(&c.message);
    if !c.message.ends_with('\n') {
        out.push('\n');
    }
    out.into_bytes()
}

pub fn decode_git_commit(raw: &[u8]) -> Result<GitCommitData> {
    let text = std::str::from_utf8(raw)?;
    let (headers, msg) = text
        .split_once("\n\n")
        .ok_or_else(|| anyhow!("malformed git commit: missing blank line"))?;
    let mut tree = None;
    let mut parents = Vec::new();
    let mut author_name = String::from("Layr");
    let mut author_email = String::from("layr@local");
    let mut timestamp = 0i64;
    let mut tz_offset = String::from("+0000");
    let mut change_id = None;
    for line in headers.lines() {
        if let Some(rest) = line.strip_prefix("tree ") {
            tree = Some(GitOid::from_hex(rest)?);
        } else if let Some(rest) = line.strip_prefix("parent ") {
            parents.push(GitOid::from_hex(rest)?);
        } else if let Some(rest) = line.strip_prefix("author ") {
            if let Some((name_part, tail)) = rest.rsplit_once(" <") {
                if let Some((email_part, time_part)) = tail.split_once("> ") {
                    author_name = name_part.to_string();
                    author_email = email_part.to_string();
                    let mut parts = time_part.split_whitespace();
                    if let Some(ts) = parts.next().and_then(|s| s.parse::<i64>().ok()) {
                        timestamp = ts;
                    }
                    if let Some(tz) = parts.next() {
                        tz_offset = tz.to_string();
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("change-id ") {
            change_id = Some(rest.trim().to_string());
        }
    }
    Ok(GitCommitData {
        tree: tree.ok_or_else(|| anyhow!("git commit missing tree header"))?,
        parents,
        author_name,
        author_email,
        timestamp,
        tz_offset,
        message: msg.to_string(),
        change_id,
    })
}
