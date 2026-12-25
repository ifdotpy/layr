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
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-input comparison floor for a timestamp build graph.
/// `global` applies to every tracked path; `subtrees` applies to a directory and
/// all tracked paths beneath it; `files` applies to an exact tracked path.
/// The effective floor for any path is the minimum of all matching bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputFloor {
    pub(crate) min_output: Stamp,
    pub(crate) global: Option<Stamp>,
    pub(crate) subtrees: BTreeMap<String, Stamp>,
    pub(crate) files: BTreeMap<String, Stamp>,
}

impl InputFloor {
    pub(crate) fn uniform(floor: Stamp) -> Self {
        Self { min_output: floor, global: Some(floor), subtrees: BTreeMap::new(), files: BTreeMap::new() }
    }

    pub(crate) fn empty(min_output: Stamp) -> Self {
        Self { min_output, global: None, subtrees: BTreeMap::new(), files: BTreeMap::new() }
    }

    pub(crate) fn min_global(&mut self, stamp: Stamp) {
        self.global = Some(self.global.map_or(stamp, |cur| cur.min(stamp)));
    }

    pub(crate) fn min_subtree(&mut self, dir: String, stamp: Stamp) {
        if dir.is_empty() {
            self.min_global(stamp);
        } else {
            self.subtrees.entry(dir).and_modify(|cur| *cur = (*cur).min(stamp)).or_insert(stamp);
        }
    }

    pub(crate) fn min_file(&mut self, rel: String, stamp: Stamp) {
        self.files.entry(rel).and_modify(|cur| *cur = (*cur).min(stamp)).or_insert(stamp);
    }

    fn min_ancestors(&self, path: &str, mut f: Option<Stamp>) -> Option<Stamp> {
        if !self.subtrees.is_empty() {
            let mut end = 0;
            while let Some(i) = path[end..].find('/') {
                end += i;
                if let Some(&s) = self.subtrees.get(&path[..end]) { f = Some(f.map_or(s, |c| c.min(s))); }
                end += 1;
            }
        }
        f
    }

    fn for_dir(&self, d: &str) -> Option<Stamp> {
        let mut f = self.global;
        if let Some(&s) = self.subtrees.get(d) { f = Some(f.map_or(s, |c| c.min(s))); }
        self.min_ancestors(d, f)
    }

    pub(crate) fn for_file(&self, rel: &str) -> Option<Stamp> {
        let mut f = self.global;
        if let Some(&s) = self.files.get(rel) { f = Some(f.map_or(s, |c| c.min(s))); }
        self.min_ancestors(rel, f)
    }
}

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

