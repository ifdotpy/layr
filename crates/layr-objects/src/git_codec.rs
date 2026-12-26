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

/// Compute raw SHA-1 digest of `data`.
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

/// Compute canonical Git SHA-1 object ID (`"<kind> <len>\0<body>"`).
pub fn git_hash(kind: GitObjKind, body: &[u8]) -> GitOid {
    let mut hdr = [0u8; 32];
    let mut cur = std::io::Cursor::new(&mut hdr[..]);
    let _ = write!(cur, "{} {}\0", kind.as_str(), body.len());
    let n = cur.position() as usize;
    let mut hasher = Sha1::new();
    hasher.update(&hdr[..n]);
    hasher.update(body);
    GitOid(hasher.finalize().into())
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

/// Decode a canonical loose Git object, verifying header length, compressed stream completeness, and SHA-1.
pub fn decode_loose_git(compressed: &[u8]) -> Result<(GitObjKind, GitOid, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut dec = ZlibDecoder::new(compressed);
    dec.read_to_end(&mut raw)?;
    if dec.total_in() as usize != compressed.len() {
        bail!("trailing bytes after zlib stream in git object");
    }
    let (header_bytes, body) = raw.split_once(|&b| b == 0).ok_or_else(|| anyhow!("missing NUL in git object"))?;
    let nul = header_bytes.len();
    let header = std::str::from_utf8(header_bytes)?;
    let (kind_str, len_str) = header
        .split_once(' ')
        .ok_or_else(|| anyhow!("malformed git object header '{header}'"))?;
    let kind = GitObjKind::from_str(kind_str)?;
    if len_str.is_empty()
        || (len_str.len() > 1 && len_str.starts_with('0'))
        || !len_str.bytes().all(|b| b.is_ascii_digit())
    {
        bail!("noncanonical git object length '{len_str}'");
    }
    let expected_len: usize = len_str.parse()?;
    let actual_len = body.len();
    if actual_len != expected_len {
        bail!("git object length mismatch: header={expected_len}, actual={actual_len}");
    }
    let digest = Sha1::digest(&raw);
    let mut oid = [0u8; 20];
    oid.copy_from_slice(&digest);
    raw.drain(..=nul);
    Ok((kind, GitOid(oid), raw))
}

/// Stream a regular file in 64 KiB chunks to compute its canonical Git blob SHA-1 without
/// buffering the entire file in memory. Retries streaming if the file size changes mid-read.
pub fn hash_git_blob_file(path: &std::path::Path, expected_len: u64) -> Result<(GitOid, u64)> {
    let mut len = expected_len;
    let mut buf = [0u8; 64 * 1024];
    for attempt in 0..3 {
        let mut f = std::fs::File::open(path)?;
        if attempt > 0 { len = f.metadata()?.len(); }
        let mut hasher = Sha1::new();
        hasher.update(format!("blob {len}\0").as_bytes());
        let mut total = 0u64;
        let mut mismatch = false;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 { break; }
            total += n as u64;
            if total > len { mismatch = true; break; }
            hasher.update(&buf[..n]);
        }
        if !mismatch && total == len {
            let digest = hasher.finalize();
            let mut out = [0u8; 20];
            out.copy_from_slice(&digest);
            return Ok((GitOid(out), total));
        }
    }
    bail!("file '{}' changed size repeatedly while hashing", path.display())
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

/// Git names are bytes. Decode text only at the workspace/API boundary.
pub fn git_tree_entries(mut raw: &[u8]) -> impl Iterator<Item = Result<(&[u8], GitOid, u32)>> {
    std::iter::from_fn(move || {
        if raw.is_empty() { return None; }
        let entry = std::mem::take(&mut raw);
        Some((|| {
            let (mode_bytes, rest) = entry.split_once(|&b| b == b' ').ok_or_else(|| anyhow!("malformed git tree: missing space"))?;
            let mode = u32::from_str_radix(std::str::from_utf8(mode_bytes)?, 8)?;
            let (name, after_nul) = rest.split_once(|&b| b == 0).ok_or_else(|| anyhow!("malformed git tree: missing NUL"))?;
            if matches!(name, b"" | b"." | b"..") || name.eq_ignore_ascii_case(b".git") || name.contains(&b'/') {
                bail!("malformed git tree: unsafe entry name");
            }
            let (oid, tail) = after_nul.split_at_checked(GitOid::LEN).ok_or_else(|| anyhow!("truncated git tree entry oid"))?;
            raw = tail;
            Ok((name, GitOid(oid.try_into()?), mode))
        })())
    })
}

pub fn decode_git_tree(raw: &[u8]) -> Result<Vec<GitTreeEntry>> {
    git_tree_entries(raw).map(|entry| {
        let (name, oid, mode) = entry?;
        Ok(GitTreeEntry { mode, name: std::str::from_utf8(name)?.to_owned(), oid })
    }).collect()
}

pub fn find_git_tree_entry(raw: &[u8], target_name: &str) -> Result<Option<(GitOid, u32)>> {
    for entry in git_tree_entries(raw) {
        let (name, oid, mode) = entry?;
        if name == target_name.as_bytes() { return Ok(Some((oid, mode))); }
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

/// Decode metadata for the index. The original bytes, including signatures, committer and
/// encoding, remain the sole source of the imported object's identity.
pub fn decode_git_commit(raw: &[u8]) -> Result<GitCommitData> {
    let end = raw.windows(2).position(|w| w == b"\n\n")
        .ok_or_else(|| anyhow!("malformed git commit: missing blank line"))?;
    let mut tree = None;
    let mut parents = Vec::new();
    let mut author = &b""[..];
    let mut latin1 = false;
    let mut change_id = None;
    for line in raw[..end].split(|&b| b == b'\n') {
        if let Some(id) = line.strip_prefix(b"tree ") {
            if tree.is_none() {
                tree = Some(GitOid::from_hex(std::str::from_utf8(id)?)?);
            }
        } else if let Some(id) = line.strip_prefix(b"parent ") {
            parents.push(GitOid::from_hex(std::str::from_utf8(id)?)?);
        } else if let Some(value) = line.strip_prefix(b"author ") {
            author = value;
        } else if let Some(value) = line.strip_prefix(b"encoding ") {
            latin1 = [b"iso-8859-1".as_slice(), b"iso8859-1", b"latin1"]
                .iter().any(|label| value.trim_ascii().eq_ignore_ascii_case(label));
        } else if let Some(value) = line.strip_prefix(b"change-id ") {
            change_id = Some(String::from_utf8_lossy(value.trim_ascii()).into_owned());
        }
    }

    let decode = |bytes: &[u8]| -> String {
        if latin1 { bytes.iter().copied().map(char::from).collect() }
        else { String::from_utf8_lossy(bytes).into_owned() }
    };
    let author = decode(author);
    let (name, email, time) = author.rsplit_once(" <")
        .and_then(|(name, tail)| tail.split_once("> ").map(|(mail, time)| (name, mail, time)))
        .unwrap_or(("Layr", "layr@local", ""));
    let mut time = time.split_ascii_whitespace();
    Ok(GitCommitData {
        tree: tree.ok_or_else(|| anyhow!("git commit missing tree header"))?,
        parents,
        author_name: name.to_owned(),
        author_email: email.to_owned(),
        timestamp: time.next().and_then(|s| s.parse().ok()).unwrap_or_default(),
        tz_offset: time.next().unwrap_or("+0000").to_owned(),
        message: decode(&raw[end + 2..]),
        change_id,
    })
}

#[test]
fn git_commit_keeps_graph_strict_and_text_fallible() {
    let raw = b"tree 1111111111111111111111111111111111111111\n\
                parent 2222222222222222222222222222222222222222\n\
                parent 3333333333333333333333333333333333333333\n\
                author Jos\xe9 <mail> 123 -0530\nencoding ISO-8859-1\n\
                gpgsig x\n parent invalid\nchange-id id\n\ncaf\xe9";
    let c = decode_git_commit(raw).unwrap();
    assert_eq!(c.parents, [GitOid([0x22; 20]), GitOid([0x33; 20])]);
    assert_eq!(c.author_name, "José");
    assert_eq!(c.timestamp, 123);
    assert_eq!(c.tz_offset, "-0530");
    assert_eq!(c.change_id.as_deref(), Some("id"));
    assert_eq!(c.message, "café");
    let raw = b"tree 1111111111111111111111111111111111111111\nextra \xff\n\n\xff";
    assert_eq!(decode_git_commit(raw).unwrap().message, "�");
    assert!(decode_git_commit(b"tree 1111111111111111111111111111111111111111\nparent \xff\n\n").is_err());
}
