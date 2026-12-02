//! Write a tree from a folder: a parallel walk that reads full metadata, stores each file as a
//! blob and each folder as a tree (docs/objects.md, "Writing a tree").

use crate::fsx;
use crate::id::Id;
use crate::store::{Store, Temperature};
use crate::times::{Record, Times};
use crate::tree::{Entry, Node, Tree, MODE_BITS};
use anyhow::{bail, Context, Result};
use layr_fs_core::{evidence::FType, EntryAttributes, EntryMetadata, LinkIdentity, RelDir, RelPath, TreeRead};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// A folder or a layered snapshot. Paths resolve to immutable files; names are the merged
/// immediate children of a folder. This lets saves read changed entries without a full checkout.
pub trait Source: Sync {
    fn path(&self, relative: &[u8]) -> Result<PathBuf>;
    fn names(&self, relative: &[u8]) -> Result<Vec<Vec<u8>>>;
    /// Classify resolved metadata without adding filesystem knowledge to the object writer.
    fn entry_kind(&self, _path: &Path, _meta: &fs::Metadata) -> Result<fsx::EntryKind> {
        Ok(fsx::EntryKind::Ordinary)
    }
    /// Portable observations let the existing writer consume sources without native paths.
    fn metadata(&self, relative: &[u8]) -> Result<EntryMetadata> {
        let path = self.path(relative)?;
        let meta = fs::symlink_metadata(&path)?;
        let kind = if meta.is_dir() {
            FType::Dir
        } else if meta.is_file() {
            FType::File
        } else if meta.file_type().is_symlink() {
            FType::Symlink
        } else {
            FType::Special
        };
        let time = crate::times::ns_of(&meta);
        Ok(EntryMetadata {
            kind,
            size: meta.len(),
            link: meta.is_file().then_some(LinkIdentity { device: meta.dev(), inode: meta.ino(), count: meta.nlink() }),
            attributes: EntryAttributes {
                acl: None,
                mode: meta.mode() & MODE_BITS,
                uid: meta.uid(),
                gid: meta.gid(),
                modified_ns: time,
                stored_time: self.entry_kind(&path, &meta)?.time(&meta),
                xattrs: if relative.is_empty() { Vec::new() } else { fsx::xattrs(&path)? },
            },
        })
    }
    fn read_link(&self, relative: &[u8]) -> Result<Vec<u8>> {
        Ok(fs::read_link(self.path(relative)?)?.as_os_str().as_bytes().to_vec())
    }
    fn store_file(
        &self,
        store: &Store,
        relative: &[u8],
        temperature: Temperature,
        bases: &[Id],
        judge: bool,
    ) -> Result<(Id, u64)> {
        store.put_file_with(&self.path(relative)?, temperature, bases, judge)
    }
}

/// Bridge a filesystem reader into the production full and incremental object writer.
pub struct ReaderSource<'a>(pub &'a dyn TreeRead);
impl Source for ReaderSource<'_> {
    fn path(&self, _: &[u8]) -> Result<PathBuf> {
        bail!("reader has no native path")
    }
    fn names(&self, relative: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut names = Vec::new();
        self.0.entries(&RelDir::from_bytes(relative)?, &mut |name| {
            names.push(name.as_bytes().to_vec());
            Ok(())
        })?;
        Ok(names)
    }
    fn metadata(&self, relative: &[u8]) -> Result<EntryMetadata> {
        let mut metadata = self.0.metadata(&RelDir::from_bytes(relative)?)?.context("reader entry disappeared")?;
        if metadata.attributes.acl.is_some() {
            bail!("object format cannot preserve native ACLs");
        }
        for (name, _) in &metadata.attributes.xattrs {
            if matches!(name.as_slice(), b"system.posix_acl_access" | b"system.posix_acl_default" | b"security.capability") {
                bail!("object format cannot preserve ACL or capability attributes");
            }
        }
        metadata.attributes.xattrs.retain(|(name, _)| fsx::keep_xattr(name));
        Ok(metadata)
    }
    fn read_link(&self, relative: &[u8]) -> Result<Vec<u8>> {
        Ok(self.0.read_link(&RelPath::new(relative)?)?)
    }
    fn store_file(
        &self,
        store: &Store,
        relative: &[u8],
        temperature: Temperature,
        bases: &[Id],
        judge: bool,
    ) -> Result<(Id, u64)> {
        let path = RelPath::new(relative)?;
        if temperature == Temperature::Hot {
            // A file on disk with the content (a native snapshot's file, a hot blob): the blob is a clone of it.
            if let Some(clone) = self.0.file_clone(&path)? {
                return store.put_hot_file(&clone.file, &|file| Ok((clone.check)(file)?));
            }
            return store.put_hot_reader(&mut self.0.open_file(&path)?);
        }
        store.put_reader_with(&mut self.0.open_file(&path)?, temperature, bases, judge)
    }
}

