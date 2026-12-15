use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const READY_MARKER: &str = ".layr-template-ready";

/// RAII cleanup guard so even a panic inside `build` never leaks `.staging-*` directories.
struct StagingGuard(Option<PathBuf>);

impl StagingGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

/// Reusable content-addressed fixture template cached on disk under `$TMPDIR`
/// (or `TestConfig::template_cache_dir`). Serialized per cache key via std
/// `File::lock`/`lock_shared` (no raw `libc::flock`), verified by full content +
/// symlink + mode BLAKE3 manifest, and cloned via `layr_objects::reflink_dir_no_replace`.
#[derive(Debug)]
pub struct Template {
    id: String,
    cache_key: String,
}

impl Template {
    /// Materialize a template once per `(id, version, seed)` key and clone it into `dst`.
    /// `dst` must NOT already exist (fails closed instead of wiping existing data).
    pub fn ensure_and_clone<F>(
        id: &str,
        version: u32,
        seed: &str,
        dst: &Path,
        build: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        let root = crate::TestConfig::current().template_cache_dir();
        Self::ensure_and_clone_in(&root, id, version, seed, dst, build)
    }

    /// Materialize a template once and clone each top-level entry into an **existing**
    /// directory `dst` (e.g., an initialized `layr` line containing `.git`), failing closed
    /// if any target entry already exists.
    pub fn ensure_and_clone_into_existing<F>(
        id: &str,
        version: u32,
        seed: &str,
        dst: &Path,
        build: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        let root = crate::TestConfig::current().template_cache_dir();
        Self::materialize_and_clone(&root, id, version, seed, dst, true, build)
    }

    /// Same as `ensure_and_clone`, using an explicit cache directory (for isolated tests).
    pub fn ensure_and_clone_in<F>(
        cache_root: &Path,
        id: &str,
        version: u32,
        seed: &str,
        dst: &Path,
        build: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        Self::materialize_and_clone(cache_root, id, version, seed, dst, false, build)
    }

