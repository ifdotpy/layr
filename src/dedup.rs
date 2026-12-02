//! `layr gc` deduplication of cache folders (docs/cache-overlays.md, "Deduplication").
//!
//! A build tool writes whole new files into a cloned cache folder, so the clone stops sharing
//! with its source. Files with equal content get one copy again:
//!
//! - APFS: whole files. Files of equal size are hashed, compared byte by byte, and the duplicate
//!   is replaced by a clone (`clonefile` to a temporary name, then an atomic rename) that keeps
//!   its mode, owner and mtime. APFS has no block-level API, so partial matches stay.
//! - btrfs: 128 KiB blocks, like `duperemove`. The kernel does the work in `FIDEDUPERANGE`, and
//!   shares an extent only when the bytes are equal. 128 KiB is the largest uncompressed btrfs
//!   extent: smaller blocks split extents into many small ones for little extra gain.
//!
//! Only files in the cache folders of lines are changed. Files in cache states and cache overlay
//! states are read as sources: they are read-only, and they are listed first, so a block that a state
//! holds is the one that a line's copy takes. Symbolic links are never followed. A file with more than
//! one link is skipped. The pass runs after gc released the project lock.
// The block pass is pure code that every platform compiles and tests; only btrfs runs it.
#![cfg_attr(any(target_os = "macos", feature = "overlayfs"), allow(dead_code))]

use crate::repo::Repo;
use anyhow::Result;
use layr_fs_core::{evidence::FType, FsError, RelDir, RelPath, TreeRead};
use layr_fs_unix::DirectoryTree;
use layr_hashers::{FastCryptographic, PurposeHasher};
#[cfg(any(target_os = "macos", test))]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Block size of the btrfs pass.
pub const BLOCK: u64 = 128 * 1024;
/// Smaller files save too little to be worth a hash.
pub const MIN_FILE: u64 = 4096;
/// The kernel shares at most this much per `FIDEDUPERANGE` call.
const MAX_CALL: u64 = 16 * 1024 * 1024;

/// What a file looked like when it was scanned. A change of any field means the file changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
    pub mtime_ns: i64,
}

impl Stamp {
    pub fn of(m: &fs::Metadata) -> Stamp {
        Stamp { dev: m.dev(), ino: m.ino(), size: m.size(), mtime: m.mtime(), mtime_ns: m.mtime_nsec() }
    }
    /// The stamp of a tree entry and its link count; none for a folder.
    fn of_entry(m: &layr_fs_core::EntryMetadata) -> Option<(Stamp, u64)> {
        let link = m.link?;
        let ns = m.attributes.modified_ns;
        let (mtime, mtime_ns) = (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000));
        Some((Stamp { dev: link.device, ino: link.inode, size: m.size, mtime, mtime_ns }, link.count))
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// For messages and the APFS replacement.
    pub path: PathBuf,
    /// The cache root it was found under (an index into the roots of `collect`) and its path there.
    pub root: usize,
    pub rel: RelPath,
    pub stamp: Stamp,
    /// In the cache folder of a line: may be replaced. Otherwise only a source.
    pub target: bool,
}

/// The bytes of a pass. Neither is a count of freed disk: a remapped range frees its old extent only when
/// nothing else (a state, a clone) still references it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bytes {
    /// A dry run: bytes of equal ranges that do not share their extents yet.
    Candidates(u64),
    /// A run: bytes that the file system remapped onto another file's extents.
    Remapped(u64),
}

impl Bytes {
    fn none(dry: bool) -> Self {
        if dry {
            Self::Candidates(0)
        } else {
            Self::Remapped(0)
        }
    }
    fn add(&mut self, n: u64) {
        let (Self::Candidates(total) | Self::Remapped(total)) = self;
        *total += n;
    }
}

/// How a pass ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Complete,
    /// The file system cannot remap ranges (`FIDEDUPERANGE` unsupported): the pass stopped.
    Unsupported,
}

#[derive(Debug, PartialEq)]
pub struct Report {
    pub bytes: Bytes,
    pub files: u64,
    /// Ranges whose remap failed with an error (not "the bytes differ"), and the first error.
    pub failed: u64,
    pub first_failure: Option<String>,
    pub end: End,
    /// Wall clock time of the pass.
    pub seconds: f64,
}

impl Report {
    fn new(dry: bool) -> Self {
        Self { bytes: Bytes::none(dry), files: 0, failed: 0, first_failure: None, end: End::Complete, seconds: 0.0 }
    }
    fn fail(&mut self, error: impl std::fmt::Display) {
        self.failed += 1;
        self.first_failure.get_or_insert_with(|| error.to_string());
    }
    fn merge(&mut self, other: Self) {
        let (Bytes::Candidates(n) | Bytes::Remapped(n)) = other.bytes;
        self.bytes.add(n);
        self.files += other.files;
        self.failed += other.failed;
        if self.first_failure.is_none() {
            self.first_failure = other.first_failure;
        }
        if other.end == End::Unsupported {
            self.end = End::Unsupported;
        }
    }
}