struct Folder<'a>(&'a Path);
impl Source for Folder<'_> {
    fn path(&self, relative: &[u8]) -> Result<PathBuf> {
        Ok(self.0.join(fsx::os(relative)))
    }
    fn names(&self, relative: &[u8]) -> Result<Vec<Vec<u8>>> {
        fs::read_dir(self.path(relative)?)?.map(|e| Ok(e?.file_name().as_bytes().to_vec())).collect()
    }
}

#[derive(Clone, Debug)]
pub struct WriteOptions {
    pub temperature: Temperature,
    /// The tree of the previous version: a cold write stores a changed file as a delta against
    /// the blob at the same path in this tree.
    pub previous: Option<Id>,
    /// Names at the top of the folder to leave out (`.git` of a working folder).
    pub exclude: Vec<Vec<u8>>,
    /// A cold file without a blob at its path in `previous` tries delta bases by similarity: the
    /// blobs of `previous` with the same name, then with the same extension and a near size (at
    /// most `SIMILAR_WINDOW`), against a whole frame.
    pub similar: bool,
}

/// The most delta bases that one file tries.
pub const SIMILAR_WINDOW: usize = 3;

/// The blobs of the previous tree by file name and by extension, for delta bases of renamed and
/// new files.
#[derive(Default)]
struct Similar {
    by_name: HashMap<Vec<u8>, Vec<(u64, Id)>>,
    /// Sorted by size.
    by_ext: HashMap<Vec<u8>, Vec<(u64, Id)>>,
}

fn extension(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|b| *b == b'.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => b"",
    }
}

impl Similar {
    fn of(store: &Store, tree: &Id) -> Result<Similar> {
        let mut s = Similar::default();
        let mut stack = vec![*tree];
        let mut seen = HashSet::new();
        while let Some(t) = stack.pop() {
            if !seen.insert(t) {
                continue;
            }
            for e in store.get_tree(&t)?.entries {
                match e.node {
                    Node::Dir { tree } => stack.push(tree),
                    Node::File { size, blob } => {
                        s.by_ext.entry(extension(&e.name).to_vec()).or_default().push((size, blob));
                        s.by_name.entry(e.name).or_default().push((size, blob));
                    }
                    Node::Symlink { .. } => {}
                }
            }
        }
        for v in s.by_ext.values_mut().chain(s.by_name.values_mut()) {
            v.sort();
            v.dedup();
        }
        Ok(s)
    }

    fn candidates(&self, name: &[u8], size: u64) -> Vec<Id> {
        let mut out: Vec<Id> = Vec::new();
        let near = |v: &Vec<(u64, Id)>, out: &mut Vec<Id>, limit: usize| {
            let mut by_distance: Vec<&(u64, Id)> =
                v.iter().filter(|(n, _)| *n <= size.saturating_mul(2) && n.saturating_mul(2) >= size).collect();
            by_distance.sort_by_key(|(n, _)| n.abs_diff(size));
            for (_, id) in by_distance {
                if out.len() >= limit {
                    break;
                }
                if !out.contains(id) {
                    out.push(*id);
                }
            }
        };
        if let Some(v) = self.by_name.get(name) {
            near(v, &mut out, 2);
        }
        if let Some(v) = self.by_ext.get(extension(name)) {
            near(v, &mut out, SIMILAR_WINDOW);
        }
        out
    }
}

/// The writer actually used, including conservative incremental fallbacks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteMode {
    Incremental { changed_paths: usize },
    Full { reason: FullReason },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FullReason {
    Requested,
    NoCheckedDelta,
    IncompleteHardLinks,
    /// The base tree or a folder of it that this write reads cannot be read (#452).
    UnreadableBase,
}

#[derive(Debug)]
pub struct WriteReport {
    pub mode: WriteMode,
    pub tree: Option<Id>,
    /// The times table of the folder (`crate::times`), in tree order.
    pub times: Option<Id>,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub bytes: u64,
    pub hard_link_groups: u64,
}

