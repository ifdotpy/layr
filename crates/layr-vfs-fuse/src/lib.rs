//! `layr-vfs-fuse`: Linux FUSE adapter over `layr-vfs-core` (ADR-0005).
//!
//! - On Linux: exposes [`LayrFuseFs`] (implementing `fuser::Filesystem` directly over
//!   `Arc<LineVfs>` with `--no-open`, FUSE-over-`io_uring` auto-detection + `/dev/fuse`
//!   fallback, stable `readdir`/`readdirplus` cursors, reusable thread-local read buffers,
//!   exact `forget(ino, nlookup)` forwarding, and `FUSE_HANDLE_KILLPRIV_V2` suid/sgid
//!   clearing) and [`FuseHub`] (multi-line unprivileged mount hub sharing one
//!   `Arc<TreeCache>` and one `Arc<OverlapRegistry>`).
//! - On non-Linux (macOS, etc.): provides matching [`FuseMountConfig`] and [`FuseHub`]
//!   stubs returning a clear `Unsupported on this OS (Linux FUSE only)` error so the
//!   workspace compiles and tests cleanly across platforms with zero warnings.

use layr_vfs_core::types::current_uid_gid;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Default attribute and entry cache TTL (seconds) for FUSE replies.
pub const DEFAULT_ATTR_TTL_SECS: u64 = 3600;

/// Parse `/etc/fuse.conf` contents and return `true` iff any non-comment line
/// (ignoring leading/trailing whitespace and `#...` comments) equals `user_allow_other`.
pub fn parse_fuse_conf_allow_other(content: &str) -> bool {
    content.lines().any(|line| {
        let active = match line.split_once('#') {
            Some((before, _)) => before,
            None => line,
        };
        active.trim() == "user_allow_other"
    })
}

/// Configuration for mounting a single [`layr_vfs_core::LineVfs`] via Linux FUSE.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FuseMountConfig {
    /// Target directory where the line will be mounted.
    pub mount_point: PathBuf,
    /// Allow other users to access the mount (`allow_other` + `default_permissions`).
    pub allow_other: bool,
    /// Prefer FUSE-over-`io_uring` when `/sys/module/fuse/parameters/enable_uring == "Y"`
    /// and kernel advertises `FUSE_OVER_IO_URING`; falls back cleanly to `/dev/fuse` otherwise.
    pub use_uring: bool,
    /// Negotiate `FUSE_NO_OPEN_SUPPORT` (zero-message open/release per ADR-0005 benchmarks).
    pub no_open: bool,
    /// File owner UID reported in FUSE attributes (defaults to current effective UID).
    pub uid: u32,
    /// File owner GID reported in FUSE attributes (defaults to current effective GID).
    pub gid: u32,
    /// Kernel attribute/entry cache TTL in seconds (default `3600`).
    pub attr_ttl_secs: u64,
}

impl Default for FuseMountConfig {
    fn default() -> Self {
        let (uid, gid) = current_uid_gid();
        Self {
            mount_point: PathBuf::new(),
            allow_other: false,
            use_uring: true,
            no_open: true,
            uid,
            gid,
            attr_ttl_secs: DEFAULT_ATTR_TTL_SECS,
        }
    }
}

impl FuseMountConfig {
    /// Create a [`FuseMountConfig`] for `mount_point` with ADR-0005 defaults
    /// (`use_uring = true`, `no_open = true`, `attr_ttl_secs = 3600`, current effective UID/GID).
    pub fn new(mount_point: impl AsRef<Path>) -> Self {
        Self {
            mount_point: mount_point.as_ref().to_path_buf(),
            ..Self::default()
        }
    }
}

/// Outcome of a transactional [`FuseHub::unmount_line_checked`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmountStatus {
    /// Mount was detached from the namespace and its `LineVfs` was closed & synced.
    Detached { token_checked: bool },
    /// Line was not mounted in this hub.
    NotMounted,
    /// `expected_token` no longer matched (concurrent writes occurred); mount stays live.
    Stale,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(not(target_os = "linux"))]
mod stub;
#[cfg(not(target_os = "linux"))]
pub use stub::*;

#[cfg(test)]
mod tests {
    use super::*;
    use layr_vfs_core::{OverlapRegistry, TreeCache};
    use std::sync::Arc;

