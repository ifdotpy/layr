//! Which tracked inputs were written in an interval: between two scans of a workspace, or since a
//! reading of its file clock. A file or link counts when its `lstat` changed. A directory on a
//! tracked path counts, of unknown time, when its `lstat` changed: an entry was added, removed or
//! renamed in it, even one that is gone again. When its parent changed too, every file below it
//! counts as well: moving it away and back leaves them untouched, but redirects their paths meanwhile.

use crate::adapters::Stamp;
use layr_objects::fsutil::{ctime_marker, CtimeScope, FileStatKey};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The `lstat` of each tracked file and link and of every directory on their paths (`""` is the
/// root), all on the root's filesystem. `None`: the path is absent.
pub struct InputScan {
    /// Path → whether it is a directory on a tracked path.
    paths: BTreeMap<String, bool>,
    stats: Vec<Option<FileStatKey>>,
}

impl InputScan {
    /// `None` when an input cannot be read for another reason than being absent, has no `ctime`,
    /// or lives on another filesystem than the root: a reading of the root's clock does not cover it.
    pub fn new(root: &Path, tracked: impl IntoIterator<Item = String>) -> Option<Self> {
        let mut paths = BTreeMap::from([(String::new(), true)]);
        for rel in tracked {
            let mut end = 0;
            while let Some(i) = rel[end..].find('/') {
                end += i;
                paths.insert(rel[..end].to_owned(), true);
                end += 1;
            }
            paths.entry(rel).or_insert(false);
        }
        Self::stat(root, paths)
    }

    fn stat(root: &Path, paths: BTreeMap<String, bool>) -> Option<Self> {
        let list: Vec<&String> = paths.keys().collect();
        layr_objects::cost::add(layr_objects::cost::Cost::FilesStat, list.len() as u64);
        let stats = list.par_iter().map(|rel| match fs::symlink_metadata(root.join(rel)) {
            Ok(m) => Some(Some(FileStatKey::of(&m))),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some(None),
            Err(_) => None,
        }).collect::<Option<Vec<_>>>()?;
        let dev = stats[0].as_ref()?.dev;
        stats.iter().flatten().all(|k| k.dev == dev && k.ctime_secs > 0).then_some(Self { paths, stats })
    }

    /// The same paths now.
    pub fn rescan(&self, root: &Path) -> Option<Self> { Self::stat(root, self.paths.clone()) }

    /// Inputs written between this scan and `post`. Any write during a command has ambiguous
    /// ordering relative to outputs written by that command, so its time is unknown (`(0, 0)`).
    pub fn written_until(&self, post: &Self, clock: Stamp) -> Vec<(String, Stamp)> {
        self.written(post, false, |i| self.stats[i] != post.stats[i] || self.stats[i].as_ref().is_some_and(|k| ctime(k) >= clock))
    }

    /// Inputs written at or after `since`, a [`file_clock`] reading, or gone.
    pub fn written_since(&self, since: Stamp) -> Vec<(String, Stamp)> {
        self.written(self, true, |i| self.stats[i].as_ref().is_none_or(|k| mtime(k).max(ctime(k)) >= since))
    }

    fn written(&self, now: &Self, keep_stamp: bool, changed: impl Fn(usize) -> bool) -> Vec<(String, Stamp)> {
        let index: BTreeMap<&str, usize> = self.paths.keys().enumerate().map(|(i, p)| (p.as_str(), i)).collect();
        let moved: BTreeSet<&str> = self.paths.iter().enumerate()
            .filter(|(i, (p, dir))| **dir && !p.is_empty() && changed(*i) && changed(index[parent(p)]))
            .map(|(_, (p, _))| p.as_str()).collect();
        let under_moved = |p: &str| {
            let mut cur = p;
            while !cur.is_empty() {
                cur = parent(cur);
                if moved.contains(cur) { return true; }
            }
            false
        };
        // A write is no older than its `ctime`, even when the old `mtime` was put back. A directory,
        // a file below a moved one, or one written during a command has no proven time of its own.
        self.paths.iter().enumerate()
            .filter(|(i, (p, dir))| changed(*i) || (!**dir && under_moved(p)))
            .map(|(i, (p, dir))| (p.clone(), now.stats[i].as_ref().filter(|_| keep_stamp && !*dir && !under_moved(p)).map_or((0, 0), |k| mtime(k).max(ctime(k))))).collect()
    }
}

fn parent(p: &str) -> &str { p.rfind('/').map_or("", |i| &p[..i]) }

fn mtime(k: &FileStatKey) -> Stamp { (k.mtime_secs, k.mtime_nanos) }

fn ctime(k: &FileStatKey) -> Stamp { (k.ctime_secs, k.ctime_nanos as u32) }

pub(crate) fn stamp_of(time: SystemTime) -> Stamp {
    time.duration_since(UNIX_EPOCH).map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()))
}

