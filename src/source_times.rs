//! The source file times that a cache saw (docs/cache-overlays.md, section 20).
//!
//! Build tools such as cargo compare file times: a source file newer than its build output is built again. A line
//! from a state, a merge and a follow pass write source files with a new time, so a warm cache looks stale. A cache
//! save writes `.layr-times` into each cache folder: path, time, size and content hash of each tracked file of the
//! working copy. The file goes with the cache (snapshots, copies, overlay layers) and goes away with it. A line that
//! takes the cache gives each file whose bytes equal the recorded bytes the recorded time back. Equal bytes make the
//! build output current, whatever the time. A file with other bytes must look newer than the build output, so the
//! tool builds it again: one whose time is not after the save of the cache (the time of `.layr-times`) gets the
//! current time. A line's files can carry an old time (a clone keeps the time of the first write), and a cache
//! built later from other bytes would look current otherwise.
//!
//! A tracked link is a row too (`layr-times 2`, only when there is one; layr 0.60.0 reads it as a receipt without rows,
//! which gives no file an older time): its own
//! time and the tracked path it led to (`End`). A tool reads through the link, so a line that has the link to the same
//! end gives the end the later of its own and the link's time (the end looked that new to the build), and the link its
//! time back. A link to another end makes that end's files other bytes for the cache; the former end keeps its own row.
//! A new end out of the line, or ignored, refuses the cache (`LinkOutside`).

use crate::fsutil;
use crate::ignore_rules::Rules;
use crate::tree::Tree;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The name of the file in a cache folder.
pub const FILE: &str = ".layr-times";

/// One tracked name: modification time (seconds, nanoseconds) and what was there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    sec: i64,
    nsec: i64,
    seen: Seen,
}

/// What a cache saw at a tracked name.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    /// A regular file: its size and content hash.
    File { size: u64, hash: String },
    /// A regular file that the build read through a link: it looked as new as the link, so its time must not end below
    /// the entry's, the later of its own and the link's (`follow`; never written).
    Through { size: u64, hash: String },
    /// A link (its own time), and where it led.
    Link(End),
    /// Other bytes than the line has: a file at the end that a link leads to now instead (`follow`; never written).
    Other,
}

impl Seen {
    fn file(&self) -> Option<(u64, &str)> {
        let (Seen::File { size, hash } | Seen::Through { size, hash }) = self else { return None };
        Some((*size, hash))
    }
}

/// Where a tracked link leads (`end`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    /// A tracked path of the line, without links (`.`: the line itself).
    Inside(String),
    /// Out of the line or ignored: `/` and the git blob id of the resolved path (the path itself is never written).
    Outside(String),
    /// Nowhere: the link does not resolve.
    Nowhere,
}

impl End {
    fn text(&self) -> &str {
        match self {
            End::Inside(text) | End::Outside(text) => text,
            End::Nowhere => "",
        }
    }

    fn parse(text: &str) -> Option<End> {
        match text {
            "" => Some(End::Nowhere),
            t if t.starts_with('/') => Some(End::Outside(t.into())),
            t => (t == "." || fsutil::check_rel(t).is_ok()).then(|| End::Inside(t.into())),
        }
    }
}

/// Where the name `path` of the line leads, through every link: `canon` is the line's canonical path. Nowhere only for
/// a missing end or a loop; another error (a folder that cannot be searched) is no answer.
fn end(canon: &Path, rules: &Rules, path: &Path) -> std::io::Result<End> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let missing = |e: &std::io::Error| matches!(e.kind(), NotFound | NotADirectory) || e.raw_os_error() == Some(libc::ELOOP);
    let real = match std::fs::canonicalize(path) {
        Err(e) if missing(&e) => return Ok(End::Nowhere),
        real => real?,
    };
    Ok(match real.strip_prefix(canon).ok().and_then(Path::to_str) {
        Some("") => End::Inside(".".into()),
        Some(rel) if !rules.ignored(rel, real.is_dir()) => End::Inside(rel.into()),
        _ => End::Outside(format!("/{}", fsutil::git_blob_id(real.as_os_str().as_bytes()))),
    })
}

/// The refusal of a cache whose link leads out of the line, or to an ignored file, at `rel`: no row tells whether its
/// output was built from the bytes there, and no time can be given to them.
fn outside(rel: &str) -> anyhow::Error {
    let why = format!("the link {rel} leads out of the line, to an ignored file, or nowhere");
    layr_adapter::Problem::new(layr_adapter::Cause::LinkOutside, why).into()
}

/// The tracked regular files that the end `at` of the line holds (itself, or the files below it), also through the
/// tracked links there, into `out`. A link there that leads nowhere refuses the cache, and one out of the line when `new`:
/// an end that the cache did not see; at the end it saw, that link has its own row.
fn leaves(w: &Path, canon: &Path, rules: &Rules, cache_root: Option<&Path>, at: &str, new: bool, out: &mut BTreeSet<String>) -> Result<()> {
    let (mut todo, mut done) = (vec![at.to_string()], HashSet::new());
    while let Some(at) = todo.pop() {
        let path = if at == "." { w.to_path_buf() } else { w.join(&at) };
        let (mut files, mut links) = (Vec::new(), Vec::new());
        match std::fs::symlink_metadata(&path) {
            _ if !done.insert(at.clone()) => continue,
            Ok(m) if m.is_dir() => walk(w, &path, rules, cache_root, &mut files, &mut links)?,
            Ok(m) if m.is_file() => files.push(at),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        out.extend(files);
        for link in links {
            match end(canon, rules, &w.join(&link))? {
                End::Inside(next) => todo.push(next),
                End::Outside(_) if !new => {}
                End::Outside(_) | End::Nowhere => return Err(outside(&link)),
            }
        }
    }
    Ok(())
}

/// The tracked files and links of the working folder `w` (the ignore rules keep them) and their entries. `.git` is left
/// out.
fn collect(w: &Path, cache_root: Option<&Path>) -> Result<BTreeMap<String, Entry>> {
    let rules = Rules::new(w);
    let (mut files, mut links) = (Vec::new(), Vec::new());
    walk(w, w, &rules, cache_root, &mut files, &mut links)?;
    let hashes = hash_all(&Tree::open(w)?, &files.iter().map(String::as_str).collect::<Vec<_>>())?;
    let mut out = BTreeMap::new();
    for (rel, hash) in files.into_iter().zip(hashes) {
        // A file that went away during the walk is left out. The entry has the time of the bytes that were read.
        if let Some((hash, m)) = hash {
            out.insert(rel, Entry { sec: m.mtime(), nsec: m.mtime_nsec(), seen: Seen::File { size: m.len(), hash } });
        }
    }
    let canon = std::fs::canonicalize(w)?;
    for rel in links {
        let path = w.join(&rel);
        // An end that cannot be resolved now, or written, is recorded as none: a take that resolves it sees another end.
        let seen = Seen::Link(end(&canon, &rules, &path).ok().filter(|e| !e.text().contains('\n')).unwrap_or(End::Nowhere));
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            out.insert(rel, Entry { sec: m.mtime(), nsec: m.mtime_nsec(), seen });
        }
    }
    Ok(out)
}

/// The tracked regular files (`files`) and links (`links`) below `dir` of `root`; a link is not followed.
fn walk(
    root: &Path,
    dir: &Path,
    rules: &Rules,
    cache_root: Option<&Path>,
    files: &mut Vec<String>,
    links: &mut Vec<String>,
) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = e?.path();
        let rel = path.strip_prefix(root)?.to_string_lossy().into_owned();
        let Ok(m) = std::fs::symlink_metadata(&path) else { continue };
        if rules.ignored(&rel, m.is_dir()) {
            continue;
        }
        if m.file_type().is_symlink() {
            // The links LayrFS leaves out of the line's content are no source files.
            if !cache_root.is_some_and(|root| std::fs::read_link(&path).is_ok_and(|t| crate::fast_cache::is_cache_target(&t, root))) {
                links.push(rel);
            }
        } else if m.is_dir() {
            walk(root, &path, rules, cache_root, files, links)?;
        } else if m.is_file() {
            files.push(rel);
        }
    }
    Ok(())
}