/// The observed link count and paths of each multiply linked inode, by (device, inode).
#[derive(Default)]
struct Links {
    count: u64,
    paths: Vec<Vec<u8>>,
}
type Inodes = HashMap<(u64, u64), Links>;

struct Walk<'a> {
    source: &'a dyn Source,
    store: &'a Store,
    options: &'a WriteOptions,
    files: AtomicU64,
    dirs: AtomicU64,
    symlinks: AtomicU64,
    bytes: AtomicU64,
    /// (device, inode) of each file with more than one link, and its paths in the tree.
    inodes: Mutex<Inodes>,
    similar: Option<Similar>,
}

/// Write the tree of the folder `root` into `store`.
pub fn write_tree(store: &Store, root: &Path, options: &WriteOptions) -> Result<WriteReport> {
    write_tree_from(store, &Folder(root), options)
}

pub fn write_tree_from(store: &Store, source: &dyn Source, options: &WriteOptions) -> Result<WriteReport> {
    write(store, source, options, None)
}

/// A tree and its times table that an earlier write made.
#[derive(Clone, Copy, Debug)]
pub struct Base {
    pub tree: Id,
    pub times: Id,
}

/// Write the tree of `root` from `base` and the paths that changed since (`changed`: every path
/// whose entry was added, removed, or changed in content, mode, attributes or time). Only the
/// folders on the way to a changed path are read; every other entry and its times come from
/// `base`. A save of a few files costs milliseconds, not a walk of the folder.
///
/// Fully listed hard-link groups remain incremental. Incomplete groups require a full walk.
pub fn write_changed(
    store: &Store,
    root: &Path,
    base: &Base,
    changed: &[Vec<u8>],
    options: &WriteOptions,
) -> Result<WriteReport> {
    write_changed_from(store, &Folder(root), base, changed, options)
}

pub fn write_changed_from(
    store: &Store,
    source: &dyn Source,
    base: &Base,
    changed: &[Vec<u8>],
    options: &WriteOptions,
) -> Result<WriteReport> {
    write_changed_with_dirty_from(store, source, base, changed, &[], options)
}

pub fn write_changed_with_dirty_from(
    store: &Store,
    source: &dyn Source,
    base: &Base,
    changed: &[Vec<u8>],
    dirty_folders: &[Vec<u8>],
    options: &WriteOptions,
) -> Result<WriteReport> {
    match write_changed_over(store, source, base, changed, dirty_folders, options) {
        // Where this write reads its base, the base cannot be read (#452): a full write makes again
        // what the tree needs. A base folder that it does not read is not checked (fsck finds it).
        Err(error) if crate::store::is_unreadable(error.as_ref()) => {
            let mut report = write_tree_from(store, source, options)?;
            report.mode = WriteMode::Full { reason: FullReason::UnreadableBase };
            Ok(report)
        }
        result => result,
    }
}

fn write_changed_over(
    store: &Store,
    source: &dyn Source,
    base: &Base,
    changed: &[Vec<u8>],
    dirty_folders: &[Vec<u8>],
    options: &WriteOptions,
) -> Result<WriteReport> {
    // A changed member can still share an inode with an unchanged path. Rebuild link groups
    // from the source in that case; retaining only the untouched groups would split the link.
    let previous = store.get_tree(&base.tree)?;
    let affects =
        |path: &[u8], changed: &[u8]| path == changed || (path.starts_with(changed) && path.get(changed.len()) == Some(&b'/'));
    let touched = |path: &Vec<u8>| changed.iter().any(|change| affects(path, change));
    if previous.links.iter().any(|group| group.iter().any(touched) && !group.iter().all(touched)) {
        let mut report = write_tree_from(store, source, options)?;
        report.mode = WriteMode::Full { reason: FullReason::IncompleteHardLinks };
        return Ok(report);
    }
    let mut plan = Plan { changed: HashSet::new(), dirty: HashSet::new() };
    for folder in dirty_folders {
        let mut at = folder.as_slice();
        loop {
            plan.dirty.insert(at.to_vec());
            match at.iter().rposition(|b| *b == b'/') {
                Some(i) => at = &at[..i],
                None => break,
            }
        }
    }
    for path in changed {
        plan.changed.insert(path.clone());
        let mut at = path.as_slice();
        while let Some(i) = at.iter().rposition(|b| *b == b'/') {
            at = &at[..i];
            plan.dirty.insert(at.to_vec());
        }
    }
    plan.dirty.insert(Vec::new());
    write(store, source, options, Some((base, &plan)))
}

