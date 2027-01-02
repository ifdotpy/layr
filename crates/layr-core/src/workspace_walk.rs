//! The workspace walk shared by status, snap and fork: which entries belong to which layer,
//! and the check that a directory listing did not drop tracked files.

use crate::{
    layer::{LayerRouter, MAIN_LAYER},
    repo::Repo,
};
use anyhow::{Result, bail};
use layr_objects::fsutil::LstatExt;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::Path,
};

pub(crate) struct WorkspaceFilter {
    pub(crate) cache_paths: HashSet<String>,
    pub(crate) skip_dirs: HashSet<String>,
    pub(crate) tracked_main_or_dir: HashSet<String>,
    gi: Option<ignore::gitignore::Gitignore>,
}

impl WorkspaceFilter {
    pub(crate) fn load(repo: &Repo, root: &Path, skip_dirs: HashSet<String>, tracked_main_or_dir: HashSet<String>) -> Self {
        // A sibling's working copy cannot define this line's caches. Keep
        // project exclusions available while a tracked config is being repaired.
        let config = repo.load_effective_config(Some(root)).or_else(|_| repo.load_project_local_config()).unwrap_or_default();
        let cache_paths = config.caches.into_values().map(|c| c.path).collect();
        let mut gi_builder = ignore::gitignore::GitignoreBuilder::new(root);
        let gi_path = root.join(".gitignore");
        if gi_path.is_file() {
            let _ = gi_builder.add(&gi_path);
        }
        Self { cache_paths, skip_dirs, tracked_main_or_dir, gi: gi_builder.build().ok() }
    }

    pub(crate) fn ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.gi.as_ref().is_some_and(|g| g.matched_path_or_any_parents(path, is_dir).is_ignore())
    }

    /// The layer of the workspace entry `rel`, or `None` when the walk leaves it out: Git or Layr
    /// data, a cache, a skipped or nested repository directory, or an ignored untracked main-layer path.
    fn owner(&self, router: &LayerRouter, path: &Path, rel: &str, meta: &fs::Metadata) -> Option<String> {
        let is_dir = meta.is_dir();
        if path.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(".git") || n == ".layr-cache") {
            return None;
        }
        if !self.tracked_main_or_dir.contains(rel) && is_apple_double(path, meta) {
            return None;
        }
        if self.cache_paths.contains(rel) || (is_dir && self.skip_dirs.contains(rel)) {
            return None;
        }
        if is_dir && !self.tracked_main_or_dir.contains(rel) && path.join(".git").lstat_exists() {
            return None;
        }
        let owner = router.layer_for_path(rel).to_string();
        // Match Git semantics: `.gitignore` ignores only UNTRACKED main-layer paths, never tracked
        // files (in any layer) or directories that could contain files routed to an upper layer!
        let upper_dir = is_dir && router.could_match_dir(rel);
        (owner != MAIN_LAYER || upper_dir || self.tracked_main_or_dir.contains(rel) || !self.ignored(path, is_dir))
            .then_some(owner)
    }
}

/// A macOS AppleDouble sidecar: a regular file named `._name` that starts with the AppleDouble
/// magic number (RFC 1740). macOS writes one to carry extended attributes on a file system
/// without them. A file or link with that name and other content is the user's and is kept.
pub(crate) fn is_apple_double(path: &Path, meta: &fs::Metadata) -> bool {
    const MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
    if !meta.is_file() || !path.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b"._")) {
        return false;
    }
    let mut head = [0u8; 4];
    fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head)).is_ok() && head == MAGIC
}

pub(crate) type Visit<'a> = dyn FnMut(String, String, &Path, &fs::Metadata) -> Result<()> + 'a;

pub(crate) fn walk_workspace_dir(
    root: &Path,
    dir: &Path,
    filter: &WorkspaceFilter,
    router: &LayerRouter,
    visit: &mut Visit,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        walk_workspace_entry(root, &entry?.path(), filter, router, visit)?;
    }
    Ok(())
}

