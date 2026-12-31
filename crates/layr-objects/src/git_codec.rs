use crate::id::{GitHashAlgo, GitOid};
use anyhow::{Result, anyhow, bail};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use sha1::{Digest, Sha1};
use sha2::Sha256;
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

/// Compute raw SHA-256 digest of `data`.
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Compute raw digest of `data` using `algo`, wrapped as a [`GitOid`].
pub fn git_digest(algo: GitHashAlgo, data: &[u8]) -> GitOid {
    match algo {
        GitHashAlgo::Sha1 => GitOid::Sha1(sha1_digest(data)),
        GitHashAlgo::Sha256 => GitOid::Sha256(sha256_digest(data)),
    }
}

/// Compute canonical Git SHA-1 object ID (`"<kind> <len>\0<body>"`).
pub fn git_hash(kind: GitObjKind, body: &[u8]) -> GitOid {
    git_hash_with(GitHashAlgo::Sha1, kind, body)
}

/// Streaming Git object hasher supporting SHA-1 and SHA-256.
pub enum GitHasher {
    Sha1(Sha1),
    Sha256(Sha256),
}

impl GitHasher {
    pub fn new(algo: GitHashAlgo) -> Self {
        match algo {
            GitHashAlgo::Sha1 => Self::Sha1(Sha1::new()),
            GitHashAlgo::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(h) => h.update(bytes),
            Self::Sha256(h) => h.update(bytes),
        }
    }

    pub fn finalize(self) -> GitOid {
        match self {
            Self::Sha1(h) => GitOid::Sha1(h.finalize().into()),
            Self::Sha256(h) => GitOid::Sha256(h.finalize().into()),
        }
    }
}

/// Compute canonical Git object ID (`"<kind> <len>\0<body>"`) using `algo`.
pub fn git_hash_with(algo: GitHashAlgo, kind: GitObjKind, body: &[u8]) -> GitOid {
    crate::cost::add(crate::cost::Cost::ObjectBytesHashed, body.len() as u64);
    let mut hdr = [0u8; 32];
    let mut cur = std::io::Cursor::new(&mut hdr[..]);
    let _ = write!(cur, "{} {}\0", kind.as_str(), body.len());
    let n = cur.position() as usize;
    let mut hasher = GitHasher::new(algo);
    hasher.update(&hdr[..n]);
    hasher.update(body);
    hasher.finalize()
}

/// Encode a canonical loose Git object (zlib-compressed `"<kind> <len>\0<body>"`), hashing with SHA-1.
pub fn encode_loose_git(kind: GitObjKind, body: &[u8]) -> Result<(GitOid, Vec<u8>)> {
    encode_loose_git_with(GitHashAlgo::Sha1, kind, body)
}

/// Encode a canonical loose Git object (zlib-compressed `"<kind> <len>\0<body>"`), hashing with `algo`.
pub fn encode_loose_git_with(algo: GitHashAlgo, kind: GitObjKind, body: &[u8]) -> Result<(GitOid, Vec<u8>)> {
    let oid = git_hash_with(algo, kind, body);
    crate::cost::add(crate::cost::Cost::ObjectBytesTranscoded, body.len() as u64);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    let header = format!("{} {}\0", kind.as_str(), body.len());
    enc.write_all(header.as_bytes())?;
    enc.write_all(body)?;
    Ok((oid, enc.finish()?))
}

/// Decode a canonical loose Git object, verifying header length, compressed stream completeness, and SHA-1.
pub fn decode_loose_git(compressed: &[u8]) -> Result<(GitObjKind, GitOid, Vec<u8>)> {
    decode_loose_git_with(GitHashAlgo::Sha1, compressed)
}