struct Plan {
    changed: HashSet<Vec<u8>>,
    /// The folders on the way to a changed path (the root included).
    dirty: HashSet<Vec<u8>>,
}

fn write(store: &Store, source: &dyn Source, options: &WriteOptions, base: Option<(&Base, &Plan)>) -> Result<WriteReport> {
    let walk = Walk {
        source,
        store,
        options,
        files: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        symlinks: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        inodes: Mutex::new(HashMap::new()),
        similar: match options.previous {
            Some(tree) if options.similar && options.temperature == Temperature::Cold => Some(Similar::of(store, &tree)?),
            _ => None,
        },
    };
    let meta = source.metadata(b"")?;
    if meta.kind != FType::Dir {
        bail!("source root is not a folder");
    }
    let mut kept_groups = Vec::new();
    let (mut tree, below) = match base {
        None => walk.folder(b"", options.previous)?,
        Some((base, plan)) => {
            let base_tree = store.get_tree(&base.tree)?;
            let base_times = store.get_times(&base.times)?;
            let touched =
                |p: &Vec<u8>| plan.changed.iter().any(|c| p == c || (p.starts_with(c) && p.get(c.len()) == Some(&b'/')));
            kept_groups = base_tree.links.iter().filter(|g| !g.iter().any(touched)).cloned().collect();
            walk.folder_changed(b"", &base_tree, &base_times, plan)?
        }
    };
    let inodes = walk.inodes.into_inner().expect("no panic holds the lock");
    // An unseen alias can connect a changed file to an unchanged entry. Only complete
    // observed groups can replace the base groups without reading every file again.
    if base.is_some() && inodes.values().any(|group| group.paths.len() as u64 != group.count) {
        let mut report = write_tree_from(store, source, options)?;
        report.mode = WriteMode::Full { reason: FullReason::IncompleteHardLinks };
        return Ok(report);
    }
    let mut groups: Vec<Vec<Vec<u8>>> =
        inodes.into_values().filter(|group| group.paths.len() > 1).map(|group| group.paths).collect();
    groups.extend(kept_groups);
    let report_groups = groups.len() as u64;
    tree.links = groups;
    tree.normalize();
    let id = store.put_tree(&tree)?;
    let times = store.put_times(&Times { own: meta.attributes.stored_time.unwrap_or(0), records: below })?;
    Ok(WriteReport {
        mode: match base {
            Some((_, plan)) => WriteMode::Incremental { changed_paths: plan.changed.len() },
            None => WriteMode::Full { reason: FullReason::Requested },
        },
        tree: Some(id),
        times: Some(times),
        files: walk.files.into_inner(),
        dirs: walk.dirs.into_inner(),
        symlinks: walk.symlinks.into_inner(),
        bytes: walk.bytes.into_inner(),
        hard_link_groups: report_groups,
    })
}

/// Folder names in byte order, without excluded top-level entries.
fn list_names(source: &dyn Source, rel: &[u8], options: &WriteOptions) -> Result<Vec<Vec<u8>>> {
    let mut names = source.names(rel)?;
    if rel.is_empty() {
        names.retain(|name| !options.exclude.contains(name));
    }
    names.sort();
    Ok(names)
}

/// Full writes need metadata for every entry. Incremental writes resolve only changed entries.
fn list(source: &dyn Source, rel: &[u8], options: &WriteOptions) -> Result<Vec<(Vec<u8>, EntryMetadata)>> {
    list_names(source, rel, options)?
        .into_iter()
        .map(|name| {
            let meta = source.metadata(&join(rel, &name))?;
            Ok((name, meta))
        })
        .collect()
}

fn join(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        [prefix, b"/", name].concat()
    }
}

