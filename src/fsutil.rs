//! File system helpers: metadata, content compare, reflink copies, walks and safe paths.
//!
//! Lines are writable by their owners. Every write into a line checks that the parent folders of the
//! target are real folders inside the root, so a symbolic link in the line cannot redirect a write
//! of the service (which runs as root) outside the line.

use anyhow::{anyhow, bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

thread_local! {
    static UNSETTLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static UNSETTLED_WARNED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Retries of one save report an unsettled copy only once, even though each capture consumes
/// its own mark. Restore the caller's warning scope when this save ends.
pub struct CopyRetryWarnings(Option<bool>);

pub fn copy_retry_warnings() -> CopyRetryWarnings {
    CopyRetryWarnings(UNSETTLED_WARNED.replace(Some(false)))
}

impl Drop for CopyRetryWarnings {
    fn drop(&mut self) {
        UNSETTLED_WARNED.set(self.0);
    }
}

fn record_unsettled() -> bool {
    let first = !UNSETTLED.replace(true);
    UNSETTLED_WARNED.with(|warned| match warned.get() {
        Some(previous) => {
            warned.set(Some(true));
            !previous
        }
        None => first,
    })
}

/// A copy of `src` could not settle: writers changed it in every round, so its files come from
/// different moments. The copy stays; save capture marks the state as taken while processes ran.
pub fn mark_unsettled(src: &Path) {
    if record_unsettled() {
        eprintln!(
            "layr: {} kept changing while it was copied; the state is kept and marked as taken while processes ran",
            src.display()
        );
    }
}

/// Whether a copy has not settled since the last call; clears the mark.
pub fn take_unsettled() -> bool {
    UNSETTLED.replace(false)
}

pub use crate::compare::{FType, Meta};

pub fn meta_of(m: &fs::Metadata) -> Meta {
    let ft = m.file_type();
    let ftype = if ft.is_symlink() {
        FType::Symlink
    } else if ft.is_dir() {
        FType::Dir
    } else if ft.is_file() {
        FType::File
    } else {
        FType::Special
    };
    Meta { ftype, mode: m.mode() & 0o7777, size: m.len(), ino: m.ino(), uid: m.uid(), gid: m.gid(), mtime: m.mtime() }
}

pub use layr_store::paths::{ancestors, check_rel};

/// Join `rel` to `root` after checking that every parent folder is a real folder (not a link).
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    check_rel(rel)?;
    let mut cur = root.to_path_buf();
    let comps: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
    for (i, c) in comps.iter().enumerate() {
        cur.push(c);
        if i + 1 < comps.len() {
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(layr_fs_core::FsError::SymlinkAncestor)
                        .with_context(|| format!("path goes through a symbolic link: {rel}"));
                }
                _ => {}
            }
        }
    }
    Ok(cur)
}

/// Logical comparison I/O; descriptor validation is deliberately measured separately by strace.
#[cfg(test)]
pub enum ComparisonIo {
    Metadata,
    Open,
    Hashed(u64),
}

/// A tree to read: a folder, or on APFS a thin state over its base (`thin::Layered`).
pub trait Src: Sync {
    fn core_reader(&self) -> Option<&dyn layr_fs_core::TreeRead> {
        None
    }
    #[cfg(test)]
    fn comparison_io(&self, _path: &str, _io: ComparisonIo) {}
    /// The path to read `rel` from; it may not exist. Fails for a path through a link.
    fn at(&self, rel: &str) -> Result<PathBuf>;
    /// The folder, when the tree is one complete folder.
    fn folder(&self) -> Option<&Path>;
    fn objects(&self) -> Option<&crate::object_tree::ObjectTree> {
        None
    }
}
impl Src for Path {
    fn at(&self, rel: &str) -> Result<PathBuf> {
        // Every read of a live folder passes here: a validated read checks these paths again.
        crate::fs::observations::note_read(self, [rel]);
        safe_join(self, rel)
    }
    fn folder(&self) -> Option<&Path> {
        Some(self)
    }
    // A snapshot of a fast line: its objects are known (`object_tree::register`).
    #[cfg(target_os = "linux")]
    fn objects(&self) -> Option<&crate::object_tree::ObjectTree> {
        crate::object_tree::registered(self)
    }
}
impl Src for PathBuf {
    fn at(&self, rel: &str) -> Result<PathBuf> {
        crate::fs::observations::note_read(self, [rel]);
        safe_join(self, rel)
    }
    fn folder(&self) -> Option<&Path> {
        Some(self)
    }
    #[cfg(target_os = "linux")]
    fn objects(&self) -> Option<&crate::object_tree::ObjectTree> {
        crate::object_tree::registered(self)
    }
}

/// On a volume that ignores case: the stored name of another entry that `path` finds, such as
/// `README` for `readme`. `None` when `path` is free or names exactly that entry.
#[cfg(any(target_os = "macos", feature = "overlayfs"))]
pub fn case_clash(path: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let name = path.file_name()?;
        let m = fs::symlink_metadata(path).ok()?;
        let sensitive = crate::sys::case_sensitive_dev(m.dev(), path);
        // A file with several links: the folder listing names the entries reliably.
        if !m.is_dir() && m.nlink() > 1 {
            let mut other = None;
            for e in fs::read_dir(path.parent()?).ok()?.flatten() {
                let n = e.file_name();
                if n == name {
                    return None;
                }
                if name_key(sensitive, &n.to_string_lossy()) == name_key(sensitive, &name.to_string_lossy()) {
                    other = Some(n.to_string_lossy().into_owned());
                }
            }
            return other;
        }
        let stored = crate::sys::stored_name(path)?;
        (stored != name).then(|| stored.to_string_lossy().into_owned())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

/// Refuse to write `rel` below `root` when the volume ignores case and another entry (or a
/// folder on the way) has the same name in another case: one would replace the other.
pub fn refuse_case_clash(root: &Path, rel: &str) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (root, rel);
        Ok(())
    }
    #[cfg(target_os = "macos")]
    refuse_case_clash_apfs(root, rel)
}

#[cfg(target_os = "macos")]
fn refuse_case_clash_apfs(root: &Path, rel: &str) -> Result<()> {
    let sensitive = fs::symlink_metadata(root).map(|m| crate::sys::case_sensitive_dev(m.dev(), root)).unwrap_or(true);
    let mut path = root.to_path_buf();
    let mut done = String::new();
    for part in rel.split('/').filter(|c| !c.is_empty()) {
        path.push(part);
        if !done.is_empty() {
            done.push('/');
        }
        done.push_str(part);
        if let Some(stored) = case_clash(&path) {
            // A folder with another case that holds no files (removals can leave empty
            // folders) holds nothing: it leaves.
            let other = path.with_file_name(&stored);
            if holds_no_files(&other, "", &|_| false) {
                remove_empty_folders(&other)?;
                continue;
            }
            let parent = done.rsplit_once('/').map(|(p, _)| format!("{p}/")).unwrap_or_default();
            bail!("{done} and {parent}{stored} {}", clash_reason(sensitive));
        }
        if fs::symlink_metadata(&path).is_err() {
            break;
        }
    }
    Ok(())
}

/// The form of a name that a volume that ignores case compares: APFS also ignores the Unicode
/// normal form (NFC or NFD). Each character is folded alone, as Unicode case folding does;
/// `str::to_lowercase` maps a final sigma by its position. A key that is too coarse only
/// refuses more names; a key that is too fine would lose a file.
#[cfg(target_os = "macos")]
pub fn case_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let fold = |c: char| match c {
        'ς' => 'σ',
        'ſ' => 's',
        'ϐ' => 'β',
        'ϑ' => 'θ',
        'ϕ' => 'φ',
        'ϖ' => 'π',
        'ϰ' => 'κ',
        'ϱ' => 'ρ',
        'ϵ' => 'ε',
        c => c,
    };
    name.nfd().flat_map(char::to_lowercase).map(fold).nfd().collect()
}

/// The form of a name that the volume compares. APFS ignores the Unicode normal form also on a
/// case-sensitive volume: `cafe\u{301}` and `caf\u{e9}` are one entry there.
#[cfg(target_os = "macos")]
pub fn name_key(case_sensitive: bool, name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    if case_sensitive {
        name.nfd().collect()
    } else {
        case_key(name)
    }
}

/// The end of a clash message: what the volume ignores and what to do.
#[cfg(target_os = "macos")]
fn clash_reason(case_sensitive: bool) -> &'static str {
    if case_sensitive {
        "differ only in Unicode normalization, and the volume of this store does not tell them apart.\nRename one of them."
    } else {
        "differ only in case, and the volume of this store does not tell them apart.\nRename one of them, or use a store on a case-sensitive APFS volume."
    }
}

/// True when the entry `rel` below `root` holds no files: it leaves (`leaves(rel)`), or it is a
/// folder whose entries all hold no files.
#[cfg(target_os = "macos")]
fn holds_no_files(root: &Path, rel: &str, leaves: &dyn Fn(&str) -> bool) -> bool {
    if leaves(rel) {
        return true;
    }
    let p = root.join(rel);
    fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir())
        && fs::read_dir(&p).is_ok_and(|rd| {
            rd.into_iter().all(|e| {
                e.is_ok_and(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    holds_no_files(root, &if rel.is_empty() { name } else { format!("{rel}/{name}") }, leaves)
                })
            })
        })
}

#[cfg(target_os = "macos")]
fn remove_empty_folders(path: &Path) -> Result<()> {
    crate::sys::apfs_immutable(path, false)?;
    for e in fs::read_dir(path)? {
        remove_empty_folders(&e?.path())?;
    }
    fs::remove_dir(path)?;
    Ok(())
}

/// Remove `gone` from `dst`, then copy `write` from `src` to the same paths.
/// Removals go first: on a volume that ignores case, `readme` must leave before `README` comes.
/// A clash that the removals do not clear (an untracked `dir/x` where `Dir/x` comes) is refused
/// before anything changes.
pub fn replace_entries(src: &Path, dst: &Path, gone: &[&str], write: &[&str], own: Option<(u32, u32)>) -> Result<()> {
    replace_entries_with(dst, gone, write, |path| copy_entry(src, path, dst, path, own))
}

/// `replace_entries` into a working folder: written files get the current time.
pub fn replace_work_entries(src: &Path, dst: &Path, gone: &[&str], write: &[&str], own: Option<(u32, u32)>) -> Result<()> {
    replace_entries_with(dst, gone, write, |path| copy_work_entry(src, path, dst, path, own))
}