/// The process id of a temporary clone `.layr-dedup-<pid>` (see `apfs::replace`).
fn temp_pid(name: &std::ffi::OsStr) -> Option<i32> {
    let pid: i32 = name.to_str()?.strip_prefix(".layr-dedup-")?.parse().ok()?;
    (pid > 0).then_some(pid)
}

/// True when the process `pid` is gone. A process that exists under another user is alive.
fn process_gone(pid: i32) -> bool {
    use rustix::process::{test_kill_process, Pid};
    match Pid::from_raw(pid) {
        Some(p) => matches!(test_kill_process(p), Err(e) if e == rustix::io::Errno::SRCH),
        None => false,
    }
}

/// An error of a tree lookup, as the I/O error it carries.
fn io_error(error: FsError) -> io::Error {
    match error {
        FsError::Io(error) => error,
        other => io::Error::other(other.to_string()),
    }
}

/// Open the file of `entry` below its cache root, without following a link on the way.
fn open(roots: &[DirectoryTree], entry: &Entry) -> io::Result<File> {
    roots[entry.root].open_native_file(&entry.rel).map_err(io_error)
}

/// The folder `folder` below `base` (a line's folder or a fast line's cache base; empty for `base` itself), each
/// component opened from `base` without following a link. None: absent, not a folder, or a link.
fn open_root(base: &Path, folder: &str) -> io::Result<Option<DirectoryTree>> {
    let absent = |e: &FsError| match e {
        FsError::SymlinkAncestor => true,
        FsError::Io(e) => {
            matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) || e.raw_os_error() == Some(libc::ELOOP)
        }
        _ => false,
    };
    let base = match DirectoryTree::open(base) {
        Ok(base) => base,
        Err(e) if absent(&e) => return Ok(None),
        Err(e) => return Err(io_error(e)),
    };
    let dir = if folder.is_empty() { RelDir::Root } else { RelDir::from_bytes(folder.as_bytes()).map_err(io_error)? };
    match base.open_directory(&dir) {
        Ok(file) => DirectoryTree::from_file(file).map(Some).map_err(io_error),
        Err(e) if absent(&e) => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

/// Remove the file `rel` of `tree`: an unlink without flags from its folder's descriptor, which refuses a folder that
/// took the name since the listing.
fn unlink_file(tree: &DirectoryTree, rel: &RelPath) -> io::Result<()> {
    let bytes = rel.as_bytes();
    let (parent, name) = bytes.iter().rposition(|b| *b == b'/').map_or((&b""[..], bytes), |i| (&bytes[..i], &bytes[i + 1..]));
    let parent = if parent.is_empty() { RelDir::Root } else { RelDir::from_bytes(parent).map_err(io_error)? };
    let dir = tree.open_directory(&parent).map_err(io_error)?;
    Ok(rustix::fs::unlinkat(&dir, layr_objects::fsx::os(name), rustix::fs::AtFlags::empty())?)
}

/// The regular files below the folder `folder` of `base` (`open_root`) that are worth a hash, found from that folder's
/// descriptor without following a link (`DirectoryTree`): a folder that a build replaces during the walk cannot lead
/// it into another tree. The folder goes to `roots`; each entry names its index. An APFS run that died left its
/// temporary clone (`.layr-dedup-<pid>`) behind: it goes unless `dry` (no other backend makes one). An entry that
/// cannot be read is a failure in `report`; one that a build removed is not.
fn collect(
    base: &Path,
    folder: &str,
    target: bool,
    dry: bool,
    roots: &mut Vec<DirectoryTree>,
    out: &mut Vec<Entry>,
    report: &mut Report,
) {
    let root = base.join(folder);
    let mut fail = |path: &Path, e: io::Error| {
        if e.kind() != io::ErrorKind::NotFound {
            report.fail(format_args!("{}: {e}", path.display()));
        }
    };
    let tree = match open_root(base, folder) {
        Ok(Some(tree)) => tree,
        Ok(None) => return,
        Err(e) => return fail(&root, e),
    };
    let at = roots.len();
    let mut stack = vec![RelDir::Root];
    while let Some(dir) = stack.pop() {
        let mut names = Vec::new();
        if let Err(e) = tree.entries(&dir, &mut |name| {
            names.push(dir.join(name));
            Ok(())
        }) {
            fail(&root.join(layr_objects::fsx::os(dir.as_bytes())), io_error(e));
            continue;
        }
        for rel in names {
            let path = root.join(layr_objects::fsx::os(rel.as_bytes()));
            let m = match tree.metadata_without_xattrs(&RelDir::Path(rel.clone())) {
                Ok(Some(m)) => m,
                Ok(None) => continue,
                Err(e) => {
                    fail(&path, io_error(e));
                    continue;
                }
            };
            let name = layr_objects::fsx::os(rel.as_bytes().rsplit(|b| *b == b'/').next().unwrap_or_default());
            match (m.kind, Stamp::of_entry(&m)) {
                (FType::Dir, _) => stack.push(RelDir::Path(rel)),
                (FType::File, _) if cfg!(target_os = "macos") && target && !dry && temp_pid(name).is_some_and(process_gone) => {
                    if let Err(e) = unlink_file(&tree, &rel) {
                        fail(&path, e);
                    }
                }
                (FType::File, Some((stamp, 1))) if stamp.size >= MIN_FILE => {
                    out.push(Entry { path, root: at, rel, stamp, target });
                }
                _ => {}
            }
        }
    }
    roots.push(tree);
}

/// Groups of two or more files of one size, with at least one file that may be replaced.
#[cfg(any(target_os = "macos", test))]
pub fn size_groups(entries: Vec<Entry>) -> Vec<Vec<Entry>> {
    let mut by_size: BTreeMap<u64, Vec<Entry>> = BTreeMap::new();
    for e in entries {
        by_size.entry(e.stamp.size).or_default().push(e);
    }
    by_size.into_values().filter(|g| g.len() > 1 && g.iter().any(|e| e.target)).collect()
}

fn read_full(f: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

#[cfg(target_os = "macos")]
fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut f = open_plain(path)?;
    let (mut h, mut buf) = (FastCryptographic::new(), vec![0u8; 1 << 20]);
    loop {
        let n = read_full(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(*h.finalize().as_bytes())
}

/// Open a regular file without following a link in the last component.
#[cfg(target_os = "macos")]
fn open_plain(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)
}

/// Hashes of the 128 KiB blocks of the first `size` bytes of a file (the last block may be shorter), 16 bytes each.
/// A file that grew since the scan has no more blocks than its scanned size.
fn block_hashes(file: File, size: u64) -> io::Result<Vec<[u8; 16]>> {
    let mut f = file.take(size);
    let (mut out, mut buf) = (Vec::new(), vec![0u8; BLOCK as usize]);
    loop {
        let n = read_full(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        let d = <FastCryptographic as PurposeHasher>::hash(&buf[..n]);
        out.push(d[..16].try_into().expect("16 bytes"));
    }
    Ok(out)
}

/// One range of equal blocks: `dst` file range takes the extents of the `src` file range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
    pub src: usize,
    pub src_off: u64,
    pub dst: usize,
    pub dst_off: u64,
    pub len: u64,
}

/// Block matches between files. `hashes[i]` are the block hashes of `files[i]` (empty for a
/// file that could not be read). The first file with a block is its source; every later block
/// of a file that may be replaced becomes a match. A file never matches itself.
pub fn plan_blocks(files: &[Entry], hashes: &[Vec<[u8; 16]>]) -> Vec<Match> {
    let len_of = |i: usize, b: usize| (files[i].stamp.size - b as u64 * BLOCK).min(BLOCK);
    let mut first: HashMap<[u8; 16], (usize, usize)> = HashMap::new();
    let mut out = Vec::new();
    for (i, hs) in hashes.iter().enumerate() {
        for (b, h) in hs.iter().enumerate() {
            match first.get(h) {
                None => {
                    first.insert(*h, (i, b));
                }
                Some(&(s, sb)) if s != i && files[i].target && len_of(s, sb) == len_of(i, b) => {
                    out.push(Match { src: s, src_off: sb as u64 * BLOCK, dst: i, dst_off: b as u64 * BLOCK, len: len_of(i, b) })
                }
                _ => {}
            }
        }
    }
    out
}

/// Join matches that follow each other in both files into one range. The input is any order.
pub fn merge_runs(mut m: Vec<Match>) -> Vec<Match> {
    m.sort_by_key(|x| (x.dst, x.src, x.dst_off));
    let mut out: Vec<Match> = Vec::new();
    for x in m {
        match out.last_mut() {
            Some(l) if l.dst == x.dst && l.src == x.src && l.dst_off + l.len == x.dst_off && l.src_off + l.len == x.src_off => {
                l.len += x.len
            }
            _ => out.push(x),
        }
    }
    out
}

/// The block pass. `shared(m)` tells that the range already shares its extents; `dedupe(m)`
/// asks the kernel and returns the bytes it remapped before it stopped, and the error that stopped
/// it. A dry run counts the ranges that are not shared yet. Bytes that differ are a miss; a "not
/// supported" error ends the pass, and any other error is counted in the report.
pub fn block_pass(
    files: &[Entry],
    hashes: &[Vec<[u8; 16]>],
    dry: bool,
    shared: &mut dyn FnMut(&Match) -> bool,
    dedupe: &mut dyn FnMut(&Match) -> (u64, io::Result<()>),
) -> Report {
    let todo: Vec<Match> = plan_blocks(files, hashes).into_iter().filter(|m| !shared(m)).collect();
    let mut r = Report::new(dry);
    let mut touched = std::collections::BTreeSet::new();
    for m in merge_runs(todo) {
        let (got, outcome) = if dry { (m.len, Ok(())) } else { dedupe(&m) };
        if got > 0 {
            r.bytes.add(got);
            touched.insert(m.dst);
        }
        match outcome {
            Ok(()) => {}
            Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS)) => {
                r.end = End::Unsupported;
                break;
            }
            // A build removed or replaced the file since the scan.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => r.fail(format_args!("{}: {e}", files[m.dst].path.display())),
        }
    }
    r.files = touched.len() as u64;
    r
}

