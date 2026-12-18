//! Node/pnpm/npm/yarn/bun workspace cache relocation adapter.

mod lockfile;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::{
    normalize_prefix, workspace_version, CacheAdapter, CacheOriginMeta, RelocateContext,
    RelocateReport,
};
use lockfile::{compute_lockfile_hash_for, verify_lockfile, NO_LOCKFILE_SENTINEL};

/// Verifies `node_modules` symlinks and lockfile freshness (ADR-0006).
#[derive(Clone, Copy, Debug, Default)]
pub struct NodeAdapter;

impl NodeAdapter {
    /// Compute a deterministic BLAKE3 fingerprint of any recognized JS/TS lockfile in `repo_root`.
    #[cfg(test)]
    pub(crate) fn compute_lockfile_hash(repo_root: &Path) -> Result<Option<String>> {
        compute_lockfile_hash_for(repo_root, None)
    }

    /// Fingerprint lockfiles from `repo_root` through every ancestor of a nested `node_modules`.
    pub fn compute_lockfile_hash_for(
        repo_root: &Path,
        cache_rel_path: Option<&Path>,
    ) -> Result<Option<String>> {
        compute_lockfile_hash_for(repo_root, cache_rel_path)
    }
}

impl CacheAdapter for NodeAdapter {
    fn identity(&self, _: &str, root: &Path) -> Option<String> {
        Some(workspace_version("node", root).unwrap_or_else(|| super::unknown_toolchain("node")))
    }

    fn name(&self) -> &'static str {
        "npm"
    }

    fn needs_workspace(&self) -> bool {
        true
    }

    fn capture_inputs(
        &self,
        root: Option<&Path>,
        cache_rel_path: Option<&Path>,
        meta: &mut CacheOriginMeta,
    ) -> Result<()> {
        if meta.lockfile_hash.is_none() {
            let root = root.context("cannot save node cache without a workspace root")?;
            let rel = cache_rel_path
                .filter(|p| !p.as_os_str().is_empty())
                .context("cannot save node cache without a workspace-relative path")?;
            meta.lockfile_hash = Some(
                compute_lockfile_hash_for(root, Some(rel))?
                    .unwrap_or_else(|| NO_LOCKFILE_SENTINEL.to_string()),
            );
        }
        Ok(())
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        if !ctx.cache_dir.is_dir() {
            bail!("node cache dir does not exist: {}", ctx.cache_dir.display());
        }

        let origin_meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old_root = ctx
            .old_root
            .clone()
            .or_else(|| origin_meta.as_ref().and_then(|m| m.origin_root.as_deref().map(PathBuf::from)));

        // 1. Verify lockfile freshness across root, intermediate, and subproject directories.
        verify_lockfile(&ctx.cache_dir, &ctx.new_root, &ctx.cache_rel_path, origin_meta.as_ref())?;

        // 2. Re-point links that leave the cache, then verify every link resolves. Absolute links
        //    under the old root move to the new root. Relative links that climb out of the cache
        //    (pnpm workspace links such as `node_modules/demo -> ../packages/demo`) resolve from
        //    the workspace path, not from the native cache dir, so they become absolute links to
        //    the destination workspace's own package.
        let mut symlinks = Vec::new();
        collect_symlinks(&ctx.cache_dir, &mut symlinks)?;
        let logical_root = ctx.new_root.join(&ctx.cache_rel_path);
        // `Some(was_relative)` for each rewritten link.
        let rewrites = symlinks
            .par_iter()
            .map(|link| -> Result<Option<bool>> {
                let target = fs::read_link(link).with_context(|| format!("read_link {}", link.display()))?;
                let new_target = if target.is_absolute() {
                    old_root
                        .as_deref()
                        .filter(|old| normalize_prefix(old) != normalize_prefix(&ctx.new_root))
                        .and_then(|old| target.strip_prefix(old).ok())
                        .map(|rest| ctx.new_root.join(rest))
                } else {
                    let rel_dir = link.parent().and_then(|p| p.strip_prefix(&ctx.cache_dir).ok());
                    let logical = lexical_join(&logical_root.join(rel_dir.unwrap_or(Path::new(""))), &target);
                    if !logical.starts_with(&ctx.new_root) {
                        bail!("broken relative link {} escapes workspace", link.display());
                    }
                    (!logical.starts_with(&logical_root)).then_some(logical)
                };
                let Some(new_target) = new_target else { return Ok(None) };
                fs::remove_file(link)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(&new_target, link)?;
                Ok(Some(target.is_relative()))
            })
            .collect::<Result<Vec<_>>>()?;
        symlinks.par_iter().zip(&rewrites).try_for_each(|(link, rewrite)| -> Result<()> {
            let target = fs::read_link(link)?;
            // Paths inside the destination cache are checked in `cache_dir`, which may not be
            // linked into the workspace yet.
            let resolved = match target.strip_prefix(&logical_root) {
                Ok(rest) if target.is_absolute() => ctx.cache_dir.join(rest),
                _ => link.parent().unwrap_or(&ctx.cache_dir).join(&target),
            };
            if !resolved.exists() {
                let relative = rewrite.unwrap_or(target.is_relative());
                bail!(
                    "broken {}link {} -> {}",
                    if relative { "relative " } else { "" },
                    Path::new(&ctx.cache_rel_path).join(link.strip_prefix(&ctx.cache_dir).unwrap_or(link)).display(),
                    resolved.display()
                );
            }
            Ok(())
        })?;

        Ok(RelocateReport {
            rewritten_files: rewrites.iter().flatten().count(),
            checked_files: symlinks.len(),
            baseline_mtime: Some(ctx.baseline_mtime),
            notes: vec!["node_modules symlinks and lockfile verified".to_string()],
            warnings: Vec::new(),
        })
    }
}

/// Join `rel` onto `base` and fold `.`/`..` components lexically (no filesystem access).
fn lexical_join(base: &Path, rel: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for c in rel.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn collect_symlinks(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            out.push(path);
        } else if ft.is_dir() {
            collect_symlinks(&path, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "node_tests.rs"]
mod node_tests;
