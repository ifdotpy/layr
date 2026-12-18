//! Capture tracked inputs whose modification time is at or after a build graph's comparison floor
//! (or whose content/type differs from the committed revision). Works uniformly on every filesystem
//! without `ctime` trust or prior restore receipts.

use crate::adapters::Stamp;
use layr_objects::{git_hash, GitObjKind, GitOid};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn stamp_of(time: SystemTime) -> Stamp {
    time.duration_since(UNIX_EPOCH).map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()))
}

fn differs_from_head(path: &Path, oid: GitOid, is_link: bool) -> bool {
    if is_link {
        fs::read_link(path).ok().is_none_or(|t| git_hash(GitObjKind::Blob, t.as_os_str().as_encoded_bytes()) != oid)
    } else {
        fs::read(path).ok().is_none_or(|b| git_hash(GitObjKind::Blob, &b) != oid)
    }
}

/// Capture obligations for a timestamp graph at `cache_rel` in `root`:
/// * Every tracked file/link in `tracked` that is missing, wrong-typed, or (when `modified_since`
///   is set and `mtime >= since`) differs from its committed blob/link target gets `(0, 0)`.
/// * Every tracked file/link with `mtime >= floor` gets its exact `mtime`.
/// * Every non-root ancestor directory of `tracked` (not an ancestor of `cache_rel`) with
///   `mtime >= floor` gets its exact `mtime` (or `(0, 0)` if missing).
///
/// Returns `None` if an input cannot be stat'd or obligations exceed `max`.
pub(crate) fn capture_obligations(
    root: &Path,
    tracked: &BTreeMap<String, (GitOid, bool)>,
    cache_rel: &Path,
    floor: Stamp,
    modified_since: Option<Stamp>,
    max: usize,
) -> Option<BTreeMap<String, Stamp>> {
    let cache_str = cache_rel.to_string_lossy();
    let cache_ancestors: BTreeSet<&str> = std::iter::successors(Some(cache_str.as_ref()), |p| {
        p.rfind('/').map(|i| &p[..i])
    }).collect();

    let mut dirs = BTreeSet::new();
    for rel in tracked.keys() {
        let mut end = 0;
        while let Some(i) = rel[end..].find('/') {
            end += i;
            let d = &rel[..end];
            if !cache_ancestors.contains(d) { dirs.insert(d); }
            end += 1;
        }
    }

    let files: Vec<(&String, &(GitOid, bool))> = tracked.iter().collect();
    let dir_list: Vec<&str> = dirs.into_iter().collect();
    layr_objects::cost::add(layr_objects::cost::Cost::FilesStat, (files.len() + dir_list.len()) as u64);

    let file_hits: Option<Vec<Option<(String, Stamp)>>> = files.par_iter().map(|&(rel, &(oid, is_link))| {
        let p = root.join(rel);
        match fs::symlink_metadata(&p) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some(Some(((*rel).clone(), (0, 0)))),
            Err(_) => None,
            Ok(m) => {
                if m.is_symlink() != is_link || (!is_link && !m.is_file()) {
                    return Some(Some(((*rel).clone(), (0, 0))));
                }
                let t = stamp_of(m.modified().ok()?);
                if modified_since.is_some_and(|s| t >= s) && differs_from_head(&p, oid, is_link) {
                    Some(Some(((*rel).clone(), (0, 0))))
                } else if t > floor {
                    Some(Some(((*rel).clone(), t)))
                } else {
                    Some(None)
                }
            }
        }
    }).collect();

    let dir_hits: Option<Vec<Option<(String, Stamp)>>> = dir_list.par_iter().map(|&d| {
        match fs::symlink_metadata(root.join(d)) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some(Some((d.to_owned(), (0, 0)))),
            Err(_) => None,
            Ok(m) if !m.is_dir() => Some(Some((d.to_owned(), (0, 0)))),
            Ok(m) => {
                let t = stamp_of(m.modified().ok()?);
                Some((t > floor).then(|| (d.to_owned(), t)))
            }
        }
    }).collect();

    let mut out = BTreeMap::new();
    for (k, v) in file_hits?.into_iter().chain(dir_hits?.into_iter()).flatten() {
        out.insert(k, v);
        if out.len() > max { return None; }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Root(std::path::PathBuf);
    impl Root { fn path(&self) -> &Path { &self.0 } }
    impl Drop for Root { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn tempdir() -> Root {
        Root(std::env::temp_dir().join(format!("layr-inputs-{}-{}", std::process::id(), rand::random::<u64>())))
    }

    fn set_sec(path: &Path, secs: u64) {
        fs::File::options().write(true).open(path).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn captures_newer_equal_missing_and_dirty_inputs() {
        let root = tempdir();
        fs::create_dir_all(root.path().join("src/sub")).unwrap();
        fs::write(root.path().join("src/old.rs"), "old").unwrap();
        fs::write(root.path().join("src/new.rs"), "new").unwrap();
        fs::write(root.path().join("src/sub/dirty.rs"), "orig").unwrap();
        set_sec(&root.path().join("src/old.rs"), 1_000_000_000);
        set_sec(&root.path().join("src/new.rs"), 1_000_000_010);
        set_sec(&root.path().join("src/sub/dirty.rs"), 1_000_000_005);
        layr_objects::fsutil::set_mtime(&fs::File::open(root.path().join("src/sub")).unwrap(), UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();
        layr_objects::fsutil::set_mtime(&fs::File::open(root.path().join("src")).unwrap(), UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();

        let tracked = BTreeMap::from([
            ("src/old.rs".into(), (git_hash(GitObjKind::Blob, b"old"), false)),
            ("src/new.rs".into(), (git_hash(GitObjKind::Blob, b"new"), false)),
            ("src/sub/dirty.rs".into(), (git_hash(GitObjKind::Blob, b"orig"), false)),
            ("src/missing.rs".into(), (git_hash(GitObjKind::Blob, b"gone"), false)),
        ]);
        // Floor = 1_000_000_009: captures `src/new.rs` (> floor) and `src/missing.rs` ((0, 0)),
        // while `src/old.rs` (<= floor) stays clean.
        let owed = capture_obligations(root.path(), &tracked, Path::new("target"), (1_000_000_009, 0), None, 100).unwrap();
        assert_eq!(owed, BTreeMap::from([
            ("src/missing.rs".into(), (0, 0)),
            ("src/new.rs".into(), (1_000_000_010, 0)),
        ]));
        // Exact equal tick (`t == floor`) is clean (not newer than the output).
        let equal = capture_obligations(root.path(), &tracked, Path::new("target"), (1_000_000_010, 0), None, 100).unwrap();
        assert_eq!(equal, BTreeMap::from([("src/missing.rs".into(), (0, 0))]));
        // Mutating dirty.rs before floor with `modified_since` catches dirty content even below floor.
        fs::write(root.path().join("src/sub/dirty.rs"), "edited").unwrap();
        set_sec(&root.path().join("src/sub/dirty.rs"), 1_000_000_008);
        let owed = capture_obligations(root.path(), &tracked, Path::new("target"), (1_000_000_010, 0), Some((1_000_000_005, 0)), 100).unwrap();
        assert_eq!(owed.get("src/sub/dirty.rs"), Some(&(0, 0)));
        // Overflow returns None.
        assert!(capture_obligations(root.path(), &tracked, Path::new("target"), (1_000_000_010, 0), Some((1_000_000_005, 0)), 1).is_none());
    }
}
