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
        validate_template_id(id)?;
        if dst.exists() {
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
            let res = clone_from_ready(&final_dir, id, dst);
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
            clone_from_ready(&final_dir, id, dst)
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

fn clone_from_ready(final_dir: &Path, id: &str, dst: &Path) -> Result<()> {
    layr_objects::reflink_dir_no_replace(final_dir, dst)
        .with_context(|| format!("clone template {id} into {}", dst.display()))?;
    let _ = fs::remove_file(dst.join(READY_MARKER));
    Ok(())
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
}
