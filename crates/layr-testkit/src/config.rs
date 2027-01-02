use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Deserialize;

use crate::Backend;

/// Single typed configuration for Layr v2 test suites.
///
/// Loaded once from `.config/testkit.toml` (located via runtime `CARGO_MANIFEST_DIR`
/// for `cargo-nextest --workspace-remap` support, falling back to the compile-time path).
/// Standard Rust/nextest signals:
/// - `cargo nextest run --profile ci` (`NEXTEST_PROFILE=ci`) -> strict mode.
/// - `cargo nextest run --profile ci-<backend>` -> strict mode + requires `<backend>`.
/// - `UPDATE_EXPECT=1` -> update golden files and generated README tables.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestConfig {
    /// Directory for disk-cached content templates (default: `$TMPDIR/layr-testkit/tpl`).
    pub template_cache_dir: Option<PathBuf>,
    /// Pre-mounted OverlayFS test root when running OverlayFS backend tests.
    pub overlayfs_root: Option<PathBuf>,
    /// Backends that must be available (never skipped) when `strict` is enabled.
    #[serde(default)]
    pub required_backends: Vec<Backend>,
    /// If true, missing required backends or tools fail instead of skipping locally.
    #[serde(default)]
    pub strict: bool,
    /// If true, golden files and generated README tables are updated in place.
    /// Controlled exclusively via `UPDATE_EXPECT=1` (cannot be committed in `testkit.toml`).
    #[serde(skip)]
    pub update_expect: bool,
    /// Active when running under `NEXTEST_PROFILE=ci-tmpfs` (requires untrusted-ctime `$TMPDIR`).
    #[serde(skip)]
    pub tmpfs_lane: bool,
    /// Active when running under `NEXTEST_PROFILE=ci-node` (requires privileged `layr-node-daemon`).
    #[serde(skip)]
    pub node_lane: bool,
}

static CACHED_CONFIG: OnceLock<TestConfig> = OnceLock::new();

impl TestConfig {
    /// Return the cached `TestConfig` for this process.
    pub fn current() -> &'static Self {
        CACHED_CONFIG.get_or_init(Self::load_fresh)
    }

    fn load_fresh() -> Self {
        let mut cfg = load_toml_from_workspace();
        if let Ok(profile) = std::env::var("NEXTEST_PROFILE") {
            if profile == "ci" {
                cfg.strict = true;
            } else if profile == "ci-tmpfs" {
                cfg.strict = true;
                cfg.tmpfs_lane = true;
            } else if profile == "ci-node" {
                cfg.strict = true;
                cfg.node_lane = true;
            } else if let Some(b_name) = profile.strip_prefix("ci-")
                && let Some(b) = Backend::from_name(b_name)
            {
                cfg.strict = true;
                if !cfg.required_backends.contains(&b) {
                    cfg.required_backends.push(b);
                }
            }
        }
        if std::env::var("UPDATE_EXPECT").ok().as_deref() == Some("1") {
            cfg.update_expect = true;
        }
        cfg
    }

    pub fn template_cache_dir(&self) -> PathBuf {
        self.template_cache_dir.clone().unwrap_or_else(|| std::env::temp_dir().join("layr-testkit/tpl"))
    }

    pub fn requires_backend(&self, backend: Backend) -> bool {
        self.strict && self.required_backends.contains(&backend)
    }
}

fn load_toml_from_workspace() -> TestConfig {
    // Prefer runtime `CARGO_MANIFEST_DIR` (remapped by `cargo-nextest --workspace-remap`),
    // falling back to the compile-time path (`crates/layr-testkit` -> `.config/testkit.toml`).
    let manifest_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let candidate = manifest_dir.parent().and_then(Path::parent).map(|v2| v2.join(".config/testkit.toml"));
    if let Some(p) = candidate
        && p.is_file()
    {
        let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
        return toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", p.display()));
    }
    TestConfig::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_rejects_unknown_keys_and_invalid_backends() {
        let err = toml::from_str::<TestConfig>("unknown_key = true\n").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let err = toml::from_str::<TestConfig>(r#"required_backends = ["btrsf"]"#).unwrap_err();
        assert!(err.to_string().contains("unknown variant"), "{err}");

        let err = toml::from_str::<TestConfig>("update_expect = true\n").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn valid_toml_parses_typed_backends() {
        let cfg: TestConfig = toml::from_str(
            r#"
            strict = true
            required_backends = ["plain", "btrfs"]
            "#,
        )
        .unwrap();
        assert!(cfg.requires_backend(Backend::Btrfs));
        assert!(!cfg.requires_backend(Backend::Apfs));
    }
}
