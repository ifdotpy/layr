use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use layr_objects::{GitOid, LayerKey, ObjectId};
use serde::{Deserialize, Serialize};
use std::{fmt, io};

/// Root inode number in every `LineVfs` and `ProjectVfs`.
pub const ROOT_INO: u64 = 1;

/// Unified POSIX-compatible VFS error type shared across FSKit, FUSE, and ProjFS adapters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    AlreadyExists,
    NotDir,
    IsDir,
    NotEmpty,
    InvalidInput(String),
    InvalidCookie,
    /// The extended attribute does not exist (`ENOATTR`).
    NoXattr,
    PermissionDenied,
    ReadOnly,
    CrossDevice,
    Busy,
    Stale,
    Io(String),
    Other(String),
}

pub type VfsResult<T> = std::result::Result<T, VfsError>;

impl VfsError {
    /// Convert to standard POSIX errno value for FUSE/FSKit/C-ABI shims.
    pub fn to_errno(&self) -> i32 {
        use libc::*;
        match self {
            Self::NotFound => ENOENT,
            Self::AlreadyExists => EEXIST,
            Self::NotDir => ENOTDIR,
            Self::IsDir => EISDIR,
            Self::NotEmpty => ENOTEMPTY,
            Self::InvalidInput(_) | Self::InvalidCookie => EINVAL,
            #[cfg(any(target_os = "linux", not(unix)))]
            Self::NoXattr => ENODATA,
            #[cfg(all(unix, not(target_os = "linux")))]
            Self::NoXattr => ENOATTR,
            Self::PermissionDenied => EACCES,
            Self::ReadOnly => EROFS,
            Self::CrossDevice => EXDEV,
            Self::Busy => EBUSY,
            #[cfg(unix)]
            Self::Stale => ESTALE,
            #[cfg(not(unix))]
            Self::Stale => 70,
            Self::Io(_) | Self::Other(_) => EIO,
        }
    }
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such file or directory"),
            Self::AlreadyExists => f.write_str("file exists"),
            Self::NotDir => f.write_str("not a directory"),
            Self::IsDir => f.write_str("is a directory"),
            Self::NotEmpty => f.write_str("directory not empty"),
            Self::InvalidInput(msg) => write!(f, "invalid argument: {msg}"),
            Self::InvalidCookie => f.write_str("invalid directory cookie"),
            Self::NoXattr => f.write_str("attribute not found"),
            Self::PermissionDenied => f.write_str("permission denied"),
            Self::ReadOnly => f.write_str("read-only filesystem"),
            Self::CrossDevice => f.write_str("cross-device link"),
            Self::Busy => f.write_str("device or resource busy"),
            Self::Stale => f.write_str("stale file handle"),
            Self::Io(msg) => write!(f, "i/o error: {msg}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<io::Error> for VfsError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::InvalidInput => Self::InvalidInput(err.to_string()),
            _ => Self::Io(err.to_string()),
        }
    }
}

impl From<anyhow::Error> for VfsError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err.to_string())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FileType {
    #[default]
    Regular,
    Directory,
    Symlink,
}

impl FileType {
    pub fn mode_type_bits(self) -> u32 {
        match self {
            Self::Regular => 0o100000,
            Self::Directory => 0o040000,
            Self::Symlink => 0o120000,
        }
    }
}

/// Virtual file attributes returned by `lookup`, `getattr`, `setattr`, `create`, `mkdir`, `symlink`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileAttr {
    pub ino: u64,
    pub generation: u64,
    pub kind: FileType,
    /// Logical POSIX permission bits (`0o7777`).
    /// Host upper files/dirs are kept writable by owner (`0o600`/`0o700`) so read-only
    /// logical modes like `0o555` or `0o444` never trigger host `EACCES`.
    pub mode: u32,
    pub size: u64,
    pub blocks: u64,
    /// For merged directories, always `1` so GNU/BSD `find` and `fts` never apply
    /// leaf-directory optimization that would skip lower subtrees.
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub ctime: i64,
    pub ctime_nsec: u32,
    pub atime: i64,
}

impl FileAttr {
    /// Full POSIX `st_mode` including file-type bits (`S_IF* | perm`).
    pub fn posix_mode(&self) -> u32 {
        self.kind.mode_type_bits() | (self.mode & 0o7777)
    }

