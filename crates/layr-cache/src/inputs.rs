//! Capture tracked inputs whose modification or metadata-change time is at or after a build
//! graph's comparison floor (or whose content/type differs from the committed revision).
//!
//! Checking ancestor directories top-down first prevents symlink escapes outside `root` and
//! propagates directory replacements (`mv src ref && ... && mv ref src`) to every tracked file
//! beneath them. Comparing `ctime` against `max(floor, settled_at)` catches timestamp-preserving
//! rewrites (`touch -r`, `cp -p`) while ignoring clean source lowerings from a prior restore.

use crate::adapters::Stamp;
use crate::store::SkipReason;
use layr_objects::{git_hash, GitObjKind, GitOid};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn stamp_of(time: SystemTime) -> Stamp {
    time.duration_since(UNIX_EPOCH).map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()))
}

#[cfg(unix)]
fn dev_and_ctime(m: &Metadata) -> Option<(u64, Stamp)> {
    use std::os::unix::fs::MetadataExt;
    let ns = u32::try_from(m.ctime_nsec()).ok().filter(|&ns| ns < 1_000_000_000)?;
    (m.ctime() > 0).then_some((m.dev(), (m.ctime(), ns)))
}

#[cfg(not(unix))]
fn dev_and_ctime(m: &Metadata) -> Option<(u64, Stamp)> {
    Some((0, stamp_of(m.modified().ok()?)))
}