fn replace_entries_with(dst: &Path, gone: &[&str], write: &[&str], copy: impl Fn(&str) -> Result<()>) -> Result<()> {
    #[cfg(target_os = "macos")]
    refuse_remaining_clashes(dst, gone, write)?;
    for g in gone {
        remove_entry(dst, g)?;
    }
    for w in write {
        copy(w)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn refuse_remaining_clashes(dst: &Path, gone: &[&str], write: &[&str]) -> Result<()> {
    let sensitive = fs::symlink_metadata(dst).map(|m| crate::sys::case_sensitive_dev(m.dev(), dst)).unwrap_or(true);
    let gone: std::collections::BTreeSet<&str> = gone.iter().copied().collect();
    let leaves = |rel: &str| rel.match_indices('/').map(|(i, _)| &rel[..i]).chain([rel]).any(|a| gone.contains(a));
    // Writes below one folder share its ancestors: check each once.
    let mut checked: std::collections::HashSet<String> = Default::default();
    for w in write {
        let mut done = String::new();
        for part in w.split('/').filter(|c| !c.is_empty()) {
            let parent = done.clone();
            if !done.is_empty() {
                done.push('/');
            }
            done.push_str(part);
            if !checked.insert(done.clone()) {
                continue;
            }
            let path = dst.join(&done);
            if let Some(stored) = case_clash(&path) {
                let other = if parent.is_empty() { stored } else { format!("{parent}/{stored}") };
                // After the removals, nothing but empty folders may stay there.
                if !holds_no_files(dst, &other, &leaves) {
                    bail!("{done} and {other} {}", clash_reason(sensitive));
                }
                break;
            }
            if fs::symlink_metadata(&path).is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// Refuse a set of paths that a volume that ignores case would store as fewer entries, such
/// as `README` and `Readme`, when `dst` is on such a volume. Ancestors count too.
pub fn refuse_case_collisions<'a>(dst: &Path, paths: impl Iterator<Item = &'a str>) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let sensitive = crate::sys::case_sensitive(dst);
        let mut seen: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = Default::default();
        for p in paths {
            let mut prefix = String::new();
            for part in p.split('/').filter(|c| !c.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                seen.entry(name_key(sensitive, &prefix)).or_default().insert(prefix.clone());
            }
        }
        let groups: Vec<String> =
            seen.into_values().filter(|v| v.len() > 1).map(|v| v.into_iter().collect::<Vec<_>>().join(", ")).collect();
        if !groups.is_empty() {
            let shown: Vec<String> = groups.iter().take(10).map(|g| format!("  {g}")).collect();
            bail!(
                "these names differ only in {}, and the volume of this store does not tell them apart:\n{}{}\nRename all but one of each group{}.",
                if sensitive { "Unicode normalization" } else { "case" },
                shown.join("\n"),
                if groups.len() > 10 { format!("\n  and {} more", groups.len() - 10) } else { String::new() },
                if sensitive { "" } else { ", or use a store on a case-sensitive APFS volume" }
            );
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (dst, paths.count());
        Ok(())
    }
}

/// Metadata of `rel` below `root` without following a final link. `None` if absent.
pub fn lmeta(root: &(impl Src + ?Sized), rel: &str) -> Option<Meta> {
    #[cfg(test)]
    root.comparison_io(rel, ComparisonIo::Metadata);
    if let Some(reader) = root.core_reader() {
        let meta = reader
            .metadata(&layr_fs_core::RelDir::from_bytes(rel.as_bytes()).ok()?)
            .ok()?
            .map(|m| layr_fs_common::observation(&m))?;
        // A volume that ignores case also finds `readme` for `README`: for Layr these are two paths.
        #[cfg(target_os = "macos")]
        if !rel.is_empty() {
            if let Some(folder) = root.folder() {
                exact_metadata(&folder.join(rel), rel)?;
            }
        }
        return Some(meta);
    }
    if let Some(o) = root.objects() {
        return o.meta(rel).ok().flatten();
    }
    let p = root.at(rel).ok()?;
    exact_metadata(&p, rel).map(|m| meta_of(&m))
}

/// Fallible metadata for comparisons: only an absent path is `None`, never an I/O failure.
/// Native readers resolve ancestors without following symlinks.
pub(crate) fn lmeta_checked(root: &(impl Src + ?Sized), rel: &str) -> Result<Option<Meta>> {
    #[cfg(test)]
    root.comparison_io(rel, ComparisonIo::Metadata);
    if let Some(objects) = root.objects() {
        return objects.meta(rel);
    }
    let native;
    let reader = match root.core_reader() {
        Some(reader) => reader,
        None => {
            let folder = root.folder().context("source has neither a reader nor a native folder")?;
            crate::fs::observations::note_read(folder, [rel]);
            native = crate::fs::reader(folder)?;
            native.as_ref()
        }
    };
    let meta = match reader.metadata(&layr_fs_core::RelDir::from_bytes(rel.as_bytes())?) {
        Ok(meta) => meta,
        // A pathspec below a symlink names no entry in the stored namespace.
        Err(error) if error.is_symlink_ancestor() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let Some(meta) = meta else { return Ok(None) };
    #[cfg(target_os = "macos")]
    if !rel.is_empty() {
        if let Some(folder) = root.folder() {
            if exact_metadata_checked(&folder.join(rel), rel)?.is_none() {
                return Ok(None);
            }
        }
    }
    Ok(Some(layr_fs_common::observation(&meta)))
}

/// Metadata of the entry at `path`, which is `rel` below some root, only when the volume
/// stores exactly that name. On a volume that ignores case, `readme` also finds `README`; APFS
/// also finds a name in another Unicode normalisation (NFD `café` for NFC, even `;` for U+037E)
/// when it is case sensitive. For Layr these are two paths.
pub fn exact_metadata(path: &Path, rel: &str) -> Option<fs::Metadata> {
    exact_metadata_checked(path, rel).ok().flatten()
}
/// Reader adapters must preserve IO failure rather than interpreting it as an absent name.
pub(crate) fn exact_metadata_checked(path: &Path, rel: &str) -> std::io::Result<Option<fs::Metadata>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    #[cfg(target_os = "macos")]
    if !rel.is_empty() && !stored_exactly(path, rel, &metadata)? {
        return Ok(None);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = rel;
    Ok(Some(metadata))
}

/// True when the listing of folder `dir` has exactly `name`. The last listings are kept per
/// thread while their folders stay the same (`Listings`): status checks each hard-linked file of
/// a folder, often in a base and a live tree in turn.
#[cfg(target_os = "macos")]
fn listed(dir: &Path, name: &std::ffi::OsStr) -> std::io::Result<bool> {
    use std::cell::RefCell;
    thread_local!(static LAST: RefCell<Listings> = RefCell::new(Listings::default()));
    let m = fs::symlink_metadata(dir)?;
    // A new, removed or renamed entry changes the ctime of the folder; tools can set its mtime
    // back, but not its ctime.
    let key = (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
    LAST.with_borrow_mut(|last| {
        let list = || fs::read_dir(dir)?.map(|entry| entry.map(|entry| entry.file_name())).collect();
        Ok(last.names(dir, key, list)?.contains(name))
    })
}

/// The listings of the folders used last, at most `KEPT`, most recent first. Code that alternates
/// between trees (a base and a live folder) keeps a listing of each.
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct Listings(std::collections::VecDeque<(PathBuf, (u64, u64, i64, i64), std::collections::HashSet<std::ffi::OsString>)>);

#[cfg(any(target_os = "macos", test))]
impl Listings {
    const KEPT: usize = 4;

    /// The names in `dir`, listed again when its `key` changed. A listing with an error is not kept.
    fn names(
        &mut self,
        dir: &Path,
        key: (u64, u64, i64, i64),
        list: impl FnOnce() -> std::io::Result<std::collections::HashSet<std::ffi::OsString>>,
    ) -> std::io::Result<&std::collections::HashSet<std::ffi::OsString>> {
        let known = self.0.iter().position(|(d, _, _)| d == dir).and_then(|at| self.0.remove(at));
        let entry = match known.filter(|(_, k, _)| *k == key) {
            Some(entry) => entry,
            None => (dir.to_path_buf(), key, list()?),
        };
        self.0.truncate(Self::KEPT - 1);
        self.0.push_front(entry);
        Ok(&self.0[0].2)
    }
}

#[cfg(test)]
mod listing_tests {
    use super::Listings;
    use std::cell::Cell;
    use std::path::Path;

    /// Lookups that alternate between a base and a live folder list each folder once; a folder
    /// whose key changed is listed again, and the least recent of more than `KEPT` folders goes.
    #[test]
    fn alternating_folders_keep_their_listings() -> std::io::Result<()> {
        let (lists, mut cache) = (Cell::new(0), Listings::default());
        let mut names = |dir: &str, key: i64| {
            let list = || {
                lists.set(lists.get() + 1);
                Ok(["f".into()].into())
            };
            cache.names(Path::new(dir), (1, 1, key, 0), list).map(|names| names.len())
        };
        for _ in 0..100 {
            names("base/d", 0)?;
            names("live/d", 0)?;
        }
        assert_eq!(lists.get(), 2);
        names("live/d", 1)?;
        assert_eq!(lists.get(), 3, "a changed folder is listed again");
        for dir in ["a", "b", "c", "d", "base/d"] {
            names(dir, 0)?;
        }
        assert_eq!(lists.get(), 8, "more folders than kept evict the least recent");
        Ok(())
    }
}

/// True when the volume stores the last `rel` components of `path` with exactly these names.
#[cfg(target_os = "macos")]
fn stored_exactly(path: &Path, rel: &str, metadata: &fs::Metadata) -> std::io::Result<bool> {
    // A hard link may be named by another alias in the kernel's full-path result.
    if !metadata.is_dir() && metadata.nlink() > 1 {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return Ok(false) };
        if !listed(parent, name)? {
            return Ok(false);
        }
        return match rel.rsplit_once('/') {
            Some((dir, _)) => stored_exactly(parent, dir, &fs::symlink_metadata(parent)?),
            None => Ok(true),
        };
    }
    if let Some(stored) = crate::sys::stored_path(path) {
        let stored = stored.to_string_lossy();
        return Ok(stored.ends_with(&format!("/{rel}")) || *stored == *rel);
    }
    // A failed full-path query is not absence. Fall back to fallible directory listings.
    let mut at = path.to_path_buf();
    for part in rel.rsplit('/') {
        let Some(parent) = at.parent() else { return Ok(false) };
        if !listed(parent, std::ffi::OsStr::new(part))? {
            return Ok(false);
        }
        at.pop();
    }
    Ok(true)
}

pub fn read_link_bytes(root: &(impl Src + ?Sized), rel: &str) -> Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(reader) = root.core_reader() {
        return Ok(reader.read_link(&layr_fs_core::RelPath::new(rel.as_bytes())?)?);
    }
    if let Some(o) = root.objects() {
        let entry = o.entry(rel)?.context("object path does not exist")?;
        let layr_objects::Node::Symlink { target } = entry.entry.node else { bail!("object path is not a symbolic link") };
        return Ok(target);
    }
    let p = root.at(rel)?;
    Ok(fs::read_link(&p).with_context(|| format!("readlink {}", p.display()))?.as_os_str().as_bytes().to_vec())
}

pub fn read_link(root: &(impl Src + ?Sized), rel: &str) -> Result<String> {
    Ok(String::from_utf8_lossy(&read_link_bytes(root, rel)?).into_owned())
}

/// Files larger than this are binary for diff, grep, blame, rename detection and merge: their
/// content is never read into memory as a whole.
pub const MAX_TEXT: u64 = 64 << 20;

/// Open a regular file read only. A link is not followed and a FIFO does not block the open.
pub fn open_regular(p: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .with_context(|| format!("open {}", p.display()))?;
    if !f.metadata()?.is_file() {
        bail!("{} is not a regular file", p.display());
    }
    Ok(f)
}

/// Read a regular file (not following links) of at most `MAX_TEXT` bytes.
pub fn read_file(root: &(impl Src + ?Sized), rel: &str) -> Result<Vec<u8>> {
    if let Some(reader) = root.core_reader() {
        let path = layr_fs_core::RelPath::new(rel.as_bytes())?;
        let metadata = reader.metadata(&layr_fs_core::RelDir::Path(path.clone()))?.context("reader entry absent")?;
        anyhow::ensure!(metadata.kind == FType::File && metadata.size <= MAX_TEXT, "reader entry is not a bounded regular file");
        let mut bytes = Vec::new();
        reader.open_file(&path)?.take(MAX_TEXT + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_TEXT, "reader file grew beyond text limit");
        return Ok(bytes);
    }
    if let Some(o) = root.objects() {
        let meta = o.meta(rel)?.context("object path does not exist")?;
        anyhow::ensure!(meta.is_file(), "object path is not a file");
        anyhow::ensure!(meta.size <= MAX_TEXT, "object file is larger than {} MiB", MAX_TEXT >> 20);
        return o.read(rel);
    }
    let p = root.at(rel)?;
    let f = open_regular(&p)?;
    let len = f.metadata()?.len();
    let mut v = Vec::with_capacity(len.min(MAX_TEXT) as usize);
    f.take(MAX_TEXT + 1).read_to_end(&mut v)?;
    if len > MAX_TEXT || v.len() as u64 > MAX_TEXT {
        bail!("{} is larger than {} MiB", p.display(), MAX_TEXT >> 20);
    }
    Ok(v)
}

/// Binary by the git rule (a NUL byte in the first 8000 bytes), or larger than `MAX_TEXT`.
/// Reads at most 8000 bytes. Not a regular file: false.
pub fn is_binary_file(root: &(impl Src + ?Sized), rel: &str) -> bool {
    let metadata = match lmeta(root, rel) {
        Some(metadata) if metadata.is_file() => metadata,
        _ => return false,
    };
    if metadata.size > MAX_TEXT {
        return true;
    }
    let f = match open_source(root, rel, &metadata) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut v = Vec::new();
    f.take(8000).read_to_end(&mut v).is_ok() && v.contains(&0)
}

/// Copy a regular file (not following links) into a new private file `dst`, in pieces.
pub fn copy_regular(src: &Path, dst: &Path) -> Result<()> {
    let mut f = open_regular(src)?;
    let mut out = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
    std::io::copy(&mut f, &mut out)?;
    Ok(())
}

/// Copy a regular file in pieces to `out`.
pub fn copy_file_to(root: &(impl Src + ?Sized), rel: &str, out: &mut dyn std::io::Write) -> Result<()> {
    if let Some(reader) = root.core_reader() {
        std::io::copy(&mut reader.open_file(&layr_fs_core::RelPath::new(rel.as_bytes())?)?, out)?;
        return Ok(());
    }
    if let Some(o) = root.objects() {
        anyhow::ensure!(o.meta(rel)?.is_some_and(|m| m.is_file()), "object path is not a regular file");
        out.write_all(&o.read(rel)?)?;
        return Ok(());
    }
    let mut f = open_regular(&root.at(rel)?)?;
    std::io::copy(&mut f, out)?;
    Ok(())
}

/// The bytes of an entry for diffs: file content, or the link target for a symbolic link.
pub fn entry_bytes(root: &(impl Src + ?Sized), rel: &str) -> Result<Vec<u8>> {
    let meta = match root.objects() {
        Some(objects) => objects.meta(rel)?,
        None => lmeta(root, rel),
    };
    match meta {
        Some(m) if m.ftype == FType::Symlink => Ok(read_link(root, rel)?.into_bytes()),
        Some(m) if m.ftype == FType::File => read_file(root, rel),
        Some(_) => Ok(Vec::new()),
        None => Ok(Vec::new()),
    }
}

fn open_ro(p: &Path) -> Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p).with_context(|| format!("open {}", p.display()))
}

/// Copy an open regular file to `dst_root/dst_rel` with the rights of this process. The source
/// path is not opened again: a daemon that runs as root copies only what the caller opened with
/// its own rights (`open_regular` as the caller), and the store folders need not be open to it.
pub fn copy_open_file(src: &File, dst_root: &Path, dst_rel: &str) -> Result<()> {
    let m = src.metadata()?;
    refuse_case_clash(dst_root, dst_rel)?;
    let t = crate::tree::Tree::open(dst_root)?;
    t.mkdirs_for(dst_rel, None)?;
    let cloned = t.clone_new_file(src, dst_rel)?;
    let d = match cloned {
        Some(d) => d,
        None => {
            let d = t.create(dst_rel, m.mode() & 0o7777)?;
            layr_fs_unix::copy_contents(src, &d)?;
            d
        }
    };
    #[cfg(target_os = "linux")]
    copy_user_xattrs(src, &d)?;
    d.set_permissions(fs::Permissions::from_mode(m.mode() & 0o7777))?;
    #[cfg(target_os = "linux")]
    copy_user_xattrs(src, &d)?;
    set_mtime(&d, m.mtime(), m.mtime_nsec())
}

/// Make the link `dst_root/dst_rel` pointing at `target` with the rights of this process.
pub fn put_symlink(dst_root: &Path, dst_rel: &str, target: &Path) -> Result<()> {
    refuse_case_clash(dst_root, dst_rel)?;
    let t = crate::tree::Tree::open(dst_root)?;
    t.symlink(dst_rel, &target.to_string_lossy())
}

thread_local! {
    /// The two compare buffers of `same_range`, reused by every call of the thread.
    static COMPARE_BUFFERS: std::cell::RefCell<(Vec<u8>, Vec<u8>)> =
        const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
}

pub(crate) fn open_source<'a>(
    source: &'a (impl Src + ?Sized),
    path: &str,
    observed: &Meta,
) -> Result<Box<dyn layr_fs_core::ReadSeek + 'a>> {
    if let Some(reader) = source.core_reader() {
        return Ok(reader.open_file(&layr_fs_core::RelPath::new(path.as_bytes())?)?);
    }
    let file = open_regular(&source.at(path)?)?;
    anyhow::ensure!(matches_observation(&file.metadata()?, observed), "file changed since observation");
    Ok(Box::new(file))
}
fn same_range(
    a: &mut (impl layr_fs_core::ReadSeek + ?Sized),
    b: &mut (impl layr_fs_core::ReadSeek + ?Sized),
    off: u64,
    len: u64,
) -> Result<bool> {
    let _t = crate::trace::span("content compare");
    a.seek(SeekFrom::Start(off))?;
    b.seek(SeekFrom::Start(off))?;
    COMPARE_BUFFERS.with(|cell| {
        let (ba, bb) = &mut *cell.borrow_mut();
        ba.resize(1 << 16, 0);
        bb.resize(1 << 16, 0);
        let mut left = len;
        while left > 0 {
            let want = left.min(ba.len() as u64) as usize;
            let na = read_full(a, &mut ba[..want])?;
            let nb = read_full(b, &mut bb[..want])?;
            if na != nb || ba[..na] != bb[..nb] {
                return Ok(false);
            }
            if na < want {
                break;
            }
            left -= na as u64;
        }
        Ok(true)
    })
}