/// Decode a canonical loose Git object, verifying header length, compressed stream completeness, and `algo` digest.
pub fn decode_loose_git_with(algo: GitHashAlgo, compressed: &[u8]) -> Result<(GitObjKind, GitOid, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut dec = ZlibDecoder::new(compressed);
    dec.read_to_end(&mut raw)?;
    if dec.total_in() as usize != compressed.len() {
        bail!("trailing bytes after zlib stream in git object");
    }
    let (header_bytes, body) = raw.split_once(|&b| b == 0).ok_or_else(|| anyhow!("missing NUL in git object"))?;
    let nul = header_bytes.len();
    let header = std::str::from_utf8(header_bytes)?;
    let (kind_str, len_str) = header.split_once(' ').ok_or_else(|| anyhow!("malformed git object header '{header}'"))?;
    let kind = GitObjKind::from_str(kind_str)?;
    if len_str.is_empty() || (len_str.len() > 1 && len_str.starts_with('0')) || !len_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("noncanonical git object length '{len_str}'");
    }
    let expected_len: usize = len_str.parse()?;
    let actual_len = body.len();
    if actual_len != expected_len {
        bail!("git object length mismatch: header={expected_len}, actual={actual_len}");
    }
    crate::cost::add(crate::cost::Cost::ObjectBytesTranscoded, actual_len as u64);
    crate::cost::add(crate::cost::Cost::ObjectBytesHashed, raw.len() as u64);
    let oid = git_digest(algo, &raw);
    raw.drain(..=nul);
    Ok((kind, oid, raw))
}

/// Stream a regular file in 64 KiB chunks to compute its canonical Git blob SHA-1 without
/// buffering the entire file in memory. Retries streaming if the file size changes mid-read.
pub fn hash_git_blob_file(path: &std::path::Path, expected_len: u64) -> Result<(GitOid, u64)> {
    hash_git_blob_file_with(GitHashAlgo::Sha1, path, expected_len)
}

/// Stream a regular file in 64 KiB chunks to compute its canonical Git blob ID using `algo`.
pub fn hash_git_blob_file_with(algo: GitHashAlgo, path: &std::path::Path, expected_len: u64) -> Result<(GitOid, u64)> {
    let mut len = expected_len;
    let mut buf = [0u8; 64 * 1024];
    for attempt in 0..3 {
        let mut f = std::fs::File::open(path)?;
        if attempt > 0 {
            len = f.metadata()?.len();
        }
        let mut hasher = GitHasher::new(algo);
        hasher.update(format!("blob {len}\0").as_bytes());
        let mut total = 0u64;
        let mut mismatch = false;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > len {
                mismatch = true;
                break;
            }
            hasher.update(&buf[..n]);
        }
        if !mismatch && total == len {
            return Ok((hasher.finalize(), total));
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
        out.extend_from_slice(e.oid.as_bytes());
    }
    out
}

/// Git names are bytes. Decode text only at the workspace/API boundary.
pub fn git_tree_entries(raw: &[u8]) -> impl Iterator<Item = Result<(&[u8], GitOid, u32)>> {
    git_tree_entries_with(GitHashAlgo::Sha1, raw)
}

/// Parse raw Git tree entries with explicit hash algorithm (`20` bytes for SHA-1, `32` for SHA-256).
pub fn git_tree_entries_with(algo: GitHashAlgo, mut raw: &[u8]) -> impl Iterator<Item = Result<(&[u8], GitOid, u32)>> {
    let oid_len = algo.byte_len();
    std::iter::from_fn(move || {
        if raw.is_empty() {
            return None;
        }
        let entry = std::mem::take(&mut raw);
        Some((|| {
            let (mode_bytes, rest) =
                entry.split_once(|&b| b == b' ').ok_or_else(|| anyhow!("malformed git tree: missing space"))?;
            let mode = u32::from_str_radix(std::str::from_utf8(mode_bytes)?, 8)?;
            let (name, after_nul) = rest.split_once(|&b| b == 0).ok_or_else(|| anyhow!("malformed git tree: missing NUL"))?;
            if matches!(name, b"" | b"." | b"..") || name.eq_ignore_ascii_case(b".git") || name.contains(&b'/') {
                bail!("malformed git tree: unsafe entry name");
            }
            let (oid, tail) = after_nul.split_at_checked(oid_len).ok_or_else(|| anyhow!("truncated git tree entry oid"))?;
            raw = tail;
            Ok((name, GitOid::from_slice(oid)?, mode))
        })())
    })
}

pub fn decode_git_tree(raw: &[u8]) -> Result<Vec<GitTreeEntry>> {
    decode_git_tree_with(GitHashAlgo::Sha1, raw)
}

pub fn decode_git_tree_with(algo: GitHashAlgo, raw: &[u8]) -> Result<Vec<GitTreeEntry>> {
    git_tree_entries_with(algo, raw)
        .map(|entry| {
            let (name, oid, mode) = entry?;
            Ok(GitTreeEntry { mode, name: std::str::from_utf8(name)?.to_owned(), oid })
        })
        .collect()
}

