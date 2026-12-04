use layr_objects::{GitOid, LayerKey, ObjectId};
use std::fmt;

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
    InvalidVerifier,
    PermissionDenied,
    ReadOnly,
    CrossDevice,
    Stale,
    Io(String),
    Other(String),
}

pub type VfsResult<T> = std::result::Result<T, VfsError>;

impl VfsError {
    /// Convert to standard POSIX errno value for FUSE/FSKit/C-ABI shims.
    pub fn to_errno(&self) -> i32 {
        match self {
            Self::NotFound => libc::ENOENT,
            Self::AlreadyExists => libc::EEXIST,
            Self::NotDir => libc::ENOTDIR,
            Self::IsDir => libc::EISDIR,
            Self::NotEmpty => libc::ENOTEMPTY,
            Self::InvalidInput(_) | Self::InvalidCookie | Self::InvalidVerifier => libc::EINVAL,
            Self::PermissionDenied => libc::EACCES,
            Self::ReadOnly => libc::EROFS,
            Self::CrossDevice => libc::EXDEV,
            Self::Stale => libc::ESTALE,
            Self::Io(_) | Self::Other(_) => libc::EIO,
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
            Self::InvalidVerifier => f.write_str("invalid directory verifier"),
            Self::PermissionDenied => f.write_str("permission denied"),
            Self::ReadOnly => f.write_str("read-only filesystem"),
            Self::CrossDevice => f.write_str("cross-device link"),
            Self::Stale => f.write_str("stale file handle"),
            Self::Io(msg) => write!(f, "i/o error: {msg}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<std::io::Error> for VfsError {
    fn from(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::NotFound => Self::NotFound,
            std::io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::InvalidInput => Self::InvalidInput(err.to_string()),
            _ => Self::Io(err.to_string()),
        }
    }
}

impl From<anyhow::Error> for VfsError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileType {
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    EncryptedTree {
        root_tree: ObjectId,
        layer_name: String,
        key: LayerKey,
    },
}

/// One layer in a line's stacked lower layers (ordered lowest to highest priority).
#[derive(Clone, Debug)]
pub struct LayerSpec {
    pub name: String,
    pub source: LayerSource,
}

impl LayerSpec {
    pub fn git(name: impl Into<String>, root_tree: GitOid, default_mtime: i64) -> Self {
        Self {
            name: name.into(),
            source: LayerSource::GitTree {
                root_tree,
                default_mtime,
            },
        }
    }

    pub fn layr(name: impl Into<String>, root_tree: ObjectId) -> Self {
        Self {
            name: name.into(),
            source: LayerSource::LayrTree { root_tree },
        }
    }

    pub fn encrypted(name: impl Into<String>, root_tree: ObjectId, key: LayerKey) -> Self {
        let name = name.into();
        Self {
            source: LayerSource::EncryptedTree {
                root_tree,
                layer_name: name.clone(),
                key,
            },
            name,
        }
    }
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