fn read_full(f: &mut (impl Read + ?Sized), buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let r = f.read(&mut buf[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    Ok(n)
}

/// Compare two entries. With `ranges`, only those byte ranges of two regular files can differ
/// (the rest share extents), so only they are read.
pub fn same_entry(
    ra: &(impl Src + ?Sized),
    pa: &str,
    rb: &(impl Src + ?Sized),
    pb: &str,
    ranges: Option<&crate::compare::ChangedRanges>,
) -> Result<bool> {
    let left = if let Some(tree) = ra.objects() { tree.meta(pa)? } else { lmeta(ra, pa) };
    let right = if let Some(tree) = rb.objects() { tree.meta(pb)? } else { lmeta(rb, pb) };
    let (ma, mb) = match (left, right) {
        (Some(a), Some(b)) => (a, b),
        (None, None) => return Ok(true),
        _ => return Ok(false),
    };
    same_entry_observed((ra, pa, &ma), (rb, pb, &mb), ranges)
}

/// Compare observations already supplied by a candidate producer. Descriptor validation and
/// content reads remain necessary for mutable files, even when their timestamps match.
pub fn same_entry_observed(
    (ra, pa, ma): (&(impl Src + ?Sized), &str, &Meta),
    (rb, pb, mb): (&(impl Src + ?Sized), &str, &Meta),
    ranges: Option<&crate::compare::ChangedRanges>,
) -> Result<bool> {
    if ma.ftype != mb.ftype {
        return Ok(false);
    }
    match ma.ftype {
        FType::Symlink => Ok(read_link_bytes(ra, pa)? == read_link_bytes(rb, pb)?),
        FType::Dir | FType::Special => Ok(true),
        FType::File => {
            if ma.size != mb.size {
                return Ok(false);
            }
            if let Some(o) = ra.objects() {
                let entry = o.entry(pa)?.context("missing object entry")?;
                if let layr_objects::Node::File { blob, .. } = entry.entry.node {
                    if let Some(other) = rb.objects() {
                        if let Some(entry) = other.entry(pb)? {
                            if let layr_objects::Node::File { blob: other_blob, .. } = entry.entry.node {
                                if blob == other_blob {
                                    return Ok(true);
                                }
                            }
                        }
                        #[cfg(test)]
                        {
                            ra.comparison_io(pa, ComparisonIo::Open);
                            rb.comparison_io(pb, ComparisonIo::Open);
                        }
                        return Ok(o.read(pa)? == other.read(pb)?);
                    }
                    return same_blob(rb, pb, mb, &o.store, blob);
                }
            }
            if let Some(o) = rb.objects() {
                let entry = o.entry(pb)?.context("missing object entry")?;
                if let layr_objects::Node::File { blob, .. } = entry.entry.node {
                    return same_blob(ra, pa, ma, &o.store, blob);
                }
            }
            #[cfg(test)]
            {
                ra.comparison_io(pa, ComparisonIo::Open);
                rb.comparison_io(pb, ComparisonIo::Open);
            }
            if ra.core_reader().is_some() || rb.core_reader().is_some() {
                let mut a = open_source(ra, pa, ma)?;
                let mut b = open_source(rb, pb, mb)?;
                if let Some(ranges) = ranges {
                    for (offset, length) in ranges.bounded(ma.size) {
                        if !same_range(&mut a, &mut b, offset, length)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                return same_range(&mut a, &mut b, 0, ma.size);
            }
            let mut a = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(ra.at(pa)?)?;
            let mut b = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(rb.at(pb)?)?;
            let (opened_a, opened_b) = (a.metadata()?, b.metadata()?);
            if !matches_observation(&opened_a, ma) || !matches_observation(&opened_b, mb) {
                return Ok(false);
            }
            match ranges {
                Some(rs) => {
                    for (off, len) in rs.bounded(ma.size) {
                        if !same_range(&mut a, &mut b, off, len)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                None => same_range(&mut a, &mut b, 0, ma.size),
            }
        }
    }
}

fn matches_observation(opened: &fs::Metadata, observed: &Meta) -> bool {
    opened.is_file() && opened.len() == observed.size && (opened.mode() & 0o111 != 0) == observed.executable()
}

fn same_blob(
    src: &(impl Src + ?Sized),
    path: &str,
    meta: &Meta,
    store: &layr_objects::Store,
    blob: layr_objects::Id,
) -> Result<bool> {
    if let Some(reader) = src.core_reader() {
        let mut file = reader.open_file(&layr_fs_core::RelPath::new(path.as_bytes())?)?;
        return Ok(store.hash_reader(&mut file, meta.size)? == blob);
    }
    // Validate the descriptor rather than reopening its path after checking the observation.
    // A replacement link is never followed and a replacement FIFO cannot block.
    #[cfg(test)]
    src.comparison_io(path, ComparisonIo::Open);
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(src.at(path)?)?;
    let opened = file.metadata()?;
    if !matches_observation(&opened, meta) {
        return Ok(false);
    }
    let _hash = crate::trace::named(|| format!("compare file hash {path}"));
    let id = store.hash_open_file(&mut file, opened.len())?;
    #[cfg(test)]
    src.comparison_io(path, ComparisonIo::Hashed(opened.len()));
    Ok(id == blob)
}

/// Create the parent folders of `rel` below `root`, with owner `own`.
///
/// All writes below a root go through `Tree` (descriptor based, no link is followed), because a
/// line belongs to its owner while the service writes as root.
pub fn make_parents(root: &Path, rel: &str, own: Option<(u32, u32)>) -> Result<()> {
    crate::tree::Tree::open(root)?.mkdirs_for(rel, own)
}

pub fn chown_nofollow(p: &Path, uid: u32, gid: u32) -> Result<()> {
    let r = rustix::fs::chownat(
        rustix::fs::CWD,
        p,
        Some(rustix::fs::Uid::from_raw(uid)),
        Some(rustix::fs::Gid::from_raw(gid)),
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    );
    match r {
        Ok(()) => Ok(()),
        // Without root, a chown to oneself fails harmlessly.
        Err(rustix::io::Errno::PERM) if !rustix::process::geteuid().is_root() => Ok(()),
        Err(e) => Err(anyhow!("chown {}: {e}", p.display())),
    }
}

/// Remove an entry (recursively for a folder; nested subvolumes are destroyed).
pub fn remove_entry(root: &Path, rel: &str) -> Result<()> {
    if rel.is_empty() {
        bail!("refusing to remove the root of {}", root.display());
    }
    // On a volume that ignores case, `readme` also finds `README`: remove only this name.
    if let Ok(p) = safe_join(root, rel) {
        if fs::symlink_metadata(&p).is_ok() && exact_metadata(&p, rel).is_none() {
            return Ok(());
        }
    }
    crate::tree::Tree::open(root)?.remove(rel)
}

fn fchown(f: &File, own: Option<(u32, u32)>) -> Result<()> {
    if let Some((u, g)) = own {
        rustix::fs::fchown(f, Some(rustix::fs::Uid::from_raw(u)), Some(rustix::fs::Gid::from_raw(g)))?;
    }
    Ok(())
}

/// Copy one entry from `src_root/src_rel` (a snapshot or a private folder) to
/// `dst_root/dst_rel`: a reflink copy for a file (in place when a file is there, so the inode
/// stays), the same target for a link, a folder for a folder.
pub fn copy_entry(
    src_root: &(impl Src + ?Sized),
    src_rel: &str,
    dst_root: &Path,
    dst_rel: &str,
    own: Option<(u32, u32)>,
) -> Result<()> {
    copy_entry_impl(src_root, src_rel, dst_root, dst_rel, own, false, false)
}

/// `copy_entry` into a working folder. A written file gets the current time, as `git checkout`
/// gives it: build tools such as Cargo and make compare times, and a file with the old time of
/// its state would look older than the build output of other content.
pub fn copy_work_entry(
    src_root: &(impl Src + ?Sized),
    src_rel: &str,
    dst_root: &Path,
    dst_rel: &str,
    own: Option<(u32, u32)>,
) -> Result<()> {
    copy_entry_impl(src_root, src_rel, dst_root, dst_rel, own, false, true)
}

/// Copy into a private index. APFS can replace a single-link inode with a new clone.
pub fn copy_index_entry(
    src_root: &(impl Src + ?Sized),
    src_rel: &str,
    dst_root: &Path,
    dst_rel: &str,
    own: Option<(u32, u32)>,
) -> Result<()> {
    copy_entry_impl(src_root, src_rel, dst_root, dst_rel, own, true, false)
}

fn copy_entry_impl(
    src_root: &(impl Src + ?Sized),
    src_rel: &str,
    dst_root: &Path,
    dst_rel: &str,
    own: Option<(u32, u32)>,
    _replace_index: bool,
    now: bool,
) -> Result<()> {
    if let Some(reader) = src_root.core_reader() {
        use layr_fs_core::{RelDir, RelPath};
        let relative = RelPath::new(src_rel.as_bytes())?;
        let meta = reader.metadata(&RelDir::Path(relative.clone()))?.context("reader source absent")?;
        refuse_case_clash(dst_root, dst_rel)?;
        let tree = crate::tree::Tree::open(dst_root)?;
        tree.mkdirs_for(dst_rel, own)?;
        if meta.kind == FType::Symlink {
            use std::os::unix::ffi::OsStrExt;
            let bytes = reader.read_link(&relative)?;
            let (parent, name) = dst_rel.rsplit_once('/').unwrap_or(("", dst_rel));
            tree.remove(dst_rel)?;
            rustix::fs::symlinkat(std::ffi::OsStr::from_bytes(&bytes), tree.open_folder(parent)?, name)?;
            if let Some((uid, gid)) = own {
                tree.chown(dst_rel, uid, gid)?;
            }
            return Ok(());
        }
        let finish = |file: &File| -> Result<()> {
            // Core states use the stored xattr vocabulary; native ACL adapters remain on
            // their existing path until their driver migration supplies explicit policy.
            let mode = meta.attributes.mode;
            fchown(file, own)?;
            file.set_permissions(fs::Permissions::from_mode(mode | 0o200))?;
            let synchronized = (|| -> Result<()> {
                let wanted = |name: &[u8]| meta.attributes.xattrs.iter().any(|(wanted, _)| wanted == name);
                for name in xattr_names(file, |name| layr_objects::fsx::keep_xattr(name) && !wanted(name))? {
                    rustix::fs::fremovexattr(file, name.as_slice())?;
                }
                for (name, value) in &meta.attributes.xattrs {
                    if layr_objects::fsx::keep_xattr(name) {
                        use std::os::unix::ffi::OsStrExt;
                        rustix::fs::fsetxattr(file, std::ffi::OsStr::from_bytes(name), value, rustix::fs::XattrFlags::empty())?;
                    }
                }
                Ok(())
            })();
            let restored = file.set_permissions(fs::Permissions::from_mode(mode));
            synchronized?;
            restored?;
            let stamp = meta.attributes.modified_ns;
            if now {
                set_mtime(file, 0, rustix::fs::UTIME_NOW as i64)?;
            } else {
                set_mtime(file, stamp.div_euclid(1_000_000_000), stamp.rem_euclid(1_000_000_000))?;
            }
            Ok(())
        };
        return match meta.kind {
            FType::Dir => {
                tree.mkdirs(dst_rel, own)?;
                finish(&tree.open_folder(dst_rel)?)
            }
            FType::File => {
                let fill = |output: &File| -> Result<()> {
                    output.set_len(0)?;
                    std::io::copy(&mut reader.open_file(&relative)?, &mut &*output)?;
                    finish(output)
                };
                if !_replace_index {
                    if let Some(output) = tree.open_write(dst_rel)? {
                        if output.metadata()?.nlink() == 1 {
                            return fill(&output);
                        }
                    }
                }
                if tree.stat(dst_rel).is_some_and(|meta| meta.is_dir()) {
                    tree.remove(dst_rel)?;
                }
                tree.replace_file_atomic(dst_rel, fill)
            }
            _ => bail!("cannot copy a special file"),
        };
    }
    let src = src_root.at(src_rel)?;
    let m = fs::symlink_metadata(&src).with_context(|| format!("stat {}", src.display()))?;
    refuse_case_clash(dst_root, dst_rel)?;
    let t = crate::tree::Tree::open(dst_root)?;
    t.mkdirs_for(dst_rel, own)?;
    let ft = m.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(&src)?.to_string_lossy().into_owned();
        t.symlink(dst_rel, &target)?;
        if let Some((u, g)) = own {
            t.chown(dst_rel, u, g)?;
        }
        return Ok(());
    }
    if ft.is_dir() {
        t.mkdirs(dst_rel, own)?;
        #[cfg(target_os = "linux")]
        {
            let source = open_ro(&src)?;
            let dest = t.open_folder(dst_rel)?;
            sync_user_xattrs(&source, &dest)?;
        }
        #[cfg(target_os = "macos")]
        sync_saved_attributes(&open_ro(&src)?, &t.open_folder(dst_rel)?)?;
        t.chmod(dst_rel, m.mode() & 0o7777)?;
        return Ok(());
    }
    if !ft.is_file() {
        bail!("cannot copy special file {}", src.display());
    }
    let s = open_ro(&src)?;
    let finish = |d: &File| -> Result<()> {
        #[cfg(target_os = "macos")]
        sync_saved_attributes(&s, d)?;
        d.set_permissions(fs::Permissions::from_mode(m.mode() & 0o7777))?;
        if now {
            set_mtime(d, 0, rustix::fs::UTIME_NOW as i64)?;
        } else {
            set_mtime(d, m.mtime(), m.mtime_nsec())?;
        }
        fchown(d, own)
    };
    if _replace_index && t.replace_index_file(&s, dst_rel, finish)? {
        return Ok(());
    }
    // Keep the inode of a file that is there: btrfs then reports an in-place change with byte
    // ranges, and running tools keep their file handles.
    let fill = |d: &File| -> Result<()> {
        layr_fs_unix::copy_contents(&s, d)?;
        // Linux clones and copies carry no attributes: keep the user ones, as an APFS clone does.
        #[cfg(target_os = "linux")]
        sync_user_xattrs(&s, d)?;
        Ok(())
    };
    // An index file is never written in place: a failed copy would lose the staged version,
    // and a write would also change every other link to the inode. Publish a new file by rename.
    if _replace_index {
        if let Some(old) = t.open_write(dst_rel)? {
            // btrfs: a reflink swaps the whole content of a single-link file in one step. The
            // inode stays, and moves are found by inode. Elsewhere the new file gets a new inode.
            let replaced = if old.metadata()?.nlink() == 1 {
                match crate::fs::host().file_copies.replace_content {
                    Some(clone) => matches!(clone(&s, &old)?, layr_fs_core::Attempt::Applied(())),
                    None => false,
                }
            } else {
                false
            };
            if replaced {
                #[cfg(target_os = "linux")]
                sync_user_xattrs(&s, &old)?;
                return finish(&old);
            }
            return t.replace_file_atomic(dst_rel, |d| {
                // The old file's attributes come first: the source's user attributes replace them.
                #[cfg(target_os = "linux")]
                let _ = copy_xattrs(&old, d);
                #[cfg(not(target_os = "linux"))]
                let _ = &old;
                fill(d)?;
                finish(d)
            });
        }
    }
    let existing = t.open_write(dst_rel)?;
    // A file with another link (cargo hard-links an uplifted library to its deps file) gets a new
    // inode by rename: a write in place would change the content and time of every other link.
    if let Some(old) = &existing {
        if old.metadata()?.nlink() > 1 {
            return t.replace_file_atomic(dst_rel, |d| {
                fill(d)?;
                finish(d)
            });
        }
    }
    let (d, cloned) = match existing {
        Some(d) => {
            d.set_len(0)?;
            (d, false)
        }
        None => {
            let cloned = t.clone_new_file(&s, dst_rel)?;
            match cloned {
                Some(d) => (d, true),
                None => (t.create(dst_rel, m.mode() & 0o7777)?, false),
            }
        }
    };
    if !cloned {
        fill(&d)?;
    }
    finish(&d)
}

/// Copy metadata of a cache entry through its open descriptors. The destination keeps its
/// layer identity, which is storage metadata rather than an attribute of the source folder.
pub fn copy_metadata(src: &File, dst: &File) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsFd;
        crate::sys::apfs_copy_acl_fd(src.as_fd(), dst.as_fd())?;
    }
    copy_xattrs(src, dst)?;
    let meta = src.metadata()?;
    dst.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o7777))?;
    set_mtime(dst, meta.mtime(), meta.mtime_nsec())
}

/// Copy extended attributes through descriptors without replacing a layer identity.
pub fn copy_xattrs(src: &File, dst: &File) -> Result<()> {
    let directory = src.metadata()?.is_dir();
    copy_named_xattrs(src, dst, &xattr_names(src, |name| !(directory && name == b"com.layr.subvolume"))?)
}

/// The user attributes and POSIX ACLs of a file, the ones a stage file takes from its source.
/// Layer markers (`trusted.*`) are not copied: the storage writes its own. Security labels are
/// not copied either: setting one can need privileges, and the policy labels new files.
#[cfg(target_os = "linux")]
fn user_xattr(name: &[u8]) -> bool {
    name.starts_with(b"user.") || name.starts_with(b"system.posix_acl_")
}

/// Copy the user attributes and POSIX ACLs of a file into a new stage file.
#[cfg(target_os = "linux")]
fn copy_user_xattrs(src: &File, dst: &File) -> Result<()> {
    copy_named_xattrs(src, dst, &xattr_names(src, user_xattr)?)
}

/// Make the stage's user attributes match the source, including removals.
#[cfg(target_os = "linux")]
fn sync_user_xattrs(src: &File, dst: &File) -> Result<()> {
    sync_xattrs(src, dst, user_xattr)
}

/// Synchronize the attributes stored in snapshots and the ACL without changing Layr's own
/// markers.
#[cfg(target_os = "macos")]
fn sync_saved_attributes(src: &File, dst: &File) -> Result<()> {
    use std::os::fd::AsFd;
    sync_xattrs(src, dst, layr_objects::fsx::keep_xattr)?;
    Ok(crate::sys::apfs_copy_acl_fd(src.as_fd(), dst.as_fd())?)
}

#[cfg(test)]
thread_local! {
    /// The descriptors that `xattr_names` listed on this thread: one size query and one read each.
    static XATTR_LISTS: std::cell::RefCell<Vec<i32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The names of the extended attributes of `file` that `keep` selects.
pub(crate) fn xattr_names(file: &File, keep: impl Fn(&[u8]) -> bool) -> Result<Vec<Vec<u8>>> {
    #[cfg(test)]
    XATTR_LISTS.with(|lists| lists.borrow_mut().push(std::os::fd::AsRawFd::as_raw_fd(file)));
    let size = rustix::fs::flistxattr_query(file)?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = vec![0; size];
    let size = rustix::fs::flistxattr(file, bytes.as_mut_slice())?;
    Ok(bytes[..size].split(|b| *b == 0).filter(|name| !name.is_empty() && keep(name)).map(<[u8]>::to_vec).collect())
}

/// The error of reading an extended attribute that does not exist.
#[cfg(target_os = "linux")]
const NO_XATTR: i32 = libc::ENODATA;
#[cfg(target_os = "macos")]
const NO_XATTR: i32 = libc::ENOATTR;

/// Copy the attributes `names` of `src` to `dst`, skipping one another writer removed after it was
/// listed.
fn copy_named_xattrs(src: &File, dst: &File, names: &[Vec<u8>]) -> Result<()> {
    for name in names {
        let size = match rustix::fs::fgetxattr_query(src, name.as_slice()) {
            Err(e) if e.raw_os_error() == NO_XATTR => continue,
            size => size?,
        };
        let mut value = vec![0; size];
        let size = rustix::fs::fgetxattr(src, name.as_slice(), value.as_mut_slice())?;
        match rustix::fs::fsetxattr(dst, name.as_slice(), &value[..size], rustix::fs::XattrFlags::empty()) {
            Ok(()) => {}
            // A LayrFS (FSKit) mount keeps the quarantine mark for its sandbox: a fast line's file
            // cannot take one.
            Err(rustix::io::Errno::PERM) if name == b"com.apple.quarantine" => {}
            Err(e) => return Err(anyhow!(e)).with_context(|| format!("set the attribute {}", String::from_utf8_lossy(&name))),
        }
    }
    Ok(())
}

/// Make the attributes of `dst` that `keep` selects match those of `src`, including removals.
/// They are written in the order the source lists them. O((s + d) log s) for s source and d
/// destination names.
fn sync_xattrs(src: &File, dst: &File, keep: impl Fn(&[u8]) -> bool) -> Result<()> {
    let source = xattr_names(src, &keep)?;
    let mut sorted: Vec<&[u8]> = source.iter().map(Vec::as_slice).collect();
    sorted.sort_unstable();
    for name in xattr_names(dst, &keep)? {
        if sorted.binary_search(&name.as_slice()).is_err() {
            rustix::fs::fremovexattr(dst, name.as_slice())?;
        }
    }
    copy_named_xattrs(src, dst, &source)
}

/// Linux symlink descriptors do not support fgetxattr. The caller pins both parent folders.
#[cfg(target_os = "linux")]
pub fn copy_symlink_xattrs(src: &Path, dst: &Path) -> Result<()> {
    let size = rustix::fs::llistxattr_query(src)?;
    let mut names = vec![0; size];
    let size = rustix::fs::llistxattr(src, names.as_mut_slice())?;
    for name in names[..size].split(|b| *b == 0).filter(|name| !name.is_empty()) {
        let size = rustix::fs::lgetxattr_query(src, name)?;
        let mut value = vec![0; size];
        let size = rustix::fs::lgetxattr(src, name, value.as_mut_slice())?;
        rustix::fs::lsetxattr(dst, name, &value[..size], rustix::fs::XattrFlags::empty())?;
    }
    Ok(())
}

pub fn set_mtime(f: &File, sec: i64, nsec: i64) -> Result<()> {
    let ts = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec { tv_sec: 0, tv_nsec: rustix::fs::UTIME_OMIT },
        last_modification: rustix::fs::Timespec { tv_sec: sec, tv_nsec: nsec as _ },
    };
    rustix::fs::futimens(f, &ts)?;
    Ok(())
}

/// Gives `dst` (a file or a folder) the access and modification times of `src`. A symbolic link is left as it is.
/// A copy keeps the times on some file systems only: cargo compares them, so a copied cache keeps them everywhere.
pub fn keep_times(src: &Path, dst: &Path) -> Result<()> {
    let m = fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
    if m.file_type().is_symlink() {
        return Ok(());
    }
    let d = File::open(dst).with_context(|| format!("open {}", dst.display()))?;
    let ts = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec { tv_sec: m.atime(), tv_nsec: m.atime_nsec() as _ },
        last_modification: rustix::fs::Timespec { tv_sec: m.mtime(), tv_nsec: m.mtime_nsec() as _ },
    };
    rustix::fs::futimens(&d, &ts)?;
    Ok(())
}