/// Share the ranges with `FIDEDUPERANGE`, at most 16 MiB per call: the bytes remapped, and the error that stopped
/// the range. Bytes that differ, or a file that is no longer the single-link regular file of the scan, end the range
/// as a miss.
fn dedupe_match(roots: &[DirectoryTree], files: &[Entry], m: &Match) -> (u64, io::Result<()>) {
    let as_scanned = |file: &File, entry: &Entry| -> io::Result<bool> {
        let meta = file.metadata()?;
        Ok(meta.is_file() && meta.nlink() == 1 && Stamp::of(&meta) == entry.stamp)
    };
    // Read-only descriptors: FIDEDUPERANGE accepts a destination that its caller may write or owns.
    let opened = open(roots, &files[m.src]).and_then(|src| {
        let dst = open(roots, &files[m.dst])?;
        Ok((as_scanned(&src, &files[m.src])? && as_scanned(&dst, &files[m.dst])?).then_some((src, dst)))
    });
    let (src, dst) = match opened {
        Ok(Some(pair)) => pair,
        Ok(None) => return (0, Ok(())),
        Err(e) => return (0, Err(e)),
    };
    let mut done = 0;
    while done < m.len {
        let n = (m.len - done).min(MAX_CALL);
        match crate::sys::dedupe_range(&src, m.src_off + done, n, &dst, m.dst_off + done) {
            Ok(crate::sys::Dedupe::Same(got)) if got > 0 => done += got,
            Ok(crate::sys::Dedupe::Same(_)) => {
                return (done, Err(io::Error::other("the kernel remapped no bytes of an equal range")))
            }
            Ok(crate::sys::Dedupe::Differs) => break,
            Err(e) => return (done, Err(e)),
        }
    }
    (done, Ok(()))
}