/// The content hash (git blob id) of each file of `tree`, on a few threads, with the metadata of the file that was read.
/// None for a file that cannot be read below the tree without a link, or that is no regular file.
fn hash_all(tree: &Tree, rels: &[&str]) -> Result<Vec<Option<(String, std::fs::Metadata)>>> {
    let hash = |rel: &&str| hash_file(tree, rel);
    let Some(width) = std::num::NonZeroUsize::new(rels.len()) else {
        return Ok(Vec::new());
    };
    crate::pools::run(crate::pools::Priority::Foreground, crate::pools::Width::Items(width), || {
        use rayon::prelude::*;
        rels.par_iter().map(hash).collect()
    })
    .map_err(Into::into)
}

/// The git blob id of one file, with its metadata; None when the file changed while it was read. Source files are
/// small, so the file is read whole.
fn hash_file(tree: &Tree, rel: &str) -> Option<(String, std::fs::Metadata)> {
    let mut f = tree.open_read(rel).ok()?;
    let m = f.metadata().ok()?;
    // `read_to_end` reserves the size that the descriptor reports.
    let mut data = Vec::new();
    f.read_to_end(&mut data).ok()?;
    let after = f.metadata().ok()?;
    (version(&after) == version(&m)).then(|| (fsutil::git_blob_id(&data), after))
}

/// What tells one version of a file from another: its inode, size, modification and inode change times.
fn version(m: &std::fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}

/// Format 1 when no link is tracked, else 2: a link row is `L <sec> <nsec> <length of the end> <end> <path>`.
fn encode(files: &BTreeMap<String, Entry>) -> Result<Vec<u8>> {
    let links = files.values().any(|e| matches!(e.seen, Seen::Link(_)));
    let mut out = String::from(if links { "layr-times 2\n" } else { "layr-times 1\n" });
    for (rel, e) in files {
        // The path is last: it may hold spaces. A path with a newline is left out.
        // A link that no row can name fails the receipt: a take must not miss it.
        match &e.seen {
            Seen::Link(_) if rel.contains('\n') => anyhow::bail!("the link {rel:?} has a newline in its name"),
            _ if rel.contains('\n') => {}
            Seen::File { size, hash } => out.push_str(&format!("{} {} {size} {hash} {rel}\n", e.sec, e.nsec)),
            Seen::Link(end) => out.push_str(&format!("L {} {} {} {} {rel}\n", e.sec, e.nsec, end.text().len(), end.text())),
            // Admission only (`follow`): never written.
            Seen::Through { .. } | Seen::Other => {}
        }
    }
    Ok(out.into_bytes())
}

/// The entries of a `.layr-times` text; None when it is none or has a row that does not parse.
fn decode(text: &str) -> Option<BTreeMap<String, Entry>> {
    let mut out = BTreeMap::new();
    // Rows end with `\n` only: a path may end with `\r`.
    let mut lines = text.split_terminator('\n');
    let links = match lines.next()? {
        "layr-times 1" => false,
        "layr-times 2" => true,
        _ => return None,
    };
    for l in lines {
        if let Some(row) = l.strip_prefix("L ").filter(|_| links) {
            let mut p = row.splitn(4, ' ');
            let (Some(sec), Some(nsec), Some(len), Some(rest)) = (p.next(), p.next(), p.next(), p.next()) else { return None };
            let (Ok(sec), Ok(nsec), Ok(len)) = (sec.parse(), nsec.parse(), len.parse::<usize>()) else { return None };
            let (end, rel) = (rest.get(..len)?, rest.get(len..)?.strip_prefix(' ')?);
            out.insert(rel.to_string(), Entry { sec, nsec, seen: Seen::Link(End::parse(end)?) });
            continue;
        }
        let mut p = l.splitn(5, ' ');
        let (Some(sec), Some(nsec), Some(size), Some(hash), Some(rel)) = (p.next(), p.next(), p.next(), p.next(), p.next())
        else {
            return None;
        };
        let (Ok(sec), Ok(nsec), Ok(size)) = (sec.parse(), nsec.parse(), size.parse()) else { return None };
        out.insert(rel.to_string(), Entry { sec, nsec, seen: Seen::File { size, hash: hash.to_string() } });
    }
    Some(out)
}

/// Writes `.layr-times` for the tracked files of `w` into each cache folder `folders` (relative to `w`) that is a
/// folder. The new file belongs to `own`, including when the service writes as root.
/// Called before the snapshot of a cache save, outside the project lock.
pub fn record(w: &Path, folders: &[String], own: (u32, u32)) -> Result<Recorded> {
    record_in(w, &folders.iter().map(|f| (w.to_path_buf(), f.clone())).collect::<Vec<_>>(), own, None)
}

/// What one `record_in` wrote: the cache folders (absolute) that got the receipt, and the receipt's size and git blob id.
/// The save that recorded it checks its captures with it (`kept`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    dirs: Vec<PathBuf>,
    read_only: Vec<PathBuf>,
    len: u64,
    id: String,
}

impl Recorded {
    pub fn read_only(&self, dir: &Path) -> bool {
        self.read_only.iter().any(|path| path == dir)
    }

    /// Whether `snapshot`, the capture of the cache folder `dir`, holds build output only with this receipt: output
    /// that came later, or a folder put in its place, is no output of those sources.
    pub fn kept(&self, dir: &Path, snapshot: &Path) -> Result<bool> {
        if !crate::cache_overlay::holds_output(snapshot)? {
            return Ok(true);
        }
        let Ok(mut file) = Tree::open(snapshot)?.open_read(FILE) else { return Ok(false) };
        if !self.dirs.iter().any(|d| d == dir) || file.metadata()?.len() != self.len {
            return Ok(false);
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(fsutil::git_blob_id(&data) == self.id)
    }
}

/// `record` for the cache folders `folder` below their `base` (a fast line keeps them in its cache root), one hash pass
/// for all of them.
pub fn record_in(w: &Path, folders: &[(PathBuf, String)], own: (u32, u32), cache_root: Option<&Path>) -> Result<Recorded> {
    let mut held = Vec::new();
    let mut recorded = Recorded::default();
    for (base, folder) in folders {
        let dir = fsutil::safe_join(base, folder)?;
        let Ok(meta) = dir.metadata() else { continue };
        if !meta.is_dir() {
            continue;
        }
        if crate::cache_overlay::holds_output(&dir)? {
            if meta.mode() & 0o222 == 0 {
                eprintln!("warning: cache {folder} is read-only; its output was not saved");
                recorded.read_only.push(dir);
            } else {
                held.push((base, folder));
            }
        } else if dir.join(FILE).symlink_metadata().is_ok() {
            // A folder without build output (only its marker) needs no times: no hash pass, and no receipt of an
            // earlier build, which a later save could carry to output built from other bytes.
            crate::tree::Tree::open(base)?.remove(&format!("{folder}/{FILE}"))?;
        }
    }
    if held.is_empty() {
        return Ok(recorded);
    }
    let _t = crate::trace::span("source times: record");
    let data = encode(&collect(w, cache_root)?)?;
    recorded.len = data.len() as u64;
    recorded.id = fsutil::git_blob_id(&data);
    for (base, folder) in held {
        let tree = crate::tree::Tree::open(base)?;
        // Set ownership on the unpublished inode. The cache is user-writable: neither
        // a symlink nor a hard link at the old name may redirect this privileged write.
        let dir = tree.open_folder(folder)?;
        let before = dir.metadata()?;
        tree.replace_file_atomic(&format!("{folder}/{FILE}"), |mut file| {
            file.write_all(&data)?;
            rustix::fs::fchown(file, Some(rustix::fs::Uid::from_raw(own.0)), Some(rustix::fs::Gid::from_raw(own.1)))?;
            file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
            file.sync_all()?;
            Ok(())
        })?;
        // Writing Layr's own `.layr-times` must not make the cache folder look newer than the
        // build outputs it holds (which would otherwise defeat `folder_changed_since`).
        let _ = fsutil::set_mtime(&dir, before.mtime(), before.mtime_nsec());
        dir.sync_all()?;
        recorded.dirs.push(fsutil::safe_join(base, folder)?);
    }
    Ok(recorded)
}

/// What one cache recorded of a file, and the time of that cache's save.
type Saw<'a> = (&'a Entry, (i64, i64));

/// A cache's `.layr-times`: what it saw of each tracked file, and the time of its save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    files: BTreeMap<String, Entry>,
    saved: (i64, i64),
}