/// Write bytes as a new file at `root/rel` (replacing what is there), with a mode and owner.
pub fn write_file(root: &Path, rel: &str, data: &[u8], mode: u32, own: Option<(u32, u32)>) -> Result<()> {
    write_file_from(root, rel, &mut &data[..], mode, own)
}

/// `write_file` with the content read from `src` in pieces.
pub fn write_file_from(root: &Path, rel: &str, src: &mut dyn Read, mode: u32, own: Option<(u32, u32)>) -> Result<()> {
    let t = crate::tree::Tree::open(root)?;
    t.mkdirs_for(rel, own)?;
    let mut f = t.create(rel, mode)?;
    std::io::copy(src, &mut f)?;
    f.set_permissions(fs::Permissions::from_mode(mode))?;
    fchown(&f, own)?;
    Ok(())
}

pub fn set_mode(root: &Path, rel: &str, mode: u32) -> Result<()> {
    crate::tree::Tree::open(root)?.chmod(rel, mode)
}

/// Walk all entries below `root/rel` (not following links, not entering nested subvolumes).
/// Paths are relative to `root`. Folders are reported before their content.
pub fn walk(root: &(impl Src + ?Sized), rel: &str, f: &mut dyn FnMut(&str, &Meta) -> Result<bool>) -> Result<()> {
    #[cfg(test)]
    let mut counted = |path: &str, meta: &Meta| {
        root.comparison_io(path, ComparisonIo::Metadata);
        f(path, meta)
    };
    #[cfg(test)]
    let f: &mut dyn FnMut(&str, &Meta) -> Result<bool> = &mut counted;
    if let Some(reader) = root.core_reader() {
        return Ok(layr_fs_common::walk(reader, &layr_fs_core::RelDir::from_bytes(rel.as_bytes())?, &mut |path, meta| {
            f(path.utf8()?, &layr_fs_common::observation(meta)).map_err(layr_fs_core::FsError::backend)
        })?);
    }
    if let Some(o) = root.objects() {
        return o.walk(rel, f);
    }
    match root.folder() {
        Some(dir) => walk_folder(dir, rel, f),
        None => bail!("source has neither a reader nor a native folder"),
    }
}