    #[test]
    fn parse_fuse_conf_allow_other_handles_comments_and_options() {
        // Commented-out directive
        assert!(!parse_fuse_conf_allow_other("#user_allow_other\n"));
        assert!(!parse_fuse_conf_allow_other("  # user_allow_other\n"));
        assert!(!parse_fuse_conf_allow_other(
            "# Set the maximum number of FUSE mounts\n#mount_max = 1000\n#user_allow_other\n"
        ));

        // Uncommented directive (plain, with surrounding whitespace, and CRLF)
        assert!(parse_fuse_conf_allow_other("user_allow_other\n"));
        assert!(parse_fuse_conf_allow_other("  \t user_allow_other  \r\n"));
        assert!(parse_fuse_conf_allow_other(
            "mount_max = 1000\nuser_allow_other\n"
        ));

        // Inline comment
        assert!(parse_fuse_conf_allow_other("user_allow_other # ok\n"));
        assert!(parse_fuse_conf_allow_other("  user_allow_other#ok\n"));

        // Unrelated options / empty / near-matches
        assert!(!parse_fuse_conf_allow_other(""));
        assert!(!parse_fuse_conf_allow_other("mount_max = 1000\n"));
        assert!(!parse_fuse_conf_allow_other("user_allow_other = 1\n"));
        assert!(!parse_fuse_conf_allow_other("user_allow_other_extra\n"));
        assert!(!parse_fuse_conf_allow_other("allow_other\n"));
    }

    #[test]
    fn config_defaults_and_json_roundtrip() {
        let cfg = FuseMountConfig::new("/tmp/layr-line-a");
        assert_eq!(cfg.mount_point, PathBuf::from("/tmp/layr-line-a"));
        assert!(!cfg.allow_other);
        assert!(cfg.use_uring);
        assert!(cfg.no_open);
        assert_eq!(cfg.attr_ttl_secs, 3600);
        let (uid, gid) = current_uid_gid();
        assert_eq!(cfg.uid, uid);
        assert_eq!(cfg.gid, gid);

        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: FuseMountConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn hub_shares_tree_cache_and_overlap_registry() {
        let tc = Arc::new(TreeCache::new());
        let reg = Arc::new(OverlapRegistry::new());
        let hub = FuseHub::new(tc.clone(), reg.clone());

        assert!(Arc::ptr_eq(hub.tree_cache(), &tc));
        assert!(Arc::ptr_eq(hub.overlap_registry(), &reg));
        assert!(hub.list_mounted().is_empty());
        assert!(hub.get_line("alpha").is_none());

        reg.mark_dirty("alpha", "src/lib.rs");
        reg.mark_dirty("beta", "src/lib.rs");
        assert_eq!(
            hub.overlaps_for("alpha"),
            vec![("beta".to_string(), vec!["src/lib.rs".to_string()])]
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_stub_returns_clear_unsupported_error() {
        use layr_objects::ObjectPool;
        use layr_vfs_core::{LineConfig, LineVfs};

        let dir = std::env::temp_dir().join(format!(
            "layr-vfs-fuse-stub-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let hub = FuseHub::with_defaults();
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "stub-line",
                dir.join("state"),
                pool,
                hub.tree_cache().clone(),
                Vec::new(),
                1_700_000_000,
            ))
            .unwrap(),
        );

        assert!(!fuse_uring_available());

        let err = hub
            .mount_line("stub-line", vfs, FuseMountConfig::new(dir.join("mnt")))
            .unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );

        let err = hub.unmount_line("stub-line").unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );
        let err = hub.unmount_line_checked("stub-line", None).unwrap_err();
        assert!(err.to_string().contains("Unsupported on this OS"), "unexpected error: {err}");

        let err = hub.fsmonitor_since("stub-line", 0).unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );

        let err = hub.fsmonitor_query_v2("stub-line", "layr:0").unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );

        let err = hub.checkpoint_line("stub-line", "cp0").unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );

        let err = hub.rollback_line("stub-line", 0).unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );

        let err = hub
            .switch_base_line("stub-line", Vec::new(), None, true, &[])
            .unwrap_err();
        assert!(
            err.to_string().contains("Unsupported on this OS"),
            "unexpected error: {err}"
        );

        hub.unmount_all().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