fn read_regular_nofollow(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(path)?;
    if !f.metadata()?.is_file() { return Err(std::io::Error::from(ErrorKind::InvalidInput)); }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

pub(crate) fn differs_from_head(path: &Path, oid: GitOid, is_link: bool) -> bool {
    if is_link {
        fs::read_link(path).ok().is_none_or(|t| git_hash(GitObjKind::Blob, t.as_os_str().as_encoded_bytes()) != oid)
    } else {
        read_regular_nofollow(path).ok().is_none_or(|b| git_hash(GitObjKind::Blob, &b) != oid)
    }
}

fn has_ancestor_in(rel: &str, set: &HashSet<&str>) -> bool {
    if set.is_empty() { return false; }
    let mut end = 0;
    while let Some(i) = rel[end..].find('/') {
        end += i;
        if set.contains(&rel[..end]) { return true; }
        end += 1;
    }
    false
}

/// Capture obligations for a timestamp graph in `root`:
/// * Ancestor directories of `tracked` are checked top-down first so a symlinked or missing
///   ancestor is never traversed; every tracked file beneath a missing, non-directory, or
///   metadata-changed ancestor (`ctime >= ctime_floor`) gets `(0, 0)` (even when the directory
///   also contains the cache itself, preventing `mv src ref && ... && mv ref src` bypasses).
/// * Every tracked file/link with `mtime >= floor`, `ctime >= ctime_floor`, content differing
///   from HEAD (when `verify_blobs` is true for mutable Git workspaces, or when touched at/after
///   `run_start`) gets its exact `mtime` (when `mtime > floor` and unbackdated) or `(0, 0)`.
///
/// Returns `Err(SkipReason::Unknown)` if `root` or an input cannot be stat'd, crosses devices,
/// or lacks `ctime`, and `Err(SkipReason::PendingInputs)` if obligations exceed `max`.
pub(crate) fn capture_obligations(
    root: &Path,
    tracked: &BTreeMap<String, (GitOid, bool)>,
    floor: Stamp,
    settled_at: Option<Stamp>,
    run_start: Option<Stamp>,
    verify_blobs: bool,
    max: usize,
) -> Result<BTreeMap<String, Stamp>, SkipReason> {
    let root_meta = fs::metadata(root).ok().filter(|m| m.is_dir()).ok_or(SkipReason::Unknown)?;
    let root_dev = dev_and_ctime(&root_meta).ok_or(SkipReason::Unknown)?.0;
    let ctime_floor = settled_at.map_or(floor, |s| floor.max(s));

    let mut dirs = BTreeSet::new();
    for rel in tracked.keys() {
        let mut end = 0;
        while let Some(i) = rel[end..].find('/') {
            end += i;
            dirs.insert(&rel[..end]);
            end += 1;
        }
    }

    layr_objects::cost::add(layr_objects::cost::Cost::FilesStat, (tracked.len() + dirs.len()) as u64);

    // Check ancestor directories top-down (sorted by path so parents always precede children)
    // to prevent symlink traversal outside `root` and detect moved/swapped directories.
    let mut tainted_dirs: HashSet<&str> = HashSet::new();
    let mut out = BTreeMap::new();
    for d in dirs {
        if has_ancestor_in(d, &tainted_dirs) {
            tainted_dirs.insert(d);
            out.insert(d.to_owned(), (0, 0));
            if out.len() > max { return Err(SkipReason::PendingInputs); }
            continue;
        }
        match fs::symlink_metadata(root.join(d)) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                tainted_dirs.insert(d);
                out.insert(d.to_owned(), (0, 0));
            }
            Err(_) => return Err(SkipReason::Unknown),
            Ok(m) if !m.is_dir() => {
                tainted_dirs.insert(d);
                out.insert(d.to_owned(), (0, 0));
            }
            Ok(m) => {
                let (dev, ct) = dev_and_ctime(&m).ok_or(SkipReason::Unknown)?;
                if dev != root_dev { return Err(SkipReason::Unknown); }
                let mt = stamp_of(m.modified().map_err(|_| SkipReason::Unknown)?);
                let touched_after = ct >= ctime_floor || run_start.is_some_and(|s| ct >= s && ct > mt);
                if touched_after {
                    tainted_dirs.insert(d);
                    out.insert(d.to_owned(), (0, 0));
                } else if mt >= floor {
                    out.insert(d.to_owned(), if mt > floor { mt } else { (0, 0) });
                }
            }
        }
        if out.len() > max { return Err(SkipReason::PendingInputs); }
    }

    let files: Vec<(&String, &(GitOid, bool))> = tracked.iter().collect();
    let file_hits: Result<Vec<Option<(String, Stamp)>>, SkipReason> = files.par_iter().map(|&(rel, &(oid, is_link))| {
        if has_ancestor_in(rel, &tainted_dirs) {
            return Ok(Some(((*rel).clone(), (0, 0))));
        }
        let p = root.join(rel);
        match fs::symlink_metadata(&p) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(Some(((*rel).clone(), (0, 0)))),
            Err(_) => Err(SkipReason::Unknown),
            Ok(m) => {
                if m.is_symlink() != is_link || (!is_link && !m.is_file()) {
                    return Ok(Some(((*rel).clone(), (0, 0))));
                }
                let (dev, ct) = dev_and_ctime(&m).ok_or(SkipReason::Unknown)?;
                if dev != root_dev { return Err(SkipReason::Unknown); }
                let mt = stamp_of(m.modified().map_err(|_| SkipReason::Unknown)?);
                let t_max = mt.max(ct);
                let touched_after = ct >= ctime_floor || run_start.is_some_and(|s| ct >= s && ct > mt);
                if (verify_blobs || run_start.is_some_and(|s| t_max >= s)) && differs_from_head(&p, oid, is_link) {
                    Ok(Some(((*rel).clone(), (0, 0))))
                } else if mt > floor && (!touched_after || ct <= mt) {
                    Ok(Some(((*rel).clone(), mt)))
                } else if mt >= floor || touched_after {
                    Ok(Some(((*rel).clone(), (0, 0))))
                } else {
                    Ok(None)
                }
            }
        }
    }).collect();

    for (k, v) in file_hits?.into_iter().flatten() {
        out.insert(k, v);
        if out.len() > max { return Err(SkipReason::PendingInputs); }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Root(std::path::PathBuf);
    impl Root { fn path(&self) -> &Path { &self.0 } }
    impl Drop for Root { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn tempdir() -> Root {
        let p = std::env::temp_dir().join(format!("layr-inputs-{}-{}", std::process::id(), rand::random::<u64>()));
        fs::create_dir_all(&p).unwrap();
        Root(p)
    }

    fn set_sec(path: &Path, secs: u64) {
        fs::File::options().write(true).open(path).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn captures_newer_equal_backdated_moved_and_symlink_escape_inputs() {
        let root = tempdir();
        let outside = tempdir();
        fs::write(outside.path().join("secret.rs"), "outside").unwrap();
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
        // Settle right after setup so setup ctimes are strictly before `settled`.
        let settled = layr_objects::fsutil::advance_clock_marker(root.path()).unwrap();
        // Floor = 1_000_000_009: captures `src/new.rs` (> floor) and `src/missing.rs` ((0, 0)),
        // while `src/old.rs` (< floor, ctime < settled) stays clean.
        let owed = capture_obligations(root.path(), &tracked, (1_000_000_009, 0), Some(settled), None, false, 100).unwrap();
        assert_eq!(owed, BTreeMap::from([
            ("src/missing.rs".into(), (0, 0)),
            ("src/new.rs".into(), (1_000_000_010, 0)),
        ]));
        // Exact equal tick (`mt == floor`) is captured conservatively as `(0, 0)`.
        let equal = capture_obligations(root.path(), &tracked, (1_000_000_010, 0), Some(settled), None, false, 100).unwrap();
        assert_eq!(equal, BTreeMap::from([
            ("src/missing.rs".into(), (0, 0)),
            ("src/new.rs".into(), (0, 0)),
        ]));
        // Backdated rewrite with old mtime restored (`touch -r`) after `settled` is caught via ctime.
        fs::write(root.path().join("src/old.rs"), "old").unwrap();
        set_sec(&root.path().join("src/old.rs"), 1_000_000_000);
        let backdated = capture_obligations(root.path(), &tracked, (1_000_000_009, 0), Some(settled), None, false, 100).unwrap();
        assert_eq!(backdated.get("src/old.rs"), Some(&(0, 0)));

        // Re-settle, then swap `src/sub` away and back: `src/sub/dirty.rs` is untouched, but `src/sub` ctime advances.
        let settled2 = layr_objects::fsutil::advance_clock_marker(root.path()).unwrap();
        fs::rename(root.path().join("src/sub"), root.path().join("src/sub_ref")).unwrap();
        fs::rename(root.path().join("src/sub_ref"), root.path().join("src/sub")).unwrap();
        let moved = capture_obligations(root.path(), &tracked, (1_000_000_009, 0), Some(settled2), None, false, 100).unwrap();
        assert_eq!(moved.get("src/sub/dirty.rs"), Some(&(0, 0)));

        // Symlinked ancestor directory is never traversed outside `root` and marks descendants `(0, 0)`.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("esc")).unwrap();
            let esc_tracked = BTreeMap::from([
                ("esc/secret.rs".into(), (git_hash(GitObjKind::Blob, b"outside"), false)),
            ]);
            let esc = capture_obligations(root.path(), &esc_tracked, (2_000_000_000, 0), Some(settled2), None, false, 100).unwrap();
            assert_eq!(esc.get("esc"), Some(&(0, 0)));
            assert_eq!(esc.get("esc/secret.rs"), Some(&(0, 0)));
        }

        // Overflow returns PendingInputs; missing root returns Unknown.
        assert_eq!(
            capture_obligations(root.path(), &tracked, (1_000_000_009, 0), Some(settled2), None, false, 1).unwrap_err(),
            SkipReason::PendingInputs,
        );
        assert_eq!(
            capture_obligations(&root.path().join("no-such-root"), &tracked, (1_000_000_009, 0), Some(settled2), None, false, 100).unwrap_err(),
            SkipReason::Unknown,
        );
    }
}