pub fn find_git_tree_entry(raw: &[u8], target_name: &str) -> Result<Option<(GitOid, u32)>> {
    find_git_tree_entry_with(GitHashAlgo::Sha1, raw, target_name)
}

pub fn find_git_tree_entry_with(algo: GitHashAlgo, raw: &[u8], target_name: &str) -> Result<Option<(GitOid, u32)>> {
    for entry in git_tree_entries_with(algo, raw) {
        let (name, oid, mode) = entry?;
        if name == target_name.as_bytes() {
            return Ok(Some((oid, mode)));
        }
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
    let end = raw.windows(2).position(|w| w == b"\n\n").ok_or_else(|| anyhow!("malformed git commit: missing blank line"))?;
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
                .iter()
                .any(|label| value.trim_ascii().eq_ignore_ascii_case(label));
        } else if let Some(value) = line.strip_prefix(b"change-id ") {
            change_id = Some(String::from_utf8_lossy(value.trim_ascii()).into_owned());
        }
    }

    let decode = |bytes: &[u8]| -> String {
        if latin1 { bytes.iter().copied().map(char::from).collect() } else { String::from_utf8_lossy(bytes).into_owned() }
    };
    let author = decode(author);
    let (name, email, time) = author
        .rsplit_once(" <")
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

/// Decode the target object OID and kind of a canonical Git annotated tag object.
pub fn decode_git_tag(raw: &[u8]) -> Result<(GitOid, GitObjKind)> {
    let head = raw.windows(2).position(|w| w == b"\n\n").map_or(raw, |i| &raw[..i]);
    let (mut object, mut kind) = (None, None);
    for line in head.split(|&b| b == b'\n') {
        if let Some(id) = line.strip_prefix(b"object ") {
            if object.is_some() {
                bail!("malformed git tag: duplicate object header");
            }
            object = Some(GitOid::from_hex(std::str::from_utf8(id)?)?);
        } else if let Some(ty) = line.strip_prefix(b"type ") {
            if kind.is_some() {
                bail!("malformed git tag: duplicate type header");
            }
            kind = Some(GitObjKind::from_str(std::str::from_utf8(ty)?)?);
        }
    }
    Ok((
        object.ok_or_else(|| anyhow!("git tag missing object header"))?,
        kind.ok_or_else(|| anyhow!("git tag missing type header"))?,
    ))
}

#[test]
fn git_tag_decode_parses_headers_and_rejects_malformed() {
    let raw = b"object 1111111111111111111111111111111111111111\ntype commit\ntag v1.0\ntagger T <t@e> 1 +0000\n\nrelease\n";
    assert_eq!(decode_git_tag(raw).unwrap(), (GitOid::Sha1([0x11; 20]), GitObjKind::Commit));
    let nested = b"object 2222222222222222222222222222222222222222\ntype tag\ntag outer\n";
    assert_eq!(decode_git_tag(nested).unwrap(), (GitOid::Sha1([0x22; 20]), GitObjKind::Tag));
    assert!(decode_git_tag(b"type commit\n\nhi\n").is_err());
    assert!(decode_git_tag(b"object 1111111111111111111111111111111111111111\n\nhi\n").is_err());
    assert!(decode_git_tag(b"object 1111111111111111111111111111111111111111\ntype bogus\n\n").is_err());
}

#[test]
fn git_commit_keeps_graph_strict_and_text_fallible() {
    let raw = b"tree 1111111111111111111111111111111111111111\n\
                parent 2222222222222222222222222222222222222222\n\
                parent 3333333333333333333333333333333333333333\n\
                author Jos\xe9 <mail> 123 -0530\nencoding ISO-8859-1\n\
                gpgsig x\n parent invalid\nchange-id id\n\ncaf\xe9";
    let c = decode_git_commit(raw).unwrap();
    assert_eq!(c.parents, [GitOid::Sha1([0x22; 20]), GitOid::Sha1([0x33; 20])]);
    assert_eq!(c.author_name, "José");
    assert_eq!(c.timestamp, 123);
    assert_eq!(c.tz_offset, "-0530");
    assert_eq!(c.change_id.as_deref(), Some("id"));
    assert_eq!(c.message, "café");
    let raw = b"tree 1111111111111111111111111111111111111111\nextra \xff\n\n\xff";
    assert_eq!(decode_git_commit(raw).unwrap().message, "�");
    assert!(decode_git_commit(b"tree 1111111111111111111111111111111111111111\nparent \xff\n\n").is_err());
}