/// The entries of the `.layr-times` file at `path` and the time of its save, read from one descriptor that follows no
/// link at its name and never waits (a FIFO). None: there is none (a cache of an older layr). An error: it cannot be
/// read or is no times file.
pub(crate) fn read(path: &Path) -> Result<Option<Receipt>> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut f = match rustix::fs::open(path, flags, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        f => std::fs::File::from(f.with_context(|| format!("open {}", path.display()))?),
    };
    let m = f.metadata()?;
    anyhow::ensure!(m.is_file(), "{} is no file", path.display());
    let mut text = String::new();
    f.read_to_string(&mut text).with_context(|| format!("read {}", path.display()))?;
    let files = decode(&text).with_context(|| format!("{} is no times file", path.display()))?;
    Ok(Some(Receipt { files, saved: (m.mtime(), m.mtime_nsec()) }))
}

/// The metadata of the regular file at the workspace-relative entry `rel` of a cache's `.layr-times`, for a decision
/// only: it may follow a link in a parent folder, so every read and time update opens the file below `w` without links
/// (`hash_file`, `same_file`), and `admit` decides on such an open. None: no entry at that path. An error: the entry is
/// no workspace-relative path, or something other than a regular file is there (a link, a folder) or cannot be
/// inspected, so the bytes that a build reads there are unknown.
fn stat(w: &Path, rel: &str) -> Result<Option<std::fs::Metadata>> {
    anyhow::ensure!(!rel.is_empty() && fsutil::check_rel(rel).is_ok(), "{rel:?} is no path in the line");
    match std::fs::symlink_metadata(w.join(rel)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() => Ok(Some(m)),
        Ok(_) => anyhow::bail!("{rel} is no regular file"),
        Err(e) => Err(anyhow::Error::from(e).context(format!("inspect {rel}"))),
    }
}

/// The file `rel` of `tree`, opened below the tree without links, when it is still the version `seen`. Its time is set
/// on this descriptor. An older time needs `alone`, no other name: another name may be outside the workspace, where an
/// older time could make output look current; a newer time only makes a build run again, as the base did.
fn same_file(tree: &Tree, rel: &str, seen: &std::fs::Metadata, alone: bool) -> Option<std::fs::File> {
    let f = tree.open_read(rel).ok()?;
    let m = f.metadata().ok()?;
    (version(&m) == version(seen) && (!alone || m.nlink() == 1)).then_some(f)
}

/// A file seen with its metadata, and the save of the newest cache that saw it with other bytes.
type Older<'a> = (&'a str, std::fs::Metadata, (i64, i64));

/// The system Make on macOS compares whole seconds. A file with different bytes must be newer at that precision.
fn after_save(time: (i64, i64), saved: (i64, i64)) -> bool {
    if cfg!(target_os = "macos") {
        time.0 > saved.0
    } else {
        time > saved
    }
}

/// Gives each file a newer time after the cache's save. On macOS, if the save and update fall in the same second,
/// wait for the next second so Make sees the difference without an mtime ahead of the clock.
fn bump(tree: &Tree, files: &[Older]) -> Result<()> {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let clock = || -> Result<_> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        Ok((i64::try_from(now.as_secs())?, i64::from(now.subsec_nanos())))
    };
    let mut now = clock()?;
    if cfg!(target_os = "macos") && files.iter().any(|(_, _, saved)| *saved <= now && !after_save(now, *saved)) {
        std::thread::sleep(Duration::from_nanos(u64::try_from(1_000_000_000 - now.1)?));
        now = clock()?;
    }
    let mut failed = None;
    // Two names of one file (a hard link in the line) get the time once: the first update changes what the second saw.
    let mut bumped = HashSet::new();
    for (rel, m, saved) in files {
        let done = if bumped.contains(&(m.dev(), m.ino())) {
            after_save(now, *saved)
        } else {
            (m.mtime(), m.mtime_nsec()) < now
                && same_file(tree, rel, m, false).is_some_and(|f| {
                    fsutil::set_mtime(&f, now.0, now.1).is_ok()
                        && f.metadata().is_ok_and(|m| after_save((m.mtime(), m.mtime_nsec()), *saved))
                })
        };
        if done {
            bumped.insert((m.dev(), m.ino()));
        } else {
            failed = failed.or(Some(*rel));
        }
    }
    match failed {
        Some(rel) => anyhow::bail!("{rel} has no time after the save of the cache"),
        None => Ok(()),
    }
}

/// The links of a receipt's rows `files`, as `w` has them now. A link to the same end makes each file row at that end
/// (`leaves`) `Seen::Through`, with the later of its time and the link's: the end looked that new to the build. A name
/// that leads to another end now (another link, or no link) makes each tracked file at that end other bytes for the
/// cache (`Seen::Other`), also a file that the cache did not see; the former end keeps its own row. A name that is gone
/// changes nothing. A new end out of the line or ignored, or one that leads nowhere, refuses the cache.
fn follow(w: &Path, files: &mut BTreeMap<String, Entry>, cache_root: Option<&Path>) -> Result<()> {
    let links: Vec<(String, (i64, i64), End)> = files
        .iter()
        .filter_map(|(rel, e)| match &e.seen {
            Seen::Link(end) => Some((rel.clone(), (e.sec, e.nsec), end.clone())),
            _ => None,
        })
        .collect();
    if links.is_empty() {
        return Ok(());
    }
    let (rules, canon) = (Rules::new(w), std::fs::canonicalize(w)?);
    let (mut raised, mut other) = (BTreeMap::new(), BTreeSet::new());
    for (rel, time, was) in links {
        anyhow::ensure!(fsutil::check_rel(&rel).is_ok(), "{rel:?} is no path in the line");
        match std::fs::symlink_metadata(w.join(&rel)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            m => m.with_context(|| format!("inspect {rel}"))?,
        };
        let now = end(&canon, &rules, &w.join(&rel))?;
        let same = now == was;
        let at = match (&now, same) {
            (End::Inside(at), _) => at,
            (End::Outside(_), true) => continue,
            // An end that leads nowhere before the cache is installed may lead into it (an ignored file) after.
            _ => return Err(outside(&rel)),
        };
        let mut found = BTreeSet::new();
        leaves(w, &canon, &rules, cache_root, at, !same, &mut found)?;
        for leaf in found {
            match same {
                true => {
                    let t = raised.entry(leaf).or_insert(time);
                    *t = (*t).max(time);
                }
                false => _ = other.insert(leaf),
            }
        }
    }
    for (leaf, time) in raised {
        if let Some(e) = files.get_mut(&leaf) {
            if let Seen::File { size, hash } = &e.seen {
                let time = time.max((e.sec, e.nsec));
                *e = Entry { sec: time.0, nsec: time.1, seen: Seen::Through { size: *size, hash: hash.clone() } };
            }
        }
    }
    for leaf in other {
        files.entry(leaf).or_insert(Entry { sec: 0, nsec: 0, seen: Seen::Other }).seen = Seen::Other;
    }
    Ok(())
}

/// Before a line takes the cache with `receipt` (`read`) whose state was captured at `captured` (ms): each tracked file
/// of `w` that the cache saw with other bytes and whose time is not after the cache's save gets the current time, so
/// the build tool builds it again. The save is the later of the receipt and the capture: a capture can hold output
/// built after its receipt. The step belongs to taking the cache: an error leaves the cache unused, because its output
/// could look current. Older times (`apply_receipts`) only make caches warmer, so they wait until every folder chose
/// its cache; they use the receipt as admitted here (with that save and its links followed, `follow`), which these
/// checks covered. After an error the receipt has its save as read, and gives newer times only.
pub fn admit(w: &Path, receipt: &mut Receipt, captured: i64, cache_root: Option<&Path>) -> Result<()> {
    let saved = receipt.saved.max((captured.div_euclid(1000), captured.rem_euclid(1000) * 1_000_000));
    let tree = Tree::open(w)?;
    follow(w, &mut receipt.files, cache_root)?;
    let mut same = Vec::new();
    let mut older = Vec::new();
    for (rel, e) in &receipt.files {
        let size = match &e.seen {
            Seen::Link(_) => continue,
            seen => seen.file().map(|(size, _)| size),
        };
        if stat(w, rel)?.is_none() {
            continue;
        }
        // The decision rests on the file below `w` reached without a link, also the time after the save.
        let m = tree.open_read(rel).and_then(|f| Ok(f.metadata()?)).with_context(|| format!("{rel} is no file of the line"))?;
        if after_save((m.mtime(), m.mtime_nsec()), saved) {
            continue;
        }
        // A file read through a newer link must look at least that new before the cache is installed.
        if matches!(e.seen, Seen::Through { .. }) && (m.mtime(), m.mtime_nsec()) < (e.sec, e.nsec) {
            older.push((rel.as_str(), m, saved));
            continue;
        }
        match size == Some(m.len()) {
            true => same.push((rel.as_str(), e, m)),
            false => older.push((rel.as_str(), m, saved)),
        }
    }
    let hashes = hash_all(&tree, &same.iter().map(|(rel, ..)| *rel).collect::<Vec<_>>())?;
    for ((rel, e, m), hash) in same.into_iter().zip(hashes) {
        match hash {
            Some((hash, _)) if e.seen.file().is_some_and(|(_, h)| h == hash) => {}
            Some((_, read)) => older.push((rel, read, saved)),
            // Unknown bytes: the bump fails unless the file is still the one seen, and then it builds again.
            None => older.push((rel, m, saved)),
        }
    }
    bump(&tree, &older)?;
    receipt.saved = saved;
    Ok(())
}