fn walk_folder(root: &Path, rel: &str, f: &mut dyn FnMut(&str, &Meta) -> Result<bool>) -> Result<()> {
    let start = safe_join(root, rel)?;
    let dev = fs::symlink_metadata(&start)?.dev();
    let mut stack = vec![rel.to_string()];
    while let Some(dir) = stack.pop() {
        let p = if dir.is_empty() { root.to_path_buf() } else { root.join(&dir) };
        let mut names = fs::read_dir(&p)?
            .map(|entry| entry?.file_name().into_string().map_err(|_| anyhow!("non-UTF-8 file name in {}", p.display())))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        let mut subdirs = Vec::new();
        for n in names {
            let child = if dir.is_empty() { n.clone() } else { format!("{dir}/{n}") };
            let m = fs::symlink_metadata(root.join(&child))?;
            let meta = meta_of(&m);
            if meta.is_dir()
                && (m.dev() != dev
                    || ((cfg!(target_os = "macos") || cfg!(feature = "overlayfs"))
                        && crate::fs::host().namespace.managed(&root.join(&child))))
            {
                continue;
            }
            let descend = f(&child, &meta)?;
            if meta.is_dir() && descend {
                subdirs.push(child);
            }
        }
        for s in subdirs.into_iter().rev() {
            stack.push(s);
        }
    }
    Ok(())
}