#[cfg(all(target_os = "linux", not(feature = "overlayfs")))]
fn shared_match(roots: &[DirectoryTree], files: &[Entry], m: &Match) -> bool {
    let (Ok(a), Ok(b)) = (open(roots, &files[m.src]), open(roots, &files[m.dst])) else { return false };
    match (crate::sys::fiemap::physical_at(&a, m.src_off), crate::sys::fiemap::physical_at(&b, m.dst_off)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// An OverlayFS store has no extents to share.
#[cfg(feature = "overlayfs")]
fn share(_: Vec<Entry>, _: &[DirectoryTree], dry: bool) -> Report {
    Report { end: End::Unsupported, ..Report::new(dry) }
}

#[cfg(all(not(target_os = "macos"), not(feature = "overlayfs")))]
fn share(entries: Vec<Entry>, roots: &[DirectoryTree], dry: bool) -> Report {
    let mut unread = Report::new(dry);
    let hashes: Vec<Vec<[u8; 16]>> = entries
        .iter()
        .map(|e| match open(roots, e).and_then(|file| block_hashes(file, e.stamp.size)) {
            Ok(hashes) => hashes,
            Err(error) => {
                // A file that a build removed since the scan is no failure.
                if error.kind() != io::ErrorKind::NotFound {
                    unread.fail(format_args!("{}: {error}", e.path.display()));
                }
                Vec::new()
            }
        })
        .collect();
    let (a, b) = (&entries, &entries);
    let mut r = block_pass(&entries, &hashes, dry, &mut |m| shared_match(roots, a, m), &mut |m| dedupe_match(roots, b, m));
    r.merge(unread);
    r
}

#[cfg(target_os = "macos")]
fn share(entries: Vec<Entry>, _: &[DirectoryTree], dry: bool) -> Report {
    let mut r = Report::new(dry);
    for group in size_groups(entries) {
        // Files that already share all their extents (a clone of a clone) are one class: one
        // hash and one compare serve the whole class.
        let mut classes: Vec<Vec<Entry>> = Vec::new();
        let mut by_extents: HashMap<Vec<(u64, u64, u64)>, usize> = HashMap::new();
        for e in group {
            match apfs::extents(&e.path) {
                Some(x) => match by_extents.get(&x) {
                    Some(&c) => classes[c].push(e),
                    None => {
                        by_extents.insert(x, classes.len());
                        classes.push(vec![e]);
                    }
                },
                None => classes.push(vec![e]),
            }
        }
        let mut by_hash: BTreeMap<[u8; 32], Vec<Vec<Entry>>> = BTreeMap::new();
        for c in classes {
            if let Ok(h) = hash_file(&c[0].path) {
                by_hash.entry(h).or_default().push(c);
            }
        }
        for mut cs in by_hash.into_values().filter(|c| c.len() > 1) {
            let canon_class = cs.remove(cs.iter().position(|c| c.iter().any(|e| !e.target)).unwrap_or(0));
            let canon = canon_class.iter().find(|e| !e.target).unwrap_or(&canon_class[0]);
            for class in &cs {
                if !class.iter().any(|e| e.target) || !apfs::same_bytes(&canon.path, &class[0].path) {
                    continue;
                }
                for dup in class.iter().filter(|e| e.target) {
                    let replaced = dry
                        || apfs::replace(canon, dup).unwrap_or_else(|e| {
                            r.fail(format_args!("{}: {e:#}", dup.path.display()));
                            false
                        });
                    if replaced {
                        r.bytes.add(dup.stamp.size);
                        r.files += 1;
                    }
                }
            }
        }
    }
    r
}

#[cfg(target_os = "macos")]
mod apfs {
    use super::*;
    use std::os::fd::AsFd;

    /// The physical extents of a file, as a key for "shares everything with".
    pub fn extents(path: &Path) -> Option<Vec<(u64, u64, u64)>> {
        let f = open_plain(path).ok()?;
        crate::sys::apfs_extents(&f, f.metadata().ok()?.len())
    }

    pub fn same_bytes(a: &Path, b: &Path) -> bool {
        let (Ok(mut fa), Ok(mut fb)) = (open_plain(a), open_plain(b)) else { return false };
        let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        loop {
            let (Ok(n), Ok(k)) = (read_full(&mut fa, &mut x), read_full(&mut fb, &mut y)) else { return false };
            if n != k || x[..n] != y[..k] {
                return false;
            }
            if n == 0 {
                return true;
            }
        }
    }

    /// Replace `dup` by a clone of `canon` with the mode, owner and mtime of `dup`. Returns
    /// false, and changes nothing, when either file changed since the scan.
    pub fn replace(canon: &Entry, dup: &Entry) -> Result<bool> {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dup.path.parent().ok_or_else(|| anyhow::anyhow!("no parent"))?)?;
        let cf = open_plain(&canon.path)?;
        if Stamp::of(&cf.metadata()?) != canon.stamp {
            return Ok(false);
        }
        let name = format!(".layr-dedup-{}", std::process::id());
        let tmp = dup.path.with_file_name(&name);
        let r = (|| -> Result<bool> {
            crate::sys::apfs_clone_at(cf.as_fd(), dir.as_fd(), &name)?;
            let df = open_plain(&dup.path)?;
            let dm = df.metadata()?;
            if Stamp::of(&dm) != dup.stamp {
                return Ok(false);
            }
            let tf = open_plain(&tmp)?;
            // A clone of a state file is immutable like its source.
            crate::sys::apfs_unseal_fd(tf.as_fd())?;
            crate::sys::apfs_copy_metadata_fd(df.as_fd(), tf.as_fd())?;
            crate::sys::apfs_mtime(&tmp, dm.mtime(), dm.mtime_nsec())?;
            // The check that guards the rename: the duplicate and the source are as scanned.
            if Stamp::of(&fs::symlink_metadata(&dup.path)?) != dup.stamp || Stamp::of(&cf.metadata()?) != canon.stamp {
                return Ok(false);
            }
            fs::rename(&tmp, &dup.path)?;
            Ok(true)
        })();
        if !matches!(r, Ok(true)) {
            if let Ok(tf) = open_plain(&tmp) {
                let _ = crate::sys::apfs_unseal_fd(tf.as_fd());
            }
            let _ = fs::remove_file(&tmp);
        }
        r
    }
}

/// Share equal content inside each cache overlay: the folders of its lines, its states and the
/// cache states of the same folder. Never between two overlays (`target` and `.layr-retest`) and
/// never between projects. A dry run changes nothing and counts what a run would share.
/// States are only read, so no state changes its content or its identifier.
pub fn run(repo: &Repo, dry: bool) -> Result<Report> {
    let started = std::time::Instant::now();
    let mut total = Report::new(dry);
    for (name, folder) in repo.folder_overlays()? {
        let (mut entries, mut roots, mut one) = (Vec::new(), Vec::new(), Report::new(dry));
        // The read-only states first: the first file with a block is the source of the others. An overlay without a
        // project here has none.
        if repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.try_exists()? {
            match repo.overlay_repo(&name) {
                Ok(orepo) => {
                    for (id, _) in orepo.p.db.present_states()? {
                        collect(&orepo.p.state_path(&id), "", false, dry, &mut roots, &mut entries, &mut one);
                    }
                }
                Err(e) => one.fail(format_args!("overlay {name}: {e:#}")),
            }
        }
        for line in repo.lines()? {
            // A fast line keeps the tree behind a link at the visible path, in its cache base (`Repo::cache_root_of`).
            match repo.cache_root_of(&line, &repo.working(&line), &folder) {
                Ok(base) => collect(&base, &folder, true, dry, &mut roots, &mut entries, &mut one),
                Err(e) => one.fail(format_args!("line {}: {folder}: {e:#}", line.name)),
            }
        }
        one.merge(share(entries, &roots, dry));
        // What doctor says after the run, to the readers of this overlay (docs/cache-overlays.md, section 25).
        let causes = [
            (one.end == End::Unsupported).then_some(layr_adapter::Cause::DedupUnsupported),
            (one.failed > 0).then_some(layr_adapter::Cause::DedupFailed),
        ];
        for cause in causes.into_iter().flatten().filter(|_| !dry) {
            use crate::cache_journal::{note_storage, Action, Op};
            note_storage(repo, [name.as_str()], Op::Dedup, Action::Withheld, cause);
        }
        total.merge(one);
    }
    total.seconds = started.elapsed().as_secs_f64();
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(size: u64, target: bool, rel: &RelPath) -> Entry {
        Entry {
            path: PathBuf::from(format!("/x/{size}/{target}")),
            root: 0,
            rel: rel.clone(),
            stamp: Stamp { dev: 1, ino: 1, size, mtime: 0, mtime_ns: 0 },
            target,
        }
    }

    #[test]
    fn candidates_are_groups_of_one_size_with_a_target() -> layr_fs_core::Result<()> {
        let f = RelPath::new("f")?;
        let sizes = [(10, true), (10, false), (20, true), (30, false), (30, false)];
        let g = size_groups(sizes.into_iter().map(|(size, target)| entry(size, target, &f)).collect());
        assert_eq!(g.len(), 1, "a lone file and a group without a target are no candidates");
        assert_eq!(g[0].len(), 2);
        assert_eq!(g[0][0].stamp.size, 10);
        Ok(())
    }

    #[test]
    fn a_changed_file_has_another_stamp() {
        let d = std::env::temp_dir().join(format!("layr-dedup-stamp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let f = d.join("f");
        fs::write(&f, vec![1u8; 5000]).unwrap();
        let before = Stamp::of(&fs::symlink_metadata(&f).unwrap());
        assert_eq!(before, Stamp::of(&fs::symlink_metadata(&f).unwrap()));
        fs::write(&f, vec![2u8; 5000]).unwrap();
        assert_ne!(before, Stamp::of(&fs::symlink_metadata(&f).unwrap()), "mtime moved");
        fs::write(&f, vec![2u8; 6000]).unwrap();
        assert_ne!(before.size, Stamp::of(&fs::symlink_metadata(&f).unwrap()).size);
        let g = d.join("g");
        fs::rename(&f, &g).unwrap();
        fs::write(&f, vec![1u8; 5000]).unwrap();
        assert_ne!(before.ino, Stamp::of(&fs::symlink_metadata(&f).unwrap()).ino, "a new file has a new inode");
        fs::remove_dir_all(&d).unwrap();
    }

    /// A run that died between its clone and its rename leaves `.layr-dedup-<pid>` behind. The
    /// next pass removes it, but only when it is not a dry run and only for a dead process.
    #[test]
    fn a_dead_run_leaves_no_temporary_clone() {
        let d = std::env::temp_dir().join(format!("layr-dedup-dead-{}", crate::ids::new_id()));
        fs::create_dir_all(&d).unwrap();
        let dead = d.join(".layr-dedup-2000000000");
        let live = d.join(format!(".layr-dedup-{}", std::process::id()));
        fs::write(&dead, vec![0u8; 5000]).unwrap();
        fs::write(&live, vec![0u8; 5000]).unwrap();
        let mut out = Vec::new();
        collect(&d, "", true, true, &mut Vec::new(), &mut out, &mut Report::new(false));
        assert!(dead.exists(), "a dry run changes nothing");
        collect(&d, "", false, false, &mut Vec::new(), &mut out, &mut Report::new(false));
        assert!(dead.exists(), "a read-only source is never changed");
        collect(&d, "", true, false, &mut Vec::new(), &mut out, &mut Report::new(false));
        assert_eq!(dead.exists(), !cfg!(target_os = "macos"), "only APFS runs make (and remove) such clones");
        assert!(live.exists(), "a live run keeps its clone");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn collect_skips_links_small_files_and_hard_links() {
        let d = std::env::temp_dir().join(format!("layr-dedup-collect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("sub/big"), vec![0u8; 5000]).unwrap();
        fs::write(d.join("small"), b"x").unwrap();
        fs::write(d.join("linked"), vec![0u8; 5000]).unwrap();
        fs::hard_link(d.join("linked"), d.join("linked2")).unwrap();
        std::os::unix::fs::symlink(d.join("sub/big"), d.join("link")).unwrap();
        let mut out = Vec::new();
        collect(&d, "", true, false, &mut Vec::new(), &mut out, &mut Report::new(false));
        assert_eq!(out.len(), 1);
        assert!(out[0].path.ends_with("sub/big"));
        let mut via_link = Vec::new();
        collect(&d, "link", true, false, &mut Vec::new(), &mut via_link, &mut Report::new(false));
        assert!(via_link.is_empty(), "a link as the root is not followed");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_file_that_grew_has_the_blocks_of_its_scanned_size() -> io::Result<()> {
        let d = std::env::temp_dir().join(format!("layr-dedup-grew-{}", crate::ids::new_id()));
        fs::create_dir_all(&d)?;
        let f = d.join("f");
        fs::write(&f, vec![3u8; 2 * 128 * 1024 + 5])?;
        assert_eq!(block_hashes(File::open(&f)?, BLOCK + 1)?.len(), 2);
        assert_eq!(block_hashes(File::open(&f)?, BLOCK)?.len(), 1);
        fs::remove_dir_all(&d)
    }

    /// The walk and the opens stay below the cache root: a linked folder is not entered, and a folder that a build
    /// replaced by a link after the scan does not lead an open into the other tree.
    #[test]
    fn collection_and_opens_stay_in_the_cache_root() -> io::Result<()> {
        let d = std::env::temp_dir().join(format!("layr-dedup-confined-{}", crate::ids::new_id()));
        let (root, outside) = (d.join("cache"), d.join("outside"));
        fs::create_dir_all(root.join("sub"))?;
        fs::create_dir_all(&outside)?;
        fs::write(root.join("sub/f"), vec![1u8; 5000])?;
        fs::write(outside.join("f"), vec![1u8; 5000])?;
        std::os::unix::fs::symlink(&outside, root.join("link"))?;
        let (mut roots, mut out, mut report) = (Vec::new(), Vec::new(), Report::new(false));
        collect(&d, "cache/sub/..", true, false, &mut roots, &mut out, &mut report);
        assert_eq!(report.failed, 1, "a folder name is checked");
        let mut report = Report::new(false);
        collect(&d, "cache", true, false, &mut roots, &mut out, &mut report);
        assert_eq!(out.iter().map(|e| e.rel.as_bytes()).collect::<Vec<_>>(), [b"sub/f".as_slice()]);
        assert_eq!(report.failed, 0);
        assert!(open(&roots, &out[0]).is_ok());
        fs::rename(root.join("sub"), d.join("moved"))?;
        std::os::unix::fs::symlink(&outside, root.join("sub"))?;
        assert!(open(&roots, &out[0]).is_err(), "a replaced folder is not followed");
        // A nested cache folder is found component by component: a link on the way is not followed.
        fs::create_dir_all(outside.join("deep"))?;
        fs::write(outside.join("deep/g"), vec![1u8; 5000])?;
        let (mut nested, mut report) = (Vec::new(), Report::new(false));
        collect(&root, "link/deep", true, false, &mut roots, &mut nested, &mut report);
        assert!(nested.is_empty() && report.failed == 0, "nothing below a linked folder");
        fs::remove_dir_all(&d)
    }

    /// The stale-clone cleanup removes a file only: a folder that took the name keeps its content.
    #[test]
    fn the_cleanup_unlinks_files_only() -> io::Result<()> {
        let d = std::env::temp_dir().join(format!("layr-dedup-unlink-{}", crate::ids::new_id()));
        fs::create_dir_all(d.join("a/.layr-dedup-2000000000"))?;
        fs::write(d.join("a/.layr-dedup-2000000000/kept"), b"x")?;
        fs::write(d.join("a/file"), b"x")?;
        let tree = DirectoryTree::open(&d).map_err(io_error)?;
        let rel = |p: &str| RelPath::new(p).map_err(io_error);
        assert!(unlink_file(&tree, &rel("a/.layr-dedup-2000000000")?).is_err());
        assert!(d.join("a/.layr-dedup-2000000000/kept").exists());
        unlink_file(&tree, &rel("a/file")?)?;
        assert!(!d.join("a/file").exists());
        fs::remove_dir_all(&d)
    }

    fn h(n: u8) -> [u8; 16] {
        [n; 16]
    }

    #[test]
    fn blocks_match_at_other_offsets_and_merge_into_runs() -> layr_fs_core::Result<()> {
        let f = RelPath::new("f")?;
        let big = BLOCK * 3;
        let files = vec![entry(big, false, &f), entry(big + BLOCK, true, &f)];
        // File 1 holds the blocks of file 0 behind one new block.
        let hashes = vec![vec![h(1), h(2), h(3)], vec![h(9), h(1), h(2), h(3)]];
        let plan = plan_blocks(&files, &hashes);
        assert_eq!(plan.len(), 3);
        let runs = merge_runs(plan);
        assert_eq!(runs, vec![Match { src: 0, src_off: 0, dst: 1, dst_off: BLOCK, len: BLOCK * 3 }]);
        Ok(())
    }

    #[test]
    fn a_source_only_file_is_never_changed_and_no_file_matches_itself() -> layr_fs_core::Result<()> {
        let f = RelPath::new("f")?;
        let files = vec![entry(BLOCK * 2, true, &f), entry(BLOCK * 2, false, &f)];
        let hashes = vec![vec![h(1), h(1)], vec![h(1), h(2)]];
        assert!(plan_blocks(&files, &hashes).is_empty());
        let only_src = vec![entry(BLOCK, false, &f), entry(BLOCK, false, &f)];
        assert!(plan_blocks(&only_src, &[vec![h(1)], vec![h(1)]]).is_empty());
        Ok(())
    }

    #[test]
    fn the_block_pass_skips_shared_ranges_and_dry_run_calls_nothing() -> layr_fs_core::Result<()> {
        let f = RelPath::new("f")?;
        let files = vec![entry(BLOCK * 2, false, &f), entry(BLOCK * 2, true, &f)];
        let hashes = vec![vec![h(1), h(2)], vec![h(1), h(2)]];
        let mut calls = Vec::new();
        let dry = block_pass(&files, &hashes, true, &mut |_| false, &mut |m| {
            calls.push(*m);
            (m.len, Ok(()))
        });
        assert_eq!((dry.bytes, dry.files), (Bytes::Candidates(BLOCK * 2), 1));
        assert!(calls.is_empty());
        let r = block_pass(&files, &hashes, false, &mut |m| m.dst_off == 0, &mut |m| {
            calls.push(*m);
            (m.len, Ok(()))
        });
        assert_eq!(r.bytes, Bytes::Remapped(BLOCK), "the first block already shares");
        assert_eq!(calls.len(), 1);
        let unsupported =
            block_pass(&files, &hashes, false, &mut |_| false, &mut |_| (0, Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))));
        assert_eq!((unsupported.bytes, unsupported.end, unsupported.failed), (Bytes::Remapped(0), End::Unsupported, 0));
        let failed =
            block_pass(&files, &hashes, false, &mut |_| false, &mut |_| (BLOCK, Err(io::Error::from_raw_os_error(libc::EIO))));
        assert_eq!(
            (failed.bytes, failed.end, failed.failed),
            (Bytes::Remapped(BLOCK), End::Complete, 1),
            "an error is not silent, and the bytes remapped before it count"
        );
        assert!(failed.first_failure.is_some_and(|e| e.contains("/x/")));
        let vanished =
            block_pass(&files, &hashes, false, &mut |_| false, &mut |_| (0, Err(io::Error::from(io::ErrorKind::NotFound))));
        assert_eq!(vanished.failed, 0, "a file that a build replaced is a miss");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn pair(name: &str) -> (PathBuf, Entry, Entry) {
        let d = std::env::temp_dir().join(format!("layr-dedup-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("canon"), vec![7u8; 9000]).unwrap();
        fs::write(d.join("dup"), vec![7u8; 9000]).unwrap();
        let e = |n: &str, target| {
            let p = d.join(n);
            Entry {
                stamp: Stamp::of(&fs::symlink_metadata(&p).unwrap()),
                path: p,
                root: 0,
                rel: RelPath::new(n).unwrap(),
                target,
            }
        };
        let (c, u) = (e("canon", false), e("dup", true));
        (d, c, u)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_replace_keeps_mtime_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (d, c, u) = pair("ok");
        fs::set_permissions(&u.path, fs::Permissions::from_mode(0o640)).unwrap();
        crate::sys::apfs_mtime(&u.path, 1_577_934_245, 123).unwrap();
        let u = Entry { stamp: Stamp::of(&fs::symlink_metadata(&u.path).unwrap()), ..u };
        assert!(apfs::replace(&c, &u).unwrap());
        let m = fs::symlink_metadata(&u.path).unwrap();
        assert_ne!(m.ino(), u.stamp.ino, "a new inode");
        assert_eq!((m.mtime(), m.mtime_nsec(), m.mode() & 0o777), (1_577_934_245, 123, 0o640));
        assert_eq!(fs::read(&u.path).unwrap(), vec![7u8; 9000]);
        assert_eq!(apfs::extents(&c.path), apfs::extents(&u.path));
        assert_eq!(fs::read_dir(&d).unwrap().count(), 2, "no temporary file");
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_replace_skips_a_file_that_changed_after_the_scan() {
        let (d, c, u) = pair("changed");
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&u.path, vec![8u8; 9000]).unwrap();
        assert!(!apfs::replace(&c, &u).unwrap(), "the duplicate changed");
        assert_eq!(fs::read(&u.path).unwrap(), vec![8u8; 9000]);
        let (_, c2, u2) = pair("srcchanged");
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&c2.path, vec![7u8; 9000]).unwrap();
        assert!(!apfs::replace(&c2, &u2).unwrap(), "the source changed");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 2, "no temporary file");
        for n in ["changed", "srcchanged"] {
            let _ = fs::remove_dir_all(std::env::temp_dir().join(format!("layr-dedup-{n}-{}", std::process::id())));
        }
    }
}