/// Gives the tracked files of `w` the times that the caches with the receipts `receipts` saw. A file gets a
/// time only when its size and content hash equal the recorded ones in every cache that records it; with two
/// caches, it gets the older time. When the caches saw other bytes, the file gets the time of the caches that saw
/// its bytes if that time is after the save of each cache that saw other bytes: those still build it again. A line
/// that saved one cache after a change and keeps older saves of the others (a line from a line) then stays warm.
/// The files that `newer_only` names (by device and inode: any path to them) get no older time, and when it names None
/// no file does; a newer one they still get. It is asked once, at the first older time, after the reads: a file
/// replaced since then keeps its time, as it is no longer the version read (`same_file`).
/// Only workspace-relative entries count, and no time goes through a link. A link that every cache saw leading to the
/// end that it leads to now gets the oldest time they saw (its own, not through it): the next save sees the same link.
/// Returns the number of files and links that got a time.
pub fn apply_receipts(w: &Path, receipts: &[&Receipt], newer_only: &dyn Fn() -> Option<Vec<(u64, u64)>>) -> Result<usize> {
    let mut backdate = true;
    // What each cache saw of a file, with the time of that cache's save.
    let mut seen: BTreeMap<&str, Vec<Saw>> = BTreeMap::new();
    // The newest save of the caches: a file with other bytes that is not newer gets the current time, as no build output
    // is newer than that save (a cache can hold output that its receipt does not describe: a named save keeps the
    // receipt of the last cache save). The time must at least pass the caches that saw other bytes (`bump`).
    let newest = receipts.iter().map(|r| r.saved).max().unwrap_or((i64::MIN, 0));
    for r in receipts {
        for (rel, e) in &r.files {
            seen.entry(rel).or_default().push((e, r.saved));
        }
    }
    if seen.is_empty() {
        return Ok(0);
    }
    let _t = crate::trace::span("source times: apply");
    let mut n = 0;
    let link = |saw: &[Saw]| saw.iter().any(|(e, _)| matches!(e.seen, Seen::Link(_)));
    let links: Vec<(&str, &[Saw])> = seen.iter().filter(|(_, saw)| link(saw)).map(|(rel, saw)| (*rel, saw.as_slice())).collect();
    // Only a file of the recorded size and another time is read; a file that the caches saw with other bytes is
    // read too.
    let mut cand: Vec<(&str, &[Saw])> = Vec::new();
    // Files with other bytes whose time is not after the save of the newest cache that saw other bytes.
    let mut older: Vec<Older> = Vec::new();
    // Two entries that name one file (a case-insensitive file system, another spelling) are not compared with each
    // other's evidence: no file gets an older time then.
    let mut files = HashSet::new();
    for (&rel, saw) in seen.iter().filter(|(_, saw)| !link(saw)) {
        // An entry that is no regular file now (a link to another source) hides which file a build reads there.
        let m = match stat(w, rel) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(_) => {
                backdate = false;
                continue;
            }
        };
        backdate &= files.insert((m.dev(), m.ino()));
        let time = (m.mtime(), m.mtime_nsec());
        let agree = saw.iter().all(|(e, _)| e.seen == saw[0].0.seen);
        let size = saw.iter().any(|(e, _)| e.seen.file().is_some_and(|(size, _)| size == m.len()));
        let first = saw.iter().map(|(e, _)| (e.sec, e.nsec)).min();
        let saved = saw.iter().map(|(_, at)| *at).max().unwrap_or((i64::MAX, 0));
        // A file read through a newer link is read again: its time must not end below the link's (`Seen::Through`).
        let through = saw.iter().any(|(e, _)| matches!(e.seen, Seen::Through { .. }));
        if size && (!agree || first != Some(time) || through) {
            cand.push((rel, saw.as_slice()));
        } else if !size && !after_save(time, newest) {
            older.push((rel, m, saved));
        }
    }
    let tree = Tree::open(w)?;
    let hashes = hash_all(&tree, &cand.iter().map(|(rel, _)| *rel).collect::<Vec<_>>())?;
    // The files of `newer_only`, sorted for the search. None: all files.
    let mut timed = None;
    let resolve = || {
        let mut ids = newer_only()?;
        ids.sort_unstable();
        Some(ids)
    };
    for ((rel, saw), hash) in cand.into_iter().zip(hashes) {
        // A file that cannot be read below `w` keeps its time.
        let Some((hash, m)) = hash else { continue };
        let same = |e: &Entry| e.seen.file() == Some((m.len(), hash.as_str()));
        // The oldest time of the caches that saw these bytes, and the newest save of those that saw others.
        // A cache that read these bytes through a newer link keeps them at least that new (`Seen::Through`).
        let through = saw.iter().filter(|(e, _)| same(e) && matches!(e.seen, Seen::Through { .. })).map(|(e, _)| (e.sec, e.nsec));
        let first = saw.iter().filter(|(e, _)| same(e)).map(|(e, _)| (e.sec, e.nsec)).min().max(through.max());
        let others = saw.iter().filter(|(e, _)| !same(e)).map(|(_, at)| *at).max();
        let time = (m.mtime(), m.mtime_nsec());
        match first {
            Some(t) if others.is_none_or(|o| after_save(t, o)) => {
                let older = |ids: &Vec<(u64, u64)>| ids.binary_search(&(m.dev(), m.ino())).is_err();
                if t == time || (t < time && !(backdate && timed.get_or_insert_with(resolve).as_ref().is_some_and(older))) {
                    continue;
                }
                // A changed file, or one of another owner, keeps its time.
                if same_file(&tree, rel, &m, t < time).is_some_and(|f| fsutil::set_mtime(&f, t.0, t.1).is_ok()) {
                    n += 1;
                }
            }
            // Every cache saw other bytes, or the ones with these bytes are older than one with others (`others`).
            _ => {
                if let Some(saved) = others.filter(|_| !after_save(time, newest)) {
                    older.push((rel, m, saved));
                }
            }
        }
    }
    // A link that every cache saw leading where it leads now gets their oldest time, its own (not through it), as the
    // line's owner: a name replaced meanwhile gets only a time that its owner could give it. An older time only when no
    // folder keeps a file from older times.
    let owner = links.first().and_then(|_| std::fs::symlink_metadata(w).ok());
    if let Some(owner) = owner.and_then(|m| crate::privs::FsIdentity::resolve(m.uid(), m.gid()).ok()) {
        let (rules, canon) = (Rules::new(w), std::fs::canonicalize(w)?);
        for (rel, saw) in links {
            let now = end(&canon, &rules, &w.join(rel)).ok().map(Seen::Link);
            let Some(t) = saw.iter().map(|(e, _)| (e.sec, e.nsec)).min() else { continue };
            let ok = fsutil::check_rel(rel).is_ok() && saw.iter().all(|(e, _)| Some(&e.seen) == now.as_ref());
            let Some(m) = std::fs::symlink_metadata(w.join(rel)).ok().filter(|m| ok && m.file_type().is_symlink()) else {
                continue;
            };
            let time = (m.mtime(), m.mtime_nsec());
            // An older time only on a link with one name, as for a file (`same_file`).
            let alone = m.nlink() == 1 && backdate;
            if t > time || (t < time && alone && timed.get_or_insert_with(resolve).as_ref().is_some_and(Vec::is_empty)) {
                n += usize::from(crate::privs::as_user_fs(&owner, || tree.set_link_time(rel, t)).is_ok());
            }
        }
    }
    bump(&tree, &older)?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(w: &Path, folders: &[String]) -> Result<Recorded> {
        super::record(w, folders, (rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw()))
    }

    /// `admit` with the receipt at `times`.
    fn admit(w: &Path, times: &Path, captured: i64) -> Result<()> {
        let Some(mut receipt) = read(times)? else { return Ok(()) };
        super::admit(w, &mut receipt, captured, None)
    }

    /// `apply_receipts` with the receipts in the cache folders `folders`.
    fn apply(w: &Path, folders: &[String], newer_only: Option<&[PathBuf]>) -> Result<usize> {
        let mut receipts = Vec::new();
        for f in folders {
            receipts.extend(read(&w.join(f).join(FILE))?);
        }
        let ids =
            |paths: &[PathBuf]| paths.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| (m.dev(), m.ino())).collect();
        apply_receipts(w, &receipts.iter().collect::<Vec<_>>(), &|| newer_only.map(ids))
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("layr-source-times-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join(".gitignore"), "/target\n").unwrap();
        d
    }

    /// A capture keeps its output only with the receipt that this process recorded for the folder.
    #[test]
    fn a_capture_holds_output_only_with_the_receipt_recorded_for_its_folder() -> Result<()> {
        let w = tmp("kept");
        std::fs::write(w.join("src/a.rs"), "a")?;
        std::fs::write(w.join("target/out"), "built")?;
        let copy = |name: &str| -> Result<PathBuf> {
            let dst = w.join(name);
            std::fs::create_dir_all(&dst)?;
            for e in std::fs::read_dir(w.join("target"))? {
                let e = e?;
                std::fs::copy(e.path(), dst.join(e.file_name()))?;
            }
            Ok(dst)
        };
        let dir = w.join("target");
        assert!(!Recorded::default().kept(&dir, &copy("none")?)?, "output and no receipt recorded");
        let first = record(&w, &["target".to_string()])?;
        let old = std::fs::read(dir.join(FILE))?;
        assert!(first.kept(&dir, &copy("same")?)?, "the receipt of this save");
        assert!(!first.kept(&w.join("other"), &copy("other")?)?, "a receipt recorded for another folder");
        std::fs::write(w.join("src/a.rs"), "b")?;
        let second = record(&w, &["target".to_string()])?;
        let replaced = copy("replaced")?;
        std::fs::write(replaced.join(FILE), &old)?;
        assert!(!second.kept(&dir, &replaced)?, "an older receipt");
        std::fs::remove_file(replaced.join("out"))?;
        std::fs::remove_file(replaced.join(FILE))?;
        assert!(second.kept(&dir, &replaced)?, "no output needs no receipt");
        std::fs::remove_dir_all(&w)?;
        Ok(())
    }

    fn mtime(p: &Path) -> (i64, i64) {
        let m = std::fs::metadata(p).unwrap();
        (m.mtime(), m.mtime_nsec())
    }

    fn set(p: &Path, sec: i64) {
        fsutil::set_mtime(&std::fs::OpenOptions::new().write(true).open(p).unwrap(), sec, 0).unwrap();
    }

    #[test]
    fn equal_bytes_get_the_recorded_time_and_other_bytes_keep_theirs() -> anyhow::Result<()> {
        let w = tmp("apply");
        std::fs::write(w.join("src/a.rs"), "fn a() {}\n")?;
        std::fs::write(w.join("src/b.rs"), "fn b() {}\n")?;
        set(&w.join("src/a.rs"), 1_000_000_000);
        set(&w.join("src/b.rs"), 1_000_000_000);
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        let text = std::fs::read_to_string(w.join("target").join(FILE))?;
        assert!(text.contains(" src/a.rs\n") && !text.contains("target/"), "{text}");

        // A checkout writes both files with a new time; b gets other bytes of the same size.
        std::fs::write(w.join("src/a.rs"), "fn a() {}\n")?;
        std::fs::write(w.join("src/b.rs"), "fn c() {}\n")?;
        // A coarse clock can give the write the time of the save; the write comes later.
        set(&w.join("src/b.rs"), mtime(&w.join("target").join(FILE)).0 + 3600);
        let b_time = mtime(&w.join("src/b.rs"));
        let a_time = mtime(&w.join("src/a.rs"));
        assert_eq!(apply(&w, &["target".to_string()], None)?, 0, "without backdate no file gets an older time");
        assert_eq!(mtime(&w.join("src/a.rs")), a_time);
        // A file older than the time the cache saw still gets that newer time.
        set(&w.join("src/a.rs"), 999_999_999);
        assert_eq!(apply(&w, &["target".to_string()], None)?, 1);
        assert_eq!(mtime(&w.join("src/a.rs")), (1_000_000_000, 0));
        set(&w.join("src/a.rs"), a_time.0);
        assert_eq!(apply(&w, &["target".to_string()], Some(&[w.join("src/a.rs")]))?, 0, "a listed file keeps its time");
        std::os::unix::fs::symlink("src/a.rs", w.join("hook"))?;
        assert_eq!(apply(&w, &["target".to_string()], Some(&[w.join("hook")]))?, 0, "also by another name");
        std::fs::remove_file(w.join("hook"))?;
        assert_eq!(apply(&w, &["target".to_string()], Some(&[]))?, 1);
        assert_eq!(mtime(&w.join("src/a.rs")), (1_000_000_000, 0));
        assert_eq!(mtime(&w.join("src/b.rs")), b_time, "other bytes keep the time of the write");
        assert_eq!(apply(&w, &["target".to_string()], Some(&[]))?, 0, "a second apply changes nothing");
        let _ = std::fs::remove_dir_all(&w);
        Ok(())
    }

    #[test]
    fn two_caches_that_saw_other_bytes_leave_the_time() {
        let w = tmp("two");
        std::fs::create_dir_all(w.join("node_modules")).unwrap();
        std::fs::write(w.join(".gitignore"), "/target\n/node_modules\n").unwrap();
        std::fs::write(w.join("target/out"), "built").unwrap();
        std::fs::write(w.join("node_modules/out"), "built").unwrap();
        std::fs::write(w.join("src/a.rs"), "one\n").unwrap();
        set(&w.join("src/a.rs"), 1_000_000_000);
        record(&w, &["target".to_string()]).unwrap();
        std::fs::write(w.join("src/a.rs"), "two\n").unwrap();
        set(&w.join("src/a.rs"), 1_100_000_000);
        record(&w, &["node_modules".to_string()]).unwrap();
        let after = mtime(&w.join("node_modules").join(FILE));
        set(&w.join("src/a.rs"), after.0 + 3600);
        assert_eq!(apply(&w, &["target".to_string(), "node_modules".to_string()], Some(&[])).unwrap(), 0);
        assert_eq!(mtime(&w.join("src/a.rs")), (after.0 + 3600, 0), "a time after both saves stays");
        set(&w.join("src/a.rs"), 1_000_000_000);
        apply(&w, &["target".to_string(), "node_modules".to_string()], Some(&[])).unwrap();
        assert!(mtime(&w.join("src/a.rs")) > after, "an older time goes past the saves");
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn a_cache_saved_after_a_change_gives_its_time_when_older_caches_saw_other_bytes() {
        // node_modules was saved before the change, target after it (a line saves one cache, then a line from it
        // takes both).
        let w = tmp("later");
        std::fs::create_dir_all(w.join("node_modules")).unwrap();
        std::fs::write(w.join(".gitignore"), "/target\n/node_modules\n").unwrap();
        std::fs::write(w.join("target/out"), "built").unwrap();
        std::fs::write(w.join("node_modules/out"), "built").unwrap();
        std::fs::write(w.join("src/a.rs"), "one\n").unwrap();
        record(&w, &["node_modules".to_string()]).unwrap();
        let before = mtime(&w.join("node_modules").join(FILE));
        std::fs::write(w.join("src/a.rs"), "two\n").unwrap();
        set(&w.join("src/a.rs"), before.0 + 10);
        record(&w, &["target".to_string()]).unwrap();
        // A checkout writes the file with a new time.
        set(&w.join("src/a.rs"), before.0 + 7200);
        let both = ["target".to_string(), "node_modules".to_string()];
        assert_eq!(apply(&w, &both, Some(&[])).unwrap(), 1);
        assert_eq!(mtime(&w.join("src/a.rs")), (before.0 + 10, 0), "target sees its own time");
        assert!(mtime(&w.join("src/a.rs")) > before, "node_modules sees a change after its save");
        assert_eq!(apply(&w, &both, Some(&[])).unwrap(), 0, "a second apply changes nothing");
        // Bytes that no cache saw get a time after the saves.
        std::fs::write(w.join("src/a.rs"), "six\n").unwrap();
        set(&w.join("src/a.rs"), 1_000_000_000);
        assert_eq!(apply(&w, &both, Some(&[])).unwrap(), 0);
        assert!(mtime(&w.join("src/a.rs")) > mtime(&w.join("target").join(FILE)));
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn other_bytes_with_an_old_time_get_a_time_after_the_save() {
        // The cache is built from older bytes after the file got its time (a clone keeps it), so
        // the time alone would make the build output look current.
        let w = tmp("older");
        std::fs::write(w.join("src/a.rs"), "old\n").unwrap();
        std::fs::write(w.join("src/b.rs"), "one\n").unwrap();
        std::fs::write(w.join("target/out"), "built").unwrap();
        record(&w, &["target".to_string()]).unwrap();
        let saved = mtime(&w.join("target").join(FILE));
        std::fs::write(w.join("src/a.rs"), "new\n").unwrap();
        std::fs::write(w.join("src/b.rs"), "longer\n").unwrap();
        set(&w.join("src/a.rs"), 1_000_000_000);
        set(&w.join("src/b.rs"), 1_000_000_000);
        assert_eq!(apply(&w, &["target".to_string()], Some(&[])).unwrap(), 0);
        assert!(mtime(&w.join("src/a.rs")) > saved, "same size, other bytes");
        assert!(mtime(&w.join("src/b.rs")) > saved, "other size");
        let now = mtime(&w.join("src/a.rs"));
        apply(&w, &["target".to_string()], Some(&[])).unwrap();
        assert_eq!(mtime(&w.join("src/a.rs")), now, "a second apply leaves the new time");
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn fast_cache_links_are_left_out_of_receipts() -> Result<()> {
        let w = tmp("fast-link");
        let root = w.join("fast-caches");
        std::fs::create_dir(&root)?;
        std::fs::write(w.join(".gitignore"), "target/\nfast-caches/\n")?;
        std::fs::remove_dir(w.join("target"))?;
        std::os::unix::fs::symlink(root.join("target"), w.join("target"))?;
        std::os::unix::fs::symlink("src/a.rs", w.join("active"))?;
        let files = collect(&w, Some(&root))?;
        assert!(!files.contains_key("target"));
        assert!(files.contains_key("active"));
        assert!(collect(&w, None)?.contains_key("target"));
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn a_read_only_cache_keeps_its_receipt_and_cannot_supply_a_new_capture() -> Result<()> {
        let w = tmp("read-only-receipt");
        let target = w.join("target");
        std::fs::write(target.join("output"), "build")?;
        std::fs::write(target.join(FILE), "old")?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o555))?;
        let recorded = record(&w, &["target".to_owned()])?;
        assert!(recorded.read_only(&target));
        assert_eq!(std::fs::read_to_string(target.join(FILE))?, "old");
        assert!(!recorded.kept(&target, &target)?);
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn an_empty_cache_folder_gets_no_times() -> Result<()> {
        let w = tmp("empty");
        std::fs::write(w.join("src/a.rs"), "a\n")?;
        record(&w, &["target".to_string()])?;
        assert!(!w.join("target").join(FILE).exists());
        // Only the marker, and the receipt of an earlier build: no times, and the old receipt goes.
        std::fs::write(w.join("target").join(crate::cache_overlay::PROVENANCE), "{}")?;
        std::fs::write(w.join("target").join(FILE), "layr-times 1\n")?;
        record(&w, &["target".to_string()])?;
        assert!(!w.join("target").join(FILE).exists(), "a marker is no output");
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        assert!(w.join("target").join(FILE).exists(), "the first output gets times");
        let _ = std::fs::remove_dir_all(&w);
        Ok(())
    }

    #[test]
    fn recording_publishes_the_intended_owner_without_changing_link_targets() -> Result<()> {
        let w = tmp("owner");
        std::fs::write(w.join("target/out"), "built")?;
        std::fs::write(w.join("outside"), "untouched")?;
        let uid = rustix::process::geteuid().as_raw();
        // A supplementary group makes the requested owner differ from the writer without root.
        let gid = rustix::process::getgroups()?
            .into_iter()
            .find(|g| g.as_raw() != rustix::process::getegid().as_raw())
            .unwrap_or(rustix::process::getegid())
            .as_raw();
        let manifest = w.join("target").join(FILE);
        let outside = w.join("outside");
        let before = std::fs::metadata(&outside)?;
        for symlink in [true, false] {
            if symlink {
                std::os::unix::fs::symlink(&outside, &manifest)?;
            } else {
                std::fs::hard_link(&outside, &manifest)?;
            }
            super::record(&w, &["target".into()], (uid, gid))?;
            let published = std::fs::symlink_metadata(&manifest)?;
            assert!(published.is_file());
            assert_eq!((published.uid(), published.gid(), published.mode() & 0o777), (uid, gid, 0o644));
            assert!(std::fs::read_to_string(&manifest)?.starts_with("layr-times 1\n"));
            let after = std::fs::metadata(&outside)?;
            assert_eq!((after.uid(), after.gid(), after.mode()), (before.uid(), before.gid(), before.mode()));
            assert_eq!(std::fs::read_to_string(&outside)?, "untouched");
            assert_eq!(std::fs::read_dir(w.join("target"))?.count(), 2);
            std::fs::remove_file(&manifest)?;
        }
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn recording_refuses_a_cache_folder_symlink() -> Result<()> {
        let w = tmp("cache-link");
        std::fs::write(w.join("target/out"), "built")?;
        std::os::unix::fs::symlink(w.join("target"), w.join("redirect"))?;
        assert!(record(&w, &["redirect".into()]).is_err());
        assert!(!w.join("target").join(FILE).exists());
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn admission_gives_other_bytes_a_time_after_the_save() -> Result<()> {
        let w = tmp("admit");
        std::fs::write(w.join("src/a.rs"), "old\n")?;
        std::fs::write(w.join("src/b.rs"), "same\n")?;
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        let times = w.join("target").join(FILE);
        let saved = mtime(&times);
        // Other bytes of the same size with an old time (a clone keeps it), and equal bytes with an old time.
        std::fs::write(w.join("src/a.rs"), "new\n")?;
        set(&w.join("src/a.rs"), 1_000_000_000);
        set(&w.join("src/b.rs"), 1_000_000_000);
        admit(&w, &times, 0)?;
        assert!(mtime(&w.join("src/a.rs")) > saved, "other bytes look newer than the build output");
        assert_eq!(mtime(&w.join("src/b.rs")), (1_000_000_000, 0), "equal bytes wait for `apply`");
        // A recorded source below a folder that is a link now, also with a time after the save (both files).
        set(&w.join("src/b.rs"), saved.0 + 10);
        std::fs::rename(w.join("src"), w.join("real"))?;
        std::os::unix::fs::symlink("real", w.join("src"))?;
        assert!(admit(&w, &times, 0).is_err());
        std::fs::remove_file(w.join("src"))?;
        std::fs::rename(w.join("real"), w.join("src"))?;
        // A recorded source that is a link now: the bytes a build reads there are unknown.
        std::fs::remove_file(w.join("src/b.rs"))?;
        std::os::unix::fs::symlink("a.rs", w.join("src/b.rs"))?;
        assert!(admit(&w, &times, 0).is_err());
        // A receipt that is no times file, or has a row that does not parse, refuses the cache; none at all is a cache of
        // an older layr.
        for text in ["garbage", "layr-times 1\n1 0 x h src/a.rs\n"] {
            std::fs::write(&times, text)?;
            assert!(admit(&w, &times, 0).is_err());
        }
        std::fs::remove_file(&times)?;
        admit(&w, &times, 0)?;
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_same_second_source_time_waits_for_the_clock() -> Result<()> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let w = tmp("coarse-clock");
        let source = w.join("src/a.rs");
        std::fs::write(&source, "input")?;
        set(&source, 1_000_000_000);
        let saved = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        bump(&Tree::open(&w)?, &[("src/a.rs", source.metadata()?, (saved, 0))])?;
        assert!(mtime(&source).0 > saved, "Make sees a later second");
        assert!(source.metadata()?.modified()? <= SystemTime::now(), "the input stays at or before wall-clock time");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn admission_counts_output_up_to_the_capture() -> Result<()> {
        let w = tmp("capture");
        std::fs::write(w.join("src/a.rs"), "old\n")?;
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        let times = w.join("target").join(FILE);
        set(&times, 1_000_000_000);
        let saved = mtime(&times);
        // The file changed after the receipt; the cache's capture (a named save) came later still.
        std::fs::write(w.join("src/a.rs"), "longer\n")?;
        set(&w.join("src/a.rs"), saved.0 + 5);
        let captured = (saved.0 + 10) * 1000;
        admit(&w, &times, captured)?;
        assert!(mtime(&w.join("src/a.rs")) > (saved.0 + 10, 0), "a.rs looks newer than output up to the capture");
        // A file with a second name gets the newer time too.
        std::fs::hard_link(w.join("src/a.rs"), w.join("twin.rs"))?;
        set(&w.join("src/a.rs"), saved.0 + 5);
        admit(&w, &times, captured)?;
        assert!(mtime(&w.join("src/a.rs")) > (saved.0 + 10, 0), "a newer time is safe on any name");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn entries_outside_the_working_folder_keep_their_times() -> Result<()> {
        let w = tmp("outside");
        let name = format!("layr-source-times-outside-{}-out", std::process::id());
        let out = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out)?;
        let file = out.join("a.rs");
        std::fs::write(&file, "outside\n")?;
        set(&file, 1_000_000_000);
        std::os::unix::fs::symlink(&out, w.join("link"))?;
        // A second name in the working folder reaches the same file.
        std::fs::hard_link(&file, w.join("twin.rs"))?;
        std::fs::write(w.join("target/out"), "built")?;
        let rels = [file.display().to_string(), format!("../{name}/a.rs"), "link/a.rs".into(), "twin.rs".into()];
        let times = w.join("target").join(FILE);
        // Equal bytes with an older time (a backdate; also not through a second name), then other bytes (a time after
        // the save; a second name in the line may get that one).
        for (entry, names) in [
            (
                Entry { sec: 500_000_000, nsec: 0, seen: Seen::File { size: 8, hash: fsutil::git_blob_id(b"outside\n") } },
                &rels[..],
            ),
            (Entry { sec: 500_000_000, nsec: 0, seen: Seen::File { size: 3, hash: "other".into() } }, &rels[..3]),
        ] {
            let files = names.iter().map(|rel| (rel.clone(), entry.clone())).collect();
            std::fs::write(&times, encode(&files)?)?;
            set(&times, 2_000_000_000);
            let _ = apply(&w, &["target".to_string()], Some(&[]));
            assert!(admit(&w, &times, 0).is_err(), "a file it cannot give a new time refuses the cache");
            assert_eq!(mtime(&file), (1_000_000_000, 0));
        }
        std::fs::remove_dir_all(w)?;
        std::fs::remove_dir_all(out)?;
        Ok(())
    }

    #[test]
    fn two_names_of_one_file_give_it_no_older_time() -> Result<()> {
        let w = tmp("alias");
        std::fs::create_dir_all(w.join("real"))?;
        std::fs::write(w.join("real/a.rs"), "one\n")?;
        std::os::unix::fs::symlink("real", w.join("alias"))?;
        set(&w.join("real/a.rs"), 1_500_000_000);
        let receipt = |rel: &str, sec, hash: String, saved| Receipt {
            files: BTreeMap::from([(rel.to_string(), Entry { sec, nsec: 0, seen: Seen::File { size: 4, hash } })]),
            saved: (saved, 0),
        };
        // A saw other bytes under one name and was saved after the file's time; B saw these bytes under the other.
        let a = receipt("alias/a.rs", 1_400_000_000, "other".into(), 1_600_000_000);
        let b = receipt("real/a.rs", 1_000_000_000, fsutil::git_blob_id(b"one\n"), 1_100_000_000);
        let _ = apply_receipts(&w, &[&a, &b], &|| Some(Vec::new()));
        assert_eq!(mtime(&w.join("real/a.rs")), (1_500_000_000, 0));
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn a_source_that_became_a_link_gives_no_older_time() -> Result<()> {
        let w = tmp("leaf-link");
        std::fs::write(w.join("src/selected.rs"), "selected\n")?;
        std::fs::write(w.join("src/shared.rs"), "shared\n")?;
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        // A later revision links the one source to the other; the checkout gives the target a new time.
        std::fs::remove_file(w.join("src/selected.rs"))?;
        std::os::unix::fs::symlink("shared.rs", w.join("src/selected.rs"))?;
        set(&w.join("src/shared.rs"), 2_000_000_000);
        apply(&w, &["target".to_string()], Some(&[]))?;
        assert_eq!(mtime(&w.join("src/shared.rs")), (2_000_000_000, 0));
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn a_receipt_from_a_clock_ahead_leaves_other_files_their_newer_time() -> Result<()> {
        let w = tmp("clock");
        std::fs::write(w.join("src/a.rs"), "one\n")?;
        set(&w.join("src/a.rs"), 1_500_000_000);
        let receipt = |rel: &str, saved| Receipt {
            files: BTreeMap::from([(
                rel.to_string(),
                Entry { sec: 1, nsec: 0, seen: Seen::File { size: 4, hash: "other".into() } },
            )]),
            saved: (saved, 0),
        };
        // A saw other bytes of a.rs; B, from a clock ahead, has no row for it.
        let ahead = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs())? + 300;
        let (a, b) = (receipt("src/a.rs", 1_600_000_000), receipt("src/b.rs", ahead));
        apply_receipts(&w, &[&a, &b], &|| Some(Vec::new()))?;
        assert!(mtime(&w.join("src/a.rs")) > (1_600_000_000, 0), "a.rs looks newer than A's build output");
        // B saw other bytes of a.rs too: its cutoff is ahead of the clock, yet a.rs still gets the newer current time.
        set(&w.join("src/a.rs"), 1_500_000_000);
        let b = receipt("src/a.rs", ahead);
        assert!(apply_receipts(&w, &[&a, &b], &|| Some(Vec::new())).is_err(), "a.rs has no time after B's save");
        assert!(mtime(&w.join("src/a.rs")) > (1_600_000_000, 0), "a.rs still looks newer than A's build output");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn other_bytes_older_than_the_newest_receipt_get_a_newer_time() -> Result<()> {
        let w = tmp("newest");
        std::fs::write(w.join("src/a.rs"), "three\n")?;
        set(&w.join("src/a.rs"), 1_100_000_000);
        let receipt = |rel: &str, saved| Receipt {
            files: BTreeMap::from([(
                rel.to_string(),
                Entry { sec: 1, nsec: 0, seen: Seen::File { size: 4, hash: "one".into() } },
            )]),
            saved: (saved, 0),
        };
        // A saw other bytes before the file's time but may hold a later build (a named save keeps the old receipt);
        // B was saved later without a row for the file.
        let (a, b) = (receipt("src/a.rs", 1_000_000_000), receipt("src/b.rs", 1_300_000_000));
        apply_receipts(&w, &[&a, &b], &|| Some(Vec::new()))?;
        assert!(mtime(&w.join("src/a.rs")) > (1_300_000_000, 0), "a.rs looks newer than any output of the caches");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    #[test]
    fn a_path_with_spaces_round_trips() -> Result<()> {
        let mut m = BTreeMap::new();
        m.insert("a b/c d.rs".to_string(), Entry { sec: 1, nsec: 2, seen: Seen::File { size: 3, hash: "h".into() } });
        m.insert("cr\r".to_string(), Entry { sec: 1, nsec: 2, seen: Seen::File { size: 3, hash: "h".into() } });
        let v1 = encode(&m)?;
        assert!(v1.starts_with(b"layr-times 1\n"), "no link: format 1");
        assert_eq!(decode(std::str::from_utf8(&v1)?), Some(m.clone()));
        for end in [End::Inside("x y/z".into()), End::Inside(".".into()), End::Outside("/0a".into()), End::Nowhere] {
            m.insert("l n k".into(), Entry { sec: 4, nsec: 5, seen: Seen::Link(end) });
            let v2 = encode(&m)?;
            assert!(v2.starts_with(b"layr-times 2\n"));
            assert_eq!(decode(std::str::from_utf8(&v2)?), Some(m.clone()));
        }
        // A link row in format 1, a length past the row, or an end that is no path refuses the receipt.
        for text in ["layr-times 1\nL 1 2 1 a b\n", "layr-times 2\nL 1 2 9 a b\n", "layr-times 2\nL 1 2 4 ../a b\n"] {
            assert_eq!(decode(text), None, "{text}");
        }
        Ok(())
    }

    /// Admission follows the links of a receipt: the same end gets at least the link's time, another end's files are
    /// other bytes, an end out of the line refuses the cache.
    #[test]
    fn links_raise_retarget_and_refuse() -> Result<()> {
        let w = tmp("links");
        for (f, text) in [("src/left", "left\n"), ("src/right", "right\n")] {
            std::fs::write(w.join(f), text)?;
            set(&w.join(f), 1_000_000_000);
        }
        std::os::unix::fs::symlink("src/left", w.join("active"))?;
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        let times = w.join("target").join(FILE);
        let text = std::fs::read_to_string(&times)?;
        assert!(text.starts_with("layr-times 2\n") && text.contains(" 8 src/left active\n"), "{text}");
        // The link is newer than its end (made after the build's input): the end looks that new to the next build.
        let mut receipt = read(&times)?.context("a receipt")?;
        super::admit(&w, &mut receipt, 0, None)?;
        let link = std::fs::symlink_metadata(w.join("active"))?;
        assert!(matches!(receipt.files["src/left"].seen, Seen::Through { .. }));
        assert_eq!((receipt.files["src/left"].sec, receipt.files["src/left"].nsec), (link.mtime(), link.mtime_nsec()));
        assert!(mtime(&w.join("src/left")) >= (link.mtime(), link.mtime_nsec()), "at least the link's time before the take");
        // Retargeted: the new end is other bytes (a time after the save), the former end keeps its time.
        set(&w.join("src/left"), 1_000_000_000);
        std::fs::remove_file(w.join("active"))?;
        std::os::unix::fs::symlink("src/right", w.join("active"))?;
        let mut receipt = read(&times)?.context("a receipt")?;
        super::admit(&w, &mut receipt, 0, None)?;
        assert_eq!(receipt.files["src/right"].seen, Seen::Other);
        assert!(mtime(&w.join("src/right")) > mtime(&times));
        assert_eq!(mtime(&w.join("src/left")), (1_000_000_000, 0));
        apply(&w, &["target".to_string()], Some(&[]))?;
        // A new end out of the line, ignored, or nowhere (yet) refuses the cache with its cause; so does a link that led
        // nowhere at the save too (once the cache is installed it may lead into it).
        for end in [std::env::temp_dir(), w.join("target/out"), w.join("target/later")] {
            std::fs::remove_file(w.join("active"))?;
            std::os::unix::fs::symlink(&end, w.join("active"))?;
            let e = admit(&w, &times, 0).unwrap_err();
            assert_eq!(e.downcast_ref::<layr_adapter::Problem>().map(|p| p.cause), Some(layr_adapter::Cause::LinkOutside));
        }
        // Saved while it led nowhere, and nowhere now.
        record(&w, &["target".to_string()])?;
        assert!(admit(&w, &times, 0).is_err(), "a link that leads nowhere");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    /// A cache that read a file through a newer link keeps it at least that new, also when another cache saw the same
    /// bytes earlier: its output (built from another end before the link came back) must build again.
    #[test]
    fn a_link_time_of_one_cache_is_a_floor_for_another() -> Result<()> {
        let w = tmp("floor");
        std::fs::write(w.join("src/left"), "left\n")?;
        std::os::unix::fs::symlink("src/left", w.join("active"))?;
        set(&w.join("src/left"), 1_500_000_000);
        let file = |sec| Entry { sec, nsec: 0, seen: Seen::File { size: 5, hash: fsutil::git_blob_id(b"left\n") } };
        let link = |sec| Entry { sec, nsec: 0, seen: Seen::Link(End::Inside("src/left".into())) };
        let receipt = |left, active, saved| Receipt {
            files: BTreeMap::from([("src/left".to_string(), file(left)), ("active".to_string(), link(active))]),
            saved: (saved, 0),
        };
        // A: built from left at 1001 (link older); B: built from right at 1002, the link back to left at 1003.
        let (mut a, mut b) =
            (receipt(1_001_000_000, 999_000_000, 1_001_500_000), receipt(1_004_000_000, 1_003_000_000, 1_004_500_000));
        super::admit(&w, &mut a, 0, None)?;
        super::admit(&w, &mut b, 0, None)?;
        apply_receipts(&w, &[&a, &b], &|| Some(Vec::new()))?;
        assert_eq!(mtime(&w.join("src/left")), (1_004_000_000, 0), "not below B's link");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    /// An unchanged folder link whose folder holds an unchanged link out of the line takes the cache; the same folder
    /// as a new end refuses it.
    #[test]
    fn an_unchanged_folder_link_may_hold_a_link_out_of_the_line() -> Result<()> {
        let w = tmp("nested");
        std::fs::create_dir_all(w.join("data"))?;
        std::fs::create_dir_all(w.join("other"))?;
        std::os::unix::fs::symlink(std::env::temp_dir(), w.join("data/tool"))?;
        std::os::unix::fs::symlink("data", w.join("current"))?;
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        let times = w.join("target").join(FILE);
        admit(&w, &times, 0)?;
        std::fs::remove_file(w.join("current"))?;
        std::fs::remove_file(w.join("data/tool"))?;
        std::os::unix::fs::symlink(std::env::temp_dir(), w.join("other/tool"))?;
        std::os::unix::fs::symlink("other", w.join("current"))?;
        assert!(admit(&w, &times, 0).is_err(), "a new end that leads out of the line");
        std::fs::remove_dir_all(w)?;
        Ok(())
    }

    /// A take with the link to the same end gives the link its recorded time back, not through it.
    #[test]
    fn a_link_to_the_same_end_gets_its_time_back() -> Result<()> {
        let w = tmp("link-time");
        std::fs::write(w.join("src/left"), "left\n")?;
        std::os::unix::fs::symlink("src/left", w.join("active"))?;
        std::fs::write(w.join("target/out"), "built")?;
        record(&w, &["target".to_string()])?;
        let saw = std::fs::symlink_metadata(w.join("active"))?;
        std::fs::remove_file(w.join("active"))?;
        std::os::unix::fs::symlink("src/left", w.join("active"))?;
        let left = mtime(&w.join("src/left"));
        apply(&w, &["target".to_string()], Some(&[]))?;
        let now = std::fs::symlink_metadata(w.join("active"))?;
        assert_eq!((now.mtime(), now.mtime_nsec()), (saw.mtime(), saw.mtime_nsec()));
        assert_eq!(mtime(&w.join("src/left")), left, "not through the link");
        // A link that no row can name fails the receipt.
        std::os::unix::fs::symlink("src/left", w.join("bad\nname"))?;
        assert!(record(&w, &["target".to_string()]).is_err());
        std::fs::remove_dir_all(w)?;
        Ok(())
    }
}

/// The cost on a real working folder: `LAYR_TIMES_BENCH=<folder> cargo test --bin layr times_bench -- --ignored
/// --nocapture`. It records into a temp folder and applies to a copy of nothing (reads only).
#[cfg(test)]
#[test]
#[ignore]
fn times_bench() {
    let Some(w) = std::env::var_os("LAYR_TIMES_BENCH") else { return };
    let w = std::path::PathBuf::from(w);
    let t = std::time::Instant::now();
    let files = collect(&w, None).unwrap();
    let rec = t.elapsed();
    let Ok(data) = encode(&files) else { return };
    let t = std::time::Instant::now();
    let Some(want) = decode(std::str::from_utf8(&data).unwrap()) else { return };
    // The apply reads: one stat per file; all times differ (the worst case: a checkout), so all are hashed.
    let rels: Vec<&str> = want.keys().map(|k| k.as_str()).collect();
    for r in &rels {
        let _ = std::fs::symlink_metadata(w.join(r));
    }
    if let Ok(tree) = Tree::open(&w) {
        let _ = hash_all(&tree, &rels);
    }
    let app = t.elapsed();
    let bytes: u64 = files.values().filter_map(|e| e.seen.file()).map(|(size, _)| size).sum();
    eprintln!("files {} bytes {} record {:?} apply-worst {:?} manifest {} bytes", files.len(), bytes, rec, app, data.len());
}