impl Walk<'_> {
    /// A folder read again from `base`: entries that did not change keep their base entry and
    /// times record; folders on the way to a change are read the same way; the rest is new.
    fn folder_changed(&self, rel: &[u8], base: &Tree, times: &Times, plan: &Plan) -> Result<(Tree, Vec<Record>)> {
        if base.entries.len() != times.records.len() {
            bail!("the base times do not match the base tree");
        }
        let mut base_at: HashMap<&[u8], (&Entry, &Record)> = HashMap::new();
        for (e, r) in base.entries.iter().zip(&times.records) {
            if matches!(r, Record::Folder(_)) != matches!(e.node, Node::Dir { .. }) {
                bail!("the base times do not match the base tree");
            }
            base_at.insert(&e.name, (e, r));
        }
        let before: HashMap<Vec<u8>, Node> = base.entries.iter().map(|e| (e.name.clone(), e.node.clone())).collect();
        let names = list_names(self.source, rel, self.options)?;
        let done = names
            .into_par_iter()
            .map(|name| -> Result<(Entry, Record)> {
                let child = join(rel, &name);
                if !plan.changed.contains(&child) && !plan.dirty.contains(&child) {
                    if let Some(&(entry, record)) = base_at.get(name.as_slice()) {
                        return Ok((entry.clone(), *record));
                    }
                }
                let meta = self.source.metadata(&child)?;
                match base_at.get(name.as_slice()) {
                    Some(&(e, r))
                        if (!plan.changed.contains(&child) || plan.dirty.contains(&child))
                            && meta.kind == FType::Dir
                            && matches!(e.node, Node::Dir { .. }) =>
                    {
                        let (Node::Dir { tree }, Record::Folder(sub_times)) = (&e.node, r) else { unreachable!() };
                        let (mut sub, below) =
                            self.folder_changed(&child, &self.store.get_tree(tree)?, &self.store.get_times(sub_times)?, plan)?;
                        sub.normalize();
                        let xattrs = meta.attributes.xattrs.clone();
                        let record = Record::Folder(
                            self.store.put_times(&Times { own: meta.attributes.stored_time.unwrap_or(0), records: below })?,
                        );
                        self.dirs.fetch_add(1, Ordering::Relaxed);
                        let entry = Entry {
                            name,
                            mode: meta.attributes.mode & MODE_BITS,
                            node: Node::Dir { tree: self.store.put_tree(&sub)? },
                            xattrs,
                        };
                        Ok((entry, record))
                    }
                    _ => self.entry(rel, name, meta, &before),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let (entries, records) = done.into_iter().unzip();
        Ok((Tree { entries, links: Vec::new() }, records))
    }

    /// The tree of one folder, without hard link groups (the root gets them), and the times
    /// records of its entries, in the tree's order.
    fn folder(&self, rel: &[u8], previous: Option<Id>) -> Result<(Tree, Vec<Record>)> {
        let names = list(self.source, rel, self.options)?;
        let before: HashMap<Vec<u8>, Node> = match previous {
            Some(id) => self.store.get_tree(&id)?.entries.into_iter().map(|e| (e.name, e.node)).collect(),
            None => HashMap::new(),
        };
        let done = names
            .into_par_iter()
            .map(|(name, meta)| self.entry(rel, name, meta, &before))
            .collect::<Result<Vec<(Entry, Record)>>>()?;
        let (entries, records) = done.into_iter().unzip();
        Ok((Tree { entries, links: Vec::new() }, records))
    }

    fn entry(&self, rel: &[u8], name: Vec<u8>, meta: EntryMetadata, before: &HashMap<Vec<u8>, Node>) -> Result<(Entry, Record)> {
        let xattrs = meta.attributes.xattrs.clone();
        let mode = meta.attributes.mode & MODE_BITS;
        let child = join(rel, &name);
        // The times format requires one table per folder; zero pads a placeholder's absent time.
        let time = meta.attributes.stored_time.unwrap_or(0);
        let mut record = Record::Time(time);
        let node = if meta.kind == FType::Dir {
            let previous = match before.get(&name) {
                Some(Node::Dir { tree }) => Some(*tree),
                _ => None,
            };
            let (mut sub, below) = self.folder(&child, previous)?;
            record = Record::Folder(self.store.put_times(&Times { own: time, records: below })?);
            sub.normalize();
            self.dirs.fetch_add(1, Ordering::Relaxed);
            Node::Dir { tree: self.store.put_tree(&sub)? }
        } else if meta.kind == FType::File {
            let (bases, judge) = match (before.get(&name), &self.similar) {
                (Some(Node::File { blob, .. }), _) => (vec![*blob], false),
                (_, Some(similar)) => (similar.candidates(&name, meta.size), true),
                _ => (Vec::new(), false),
            };
            let (blob, size) = self.source.store_file(self.store, &child, self.options.temperature, &bases, judge)?;
            if let Some(link) = meta.link.filter(|link| link.count > 1) {
                let mut inodes = self.inodes.lock().map_err(|_| anyhow::anyhow!("hard-link observation lock poisoned"))?;
                let group = inodes.entry((link.device, link.inode)).or_default();
                group.count = group.count.max(link.count);
                group.paths.push(child);
            }
            self.files.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(size, Ordering::Relaxed);
            Node::File { size, blob }
        } else if meta.kind == FType::Symlink {
            let target = self.source.read_link(&child)?;
            self.symlinks.fetch_add(1, Ordering::Relaxed);
            return Ok((Entry { name, mode: 0, node: Node::Symlink { target }, xattrs }, record));
        } else {
            bail!("a tree holds files, folders and symbolic links");
        };
        Ok((Entry { name, mode, node, xattrs }, record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{testutil::scratch, Keying};

    #[test]
    fn an_io_error_in_the_base_stops_an_incremental_write() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::geteuid().is_root() {
            return;
        }
        let dir = scratch("io-error-base");
        let store = Store::open(&dir.join("store"), Keying::Plain).unwrap();
        let src = dir.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/f"), b"one").unwrap();
        let opts = WriteOptions { temperature: Temperature::Hot, previous: None, exclude: Vec::new(), similar: false };
        let first = write_tree(&store, &src, &opts).unwrap();
        let base = Base { tree: first.tree.unwrap(), times: first.times.unwrap() };
        let root = store.root().join("objects").join(&base.tree.hex()[..2]).join(&base.tree.hex()[2..]);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
        fs::write(src.join("sub/f"), b"two").unwrap();
        let error = write_changed(&store, &src, &base, &[b"sub/f".to_vec()], &opts).unwrap_err();
        assert!(!crate::store::is_unreadable(error.as_ref()), "{error:#}");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o444)).unwrap();
    }

    #[test]
    fn an_incremental_write_over_an_unreadable_base_folder_writes_in_full() {
        let dir = scratch("unreadable-base");
        let store = Store::open(&dir.join("store"), Keying::Plain).unwrap();
        let src = dir.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/f"), b"one").unwrap();
        let opts = WriteOptions { temperature: Temperature::Hot, previous: None, exclude: Vec::new(), similar: false };
        let first = write_tree(&store, &src, &opts).unwrap();
        let base = Base { tree: first.tree.unwrap(), times: first.times.unwrap() };
        let sub = match store.get_tree(&base.tree).unwrap().entries[0].node {
            Node::Dir { tree } => tree,
            _ => unreachable!("sub is a folder"),
        };
        crate::testutil::make_writable(&dir.join("store"));
        fs::remove_file(store.root().join("objects").join(&sub.hex()[..2]).join(&sub.hex()[2..])).unwrap();
        fs::write(src.join("sub/f"), b"two").unwrap();
        let report = write_changed(&store, &src, &base, &[b"sub/f".to_vec()], &opts).unwrap();
        assert_eq!(report.mode, WriteMode::Full { reason: FullReason::UnreadableBase });
        let tree = store.get_tree(&report.tree.unwrap()).unwrap();
        let Node::Dir { tree: sub } = tree.entries[0].node else { unreachable!("sub is a folder") };
        assert!(store.get_tree(&sub).is_ok(), "the full write wrote the folder");
        // A base root that cannot be read too.
        let base = Base { tree: report.tree.unwrap(), times: report.times.unwrap() };
        fs::remove_file(store.root().join("objects").join(&base.tree.hex()[..2]).join(&base.tree.hex()[2..])).unwrap();
        fs::write(src.join("sub/f"), b"three").unwrap();
        let report = write_changed(&store, &src, &base, &[b"sub/f".to_vec()], &opts).unwrap();
        assert_eq!(report.mode, WriteMode::Full { reason: FullReason::UnreadableBase });
    }

    #[test]
    fn a_directory_time_change_keeps_its_files_and_updates_times() {
        let dir = scratch("directory-time");
        let src = dir.join("src");
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("a/b/file"), "unchanged").unwrap();
        let store = Store::open(&dir.join("store"), Keying::Plain).unwrap();
        let options = WriteOptions { temperature: Temperature::Cold, previous: None, exclude: vec![], similar: false };
        let first = write_tree(&store, &src, &options).unwrap();
        let base = Base { tree: first.tree.unwrap(), times: first.times.unwrap() };
        crate::times::set(&src.join("a/b"), 1_234_567_890).unwrap();
        let incremental = write_changed_with_dirty_from(&store, &Folder(&src), &base, &[], &[b"a/b".to_vec()], &options).unwrap();
        let full = write_tree(&store, &src, &options).unwrap();
        assert_eq!(incremental.tree, full.tree);
        assert_eq!(incremental.times, full.times);
        assert_eq!(incremental.files, 0, "time-only directories do not reread files");
    }
}