/// Write `data` to `path` atomically: a temporary file, `fsync`, rename, `fsync` of the folder.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    write_durable(path, data, mode, true)
}

/// Write a rebuildable cache file: published atomically (never a partial file), without
/// `fsync`. A crash can lose it; the next command makes it again.
pub fn cache_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    write_durable(path, data, mode, false)
}

fn write_durable(path: &Path, data: &[u8], mode: u32, durable: bool) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| anyhow!("no parent"))?;
    // A new file with an unpredictable name, never through an existing name or a link.
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{:016x}",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        crate::ids::random_u64()
    ));
    let _temporary = TempGuard(&tmp);
    {
        let mut f = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(mode).open(&tmp)?;
        f.write_all(data)?;
        if durable {
            f.sync_all()?;
        }
    }
    fs::rename(&tmp, path)?;
    if durable {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Removes a temporary file when its writer returns, on an error too. After a rename the name is
/// gone and the removal does nothing.
pub struct TempGuard<'a>(pub &'a Path);

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

/// The git blob id of some bytes.
pub fn git_blob_id(data: &[u8]) -> String {
    hex::encode(layr_hashers::git_blob_id(data))
}

/// The git blob id of a regular file, read in pieces (any size).
pub fn git_blob_id_file(root: &(impl Src + ?Sized), rel: &str) -> Result<String> {
    use layr_hashers::Digest;
    let mut f = open_regular(&root.at(rel)?)?;
    let len = f.metadata()?.len();
    let mut h = layr_hashers::git_blob_hasher(len);
    let mut buf = vec![0u8; 1 << 20];
    let mut n_total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        n_total += n as u64;
        h.update(&buf[..n]);
    }
    if n_total != len {
        bail!("{rel} changed while it was read");
    }
    Ok(hex::encode(h.finalize()))
}

/// Binary content by the git rule: a NUL byte in the first 8000 bytes.
pub fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(8000)].contains(&0)
}

// ----- writes into folders owned by users, through file descriptors -----

/// Open a folder without following a link at its last component.
pub fn open_dir_nofollow(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open folder {}", path.display()))
}

/// Open a regular cached stream through its retained parent, without following a leaf link.
#[cfg(all(target_os = "linux", not(feature = "overlayfs")))]
pub fn open_file_at(dir: &File, name: &str) -> Result<File> {
    use rustix::fs::{Mode, OFlags};
    let file = File::from(rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        bail!("{name} is not a regular file");
    }
    Ok(file)
}

/// Read a regular file `name` of an open folder; `None` if absent, a link or not a file.
pub fn read_at(dir: &File, name: &str) -> Option<Vec<u8>> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::openat(dir, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())
        .ok()?;
    let mut f = File::from(fd);
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut v = Vec::new();
    f.read_to_end(&mut v).ok()?;
    Some(v)
}

/// Replace `name` in an open folder: write a new file (never through an existing name), then
/// rename it over `name`. A link at `name` is replaced, not followed.
pub fn replace_at(dir: &File, name: &str, content: &mut dyn FnMut(&File) -> Result<()>, own: Option<(u32, u32)>) -> Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags};
    let tmp = format!(".{name}.layr-{}-{:016x}", std::process::id(), crate::ids::random_u64());
    let _ = rustix::fs::unlinkat(dir, tmp.as_str(), AtFlags::empty());
    let fd = rustix::fs::openat(
        dir,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|e| anyhow!("create {tmp}: {e}"))?;
    let f = File::from(fd);
    let r = (|| -> Result<()> {
        content(&f)?;
        fchown(&f, own)?;
        rustix::fs::renameat(dir, tmp.as_str(), dir, name).map_err(|e| anyhow!("rename to {name}: {e}"))?;
        Ok(())
    })();
    if r.is_err() {
        let _ = rustix::fs::unlinkat(dir, tmp.as_str(), AtFlags::empty());
    }
    r
}

/// Remove `name` from an open folder (a link is removed, not followed).
pub fn unlink_at(dir: &File, name: &str) {
    let _ = rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::empty());
}

/// Make the folders of the `.git` folder that layr made in the working folder `w` writable or
/// read only (0755 or 0555), so git cannot take lock files or write objects. Files keep their
/// modes. A `.git` folder that the line owner made is left alone. Never follows a link.
pub fn git_writable(w: &Path, writable: bool) {
    use rustix::fs::{Mode, OFlags};
    let Ok(g) = open_dir_nofollow(&w.join(".git")) else { return };
    let Ok(m) = g.metadata() else { return };
    if !is_layer(w, ".git", &meta_of(&m)) {
        return;
    }
    let mode = Mode::from_raw_mode(if writable { 0o755 } else { 0o555 });
    // Writable first for the top folder, read only last, so every child stays reachable.
    let subs = ["info", "objects/info", "objects", "refs/tags", "refs/heads", "refs"];
    if writable {
        let _ = rustix::fs::fchmod(&g, mode);
    }
    for s in subs {
        if let Ok(fd) =
            rustix::fs::openat(&g, s, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
        {
            let _ = rustix::fs::fchmod(&fd, mode);
        }
    }
    if !writable {
        let _ = rustix::fs::fchmod(&g, mode);
    }
}

/// A directory's role in a source snapshot. Query errors remain separate from this role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageRoot {
    Unmanaged,
    Managed,
}

/// Whether a known directory is a nested storage root.
pub fn is_layer(root: &Path, rel: &str, m: &Meta) -> bool {
    (crate::fs::host().nested_entry)(root, rel, m)
}

/// Move a managed tree, including its mount when the backend requires it.
pub fn rename_tree(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    crate::fs::move_tree(from.as_ref(), to.as_ref())
}

/// Disk space of a folder for `layr du`: the allocated bytes of its files, and the bytes that
/// no clone, snapshot or state shares, which deleting the folder frees. A file with several
/// links counts once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Space {
    pub total: u64,
    pub unique: u64,
}

