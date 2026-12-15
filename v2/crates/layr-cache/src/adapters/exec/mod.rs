//! Executable-hash and no-op cache adapters (`clang`, `rustc`, `python3`, `tsc`, `none`).

use anyhow::Result;
use std::path::Path;

use super::{
    checkout_revisions, unknown_toolchain, CacheAdapter, RelocateContext, RelocateReport,
    CLANG_REVISION, RUST_REVISION,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopAdapter;

pub(crate) struct ExecutableAdapter(pub(crate) &'static str);

impl CacheAdapter for ExecutableAdapter {
    fn needs_workspace(&self) -> bool { true }
    fn checkout_identity(&self, name: &str, root: &Path) -> Option<String> {
        match name {
            "clang" | "clang++" => checkout_revisions(root, &[CLANG_REVISION]),
            "rustc" => checkout_revisions(root, &[RUST_REVISION]),
            _ => Some(String::new()),
        }
    }
    fn identity(&self, name: &str, root: &Path) -> Option<String> {
        let probe = || -> Option<String> {
            let path = super::executable_path(self.0, &std::env::var("PATH").ok()?, root)?;
            let ver = super::workspace_version(self.0, root)?;
            super::registry::check_version_output(name, "identity", &ver).ok()?;
            let digest = crate::digest_cache::hash_file_blake3_cached(&path).ok()?;
            Some(format!("{ver}:{digest}"))
        };
        Some(probe().unwrap_or_else(|| unknown_toolchain(self.0)))
    }
    fn name(&self) -> &'static str { self.0 }
    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> { NoopAdapter.relocate(ctx) }
}

impl CacheAdapter for NoopAdapter {
    fn executable<'a>(&self, _: &'a str) -> Option<&'a str> { None }
    fn identity(&self, _: &str, _: &Path) -> Option<String> { None }

    fn name(&self) -> &'static str {
        "none"
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        Ok(RelocateReport {
            rewritten_files: 0,
            checked_files: 0,
            baseline_mtime: Some(ctx.baseline_mtime),
            notes: Vec::new(),
            warnings: Vec::new(),
        })
    }
}