/// A reading of the file clock on `root`'s filesystem: every later write to an input there gets a
/// `ctime` at or after it. It touches the access time of `root/.git`, never a tracked path. `None`
/// when that filesystem does not keep `ctime` for `scope` or the probe lives on another one. A
/// reading for [`CtimeScope::Mount`] holds only while the caller keeps the mount open.
pub fn file_clock(root: &Path, scope: CtimeScope) -> Option<Stamp> {
    let marker = ctime_marker(&fs::File::open(root.join(".git")).ok()?, scope)?;
    (marker.dev == FileStatKey::of(&fs::symlink_metadata(root).ok()?).dev).then(|| ctime(&marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Root(std::path::PathBuf);
    impl Root { fn path(&self) -> &Path { &self.0 } }
    impl Drop for Root { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn tempdir() -> Root {
        Root(std::env::temp_dir().join(format!("layr-inputs-{}-{}", std::process::id(), rand::random::<u64>())))
    }

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join("src/main.rs"), "A").unwrap();
        fs::write(root.join("src/sub/lib.rs"), "L").unwrap();
        fs::write(root.join("Cargo.toml"), "C").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("Cargo.toml", root.join("link")).unwrap();
    }

    fn tracked() -> Vec<String> {
        ["src/main.rs", "src/sub/lib.rs", "Cargo.toml", "link"].map(String::from).to_vec()
    }

    fn names(w: Vec<(String, Stamp)>) -> Vec<String> { w.into_iter().map(|(p, _)| p).collect() }

    /// A clock reading after every write in a test: only a changed key counts.
    const LATER: Stamp = (i64::MAX, 0);

    #[test]
    fn a_directory_moved_away_and_back_writes_every_input_below_it() {
        let root = tempdir();
        tree(root.path());
        let pre = InputScan::new(root.path(), tracked()).unwrap();
        // An unrelated output changes only the root's entries; an untouched link nothing.
        fs::write(root.path().join("out"), "x").unwrap();
        assert_eq!(pre.written_until(&pre.rescan(root.path()).unwrap(), LATER), [("".into(), (0, 0))]);
        let r = root.path();
        fs::rename(r.join("src"), r.join("ref")).unwrap();
        fs::create_dir(r.join("src")).unwrap();
        fs::write(r.join("src/main.rs"), "Z").unwrap();
        fs::remove_dir_all(r.join("src")).unwrap();
        fs::rename(r.join("ref"), r.join("src")).unwrap();
        let post = pre.rescan(r).unwrap();
        assert_eq!(names(pre.written_until(&post, LATER)), ["", "src", "src/main.rs", "src/sub/lib.rs"]);
    }

    /// A file added to a tracked directory and removed again leaves its listing changed: the
    /// directory counts, of unknown time, and no tracked file does.
    #[test]
    fn a_transient_file_in_a_tracked_directory_writes_the_directory() {
        let root = tempdir();
        tree(root.path());
        let pre = InputScan::new(root.path(), tracked()).unwrap();
        fs::write(root.path().join("src/sub/tmp"), "t").unwrap();
        fs::remove_file(root.path().join("src/sub/tmp")).unwrap();
        assert_eq!(pre.written_until(&pre.rescan(root.path()).unwrap(), LATER), [("src/sub".into(), (0, 0))]);
        // An input or directory in the clock's own tick or later is uncertain.
        assert_eq!(names(pre.written_until(&pre.rescan(root.path()).unwrap(), (0, 0))).len(), tracked().len() + 3);
    }

    /// A write that puts the old modification time back still moves `ctime`, which counts.
    #[test]
    fn an_old_time_put_back_is_a_write() {
        let root = tempdir();
        tree(root.path());
        let path = root.path().join("src/main.rs");
        // A known old time, so the write's `ctime` is later even on a coarse clock.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let set_old = || fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        set_old();
        fs::write(&path, "A").unwrap();
        set_old();
        let scan = InputScan::new(root.path(), tracked()).unwrap();
        let key = FileStatKey::of(&fs::metadata(&path).unwrap());
        assert!(mtime(&key) < ctime(&key), "{key:?}");
        assert!(names(scan.written_since(ctime(&key))).contains(&"src/main.rs".to_owned()));
        assert!(scan.written_since(LATER).is_empty());
        fs::remove_file(root.path().join("Cargo.toml")).unwrap();
        let scan = InputScan::new(root.path(), tracked()).unwrap();
        assert_eq!(scan.written_since(LATER), [("Cargo.toml".into(), (0, 0))]);
    }

    /// A clock reading needs a filesystem that keeps `ctime`. Where one exists, a later write
    /// reaches it.
    #[test]
    fn a_clock_is_read_only_where_ctime_is_kept() {
        let root = tempdir();
        tree(root.path());
        let clock = file_clock(root.path(), CtimeScope::Durable);
        assert_eq!(clock.is_some(), layr_objects::fsutil::path_has_trusted_ctime(root.path()));
        assert_eq!(file_clock(root.path(), CtimeScope::Mount).is_some(), layr_objects::fsutil::ctime_scope(layr_objects::fsutil::StatAt::Path(root.path())).is_some());
        if let Some(clock) = clock {
            fs::write(root.path().join("src/main.rs"), "B").unwrap();
            assert!(ctime(&FileStatKey::of(&fs::metadata(root.path().join("src/main.rs")).unwrap())) >= clock);
        }
    }
}