    /// Compute 512-byte blocks purely from logical size (zero `stat()` syscalls on disk).
    #[inline]
    pub fn blocks_for_size(size: u64) -> u64 {
        size.saturating_add(511) / 512
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub mtime_nsec: Option<u32>,
    pub atime: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatFs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}

impl Default for StatFs {
    fn default() -> Self {
        Self {
            blocks: 1 << 30,
            bfree: 1 << 29,
            bavail: 1 << 29,
            files: 1 << 24,
            ffree: 1 << 23,
            bsize: 4096,
            namelen: 255,
            frsize: 4096,
        }
    }
}

/// Source tree for a read-only lower layer in a line's layer stack.
#[derive(Clone, Debug)]
pub enum LayerSource {
    /// Canonical Git tree (`Layer("main")`) stored in `ObjectPool::git/`.
    GitTree {
        root_tree: GitOid,
        /// Commit/layer timestamp (Unix seconds) used as entry mtime for Git entries.
        default_mtime: i64,
    },
    /// Unencrypted Layr `Tree` stored in `ObjectPool::blobs/`.
    LayrTree { root_tree: ObjectId },
    /// AEAD-encrypted private Layr `Tree` stored in `ObjectPool::blobs/`.
    EncryptedTree { root_tree: ObjectId, layer_name: String, key: LayerKey },
}

/// One layer in a line's stacked lower layers (ordered lowest to highest priority).
#[derive(Clone, Debug)]
pub struct LayerSpec {
    pub name: String,
    pub source: LayerSource,
}

impl LayerSpec {
    pub fn git(name: impl Into<String>, root_tree: GitOid, default_mtime: i64) -> Self {
        Self { name: name.into(), source: LayerSource::GitTree { root_tree, default_mtime } }
    }

    pub fn layr(name: impl Into<String>, root_tree: ObjectId) -> Self {
        Self { name: name.into(), source: LayerSource::LayrTree { root_tree } }
    }

    pub fn encrypted(name: impl Into<String>, root_tree: ObjectId, key: LayerKey) -> Self {
        let name = name.into();
        Self { source: LayerSource::EncryptedTree { root_tree, layer_name: name.clone(), key }, name }
    }
}

/// Target entry/inode returned by [`crate::LineVfs::rollback_with_invalidations`] and
/// [`crate::LineVfs::switch_base_clearing_paths`] so kernel VFS adapters (e.g. Linux
/// FUSE `Notifier`) can immediately purge cached dentries and pagecache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidationTarget {
    pub parent_ino: u64,
    pub name: String,
    pub ino: Option<u64>,
}

/// VFS-level write access policy enforced on mutating operations (`create`, `write`,
/// `setattr`, `mkdir`, `unlink`, `rmdir`, `rename`, `symlink`).
///
/// Evaluation order:
/// 1. If `read_only` is `true`, every write is denied (`-EROFS`).
/// 2. If any glob in `deny_write` matches `rel_path`, the write is denied (`-EROFS`).
/// 3. If `allow_write` is non-empty, only paths matching at least one `allow_write` glob
///    (plus intermediate parent directories for `mkdir`) are permitted; all others return `-EROFS`.
/// 4. Otherwise all writes are allowed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritePolicy {
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub allow_write: Vec<String>,
    #[serde(default)]
    pub deny_write: Vec<String>,
}

impl WritePolicy {
    /// Returns `true` when this policy imposes no restrictions at all.
    #[inline]
    pub fn is_unrestricted(&self) -> bool {
        !self.read_only && self.allow_write.is_empty() && self.deny_write.is_empty()
    }

    /// Compile this policy into an immutable fast-path matcher for repeated VFS checks.
    pub(crate) fn compile(&self) -> CompiledWritePolicy {
        let glob_set = |patterns: &[String]| (!patterns.is_empty()).then(|| build_glob_set(patterns));
        CompiledWritePolicy {
            policy: self.clone(),
            allow_set: glob_set(&self.allow_write),
            deny_set: glob_set(&self.deny_write),
            allow_segments: self
                .allow_write
                .iter()
                .map(|p| strip_leading_root(p).split('/').filter(|s| !s.is_empty()).map(str::to_string).collect())
                .collect(),
            deny_segments: self
                .deny_write
                .iter()
                .map(|p| strip_leading_root(p).split('/').filter(|s| !s.is_empty()).map(str::to_string).collect())
                .collect(),
        }
    }
}

/// Pre-compiled glob matcher for [`WritePolicy`] so hot-path VFS operations avoid
/// recompiling globs on every call.
#[derive(Clone, Debug)]
pub(crate) struct CompiledWritePolicy {
    policy: WritePolicy,
    allow_set: Option<GlobSet>,
    deny_set: Option<GlobSet>,
    /// Normalized path segments for each `allow_write` pattern, used to allow
    /// creating intermediate parent directories (`mkdir`) leading to an allowed glob.
    allow_segments: Vec<Vec<String>>,
    /// Normalized path segments for each `deny_write` pattern, used to block
    /// renaming a parent directory to bypass subtree `deny_write` rules.
    deny_segments: Vec<Vec<String>>,
}

