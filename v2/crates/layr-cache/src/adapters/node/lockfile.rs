//! Workspace-contained Node lockfile discovery, hashing, and freshness checks.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::adapters::CacheOriginMeta;

pub(super) const NO_LOCKFILE_SENTINEL: &str = "none";

const NODE_LOCKFILES: &[&str] = &[
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

fn short_hash(s: &str) -> &str {
    &s[..s.floor_char_boundary(s.len().min(12))]
}

/// Fingerprint lockfiles from `repo_root` through every ancestor of a nested `node_modules`.
///
/// Rejects symlinks that resolve outside `repo_root`, dangling lockfile links, non-regular
/// files, and unexpected metadata errors.
pub(super) fn compute_lockfile_hash_for(
    repo_root: &Path,
    cache_rel_path: Option<&Path>,
) -> Result<Option<String>> {
    let canon_root = fs::canonicalize(repo_root)
        .with_context(|| format!("canonicalize workspace root {}", repo_root.display()))?;
    let mut dirs: Vec<(String, PathBuf)> = vec![(String::new(), repo_root.to_path_buf())];
    if let Some(parent) = cache_rel_path.and_then(Path::parent) {
        let (mut cur, mut prefix) = (PathBuf::new(), String::new());
        for comp in parent.components() {
            match comp {
                Component::Normal(seg) => {
                    cur.push(seg);
                    prefix.push_str(&seg.to_string_lossy());
                    prefix.push('/');
                    dirs.push((prefix.clone(), repo_root.join(&cur)));
                }
                Component::CurDir => {}
                _ => bail!("invalid node cache relative path {}", parent.display()),
            }
        }
    }
    let mut hasher = blake3::Hasher::new();
    let mut found = false;
    for (prefix, dir) in dirs {
        for name in NODE_LOCKFILES {
            let p = dir.join(name);
            match fs::symlink_metadata(&p) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("stat {}", p.display())),
            }
            let canon_p = fs::canonicalize(&p)
                .with_context(|| format!("resolve lockfile {}", p.display()))?;
            if !canon_p.starts_with(&canon_root) {
                bail!("lockfile {} escapes workspace root", p.display());
            }
            if !canon_p.is_file() {
                bail!("lockfile {} is not a regular file", p.display());
            }
            found = true;
            let bytes = fs::read(&canon_p).with_context(|| format!("read {}", p.display()))?;
            hasher.update(prefix.as_bytes());
            hasher.update(name.as_bytes());
            hasher.update(&[0u8]);
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
    }
    Ok(found.then(|| hex::encode(hasher.finalize().as_bytes())))
}

pub(super) fn verify_lockfile(
    cache_dir: &Path,
    new_root: &Path,
    cache_rel_path: &str,
    origin_meta: Option<&CacheOriginMeta>,
) -> Result<()> {
    let recorded_lock_hash = origin_meta
        .and_then(|m| m.lockfile_hash.clone())
        .or_else(|| {
            let sidecar = cache_dir.join(".layr-lockfile.blake3");
            fs::read_to_string(sidecar)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    let rel_path = (!cache_rel_path.is_empty()).then(|| Path::new(cache_rel_path));
    let current_lock_hash = compute_lockfile_hash_for(new_root, rel_path)?;
    match (recorded_lock_hash.as_deref(), current_lock_hash.as_deref()) {
        (Some(NO_LOCKFILE_SENTINEL), None) | (None, None) => Ok(()),
        (Some(NO_LOCKFILE_SENTINEL), Some(_)) => {
            bail!("node_modules cache was saved without a lockfile, but workspace now has one")
        }
        (Some(expected), Some(actual)) if expected == actual => Ok(()),
        (Some(expected), Some(actual)) => bail!(
            "node_modules lockfile stale (cached={}, workspace={})",
            short_hash(expected),
            short_hash(actual)
        ),
        (Some(_), None) => bail!(
            "node_modules cache expects lockfile, but none found in {}",
            new_root.display()
        ),
        (None, Some(_)) if origin_meta.is_some() => {
            bail!("node_modules cache missing recorded lockfile hash")
        }
        (None, Some(_)) => Ok(()),
    }
}