    fn materialize_and_clone<F>(
        cache_root: &Path,
        id: &str,
        version: u32,
        seed: &str,
        dst: &Path,
        into_existing: bool,
        build: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        validate_template_id(id)?;
        if into_existing {
            if !dst.is_dir() {
                bail!("template target directory does not exist: {}", dst.display());
            }
        } else if dst.exists() {
            bail!("template clone destination already exists: {}", dst.display());
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(id.as_bytes());
        hasher.update(&[0]);
        hasher.update(&version.to_le_bytes());
        hasher.update(&[0]);
        hasher.update(seed.as_bytes());
        let key = hasher.finalize().to_hex()[..16].to_string();

        fs::create_dir_all(cache_root)?;
        let final_dir = cache_root.join(format!("{id}-{key}"));
        let lock_path = cache_root.join(format!(".lock-{id}-{key}"));
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open template lock {}", lock_path.display()))?;

        // Fast path: acquire shared lock so parallel readers clone concurrently without blocking.
        lock_file.lock_shared()?;
        if template_is_intact(&final_dir) {
            let res = clone_from_ready(&final_dir, id, dst, into_existing);
            let _ = lock_file.unlock();
            res?;
            return Ok(Self { id: id.to_string(), cache_key: key });
        }
        let _ = lock_file.unlock();

        // Slow path: acquire exclusive lock, re-check, repair if corrupted, build & publish.
        lock_file.lock()?;
        let res = (|| -> Result<()> {
            if !template_is_intact(&final_dir) {
                if final_dir.exists() {
                    let trash = cache_root.join(format!(
                        ".broken-{id}-{key}-{}-{}",
                        std::process::id(),
                        uuid::Uuid::now_v7().simple()
                    ));
                    if fs::rename(&final_dir, &trash).is_ok() {
                        let _ = fs::remove_dir_all(&trash);
                    } else {
                        let _ = fs::remove_dir_all(&final_dir);
                    }
                }

                let staging = cache_root.join(format!(
                    ".staging-{id}-{key}-{}-{}",
                    std::process::id(),
                    uuid::Uuid::now_v7().simple()
                ));
                fs::create_dir_all(&staging)?;
                let mut guard = StagingGuard(Some(staging.clone()));
                build(&staging).with_context(|| format!("build template {id}"))?;
                let manifest = compute_tree_manifest(&staging)?;
                fs::write(staging.join(READY_MARKER), manifest)?;
                fs::rename(&staging, &final_dir).with_context(|| {
                    format!("publish template {} -> {}", staging.display(), final_dir.display())
                })?;
                guard.disarm();
            }
            clone_from_ready(&final_dir, id, dst, into_existing)
        })();
        let _ = lock_file.unlock();
        res?;

        Ok(Self { id: id.to_string(), cache_key: key })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn cache_key(&self) -> &str {
        &self.cache_key
    }
}

fn clone_from_ready(final_dir: &Path, id: &str, dst: &Path, into_existing: bool) -> Result<()> {
    if !into_existing {
        layr_objects::reflink_dir_no_replace(final_dir, dst)
            .with_context(|| format!("clone template {id} into {}", dst.display()))?;
        let _ = fs::remove_file(dst.join(READY_MARKER));
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(final_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == READY_MARKER {
            continue;
        }
        let target = dst.join(&name);
        // Use `symlink_metadata` (not `exists`) so dangling symlinks are detected and never overwritten.
        if fs::symlink_metadata(&target).is_ok() {
            bail!(
                "template {id} entry {} already exists in {}",
                name.to_string_lossy(),
                dst.display()
            );
        }
        entries.push((entry.path(), target));
    }

    let mut created: Vec<(PathBuf, bool)> = Vec::new();
    let res = (|| -> Result<()> {
        for (src, target) in entries {
            let meta = fs::symlink_metadata(&src)?;
            if meta.is_dir() {
                layr_objects::reflink_dir_no_replace(&src, &target)?;
                created.push((target, true));
            } else if meta.file_type().is_symlink() {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(fs::read_link(&src)?, &target)?;
                    created.push((target, false));
                }
                #[cfg(not(unix))]
                bail!("template {id} contains symlink unsupported on this platform: {}", src.display());
            } else {
                // Re-verify no racing entry appeared (including a dangling symlink) before writing.
                if fs::symlink_metadata(&target).is_ok() {
                    bail!("template {id} target appeared concurrently: {}", target.display());
                }
                created.push((target.clone(), false));
                layr_objects::reflink_file(&src, &target)?;
            }
        }
        Ok(())
    })();
    if res.is_err() {
        for (p, is_dir) in created.into_iter().rev() {
            if is_dir {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
    res
}

fn validate_template_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.starts_with('.')
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid template id {id:?}: must match [A-Za-z0-9_-]+");
    }
    Ok(())
}

fn template_is_intact(dir: &Path) -> bool {
    let marker = dir.join(READY_MARKER);
    let Ok(expected) = fs::read_to_string(&marker) else {
        return false;
    };
    compute_tree_manifest(dir).ok().as_deref() == Some(expected.as_str())
}

fn compute_tree_manifest(root: &Path) -> Result<String> {
    let mut paths: Vec<(String, PathBuf)> = Vec::new();
    collect_paths(root, root, &mut paths)?;
    paths.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = blake3::Hasher::new();
    for (rel, path) in paths {
        let meta = fs::symlink_metadata(&path)?;
        hasher.update(rel.as_bytes());
        hasher.update(&[0]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            hasher.update(&(meta.permissions().mode() & 0o7777).to_le_bytes());
        }
        if meta.file_type().is_symlink() {
            hasher.update(b"L");
            let target = fs::read_link(&path)?;
            hasher.update(target.as_os_str().as_encoded_bytes());
        } else if meta.is_dir() {
            hasher.update(b"D");
        } else {
            hasher.update(b"F");
            hasher.update(&meta.len().to_le_bytes());
            let mut file = File::open(&path)?;
            hasher.update_reader(&mut file)?;
        }
        hasher.update(&[0]);
    }
    Ok(format!("{}\n", hasher.finalize().to_hex()))
}

fn collect_paths(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(READY_MARKER) {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            out.push((format!("{rel}/"), path.clone()));
            collect_paths(root, &path, out)?;
        } else {
            out.push((rel, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sandbox;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn template_rejects_traversal_id_and_existing_dst() {
        let sb = Sandbox::new("tpl-guards").unwrap();
        let cache = sb.dir().join("cache");
        assert!(
            Template::ensure_and_clone_in(&cache, "../../escape", 1, "s", &sb.dir().join("d"), |_| Ok(()))
                .is_err()
        );
        assert!(
            Template::ensure_and_clone_in(&cache, "sub/dir", 1, "s", &sb.dir().join("d"), |_| Ok(()))
                .is_err()
        );

        let existing = sb.dir().join("existing");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("keep.txt"), "important").unwrap();
        assert!(
            Template::ensure_and_clone_in(&cache, "valid", 1, "s", &existing, |d| {
                fs::write(d.join("new.txt"), "x")?;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(existing.join("keep.txt")).unwrap(), "important");
    }

    #[test]
    fn template_panic_cleans_up_staging() {
        let sb = Sandbox::new("tpl-panic").unwrap();
        let cache = sb.dir().join("cache");
        let dst = sb.dir().join("dst");
        let res = std::panic::catch_unwind(|| {
            let _ = Template::ensure_and_clone_in(&cache, "boom", 1, "s", &dst, |d| {
                fs::write(d.join("partial.txt"), "x")?;
                panic!("simulated builder panic");
            });
        });
        assert!(res.is_err());
        let stray: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
            .collect();
        assert!(stray.is_empty(), "staging dir leaked after panic: {stray:?}");
    }

    #[test]
    fn template_concurrent_cold_stress_and_same_length_corruption_heal() {
        let sb = Sandbox::new("tpl-stress").unwrap();
        let cache = sb.dir().join("cache");

        // 10 rounds x 8 threads cold-cache race: 0 errors allowed, exactly 1 build per round.
        for round in 0..10 {
            let builds = Arc::new(AtomicUsize::new(0));
            let seed = format!("round-{round}");
            std::thread::scope(|scope| {
                for tid in 0..8 {
                    let cache = &cache;
                    let dst = sb.dir().join(format!("r{round}-t{tid}"));
                    let builds = Arc::clone(&builds);
                    let seed = &seed;
                    scope.spawn(move || {
                        Template::ensure_and_clone_in(cache, "race-tree", 1, seed, &dst, |dir| {
                            builds.fetch_add(1, Ordering::SeqCst);
                            fs::write(dir.join("hello.txt"), "world\n")?;
                            Ok(())
                        })
                        .unwrap();
                        assert_eq!(fs::read_to_string(dst.join("hello.txt")).unwrap(), "world\n");
                        assert!(!dst.join(READY_MARKER).exists());
                    });
                }
            });
            assert_eq!(builds.load(Ordering::SeqCst), 1, "round {round} built more than once");
        }

        // Same-length content corruption ("world\n" -> "WORLD\n") MUST trigger self-heal.
        let tpl_dir = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_dir() && p.file_name().unwrap().to_string_lossy().starts_with("race-tree-"))
            .unwrap();
        fs::write(tpl_dir.join("hello.txt"), "WORLD\n").unwrap();
        assert!(!template_is_intact(&tpl_dir), "same-length content flip must fail manifest check");
    }

    #[test]
    fn into_existing_rejects_dangling_symlinks_and_leaves_zero_partial_entries() {
        let sb = crate::Sandbox::new("tpl-into-existing").unwrap();
        let cache = sb.dir().join("cache");
        let build = |dir: &Path| -> Result<()> {
            fs::write(dir.join("Cargo.toml"), "pkg\n")?;
            fs::create_dir_all(dir.join("src"))?;
            fs::write(dir.join("src/main.rs"), "fn main() {}\n")?;
            fs::write(dir.join("zzz.txt"), "z\n")?;
            Ok(())
        };

        // 1. Existing directory collision must fail closed and leave ZERO partial files.
        let dst_dir = sb.dir().join("existing-dir");
        fs::create_dir_all(dst_dir.join("src")).unwrap();
        let err = Template::materialize_and_clone(&cache, "coll", 1, "s1", &dst_dir, true, build)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(!dst_dir.join("Cargo.toml").exists(), "partial Cargo.toml leaked");
        assert!(!dst_dir.join("zzz.txt").exists(), "partial zzz.txt leaked");

        // 2. Dangling symlink collision must fail closed without deleting or replacing the symlink.
        #[cfg(unix)]
        {
            let dst_sym = sb.dir().join("existing-dangling");
            fs::create_dir_all(&dst_sym).unwrap();
            let link = dst_sym.join("Cargo.toml");
            std::os::unix::fs::symlink("does-not-exist", &link).unwrap();
            let err = Template::materialize_and_clone(&cache, "coll", 1, "s1", &dst_sym, true, build)
                .unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
            assert!(!dst_sym.join("src").exists(), "partial src/ leaked");
        }
    }
}
