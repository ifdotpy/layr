//! Node/pnpm/npm/yarn/bun workspace cache relocation adapter.

mod lockfile;
#[cfg(test)]
#[cfg(all(test, unix))]
pub(crate) use lockfile::install_identity;
pub use lockfile::{InstallChecks, installed};
pub(crate) use lockfile::{StagedInstall, installed_at, installed_at_with, legacy_lockfile_sidecar};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::fs::{self, canonicalize, read_link};
use std::path::{Component, Path, PathBuf};

use super::{CacheAdapter, Evidence, RelocateContext, RelocateReport, normalize_prefix, workspace_version};
use lockfile::verify_lockfile;

/// Verifies `node_modules` symlinks and the install identity (ADR-0006) for the declared alias:
/// `node`, or the manager `npm`, `pnpm`, `yarn` or `bun`. A lockfile's manager overrides it.
#[derive(Clone, Copy, Debug)]
pub struct NodeAdapter(pub &'static str);

impl NodeAdapter {
    /// The identity of the install at the workspace root.
    #[cfg(test)]
    pub(crate) fn compute_lockfile_hash(&self, repo_root: &Path) -> Result<String> {
        lockfile::install_identity(self.0, repo_root, None)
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

    fn evidence(&self) -> Evidence {
        Evidence::Install
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        if !ctx.cache_dir.is_dir() {
            bail!("node cache dir does not exist: {}", ctx.cache_dir.display());
        }

        let old_root = ctx.old_root.clone();

        // 1. The lockfiles from the root to the cache (or manifests when lockless) are unchanged.
        verify_lockfile(self.0, ctx)?;

        // 2. Re-point links that leave the cache, then verify every link resolves. Absolute links
        //    under the old root move to the new root. Relative links that climb out of the cache
        //    (pnpm workspace links such as `node_modules/demo -> ../packages/demo`) resolve from
        //    the workspace path, not from the native cache dir, so they become absolute links to
        //    the destination workspace's own package.
        let mut symlinks = vec![];
        collect_symlinks(&ctx.cache_dir, &mut symlinks)?;
        let logical_root = ctx.new_root.join(&ctx.cache_rel_path);
        // `Some(was_relative)` for each rewritten link.
        let rewrites = symlinks
            .par_iter()
            .map(|link| -> Result<Option<bool>> {
                let target = read_link(link).with_context(|| format!("read_link {}", link.display()))?;
                let new_target = if target.is_absolute() {
                    old_root
                        .as_deref()
                        .filter(|old| normalize_prefix(old) != normalize_prefix(&ctx.new_root))
                        .and_then(|old| target.strip_prefix(old).ok())
                        .map(|rest| ctx.new_root.join(rest))
                } else {
                    let rel_dir = link.parent().and_then(|p| p.strip_prefix(&ctx.cache_dir).ok());
                    let logical = lexical_join(&logical_root.join(rel_dir.unwrap_or(Path::new(""))), &target);
                    if logical.starts_with(&ctx.new_root) {
                        (!logical.starts_with(&logical_root)).then_some(logical)
                    } else if let Some(old) = old_root.as_deref()
                        && let Ok(rest) = lexical_join(link.parent().unwrap_or(&ctx.cache_dir), &target).strip_prefix(old)
                    {
                        Some(ctx.new_root.join(rest))
                    } else {
                        bail!("broken relative link {} escapes workspace", link.display());
                    }
                };
                let Some(new_target) = new_target else { return Ok(None) };
                #[cfg(unix)]
                {
                    fs::remove_file(link)?;
                    std::os::unix::fs::symlink(&new_target, link)?;
                    Ok(Some(target.is_relative()))
                }
                #[cfg(not(unix))]
                {
                    let _ = new_target;
                    bail!("symlink rewrite unsupported on this OS: {}", link.display())
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let canon_root = canonicalize(&ctx.new_root).unwrap_or_else(|_| ctx.new_root.clone());
        let canon_cache = canonicalize(&ctx.cache_dir).unwrap_or_else(|_| ctx.cache_dir.clone());
        let is_scope_dir = |p: &Path| p.parent().and_then(Path::file_name).is_some_and(|n| n == "caches");
        let canon_scope = ctx
            .cache_dir
            .parent()
            .and_then(|p| if is_scope_dir(p) { Some(p) } else { p.parent().filter(|pp| is_scope_dir(pp)) })
            .and_then(|p| canonicalize(p).ok());
        symlinks.par_iter().zip(&rewrites).try_for_each(|(link, rewrite)| -> Result<()> {
            let target = read_link(link)?;
            // Paths inside the destination cache are checked in `cache_dir`, which may not be
            // linked into the workspace yet.
            let resolved = match target.strip_prefix(&logical_root) {
                Ok(rest) if target.is_absolute() => ctx.cache_dir.join(rest),
                _ => link.parent().unwrap_or(&ctx.cache_dir).join(&target),
            };
            let Ok(canon) = canonicalize(&resolved) else {
                let relative = rewrite.unwrap_or(target.is_relative());
                bail!(
                    "broken {}link {} -> {}",
                    if relative { "relative " } else { "" },
                    Path::new(&ctx.cache_rel_path).join(link.strip_prefix(&ctx.cache_dir).unwrap_or(link)).display(),
                    resolved.display()
                );
            };
            let in_scope = resolved.starts_with(&ctx.new_root) && canon_scope.as_deref().is_some_and(|s| canon.starts_with(s));
            if !canon.starts_with(&canon_root) && !canon.starts_with(&canon_cache) && !in_scope {
                bail!("relocated link {} escapes workspace via {}", link.display(), canon.display());
            }
            Ok(())
        })?;

        Ok(RelocateReport {
            rewritten_files: rewrites.iter().flatten().count(),
            checked_files: symlinks.len(),
            baseline_mtime: Some(ctx.baseline_mtime),
            notes: vec!["node_modules symlinks and lockfile verified".to_string()],
            warnings: vec![],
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

#[cfg(all(test, unix))]
#[path = "node_tests.rs"]
mod node_tests;