impl CompiledWritePolicy {
    pub(crate) fn policy(&self) -> &WritePolicy {
        &self.policy
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.policy.read_only
    }

    pub(crate) fn is_write_allowed(&self, rel_path: &str) -> bool {
        if self.policy.read_only {
            return false;
        }
        let norm = normalize_policy_path(rel_path);
        !self.deny_set.as_ref().is_some_and(|deny| deny.is_match(norm))
            && self.allow_set.as_ref().is_none_or(|allow| allow.is_match(norm))
    }

    pub(crate) fn is_mkdir_allowed(&self, rel_path: &str) -> bool {
        if self.policy.read_only {
            return false;
        }
        let norm = normalize_policy_path(rel_path);
        let matches_dir = |set: &GlobSet| set.is_match(norm) || (!norm.is_empty() && set.is_match(format!("{norm}/")));
        !self.deny_set.as_ref().is_some_and(matches_dir)
            && self
                .allow_set
                .as_ref()
                .is_none_or(|allow| matches_dir(allow) || is_intermediate_dir_for_any(norm, &self.allow_segments))
    }

    /// Renaming a directory must not move protected `deny_write` subtrees out from under their
    /// rule, move entries into a `deny_write` subtree, or move an intermediate parent of
    /// `allow_write` containing non-allowed siblings.
    pub(crate) fn is_dir_rename_allowed(&self, old_rel: &str, new_rel: &str) -> bool {
        if self.policy.read_only {
            return false;
        }
        let (old_norm, new_norm) = (normalize_policy_path(old_rel), normalize_policy_path(new_rel));
        if is_intermediate_dir_for_any(old_norm, &self.deny_segments)
            || is_intermediate_dir_for_any(new_norm, &self.deny_segments)
        {
            return false;
        }
        self.is_write_allowed(old_norm) && self.is_write_allowed(new_norm)
    }
}

/// Trim whitespace and every leading `/` or `./`.
fn strip_leading_root(path: &str) -> &str {
    let mut s = path.trim();
    while let Some(rest) = s.strip_prefix("./").or_else(|| s.strip_prefix('/')) {
        s = rest;
    }
    s
}

fn normalize_policy_path(path: &str) -> &str {
    strip_leading_root(path).trim_end_matches('/')
}

fn build_glob_set(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    let mut add = |pat: &str| {
        if let Ok(glob) = GlobBuilder::new(pat).literal_separator(true).build() {
            builder.add(glob);
        }
    };
    for pat in patterns.iter().map(|p| strip_leading_root(p)).filter(|p| !p.is_empty()) {
        add(pat);
        // If a pattern ends with `/**` (e.g. `crates/foo/**`), also match the directory
        // prefix itself (`crates/foo`) and if it ends with `/` (e.g. `crates/foo/`), match
        // everything beneath it (`crates/foo/**`).
        if let Some(prefix) = pat.strip_suffix("/**") {
            add(prefix);
        } else if let Some(prefix) = pat.strip_suffix('/') {
            add(prefix);
            add(&format!("{prefix}/**"));
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

/// Whether `dir_path` can lead to a path that one of `patterns` matches.
fn is_intermediate_dir_for_any(dir_path: &str, patterns: &[Vec<String>]) -> bool {
    let dir_parts: Vec<_> = dir_path.split('/').filter(|s| !s.is_empty()).collect();
    !dir_parts.is_empty()
        && patterns.iter().any(|pat_parts| {
            for (dseg, pseg) in dir_parts.iter().zip(pat_parts) {
                if pseg == "**" {
                    return true;
                }
                if !segment_matches(pseg, dseg) {
                    return false;
                }
            }
            dir_parts.len() < pat_parts.len()
        })
}

fn segment_matches(pattern_seg: &str, dir_seg: &str) -> bool {
    if pattern_seg == dir_seg {
        return true;
    }
    GlobBuilder::new(pattern_seg).literal_separator(true).build().is_ok_and(|g| g.compile_matcher().is_match(dir_seg))
}

/// Current process effective UID/GID (never spoofed from `.git/index`).
#[cfg(unix)]
pub fn current_uid_gid() -> (u32, u32) {
    // SAFETY: geteuid/getegid are thread-safe POSIX syscalls with no memory arguments.
    unsafe { (libc::geteuid() as u32, libc::getegid() as u32) }
}

#[cfg(not(unix))]
pub fn current_uid_gid() -> (u32, u32) {
    (0, 0)
}

/// How `setxattr` treats an existing attribute (the FSKit `SetXattrPolicy` / `XATTR_*` flags).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XattrPolicy {
    Set,
    Create,
    Replace,
    Delete,
}
