use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Storage / VFS backend under test. Scenarios express differences via `Caps`,
/// never by matching on `Backend` directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Plain,
    Btrfs,
    OverlayFs,
    Fuse,
    Apfs,
    FsKit,
}

/// Bitmask of filesystem / VFS capabilities used by scenario contracts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps(pub u32);

impl Caps {
    pub const NONE: Self = Self(0);
    pub const REFLINK: Self = Self(1 << 0);
    pub const SNAPSHOT: Self = Self(1 << 1);
    pub const UPPER_LAYER: Self = Self(1 << 2);
    pub const VFS_COUNTERS: Self = Self(1 << 3);
    pub const CASE_FOLD: Self = Self(1 << 4);
    pub const NEEDS_DAEMON: Self = Self(1 << 5);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl Backend {
    pub const ALL: &[(Self, &'static str)] = &[
        (Self::Plain, "plain"),
        (Self::Btrfs, "btrfs"),
        (Self::OverlayFs, "overlayfs"),
        (Self::Fuse, "fuse"),
        (Self::Apfs, "apfs"),
        (Self::FsKit, "fskit"),
    ];

    pub const fn name(self) -> &'static str {
        let mut i = 0;
        while i < Self::ALL.len() {
            if Self::ALL[i].0 as u8 == self as u8 {
                return Self::ALL[i].1;
            }
            i += 1;
        }
        "plain"
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.iter().find(|&&(_, n)| n == s).map(|&(b, _)| b)
    }

    pub const fn caps(self) -> Caps {
        match self {
            Self::Plain => Caps::NONE,
            Self::Btrfs => Caps(Caps::REFLINK.0 | Caps::SNAPSHOT.0),
            Self::OverlayFs => Caps(Caps::UPPER_LAYER.0),
            Self::Fuse => Caps(Caps::UPPER_LAYER.0 | Caps::VFS_COUNTERS.0 | Caps::NEEDS_DAEMON.0),
            Self::Apfs => Caps(Caps::REFLINK.0 | Caps::SNAPSHOT.0),
            Self::FsKit => Caps(
                Caps::REFLINK.0
                    | Caps::UPPER_LAYER.0
                    | Caps::VFS_COUNTERS.0
                    | Caps::NEEDS_DAEMON.0,
            ),
        }
    }

    /// Root directory where a `Sandbox` for this backend should place its files.
    pub fn sandbox_base_dir(self) -> PathBuf {
        let cfg = crate::TestConfig::current();
        match self {
            Self::OverlayFs => cfg
                .overlayfs_root
                .clone()
                .unwrap_or_else(std::env::temp_dir),
            _ => std::env::temp_dir(),
        }
    }

    /// Check whether this backend is genuinely usable on the current host.
    pub fn is_available(self) -> bool {
        let cfg = crate::TestConfig::current();
        match self {
            Self::Plain => true,
            Self::Btrfs => cfg!(target_os = "linux") && dir_is_btrfs(&std::env::temp_dir()),
            Self::OverlayFs => {
                cfg!(target_os = "linux")
                    && cfg
                        .overlayfs_root
                        .as_deref()
                        .is_some_and(dir_is_writable_dir)
            }
            Self::Fuse => cfg!(target_os = "linux") && fuse_is_usable(),
            Self::Apfs => cfg!(target_os = "macos") && dir_is_apfs(&std::env::temp_dir()),
            Self::FsKit => {
                cfg!(target_os = "macos")
                    && Path::new("/System/Library/Frameworks/FSKit.framework").exists()
            }
        }
    }

    /// Gate a backend test: returns `true` to run, `false` to skip locally, or panics
    /// when `TestConfig` (`--profile ci` / `--profile ci-<backend>`) requires this backend.
    pub fn require_or_skip(self) -> bool {
        if self.is_available() {
            return true;
        }
        let cfg = crate::TestConfig::current();
        if cfg.requires_backend(self) {
            panic!(
                "backend '{}' is required by strict test configuration but unavailable on this host",
                self.name()
            );
        }
        eprintln!("skipped (backend '{}' unavailable locally)", self.name());
        false
    }
}

fn dir_is_writable_dir(p: &Path) -> bool {
    if !p.is_dir() {
        return false;
    }
    let probe = p.join(format!(
        ".layr-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    if OpenOptions::new().write(true).create_new(true).open(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn fuse_is_usable() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut u: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut u) } != 0 { return false; }
        let rel = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }.to_string_lossy();
        let mut parts = rel.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse::<u32>().ok());
        if !matches!((parts.next(), parts.next()), (Some(maj), Some(min)) if (maj, min) >= (6, 6)) { return false; }
    }
    let dev_ok = OpenOptions::new().read(true).write(true).open("/dev/fuse").is_ok();
    if !dev_ok {
        return false;
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path_var).any(|d| {
        d.join("fusermount3").is_file() || d.join("fusermount").is_file()
    })
}

#[cfg(target_os = "linux")]
fn dir_is_btrfs(dir: &Path) -> bool {
    let Ok(cpath) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is NUL-terminated and `stat` is valid writable memory.
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    stat.f_type as i64 == layr_objects::fsutil::BTRFS_SUPER_MAGIC
}

#[cfg(not(target_os = "linux"))]
fn dir_is_btrfs(_dir: &Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn dir_is_apfs(dir: &Path) -> bool {
    let Ok(cpath) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is NUL-terminated and `stat` is valid writable memory.
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    name.to_str() == Ok("apfs")
}

#[cfg(not(target_os = "macos"))]
fn dir_is_apfs(_dir: &Path) -> bool {
    false
}

/// Map a lowercase backend token to `Backend`.
#[macro_export]
#[doc(hidden)]
macro_rules! __backend_variant {
    (plain) => { $crate::Backend::Plain };
    (btrfs) => { $crate::Backend::Btrfs };
    (overlayfs) => { $crate::Backend::OverlayFs };
    (fuse) => { $crate::Backend::Fuse };
    (apfs) => { $crate::Backend::Apfs };
    (fskit) => { $crate::Backend::FsKit };
}

/// Generate one snake_case `#[test]` per listed backend without needing a proc-macro crate.
/// Nextest filters select backends via `-E 'test(/::btrfs$/)'`, etc.
#[macro_export]
macro_rules! backends {
    ($fn_name:ident, [$($backend:ident),+ $(,)?], $body:ident) => {
        mod $fn_name {
            $(
                #[test]
                fn $backend() {
                    let b = $crate::__backend_variant!($backend);
                    if !b.require_or_skip() {
                        return;
                    }
                    super::$body(b);
                }
            )+
        }
    };
}