/// Visit the workspace file or link at `path`, or every one the walk reaches below the directory.
fn walk_workspace_entry(
    root: &Path,
    path: &Path,
    filter: &WorkspaceFilter,
    router: &LayerRouter,
    visit: &mut Visit,
) -> Result<()> {
    let rel_path = path.strip_prefix(root)?;
    let (rel, meta) = (crate::path_to_repo_rel(rel_path), path.symlink_metadata()?);
    let Some(owner) = filter.owner(router, path, &rel, &meta) else { return Ok(()) };
    // Non-UTF-8 workspace entry names cannot exist on macOS APFS or Windows and cannot be stored
    // in Layr's UTF-8 Git trees, VFS layers, or SQLite metadata. Reject any non-ignored entry
    // uniformly on every OS instead of silently rewriting it to U+FFFD (see `db::require_utf8_path`).
    crate::db::require_utf8_path(rel_path, "workspace entry")?;
    if meta.is_dir() {
        return walk_workspace_dir(root, path, filter, router, visit);
    }
    if meta.is_symlink() || meta.is_file() {
        visit(rel, owner, path, &meta)?;
    }
    Ok(())
}

/// Walk only the workspace entries at or below `paths`, as the full walk reaches them: one that is
/// gone, or below a directory the walk would not enter, is left out.
pub(crate) fn walk_workspace_paths(
    root: &Path,
    paths: &HashSet<String>,
    filter: &WorkspaceFilter,
    router: &LayerRouter,
    visit: &mut Visit,
) -> Result<()> {
    let above = |p: &str| {
        std::iter::successors(p.rsplit_once('/').map(|(d, _)| d.to_owned()), |d| d.rsplit_once('/').map(|(d, _)| d.to_owned()))
    };
    let found = |rel: &str| {
        root.join(rel)
            .symlink_metadata()
            .map(Some)
            .or_else(|e| if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) { Ok(None) } else { Err(e) })
    };
    for rel in paths.iter().filter(|p| !above(p).any(|d| paths.contains(&d))) {
        let entered = above(rel).try_fold(true, |ok, d| {
            anyhow::Ok(ok && found(&d)?.is_some_and(|m| m.is_dir() && filter.owner(router, &root.join(&d), &d, &m).is_some()))
        })?;
        if entered && found(rel)?.is_some() {
            walk_workspace_entry(root, &root.join(rel), filter, router, visit)?;
        }
    }
    Ok(())
}

/// A tracked file that the walk did not list is reported deleted. Check each one with a direct
/// lookup first: if the walk would visit it, the file system returned an incomplete directory
/// listing, and reporting (or committing) its deletion would lose data. Costs one lookup per
/// unlisted tracked file. A name that differs from a listed one only in case is not a gap when
/// both names open the same file: a case-folding collision on a case-insensitive volume.
pub(crate) fn ensure_listing_complete(
    root: &Path,
    unseen: &HashSet<String>,
    visited: &HashSet<String>,
    filter: &WorkspaceFilter,
    router: &LayerRouter,
) -> Result<()> {
    if unseen.is_empty() {
        return Ok(());
    }
    let mut present = vec![];
    walk_workspace_paths(root, unseen, filter, router, &mut |rel, _, _, _| {
        if unseen.contains(&rel) {
            present.push(rel);
        }
        Ok(())
    })?;
    if present.is_empty() {
        return Ok(());
    }
    let mut by_folded: HashMap<String, Vec<&String>> = HashMap::new();
    for v in visited {
        by_folded.entry(v.to_lowercase()).or_default().push(v);
    }
    present.retain(|p| {
        !by_folded.get(&p.to_lowercase()).is_some_and(|vs| vs.iter().any(|v| same_file(&root.join(p), &root.join(v))))
    });
    if present.is_empty() {
        return Ok(());
    }
    present.sort();
    let n = present.len();
    let shown = present.into_iter().take(5).collect::<Vec<_>>().join(", ");
    bail!(
        "the directory listing of {} omitted {n} tracked file(s) that still exist ({shown}{}); \
         the file system returned an incomplete listing, so layr refuses to report them as deleted",
        root.display(),
        if n > 5 { ", ..." } else { "" }
    )
}