/// Capture obligations for a timestamp graph in `root`:
/// * Ancestor directories of `tracked` are checked top-down first so a symlinked or missing
///   ancestor is never traversed; every tracked file beneath a missing, non-directory, or
///   metadata-changed ancestor (`ctime >= max(file_floor, settled_at)`) gets `(0, 0)` (even when
///   the directory also contains the cache itself, preventing `mv src ref && ... && mv ref src`
///   bypasses).
/// * Every tracked file/link watched by `floor` with `mtime >= file_floor`, `ctime >= ctime_floor`,
///   or any tracked file whose content differs from HEAD (when `verify_blobs` is true for mutable
///   Git workspaces, or when touched at/after `run_start`) gets its exact `mtime` (when
///   `mtime > file_floor` and unbackdated) or `(0, 0)`.
///
/// Returns `Err(SkipReason::Unknown)` if `root` or an input cannot be stat'd, crosses devices,
/// or lacks `ctime`, and `Err(SkipReason::PendingInputs)` if obligations exceed `max`.
pub(crate) fn capture_obligations(
    root: &Path,
    tracked: &BTreeMap<String, (GitOid, bool)>,
    floor: &InputFloor,
    settled_at: Option<Stamp>,
    run_start: Option<Stamp>,
    verify_blobs: bool,
    max: usize,
) -> Result<BTreeMap<String, Stamp>, SkipReason> {
    let root_meta = fs::metadata(root).ok().filter(|m| m.is_dir()).ok_or(SkipReason::Unknown)?;
    let root_dev = dev_and_ctime(&root_meta).ok_or(SkipReason::Unknown)?.0;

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
    let mut bad_dirs: HashSet<&str> = HashSet::new();
    let mut dir_max_ct: HashMap<&str, Stamp> = HashMap::with_capacity(dirs.len());
    let mut backdated_dirs: HashSet<&str> = HashSet::new();
    let mut out = BTreeMap::new();
    for d in dirs {
        let parent = d.rfind('/').map(|i| &d[..i]);
        if parent.is_some_and(|p| bad_dirs.contains(p)) {
            bad_dirs.insert(d);
            out.insert(d.to_owned(), (0, 0));
            if out.len() > max { return Err(SkipReason::PendingInputs); }
            continue;
        }
        match fs::symlink_metadata(root.join(d)) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                bad_dirs.insert(d);
                out.insert(d.to_owned(), (0, 0));
            }
            Err(_) => return Err(SkipReason::Unknown),
            Ok(m) if !m.is_dir() => {
                bad_dirs.insert(d);
                out.insert(d.to_owned(), (0, 0));
            }
            Ok(m) => {
                let (dev, ct) = dev_and_ctime(&m).ok_or(SkipReason::Unknown)?;
                if dev != root_dev { return Err(SkipReason::Unknown); }
                let mt = stamp_of(m.modified().map_err(|_| SkipReason::Unknown)?);
                let anc_ct = parent.and_then(|p| dir_max_ct.get(p).copied()).map_or(ct, |p| p.max(ct));
                dir_max_ct.insert(d, anc_ct);
                let is_backdated = parent.is_some_and(|p| backdated_dirs.contains(p))
                    || run_start.is_some_and(|s| ct >= s && ct > mt);
                if is_backdated { backdated_dirs.insert(d); }
                if let Some(df) = floor.for_dir(d) {
                    let ctime_floor = settled_at.map_or(df, |s| df.max(s));
                    if is_backdated || anc_ct >= ctime_floor {
                        out.insert(d.to_owned(), (0, 0));
                    } else if mt >= df {
                        out.insert(d.to_owned(), if mt > df { mt } else { (0, 0) });
                    }
                }
            }
        }
        if out.len() > max { return Err(SkipReason::PendingInputs); }
    }

    let files: Vec<(&String, &(GitOid, bool))> = tracked.iter().collect();
    let file_hits: Result<Vec<Option<(String, Stamp)>>, SkipReason> = files.par_iter().map(|&(rel, &(oid, is_link))| {
        let parent = rel.rfind('/').map(|i| &rel[..i]);
        if parent.is_some_and(|p| bad_dirs.contains(p)) {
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
                if (verify_blobs || run_start.is_some_and(|s| t_max >= s)) && differs_from_head(&p, oid, is_link) {
                    return Ok(Some(((*rel).clone(), (0, 0))));
                }
                let Some(ff) = floor.for_file(rel) else { return Ok(None); };
                let ctime_floor = settled_at.map_or(ff, |s| ff.max(s));
                let anc_tainted = parent.is_some_and(|d| {
                    backdated_dirs.contains(d) || dir_max_ct.get(d).is_some_and(|&act| act >= ctime_floor)
                });
                if anc_tainted {
                    return Ok(Some(((*rel).clone(), (0, 0))));
                }
                let touched_after = ct >= ctime_floor || run_start.is_some_and(|s| ct >= s && ct > mt);
                if mt > ff && (!touched_after || ct <= mt) {
                    Ok(Some(((*rel).clone(), mt)))
                } else if mt >= ff || touched_after {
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
        let f = |s| InputFloor::uniform((s, 0));
        // Floor = 1_000_000_009: captures `src/new.rs` (> floor) and `src/missing.rs` ((0, 0)),
        // while `src/old.rs` (< floor, ctime < settled) stays clean.
        let owed = capture_obligations(root.path(), &tracked, &f(1_000_000_009), Some(settled), None, false, 100).unwrap();
        assert_eq!(owed, BTreeMap::from([
            ("src/missing.rs".into(), (0, 0)),
            ("src/new.rs".into(), (1_000_000_010, 0)),
        ]));
        // Exact equal tick (`mt == floor`) is captured conservatively as `(0, 0)`.
        let equal = capture_obligations(root.path(), &tracked, &f(1_000_000_010), Some(settled), None, false, 100).unwrap();
        assert_eq!(equal, BTreeMap::from([
            ("src/missing.rs".into(), (0, 0)),
            ("src/new.rs".into(), (0, 0)),
        ]));
        // Backdated rewrite with old mtime restored (`touch -r`) after `settled` is caught via ctime.
        fs::write(root.path().join("src/old.rs"), "old").unwrap();
        set_sec(&root.path().join("src/old.rs"), 1_000_000_000);
        let backdated = capture_obligations(root.path(), &tracked, &f(1_000_000_009), Some(settled), None, false, 100).unwrap();
        assert_eq!(backdated.get("src/old.rs"), Some(&(0, 0)));

        // Re-settle, then swap `src/sub` away and back: `src/sub/dirty.rs` is untouched, but `src/sub` ctime advances.
        let settled2 = layr_objects::fsutil::advance_clock_marker(root.path()).unwrap();
        fs::rename(root.path().join("src/sub"), root.path().join("src/sub_ref")).unwrap();
        fs::rename(root.path().join("src/sub_ref"), root.path().join("src/sub")).unwrap();
        let moved = capture_obligations(root.path(), &tracked, &f(1_000_000_009), Some(settled2), None, false, 100).unwrap();
        assert_eq!(moved.get("src/sub/dirty.rs"), Some(&(0, 0)));

        // Per-file InputFloor isolates a rebuilt crate from an older crate while still catching swapped dirs.
        let mut scoped = InputFloor::empty((1_000_000_009, 0));
        scoped.min_file("src/old.rs".into(), (1_000_000_009, 0));
        scoped.min_file("src/new.rs".into(), (2_000_000_000, 0));
        scoped.min_file("src/sub/dirty.rs".into(), (1_000_000_009, 0));
        let scoped_owed = capture_obligations(root.path(), &tracked, &scoped, Some(settled2), None, false, 100).unwrap();
        assert!(!scoped_owed.contains_key("src/new.rs"), "rebuilt file must stay clean: {scoped_owed:?}");
        assert_eq!(scoped_owed.get("src/sub/dirty.rs"), Some(&(0, 0)), "swapped ancestor must still taint watched file");

        // Symlinked ancestor directory is never traversed outside `root` and marks descendants `(0, 0)`.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("esc")).unwrap();
            let esc_tracked = BTreeMap::from([
                ("esc/secret.rs".into(), (git_hash(GitObjKind::Blob, b"outside"), false)),
            ]);
            let esc = capture_obligations(root.path(), &esc_tracked, &f(2_000_000_000), Some(settled2), None, false, 100).unwrap();
            assert_eq!(esc.get("esc"), Some(&(0, 0)));
            assert_eq!(esc.get("esc/secret.rs"), Some(&(0, 0)));
        }

        // Overflow returns PendingInputs; missing root returns Unknown.
        assert_eq!(
            capture_obligations(root.path(), &tracked, &f(1_000_000_009), Some(settled2), None, false, 1).unwrap_err(),
            SkipReason::PendingInputs,
        );
        assert_eq!(
            capture_obligations(&root.path().join("no-such-root"), &tracked, &f(1_000_000_009), Some(settled2), None, false, 100).unwrap_err(),
            SkipReason::Unknown,
        );
    }
}