/// Use the parallelism available to this process, including system-imposed limits.
pub fn workers() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// Run a dynamic queue of background jobs, each of which can add more jobs.
#[cfg(any(target_os = "macos", all(target_os = "linux", not(feature = "overlayfs"))))]
pub fn work_queue<T: Send>(seed: Vec<T>, work: impl Fn(T, &dyn Fn(T)) + Sync) -> Result<(), crate::pools::PoolError> {
    if seed.is_empty() {
        return Ok(());
    }
    fn spawn<'scope, T: Send + 'scope>(scope: &rayon::Scope<'scope>, job: T, work: &'scope (impl Fn(T, &dyn Fn(T)) + Sync)) {
        scope.spawn(move |scope| work(job, &|child| spawn(scope, child, work)));
    }
    crate::pools::run(crate::pools::Priority::Background, crate::pools::Width::Unbounded, || {
        rayon::scope(|scope| {
            for job in seed {
                spawn(scope, job, &work);
            }
        });
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExtentKey {
    /// Data at a device address (btrfs disk_bytenr, or the FIEMAP physical address).
    #[cfg(target_os = "linux")]
    Disk(u64),
    /// Compressed (encoded) FIEMAP data at a device address: its length is the file's, not its bytes on disk, so it
    /// names the extent without giving its address range.
    #[cfg(target_os = "linux")]
    Encoded(u64),
    /// Inline btrfs data, which lives in metadata: snapshots that share the file share the item.
    #[cfg(all(target_os = "linux", not(feature = "overlayfs")))]
    Inline { ino: u64, offset: u64, generation: u64, payload: u64 },
    /// Data without a physical address, identified by its inode and logical offset.
    #[cfg(target_os = "linux")]
    Unaddressed { dev: u64, ino: u64, offset: u64 },
    /// An APFS clone id: files cloned from one another share it.
    #[cfg(target_os = "macos")]
    ApfsClone(u64),
    /// Shared APFS bytes without a clone id, keyed by their file id.
    #[cfg(target_os = "macos")]
    ApfsFile(u64),
}

/// What one file holds for `layr du`: its allocated bytes, the bytes that no other file shares,
/// and data that clones of it share, by a key that names that data with its size (the APFS
/// clone id, or the physical address of a Linux extent).
pub struct Held<'a> {
    pub alloc: u64,
    /// Bytes that the file system reports as not shared (`layr du` of lines).
    pub own: u64,
    /// The part of `own` that has no key (`layr du --store` counts it for its part alone).
    pub exclusive: u64,
    pub shared: &'a [(ExtentKey, u64)],
}

impl Space {
    /// Add one file: its own bytes are unique to the folder.
    pub fn add(&mut self, h: &Held) {
        self.total += h.alloc;
        self.unique += h.own;
    }
}

/// Visit the files of a folder on APFS: allocated size, private size and clone id of each.
#[cfg(target_os = "macos")]
pub fn apfs_visit(root: &Path, f: &mut dyn FnMut(&Held)) -> Result<()> {
    use std::os::fd::AsFd;
    fn walk(dir: &File, f: &mut dyn FnMut(&Held), seen: &mut std::collections::HashSet<u64>, buf: &mut Vec<u8>) -> Result<()> {
        for e in crate::sys::apfs_space_read(dir.as_fd(), buf)? {
            if e.dir {
                let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW;
                match rustix::fs::openat(dir, e.name.as_os_str(), flags, rustix::fs::Mode::empty()) {
                    Ok(fd) => walk(&File::from(fd), f, seen, buf)?,
                    Err(rustix::io::Errno::ACCESS) => {}
                    Err(err) => return Err(err.into()),
                }
            } else if e.links <= 1 || seen.insert(e.ino) {
                let rest = e.alloc.saturating_sub(e.private);
                let key = if e.clone != 0 { ExtentKey::ApfsClone(e.clone) } else { ExtentKey::ApfsFile(e.ino) };
                let shared = [(key, rest)];
                let own = e.private.min(e.alloc);
                f(&Held { alloc: e.alloc, own, exclusive: own, shared: &shared[..usize::from(rest > 0)] });
            }
        }
        Ok(())
    }
    let dir = File::open(root).with_context(|| format!("open {}", root.display()))?;
    walk(&dir, f, &mut Default::default(), &mut Vec::new())
}

/// `Space` of a folder on APFS.
#[cfg(target_os = "macos")]
pub fn apfs_space(root: &Path) -> Result<Space> {
    let mut space = Space::default();
    apfs_visit(root, &mut |h| space.add(h))?;
    Ok(space)
}

/// Account for unaddressable extents separately from addressable extents.
#[cfg(target_os = "linux")]
fn fiemap_held(extents: &[crate::sys::fiemap::MappedExtent], dev: u64, ino: u64, f: &mut dyn FnMut(&Held)) {
    let alloc = extents.iter().map(|x| x.len).sum();
    let own = extents.iter().filter(|x| !x.shared).map(|x| x.len).sum();
    // An inode key preserves hard-link sharing when FIEMAP has no physical address.
    let shared: Vec<_> = extents
        .iter()
        .map(|x| match x.addr {
            Some(addr) if x.encoded => (ExtentKey::Encoded(addr), x.len),
            Some(addr) => (ExtentKey::Disk(addr), x.len),
            None => (ExtentKey::Unaddressed { dev, ino, offset: x.logical }, x.len),
        })
        .collect();
    f(&Held { alloc, own, exclusive: 0, shared: &shared });
}

/// What a walk does with a folder or file that it may not read.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// Leave it out: a best-effort size (`layr du` of a line, the size of a copy).
    Skip,
    /// Fail: a total that decides something (the cache limit, `layr du --store`).
    Fail,
}

#[cfg(target_os = "linux")]
impl Denied {
    /// Whether `error` ends the walk.
    fn fails(self, error: &std::io::Error) -> bool {
        self == Self::Fail || error.kind() != std::io::ErrorKind::PermissionDenied
    }
}

/// Visit the files of a folder on Linux: the extents of each, shared ones by physical address.
#[cfg(target_os = "linux")]
pub fn fiemap_visit(root: &Path, denied: Denied, f: &mut dyn FnMut(&Held)) -> Result<()> {
    fn walk(
        dir: &Path,
        denied: Denied,
        f: &mut dyn FnMut(&Held),
        seen: &mut std::collections::HashSet<(u64, u64)>,
    ) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(v) => v,
            Err(e) if !denied.fails(&e) => return Ok(()),
            Err(e) => return Err(e).with_context(|| dir.display().to_string()),
        };
        for e in entries {
            let e = e?;
            let m = e.metadata()?;
            if m.is_dir() {
                walk(&e.path(), denied, f, seen)?;
            } else if m.is_file() && (m.nlink() <= 1 || seen.insert((m.dev(), m.ino()))) {
                match File::open(e.path()).and_then(|file| crate::sys::fiemap::extents(&file)) {
                    Ok(extents) => fiemap_held(&extents, m.dev(), m.ino(), f),
                    Err(err) if !denied.fails(&err) => {}
                    Err(err) => return Err(err).with_context(|| e.path().display().to_string()),
                }
            }
        }
        Ok(())
    }
    walk(root, denied, f, &mut Default::default())
}

/// Visit just the files directly in a directory, sharing hard-link tracking with other units.
#[cfg(all(target_os = "linux", not(feature = "overlayfs")))]
pub fn fiemap_visit_shallow(
    root: &Path,
    seen: &std::sync::Mutex<std::collections::HashSet<(u64, u64)>>,
    denied: Denied,
    dirs: &mut dyn FnMut(std::path::PathBuf),
    f: &mut dyn FnMut(&Held, &File, u64),
) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(v) => v,
        Err(e) if !denied.fails(&e) => return Ok(()),
        Err(e) => return Err(e).with_context(|| root.display().to_string()),
    };
    for entry in entries {
        let entry = entry?;
        let m = entry.metadata()?;
        if m.is_dir() {
            dirs(entry.path());
        } else if m.is_file() && (m.nlink() <= 1 || seen.lock().unwrap().insert((m.dev(), m.ino()))) {
            match File::open(entry.path()).and_then(|file| crate::sys::fiemap::extents(&file).map(|extents| (file, extents))) {
                Ok((file, extents)) => fiemap_held(&extents, m.dev(), m.ino(), &mut |held| f(held, &file, m.dev())),
                Err(err) if !denied.fails(&err) => {}
                Err(err) => return Err(err).with_context(|| entry.path().display().to_string()),
            }
        }
    }
    Ok(())
}

/// `Space` of a folder on Linux.
#[cfg(target_os = "linux")]
pub fn fiemap_space(root: &Path) -> Result<Space> {
    let mut space = Space::default();
    fiemap_visit(root, Denied::Skip, &mut |h| space.add(h))?;
    Ok(space)
}

#[cfg(test)]
mod range_tests {
    use super::copy_index_entry;
    fn merged_ranges(ranges: &[(u64, u64)], size: u64) -> Vec<(u64, u64)> {
        crate::compare::ChangedRanges::from_native(ranges).unwrap().bounded(size)
    }
    use std::fs;

    #[test]
    fn unsettled_retries_warn_once_but_mark_every_capture() {
        let warnings = super::copy_retry_warnings();
        for attempt in 0..3 {
            assert_eq!(super::record_unsettled(), attempt == 0);
            assert!(super::take_unsettled());
            assert!(!super::take_unsettled());
        }
        drop(warnings);
        let _next_save = super::copy_retry_warnings();
        assert!(super::record_unsettled(), "the next save reports its own unsettled copy");
        assert!(super::take_unsettled());
    }