/// Whether two paths name the same file (same device and inode).
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.symlink_metadata().ok().zip(b.symlink_metadata().ok()).is_some_and(|(a, b)| (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Windows volumes fold case, so two names that differ only in case open one file.
#[cfg(not(unix))]
fn same_file(_: &Path, _: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::LayerRouter;

    fn scratch(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("layr-walk-{label}-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn filter(tracked: &[&str]) -> WorkspaceFilter {
        WorkspaceFilter {
            cache_paths: HashSet::new(),
            skip_dirs: HashSet::new(),
            tracked_main_or_dir: tracked.iter().map(|s| s.to_string()).collect(),
            gi: None,
        }
    }

    fn walk(root: &Path, f: &WorkspaceFilter) -> Vec<String> {
        let mut out = Vec::new();
        walk_workspace_dir(root, root, f, &LayerRouter::from_layers(&[]).unwrap(), &mut |rel, _, _, _| {
            out.push(rel);
            Ok(())
        })
        .unwrap();
        out.sort();
        out
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_real_apple_double_sidecars_are_skipped() {
        let root = scratch("appledouble");
        fs::write(root.join("._photo.jpg"), [0x00, 0x05, 0x16, 0x07, 0x00, 0x02, 0x00, 0x00]).unwrap();
        fs::write(root.join("._config.json"), "{}\n").unwrap();
        fs::write(root.join("._x"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("._photo.jpg", root.join("._link")).unwrap();
        let mut want = vec!["._config.json", "._x"];
        if cfg!(unix) {
            want.insert(1, "._link");
        }
        assert_eq!(walk(&root, &filter(&[])), want);
        // A tracked sidecar stays tracked.
        assert!(walk(&root, &filter(&["._photo.jpg"])).contains(&"._photo.jpg".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn listing_guard_fires_only_for_files_that_still_exist() {
        let root = scratch("guard");
        fs::create_dir_all(root.join("d")).unwrap();
        for f in ["a", "d/b"] {
            fs::write(root.join(f), f).unwrap();
        }
        let router = LayerRouter::from_layers(&[]).unwrap();
        let f = filter(&["a", "d", "d/b", "gone", "e/c"]);
        // Deleted files, and a file replaced by a directory, are real deletions.
        fs::create_dir_all(root.join("e/c")).unwrap();
        ensure_listing_complete(&root, &set(&["gone", "e/c"]), &set(&["a", "d/b"]), &f, &router).unwrap();
        // A tracked file the listing missed but a lookup finds is a gap: refuse.
        let err = ensure_listing_complete(&root, &set(&["d/b"]), &set(&["a"]), &f, &router).unwrap_err();
        assert!(err.to_string().contains("omitted 1 tracked file(s) that still exist (d/b)"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_case_variant_hides_a_gap_only_when_it_is_the_same_file() {
        let root = scratch("case");
        fs::write(root.join("Foo.txt"), "F").unwrap();
        let router = LayerRouter::from_layers(&[]).unwrap();
        let f = filter(&["Foo.txt"]);
        let case_insensitive = root.join("foo.txt").exists();
        if case_insensitive {
            // `foo.txt` opens `Foo.txt`: the listing showed the file under the other case.
            ensure_listing_complete(&root, &set(&["Foo.txt"]), &set(&["foo.txt"]), &f, &router).unwrap();
        } else {
            // Two distinct files: the listing dropped `Foo.txt` while returning `foo.txt`.
            fs::write(root.join("foo.txt"), "f").unwrap();
            assert!(ensure_listing_complete(&root, &set(&["Foo.txt"]), &set(&["foo.txt"]), &f, &router).is_err());
        }
        #[cfg(unix)]
        {
            fs::write(root.join("other"), "o").unwrap();
            fs::hard_link(root.join("Foo.txt"), root.join("link")).unwrap();
            assert!(same_file(&root.join("Foo.txt"), &root.join("link")));
            assert!(!same_file(&root.join("Foo.txt"), &root.join("other")));
        }
        let _ = fs::remove_dir_all(&root);
    }
}