    #[test]
    fn copying_metadata_keeps_empty_and_nonempty_attributes() {
        let root = std::env::temp_dir().join(format!("layr-metadata-attributes-{}", crate::ids::new_id()));
        fs::create_dir_all(&root).unwrap();
        for directory in [false, true] {
            let source = root.join(format!("source-{directory}"));
            let destination = root.join(format!("destination-{directory}"));
            for path in [&source, &destination] {
                if directory {
                    fs::create_dir(path).unwrap();
                } else {
                    fs::write(path, b"data").unwrap();
                }
            }
            let source = fs::File::open(source).unwrap();
            let destination = fs::File::open(destination).unwrap();
            for (name, value) in [("user.layr-empty", b"".as_slice()), ("user.layr-value", b"value".as_slice())] {
                rustix::fs::fsetxattr(&source, name, value, rustix::fs::XattrFlags::empty()).unwrap();
            }
            super::copy_metadata(&source, &destination).unwrap();
            for (name, expected) in [("user.layr-empty", b"".as_slice()), ("user.layr-value", b"value".as_slice())] {
                let mut value = [0; 32];
                let len = rustix::fs::fgetxattr(&destination, name, &mut value[..]).unwrap();
                assert_eq!(&value[..len], expected);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copying_an_open_file_keeps_user_attributes() {
        let root = std::env::temp_dir().join(format!("layr-open-attributes-{}", crate::ids::new_id()));
        let dst = root.join("dst");
        fs::create_dir_all(&dst).unwrap();
        let path = root.join("source");
        fs::write(&path, b"data").unwrap();
        let file = fs::File::open(&path).unwrap();
        let name = std::ffi::CString::new("user.layr-test").unwrap();
        rustix::fs::fsetxattr(&file, name.as_c_str(), b"value", rustix::fs::XattrFlags::empty()).unwrap();
        super::copy_open_file(&file, &dst, "file").unwrap();
        let copied = fs::File::open(dst.join("file")).unwrap();
        let mut value = [0; 32];
        let len = rustix::fs::fgetxattr(&copied, name.as_c_str(), &mut value[..]).unwrap();
        assert_eq!(&value[..len], b"value");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staging_attributes_removes_old_values() {
        let root = std::env::temp_dir().join(format!("layr-sync-attributes-{}", crate::ids::new_id()));
        fs::create_dir_all(root.join("source")).unwrap();
        fs::create_dir_all(root.join("stage")).unwrap();
        let source = fs::File::open(root.join("source")).unwrap();
        let stage = fs::File::open(root.join("stage")).unwrap();
        let old = std::ffi::CString::new("user.old").unwrap();
        let new = std::ffi::CString::new("user.new").unwrap();
        let (both, first) = (c"user.both".to_owned(), c"user.a-first".to_owned());
        // The source names are out of order: the sync searches them sorted.
        let sources = [(&new, b"new".as_slice()), (&both, b"source"), (&first, b"first")];
        let stages = [(&old, b"old".as_slice()), (&both, b"stage")];
        for (file, name, value) in sources.map(|(n, v)| (&source, n, v)).into_iter().chain(stages.map(|(n, v)| (&stage, n, v))) {
            rustix::fs::fsetxattr(file, name.as_c_str(), value, rustix::fs::XattrFlags::empty()).unwrap();
        }
        super::XATTR_LISTS.with(|lists| lists.borrow_mut().clear());
        super::sync_user_xattrs(&source, &stage).unwrap();
        // The source is listed once: its names serve both the removals and the copy.
        use std::os::fd::AsRawFd;
        assert_eq!(super::XATTR_LISTS.with(|lists| lists.take()), [source.as_raw_fd(), stage.as_raw_fd()]);
        let mut value = [0; 32];
        assert_eq!(rustix::fs::fgetxattr(&stage, old.as_c_str(), &mut value[..]).unwrap_err(), rustix::io::Errno::NODATA);
        for (name, expected) in sources {
            let len = rustix::fs::fgetxattr(&stage, name.as_c_str(), &mut value[..]).unwrap();
            assert_eq!(&value[..len], expected);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copying_attributes_skips_one_removed_after_listing() {
        let root = std::env::temp_dir().join(format!("layr-copy-removed-attribute-{}", crate::ids::new_id()));
        fs::create_dir_all(root.join("source")).unwrap();
        fs::create_dir_all(root.join("stage")).unwrap();
        let source = fs::File::open(root.join("source")).unwrap();
        let stage = fs::File::open(root.join("stage")).unwrap();
        rustix::fs::fsetxattr(&source, c"user.kept", b"kept", rustix::fs::XattrFlags::empty()).unwrap();
        // `user.gone` was listed, then removed by another writer before the copy.
        let names = [b"user.gone".to_vec(), b"user.kept".to_vec()];
        super::copy_named_xattrs(&source, &stage, &names).unwrap();
        let mut value = [0; 8];
        assert_eq!(rustix::fs::fgetxattr(&stage, c"user.gone", &mut value[..]).unwrap_err(), rustix::io::Errno::NODATA);
        let len = rustix::fs::fgetxattr(&stage, c"user.kept", &mut value[..]).unwrap();
        assert_eq!(&value[..len], b"kept");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stage_files_take_user_attributes_and_acls_only() -> anyhow::Result<()> {
        for name in ["user.x", "system.posix_acl_access", "system.posix_acl_default"] {
            assert!(super::user_xattr(name.as_bytes()), "{name}");
        }
        for name in ["", "user", "trusted.layr", "security.selinux", "security.capability", "system.other"] {
            assert!(!super::user_xattr(name.as_bytes()), "{name}");
        }
        // A POSIX ACL in the kernel's xattr form: version 2, then (tag, permissions, id) entries
        // sorted by tag: owner rw, the owner's user id r, group r, mask r, other r.
        let uid = rustix::process::geteuid().as_raw();
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in
            [(0x01u16, 6u16, u32::MAX), (0x02, 4, uid), (0x04, 4, u32::MAX), (0x10, 4, u32::MAX), (0x20, 4, u32::MAX)]
        {
            acl.extend(tag.to_le_bytes().into_iter().chain(perm.to_le_bytes()).chain(id.to_le_bytes()));
        }
        let root = std::env::temp_dir().join(format!("layr-sync-acl-{}", crate::ids::new_id()));
        fs::create_dir_all(root.join("source"))?;
        fs::create_dir_all(root.join("stage"))?;
        let (source, stage) = (fs::File::open(root.join("source"))?, fs::File::open(root.join("stage"))?);
        let names = [c"system.posix_acl_access", c"system.posix_acl_default"];
        let set = names.iter().try_for_each(|name| rustix::fs::fsetxattr(&source, *name, &acl, rustix::fs::XattrFlags::empty()));
        let synced = match set {
            Err(rustix::io::Errno::NOTSUP) => None,
            set => Some(set.map_err(anyhow::Error::from).and_then(|()| super::sync_user_xattrs(&source, &stage))),
        };
        let mut value = [0; 64];
        let copied: Vec<_> = names
            .iter()
            .map(|name| rustix::fs::fgetxattr(&stage, *name, &mut value[..]).map(|len| value[..len].to_vec()))
            .collect();
        fs::remove_dir_all(root)?;
        let Some(synced) = synced else {
            eprintln!("no POSIX ACLs here");
            return Ok(());
        };
        synced?;
        for copied in copied {
            assert_eq!(copied?, acl);
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", all(target_os = "linux", not(feature = "overlayfs"))))]
    #[test]
    fn work_queue_finishes_dynamic_jobs_and_propagates_panics() {
        let visited = std::sync::Mutex::new(Vec::new());
        super::work_queue(vec![1, 2], |job, add| {
            visited.lock().unwrap().push(job);
            if job < 16 {
                add(job * 2 + 1);
                add(job * 2 + 2);
            }
        })
        .unwrap();
        let mut jobs = visited.into_inner().unwrap();
        jobs.sort_unstable();
        assert_eq!(jobs, (1..=32).collect::<Vec<_>>());
        assert!(std::panic::catch_unwind(|| super::work_queue(vec![()], |(), _| panic!("job failed"))).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unaddressable_extents_are_not_deduplicated_by_address_zero() {
        let mut keys = Vec::new();
        use crate::sys::fiemap::MappedExtent;
        for ino in [1, 1, 2] {
            let extents = [MappedExtent { logical: 0, addr: None, len: 4096, shared: false, encoded: false }];
            super::fiemap_held(&extents, 7, ino, &mut |held| {
                assert_eq!(held.own, 4096);
                keys.extend_from_slice(held.shared);
            });
        }
        assert_eq!(keys[0], keys[1]);
        assert_ne!(keys[0], keys[2]);
    }

    #[test]
    fn ranges_merge_and_clip() {
        let r = [(100, 50), (0, 10), (10, 5), (120, 100), (500, 1), (300, u64::MAX)];
        assert_eq!(merged_ranges(&r, 400), vec![(0, 15), (100, 120), (300, 100)]);
        assert_eq!(merged_ranges(&[], 400), vec![]);
    }

    #[test]
    fn index_copy_keeps_old_file_and_other_links() {
        let root = std::env::temp_dir().join(format!("layr-index-copy-{}", crate::ids::new_id()));
        let (src, dst) = (root.join("src"), root.join("index"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("f"), b"new").unwrap();
        fs::write(dst.join("f"), b"old").unwrap();
        fs::hard_link(dst.join("f"), dst.join("g")).unwrap();
        // A failed write leaves the old version and no temporary file.
        let t = crate::tree::Tree::open(&dst).unwrap();
        assert!(t.replace_file_atomic("f", |_| anyhow::bail!("copy failed")).is_err());
        assert_eq!(fs::read(dst.join("f")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
        // A copy publishes a new file: the other link keeps the old content.
        copy_index_entry(&src, "f", &dst, "f", None).unwrap();
        assert_eq!(fs::read(dst.join("f")).unwrap(), b"new");
        assert_eq!(fs::read(dst.join("g")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod write_tests {
    use super::{atomic_write, cache_write, copy_entry};
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn replacements_remove_paths_first_and_keep_their_timestamp_policy() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("layr-replace-{}", crate::ids::new_id()));
        let src = root.join("src");
        fs::create_dir_all(src.join("dir"))?;
        let path = src.join("dir/file");
        fs::write(&path, b"new")?;
        let file = fs::File::open(&path)?;
        let old = 978_307_200;
        super::set_mtime(&file, old, 0)?;

        let snapshot = root.join("snapshot");
        let work = root.join("work");
        for dst in [&snapshot, &work] {
            fs::create_dir(dst)?;
            fs::write(dst.join("dir"), b"old")?;
        }
        super::replace_entries(&src, &snapshot, &["dir"], &["dir/file"], None)?;
        super::replace_work_entries(&src, &work, &["dir"], &["dir/file"], None)?;
        for dst in [&snapshot, &work] {
            assert_eq!(fs::read(dst.join("dir/file"))?, b"new");
        }
        assert_eq!(fs::metadata(snapshot.join("dir/file"))?.mtime(), old);
        assert!(fs::metadata(work.join("dir/file"))?.mtime() > old);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn importing_an_open_file_preserves_user_xattrs() {
        let dir = std::env::temp_dir().join(format!("layr-import-xattr-{}", crate::ids::new_id()));
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("source"), b"content").unwrap();
        let src = fs::File::open(dir.join("source")).unwrap();
        rustix::fs::fsetxattr(&src, "user.layr-test", b"value", rustix::fs::XattrFlags::empty()).unwrap();
        super::copy_open_file(&src, &dir.join("out"), "copy").unwrap();
        let dst = fs::File::open(dir.join("out/copy")).unwrap();
        let mut value = [0; 5];
        assert_eq!(rustix::fs::fgetxattr(&dst, "user.layr-test", &mut value[..]).unwrap(), 5);
        assert_eq!(&value, b"value");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A copy over a file with a second link (cargo hard-links an uplifted library to its deps
    /// file) must leave the other link as it was: the copied file is a new inode.
    #[test]
    fn a_copy_over_a_hard_link_leaves_the_other_link() {
        let dir = std::env::temp_dir().join(format!("layr-copy-link-{}", crate::ids::new_id()));
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("lib"), b"new content").unwrap();
        fs::write(dst.join("lib"), b"old content").unwrap();
        fs::hard_link(dst.join("lib"), dst.join("deps")).unwrap();
        let before = fs::metadata(dst.join("deps")).unwrap();
        copy_entry(src.as_path(), "lib", &dst, "lib", None).unwrap();
        assert_eq!(fs::read(dst.join("lib")).unwrap(), b"new content");
        assert_eq!(fs::read(dst.join("deps")).unwrap(), b"old content");
        let after = fs::metadata(dst.join("deps")).unwrap();
        assert_eq!((after.mtime(), after.mtime_nsec()), (before.mtime(), before.mtime_nsec()));
        assert_eq!(fs::metadata(dst.join("lib")).unwrap().nlink(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A rename onto a non-empty folder fails after the temporary file exists. The failed write
    /// must leave no `.<name>.tmp-*` file behind, for the durable and the cache write alike.
    #[test]
    fn a_failed_rename_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("layr-atomic-write-{}", crate::ids::new_id()));
        fs::create_dir_all(dir.join("target/inner")).unwrap();
        let target = dir.join("target");
        assert!(atomic_write(&target, b"data", 0o600).is_err());
        assert!(cache_write(&target, b"data", 0o600).is_err());
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("target")]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_written_file_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("layr-atomic-ok-{}", crate::ids::new_id()));
        fs::create_dir_all(&dir).unwrap();
        atomic_write(&dir.join("file"), b"data", 0o600).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
