//! Build-output overlays (docs/overlays.md, section 1a, slices 3 and 6; docs/cache-overlays.md).
//!
//! A cache is an ordinary overlay: a folder overlay with `quiet`, `history=last`,
//! `merge=union-theirs`, `platform` and `trust=protected`. The general folder overlay code
//! (`folder_path`, `folder_overlays`) is in `overlay.rs`. This module keeps what build output
//! still needs and what old data needs:
//!
//! - The overlay of a `regenerable` folder for this platform, made at its first save
//!   (`ensure_cache_overlay`), and the parts that a named save makes (`save_cache_overlays`).
//! - The platform key and its parts (`cache_key`): which part fits a line.
//! - Which part a new line takes (`cache_source`): the part that a state names, else the parts of
//!   older data (`cache_of`, the overlay line of the source line), with the `trust` rule.
//! - Overlay lines per platform (`line-<id>.<os>-<arch>`) of a `cache.<folder>` overlay that an
//!   older layr made, and the old cache fields of state records (`cache_by`, `cache_shared`).
//! - Prune and size limits of the folder, and the cleanup of lines that are gone.

use crate::cache_journal::{note, Action, Entry, Op};
use crate::ctx::Ctx;
use crate::errors::{error, Kind as ErrorKind};
use crate::fsutil;
use crate::ids;
use crate::ignore_rules::Rules;
use crate::model::{Line, LineChange, StateKind};
use crate::overlay::{MergeKind, Mode, Props};
use crate::repo::Repo;
use crate::source_times::Receipt;
use anyhow::{bail, Context, Result};
use layr_adapter::{Cause, Outcome, Problem, Restore, Tools};

/// The overlay whose readers may see a cache decision: its root state and name.
type Scope = Result<(String, String)>;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The name of the build-output overlay of `folder` on `platform` (docs/overlays.md, section 1a,
/// slices 3 and 6): `<folder>.<platform>` with `/` as `.`, or a hash when the folder has other
/// characters. Older layr named the one overlay of all platforms `cache.<folder>`; such an overlay
/// stays the overlay of its folder (`folder_overlay_of`).
pub fn cache_overlay_name(folder: &str, platform: &str) -> String {
    let name = format!("{}.{platform}", folder.replace('/', "."));
    if crate::store::check_name("overlay", &name).is_ok() && !name.starts_with('.') {
        return name;
    }
    use layr_hashers::Digest;
    format!("folder-{}.{platform}", &hex::encode(layr_hashers::ContentAddress::digest(folder.as_bytes()))[..12])
}

thread_local! {
    /// The overlays of the view of a line that `line new` prepares, before its record names them.
    static VIEW_HINT: std::cell::RefCell<BTreeMap<String, Vec<String>>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

thread_local! {
    /// What the relocation of a cache that `place_caches` put in a folder of a line, by line id and folder, gates on
    /// later in the command: the tools that wrote the cache state, and those that the line's probes named.
    static PLACED: std::cell::RefCell<BTreeMap<(String, String), (Tools, Tools)>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

/// The tools that wrote the cache that this command placed in `folder` of `line`, and those of the line (`PLACED`).
/// Another tree is of an unknown writer.
fn placed(line: &Line, folder: &str) -> (Tools, Tools) {
    PLACED.with(|p| p.borrow().get(&(line.id.clone(), folder.to_owned())).cloned()).unwrap_or_default()
}

thread_local! {
    /// The paths that merges of this command changed in each line (both names of a renamed one), by line id, until
    /// `install_required` takes them.
    static LANDED: std::cell::RefCell<BTreeMap<String, Vec<String>>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

/// The changes that a merge applied to the line `line_id` (`install_required`).
/// The tools may have changed with them (a toolchain file): the probes run again.
pub(crate) fn landed(line_id: &str, changes: &[crate::changes::EntryChange]) {
    crate::cache_hook::clear_toolchain_probes();
    let paths = changes.iter().flat_map(|c| [Some(c.path()), c.old_path()]).flatten().cloned();
    LANDED.with(|l| l.borrow_mut().entry(line_id.to_owned()).or_default().extend(paths));
}

/// Start of a command: no cache is placed yet, and no merge landed.
pub(crate) fn clear_placed() {
    PLACED.with(|p| p.borrow_mut().clear());
    LANDED.with(|l| l.borrow_mut().clear());
}

/// The overlays of the view of the new line `line_id` for the caches that it takes (`place_caches`).
pub fn hint_view(line_id: &str, overlays: Vec<String>) {
    VIEW_HINT.with(|h| h.borrow_mut().insert(line_id.to_string(), overlays));
}

/// The properties of a build-output overlay of this platform (docs/cache-overlays.md, section 2).
pub fn cache_props() -> Props {
    Props {
        history: Some(1),
        quiet: true,
        merge: MergeKind::UnionTheirs,
        prune: None,
        platform: Some(crate::model::cache_platform()),
        trust: Some(crate::overlay::Trust::Protected),
        secret_index: true,
    }
}

/// What a folder of a folder overlay is in one line (`FolderIn` in `Repo::folder_kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderIn {
    /// A cache path with no versioned files in the head: the overlay's cache applies.
    Cache,
    /// A cache path whose folder holds versioned files in the head: no cache.
    Versioned,
    /// Not a cache path of the line.
    Other,
}

/// Whether a caller owns a private preparation copy or is touching a live build location.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CacheAccess {
    Prepared,
    Live,
}

/// Proof that classification excluded versioned files. Only `cache_folder` constructs this.
struct CacheFolder<'a> {
    root: &'a Path,
    relative: &'a str,
    /// A fast line keeps its cache trees in its cache root and shows each with a link
    /// (`fast_cache`): its mount cannot hold one.
    fast: Option<Line>,
}

/// Where a line takes caches from.
pub enum Source<'s> {
    Line(&'s Line),
    State(&'s str),
    /// A shared cache of this exact state, with no fallback to its ancestors.
    ExactState(&'s str, &'s str, Option<&'s str>),
}

/// What `pull_caches` did with a cache folder.
#[derive(Debug, PartialEq, Eq)]
pub enum Pulled {
    /// The folder took this cache state whole, with the source times that its copy recorded (`source_times::admit`;
    /// none: no output, or a supplier whose tool compares no file by time).
    Taken(String, Option<Receipt>),
    /// The folder's saved cache already holds the incoming one.
    Current,
    /// The folder kept its own cache: it holds output that the incoming cache would replace.
    Kept,
    /// The folder kept its own output because the incoming cache's source times could not be set (`source_times::admit`).
    /// Its receipt still gives newer times: another taken cache may hold output that its own receipt does not describe.
    Refused(Option<Receipt>),
}

/// The choice of `pull_caches` for one folder.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    Take,
    Current,
    Keep,
}

/// The platform key of a cache (docs/cache-overlays.md, section 6): `<os>-<arch>`, and with key
/// parts the first 16 hex digits of the SHA-256 of their names and values.
pub fn platform_key_of(parts: &BTreeMap<String, String>) -> String {
    let base = crate::model::cache_platform();
    if parts.is_empty() {
        return base;
    }
    let text: String = parts.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    format!("{base}-{}", short_hash(text.as_bytes()))
}

/// The first 16 hex digits of the SHA-256 of `data`.
fn short_hash(data: &[u8]) -> String {
    use layr_hashers::Digest;
    let mut h = layr_hashers::ContentAddress::new();
    h.update(data);
    hex::encode(h.finalize())[..16].to_string()
}

/// The key parts of the key files: `file:<path>`, the hash of the file in the working folder `w`, or `-`
/// when it is missing. layr knows no toolchains: the files name them.
fn file_parts(w: &Path, key_files: &[String]) -> BTreeMap<String, String> {
    let read = |f: &str| fsutil::safe_join(w, f).ok().and_then(|p| std::fs::read(p).ok());
    key_files.iter().map(|f| (format!("file:{f}"), read(f).map_or("-".to_string(), |d| short_hash(&d)))).collect()
}

/// The names of the parts in which `ours` and `theirs` differ. A toolchain that one side could not
/// name (`-`: no toolchain command for that user, such as root without rustc) is no difference. Another tool
/// (`toolchain:<program>`, a package manager) that one side could not name is one: its output is its own.
pub fn key_differences(ours: &BTreeMap<String, String>, theirs: &BTreeMap<String, String>) -> Vec<String> {
    let names: BTreeSet<&String> = ours.keys().chain(theirs.keys()).collect();
    let unknown = |v: Option<&String>| v.is_none_or(|v| v == "-");
    names
        .into_iter()
        .filter(|n| ours.get(*n) != theirs.get(*n) || (n.starts_with("toolchain:") && unknown(ours.get(*n))))
        .filter(|n| !(n.as_str() == "toolchain" && (unknown(ours.get(*n)) || unknown(theirs.get(*n)))))
        .cloned()
        .collect()
}

/// The logical execution location, independent of a temporary snapshot/preparation folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildLocation {
    pub workspace: PathBuf,
    pub target: PathBuf,
}

impl BuildLocation {
    pub fn new(workspace: &Path, folder: &str) -> Result<Self> {
        let location = Self { workspace: workspace.to_path_buf(), target: fsutil::safe_join(workspace, folder)? };
        anyhow::ensure!(location.valid(), "a cache build location must be absolute and normalized");
        Ok(location)
    }

    fn valid(&self) -> bool {
        self.workspace.is_absolute()
            && self.target.is_absolute()
            && self.target != self.workspace
            && self.target.starts_with(&self.workspace)
            && !self.target.components().any(|part| part == std::path::Component::ParentDir)
    }
}

/// Regenerable output is shared between build locations (relocated by its adapter) unless a folder
/// opts out: location-bound output is used only where it was built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheMobility {
    LocationBound,
    Portable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Provenance {
    location: BuildLocation,
    mobility: CacheMobility,
}

pub(crate) const PROVENANCE: &str = ".layr-cache-location";

/// The marker of the live cache folder `dir` when the folder may be reset cold: `Some(None)` without a marker,
/// `Some(Some(marker))` with a regular marker file that parses. None for any other marker (unreadable, no regular
/// file, or not parsing): the folder stays.
fn cold_marker(dir: &std::fs::File) -> Option<Option<Provenance>> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut file = match rustix::fs::openat(dir, PROVENANCE, flags, Mode::empty()) {
        Ok(fd) => std::fs::File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Some(None),
        Err(_) => return None,
    };
    let mut bytes = Vec::new();
    file.metadata().ok().filter(std::fs::Metadata::is_file)?;
    file.read_to_end(&mut bytes).ok()?;
    Provenance::parse(&bytes).map(Some)
}

/// Removes the live cache folder `folder` of `tree` (opened as `dir`, with the marker that `cold_marker` read), with an
/// empty-only `rmdir`: output that a build writes meanwhile stays, and the marker is put back.
fn retire_cold(
    tree: &crate::tree::Tree,
    folder: &str,
    dir: &std::fs::File,
    marker: Option<Provenance>,
    uid: u32,
    gid: u32,
) -> Result<bool> {
    if marker.is_some() {
        rustix::fs::unlinkat(dir, PROVENANCE, rustix::fs::AtFlags::empty())?;
    }
    if tree.rmdir(folder) {
        return Ok(true);
    }
    if let Some(marker) = marker {
        marker.write(dir, uid, gid)?;
    }
    Ok(false)
}

/// What `admit_copy` decided: Ok, the receipt that admitted the copy (None: nothing to check); Err, why not, with the
/// receipt as read when it parsed.
type Admitted = std::result::Result<Option<Receipt>, (Problem, Option<Receipt>)>;

/// `source_times::admit` for the copy `cp` of a cache that a line takes, whose state was captured at `captured` (ms).
/// A copy with output and no receipt fails too: the sources that it was built from are unknown (an older layr), so its
/// output could look current for a file of other bytes with an older time. A refused receipt still gives newer times.
/// `untimed`: the supplier's tool compares no file by time (`timed-files=[]`): a valid receipt gives no times.
fn admit_copy(w: &Path, cp: &Path, captured: i64, untimed: bool, cache_root: Option<&Path>) -> Admitted {
    // A refusal keeps its cause (`LinkOutside`); any other error is a receipt that cannot be used.
    let refused = |e: anyhow::Error| e.downcast().unwrap_or_else(|e| Problem::new(Cause::ReceiptRefused, format!("{e:#}")));
    let mut receipt = crate::source_times::read(&cp.join(crate::source_times::FILE)).map_err(|e| (refused(e), None))?;
    let Some(r) = receipt.as_mut() else {
        return match holds_output(cp) {
            Ok(false) => Ok(None),
            Ok(true) => Err((refused(anyhow::anyhow!("the cache records no source file times")), None)),
            Err(e) => Err((refused(e), None)),
        };
    };
    if untimed {
        return Ok(None);
    }
    match crate::source_times::admit(w, r, captured, cache_root) {
        Ok(()) => Ok(receipt),
        Err(e) => Err((refused(e), receipt)),
    }
}

/// Whether a live cache folder holds build output: an entry other than its marker and `.layr-times` files. Reads entries
/// until the first such one. An absent folder holds none.
pub(crate) fn holds_output(path: &Path) -> Result<bool> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if (name != PROVENANCE && name != crate::source_times::FILE) || !entry.file_type()?.is_file() {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Provenance {
    fn fits(&self, other: &Self) -> bool {
        self.mobility == other.mobility && (self.mobility == CacheMobility::Portable || self.location == other.location)
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(bytes).ok().filter(|provenance| provenance.location.valid())
    }

    fn read(folder: &Path) -> Option<Self> {
        Self::parse(&std::fs::read(folder.join(PROVENANCE)).ok()?)
    }

    fn read_at(dir: &std::fs::File) -> Option<Self> {
        Self::parse(&fsutil::read_at(dir, PROVENANCE)?)
    }

    /// Publish without replacement: a concurrent restore owns any marker it installed first.
    fn write(&self, dir: &std::fs::File, uid: u32, gid: u32) -> Result<()> {
        use rustix::fs::{AtFlags, Mode, OFlags};
        use std::io::Write;
        let temp = format!("{PROVENANCE}.tmp-{}", ids::new_id());
        let fd = rustix::fs::openat(
            dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )?;
        let mut file = std::fs::File::from(fd);
        let installed = (|| -> Result<()> {
            file.write_all(&serde_json::to_vec(self)?)?;
            rustix::fs::fchown(&file, Some(rustix::fs::Uid::from_raw(uid)), Some(rustix::fs::Gid::from_raw(gid)))?;
            file.sync_all()?;
            match rustix::fs::linkat(dir, temp.as_str(), dir, PROVENANCE, AtFlags::empty()) {
                Ok(()) => Ok(()),
                Err(rustix::io::Errno::EXIST) => {
                    anyhow::ensure!(
                        Self::read_at(dir).as_ref() == Some(self),
                        "conflicting location provenance; output left intact"
                    );
                    Ok(())
                }
                Err(e) => Err(e.into()),
            }
        })();
        let cleaned = rustix::fs::unlinkat(dir, temp.as_str(), AtFlags::empty());
        installed?;
        cleaned?;
        dir.sync_all()?;
        Ok(())
    }
}

/// Marker maintenance in a private copy must not look like an output change. Call separately
/// before and after the adapter, reopening its directory so adapter changes retain their times.
fn preserve_directory_mtime(dir: &std::fs::File, edit: impl FnOnce() -> Result<()>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let before = dir.metadata()?;
    let result = edit();
    fsutil::set_mtime(dir, before.mtime(), before.mtime_nsec())?;
    result
}

/// Publish provenance without hiding adapter rewrites that retain Cargo's file timestamps.
fn publish_relocated(dir: &std::fs::File, wanted: &Provenance, uid: u32, gid: u32, changed: bool) -> Result<()> {
    if changed {
        wanted.write(dir, uid, gid)
    } else {
        preserve_directory_mtime(dir, || wanted.write(dir, uid, gid))
    }
}

/// The cache key of a line (`Repo::cache_key`): the platform key and its parts.
pub struct CacheKey {
    pub key: String,
    pub parts: BTreeMap<String, String>,
    allow_foreign: bool,
    /// The tools that the probes named (not part of the key): the writer of a cache saved with this key.
    pub tools: layr_adapter::Tools,
}

impl CacheKey {
    /// Whether a cache state with this platform key and these parts fits: the same platform, and
    /// equal parts (`key_differences`). Missing location provenance is always incompatible.
    pub fn fits(&self, platform: Option<&str>, parts: &BTreeMap<String, String>) -> bool {
        let provenance =
            |parts: &BTreeMap<String, String>| parts.get("location").and_then(|value| Provenance::parse(value.as_bytes()));
        let (Some(ours), Some(theirs)) = (provenance(&self.parts), provenance(parts)) else { return false };
        if !ours.fits(&theirs) || (!self.allow_foreign && ours.location != theirs.location) {
            return false;
        }
        let mut theirs_parts = parts.clone();
        if ours.mobility == CacheMobility::Portable {
            theirs_parts.insert("location".into(), self.parts["location"].clone());
        }
        let base = crate::model::cache_platform();
        let ours = self.key == base || self.key.starts_with(&format!("{base}-"));
        ours && !other_platform(platform) && platform.is_some() && key_differences(&self.parts, &theirs_parts).is_empty()
    }
}

/// A state of a cache overlay made on another operating system or processor: a machine never
/// imports it from a layr remote (docs/cache-overlays.md, section 6).
pub fn other_platform(platform: Option<&str>) -> bool {
    let base = crate::model::cache_platform();
    platform.is_some_and(|p| p != base && !p.starts_with(&format!("{base}-")))
}

/// Whether a read of cache state `id` can give its tree: the state is here, or it is in the object
/// store and not freed. A freed state stays freed (`Repo::check_state`), even while its objects remain.
fn cache_objects(orepo: &Repo, id: &str) -> Result<Option<(std::sync::Arc<layr_objects::Store>, layr_objects::StateRef)>> {
    if matches!(orepo.p.db.state_flags(id)?, Some((_, true))) {
        return Ok(None);
    }
    crate::objstore::verified(&orepo.p, id)
}

pub(crate) fn cache_readable(orepo: &Repo, id: &str) -> Result<bool> {
    Ok(orepo.p.has_state(id) || cache_objects(orepo, id)?.is_some())
}

/// Reuse an unchanged part only if its objects are complete and rooted by the local state mapping
/// that object GC uses, or, in an overlay without objects, if its native tree is here. A kept native
/// head must not hide a missing mapping. A failed availability check leaves the working folder eligible
/// for a fresh capture.
pub(crate) fn cache_reusable(orepo: &Repo, id: &str) -> bool {
    (orepo.p.has_state(id) && !crate::objstore::enabled(&orepo.p).unwrap_or(true))
        || cache_objects(orepo, id)
            .and_then(|part| match part {
                Some((store, refs)) => Ok(store.state_ref(id)? == Some(refs) && store.has_state_objects(&refs)?),
                None => Ok(false),
            })
            .unwrap_or(false)
}

/// `gc` can evict a chosen cache state before the pin. Check again after pinning it.
fn cache_here(orepo: &Repo, sid: &str, folder: &str) -> Result<bool> {
    if cache_readable(orepo, sid)? {
        return Ok(true);
    }
    eprintln!("layr: no cache for {folder}: gc evicted state {} meanwhile; the folder starts cold", ids::short(sid));
    Ok(false)
}

impl<'a> Repo<'a> {
    /// The key files of overlay `name` (`overlay.<name>.key-files`).
    pub fn key_files(&self, name: &str) -> Result<Vec<String>> {
        Ok(self
            .overlay_setting(name, "key-files")?
            .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
            .unwrap_or_default())
    }

    /// The platform key of overlay `name` for the working folder `w` of a line of `uid`, and its parts:
    /// the key files, the environment that changes the build in the folder (the values that the project
    /// pins, else the caller's), and the output of the toolchain command, both named by the folder's
    /// cache adapter (docs/cache-overlays.md, section 6).
    pub fn cache_key(&self, ctx: &Ctx, name: &str, w: &Path, uid: u32) -> Result<CacheKey> {
        self.cache_key_at(ctx, name, w, w, uid, true)
    }

    fn cache_key_at(&self, ctx: &Ctx, name: &str, w: &Path, at: &Path, uid: u32, probe: bool) -> Result<CacheKey> {
        let mut parts = file_parts(w, &self.key_files(name)?);
        let folder = self.overlay_setting(name, "folder")?.and_then(|v| v.as_str().map(str::to_owned));
        if let Some(folder) = folder.as_deref() {
            parts.insert("location".into(), serde_json::to_string(&self.provenance(folder, w, at)?)?);
        }
        let (mut allow_foreign, mut tools) = (true, layr_adapter::Tools::new());
        if let Some((folder, path)) = folder.as_deref().and_then(|f| fsutil::safe_join(w, f).ok().map(|p| (f, p))) {
            let setting = self.overlay_props(name)?.prune;
            let adapter = crate::cache_hook::adapter_for(setting.as_deref(), &path);
            allow_foreign = self.cache_allows_foreign(folder, w, &path, adapter);
            if let Some(adapter) = adapter {
                let (spec, pins) = (adapter.spec(), adapter.pins(&path));
                let pin = |name: &str| pins.iter().rfind(|(key, _)| key == name).map(|(_, value)| value.as_str());
                let extra: Vec<String> =
                    self.p.config_value("cache.key-env")?.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                let dynamic = ctx.env.keys().chain(pins.iter().map(|(name, _)| name)).filter(|name| (spec.key_env_like)(name));
                let names: BTreeSet<&str> =
                    spec.key_env.iter().copied().chain(extra.iter().chain(dynamic).map(String::as_str)).collect();
                for n in names {
                    let value = pin(n).or_else(|| ctx.env.get(n).map(String::as_str));
                    parts.insert(format!("env:{n}"), value.map_or("-".to_string(), |v| short_hash(v.as_bytes())));
                }
                // A check's compiler runs inside its own environment. Its host identity is unknown here.
                let outs = if probe {
                    crate::cache_hook::toolchain_outputs(ctx, spec.probes, path.parent().unwrap_or(w), uid, &pins)
                } else {
                    vec![None; spec.probes.len()]
                };
                tools = crate::cache_hook::tools_of(spec.probes, &outs);
                let keyed = spec.probes.iter().zip(outs).filter(|(p, _)| p.key);
                for (i, (p, out)) in keyed.enumerate() {
                    let part = if i == 0 { "toolchain".to_string() } else { format!("toolchain:{}", p.program) };
                    parts.insert(part, out.map_or("-".to_string(), |o| short_hash(o.as_bytes())));
                }
            }
        }
        Ok(CacheKey { key: platform_key_of(&parts), parts, allow_foreign, tools })
    }

    /// Caches are portable by default. A folder opts out with the `cache-location-bound` attribute or the
    /// `cache.location-bound` path list (same mechanisms as `regenerable`). `cache-portable` and
    /// `cache.portable` still name portable folders, and win over nothing: location-bound is the stricter choice.
    pub fn cache_mobility(&self, folder: &str, w: &Path) -> CacheMobility {
        if self.p.config_strings("cache.location-bound").iter().any(|p| p == folder)
            || Rules::attribute(w, "cache-location-bound").ignored(folder, true)
        {
            CacheMobility::LocationBound
        } else {
            CacheMobility::Portable
        }
    }

    fn cache_allows_foreign(
        &self,
        folder: &str,
        root: &Path,
        path: &Path,
        adapter: Option<&dyn layr_adapter::CacheAdapter>,
    ) -> bool {
        let adapter = adapter.or_else(|| {
            crate::cache_hook::import_adapter(path)
                .and_then(|(adapter, kind)| (kind == layr_adapter::Import::Cache).then_some(adapter))
        });
        adapter.is_none_or(|adapter| adapter.spec().portable)
            || self.p.config_strings("cache.portable").iter().any(|path| path == folder)
            || Rules::attribute(root, "cache-portable").ignored(folder, true)
    }

    fn provenance(&self, folder: &str, root: &Path, at: &Path) -> Result<Provenance> {
        Ok(Provenance { location: BuildLocation::new(at, folder)?, mobility: self.cache_mobility(folder, root) })
    }

    fn cache_folder<'f>(&self, line: &Line, state: &str, root: &'f Path, folder: &'f str) -> Result<Option<CacheFolder<'f>>> {
        Ok(match self.folder_kind_at(line, state, root, folder)? {
            FolderIn::Cache => Some(CacheFolder {
                root,
                relative: folder,
                fast: crate::fast_cache::root_for(self, line, root).map(|_| line.clone()),
            }),
            FolderIn::Versioned | FolderIn::Other => None,
        })
    }

    /// Non-empty output may be destroyed only in a private copy. An atomic rmdir can discard an
    /// empty live folder without losing output from builds that do not share Layr's line lock.
    fn cold_cache(&self, cache: &CacheFolder<'_>, at: &Path, access: CacheAccess, uid: u32, gid: u32) -> Result<()> {
        let (root, folder) = (cache.root, cache.relative);
        if let Some(line) = &cache.fast {
            let base = crate::fast_cache::ensure_root(self, line)?;
            let tree_path = fsutil::safe_join(&base, folder)?;
            if tree_path.symlink_metadata().is_ok() || fsutil::safe_join(root, folder)?.symlink_metadata().is_ok() {
                anyhow::ensure!(access == CacheAccess::Prepared,
                    "cache {folder}: incompatible or missing location provenance; cannot exclude active builds; output left intact. Stop builds and remove the cache folder. Before rebuilding, declare this exact folder regenerable (a literal .layrattributes rule or the regenerable config list), then rerun Layr to establish cold output; a wildcard alone cannot initialize an absent folder");
                if tree_path.symlink_metadata().is_ok() {
                    fsutil::remove_entry(&base, folder)?;
                }
            }
            let tree = crate::tree::Tree::open(&base)?;
            tree.mkdirs_for(folder, Some((uid, gid)))?;
            tree.create_subvolume(folder)?;
            let dir = tree.open_folder(folder)?;
            self.provenance(folder, root, at)?.write(&dir, uid, gid)?;
            tree.chown(folder, uid, gid)?;
            return crate::fast_cache::link(root, folder, &tree_path, uid, gid);
        }
        let path = fsutil::safe_join(root, folder)?;
        let tree = crate::tree::Tree::open(root)?;
        let moving = access == CacheAccess::Live && root != at;
        if let Ok(meta) = path.symlink_metadata() {
            if access == CacheAccess::Prepared {
                fsutil::remove_entry(root, folder)?;
            } else {
                // A folder with nothing but its marker is cold. Move preflight only checks it: every cache stays until
                // the line moves.
                let empty = meta.is_dir()
                    && !holds_output(&path)?
                    && path.join(crate::source_times::FILE).symlink_metadata().is_err()
                    && {
                        let dir = tree.open_folder(folder)?;
                        match cold_marker(&dir) {
                            Some(marker) => moving || retire_cold(&tree, folder, &dir, marker, uid, gid)?,
                            None => false,
                        }
                    };
                anyhow::ensure!(empty,
                    "cache {folder}: incompatible or missing location provenance; cannot exclude active builds; output left intact. Stop builds and remove the cache folder. Before rebuilding, declare this exact folder regenerable (a literal .layrattributes rule or the regenerable config list), then rerun Layr to establish cold output; a wildcard alone cannot initialize an absent folder");
            }
        }
        if moving {
            return Ok(()); // Preflight leaves every cache intact until the line moves.
        }
        // Unlike make_cache, creation must fail on a racing pre-existing directory: never stamp it.
        tree.mkdirs_for(folder, Some((uid, gid)))?;
        tree.create_subvolume(folder)?;
        let dir = tree.open_folder(folder)?;
        self.provenance(folder, root, at)?.write(&dir, uid, gid)?;
        tree.chown(folder, uid, gid)
    }

    /// Existing paths, declared literal paths, and saved overlays all need classification.
    pub fn cache_candidates(&self, root: &Path) -> Result<Vec<String>> {
        let mut folders = self.cache_paths(root)?;
        folders.extend(self.folder_overlays()?.into_iter().map(|(_, folder)| folder));
        folders.sort();
        folders.dedup();
        Ok(folders)
    }

    pub fn initialize_missing_caches(&self, line: &Line) -> Result<()> {
        let root = self.working(line);
        let (uid, gid) = self.owner_ids(line);
        for folder in self.cache_candidates(&root)? {
            let Some(cache) = self.cache_folder(line, &line.head, &root, &folder)? else { continue };
            if fsutil::safe_join(&root, &folder)?.symlink_metadata().is_err() {
                self.cold_cache(&cache, &root, CacheAccess::Live, uid, gid)?;
            }
        }
        Ok(())
    }

    /// Before `line delete` of a folder line: a live cache folder that holds output but whose location provenance is
    /// missing or does not fit makes `relocate_folders` refuse every save, so the final save of the delete failed
    /// ("incompatible or missing location provenance"). Folders that an older layr made have no marker: on
    /// 2026-12-03, 40 of 44 lines of a project could not be deleted until a person removed `web/node_modules` by hand.
    /// The line goes and its folder goes to the trash after the record, so such a folder goes into the trash now and
    /// the final save starts that cache cold. The caller holds the line lock. Returns the folders that went.
    pub(crate) fn discard_unplaced_caches(&self, line: &Line) -> Result<Vec<String>> {
        let root = self.working(line);
        if self.p.is_overlay() || !root.is_dir() || crate::fast_cache::root_for(self, line, &root).is_some() {
            return Ok(Vec::new());
        }
        let mut gone = Vec::new();
        for folder in self.cache_candidates(&root)? {
            if self.cache_folder(line, &line.head, &root, &folder)?.is_none() {
                continue;
            }
            let path = fsutil::safe_join(&root, &folder)?;
            if !path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                continue;
            }
            if Provenance::read(&path) == Some(self.provenance(&folder, &root, &root)?) {
                continue;
            }
            // The same test as `cold_cache`: a folder with nothing but its marker is cold and stays.
            if !holds_output(&path)? && path.join(crate::source_times::FILE).symlink_metadata().is_err() {
                continue;
            }
            self.p.trash_background(&path)?;
            gone.push(folder);
        }
        Ok(gone)
    }

    pub(crate) fn prepare_cache_locations(&self, line: &Line) -> Result<()> {
        self.validate_cache_locations(line, &self.working(line), &self.working(line), CacheAccess::Live)
    }

    pub fn validate_cache_locations(&self, line: &Line, root: &Path, at: &Path, access: CacheAccess) -> Result<()> {
        let folders = self.cache_candidates(root)?;
        self.relocate_folders(line, &folders, root, at, access)
    }

    /// Whether `folder` is a cache path of the working folder `w`: the machine setting names it, or
    /// a `.layrattributes` file marks it regenerable and the ignore rules ignore it. The folder may
    /// be absent (docs/cache-overlays.md, section 3).
    pub fn is_cache_path(&self, folder: &str, w: &Path) -> bool {
        self.p.config_strings("regenerable").iter().any(|p| p == folder)
            || (Rules::attribute(w, "regenerable").ignored(folder, true) && Rules::new(w).ignored(folder, true))
    }

    /// Whether folder overlay `name` takes part in the working folder `w`. A folder overlay of one
    /// platform (property `platform`) holds build output: only where its folder is a cache path of
    /// the line. Other folder overlays always do.
    pub fn applies_in(&self, name: &str, folder: &str, w: &Path) -> Result<bool> {
        let platform = self.overlay_info(name)?.is_some_and(|i| i.platform.is_some());
        Ok(!platform || self.is_cache_path(folder, w))
    }

    /// What `folder` is in `line`: a cache path, a cache path that holds versioned files in the head
    /// (not a cache), or no cache path of the line.
    pub fn folder_kind(&self, line: &Line, folder: &str) -> Result<FolderIn> {
        self.folder_kind_at(line, &line.head, &self.working(line), folder)
    }

    fn folder_kind_at(&self, line: &Line, state: &str, root: &Path, folder: &str) -> Result<FolderIn> {
        if !self.is_cache_path(folder, root) {
            return Ok(FolderIn::Other);
        }
        if crate::repo::holds_files_in(&self.state_src(state)?, folder)
            || self.current_stage(line)?.is_some_and(|stage| crate::repo::holds_files(&stage, folder))
        {
            return Ok(FolderIn::Versioned);
        }
        for layer in self.layers(line)? {
            if crate::repo::holds_files_in(&self.overlay_repo(&layer.overlay)?.state_src(&layer.state)?, folder) {
                return Ok(FolderIn::Versioned);
            }
        }
        Ok(FolderIn::Cache)
    }

    /// The cache overlays that `overlay remove` removed and that gc has not freed yet, with their
    /// empty first state. The setting `overlay.<name>.removed` holds that state's id as a string.
    pub fn removed_overlays(&self) -> Result<Vec<(String, String)>> {
        let mut out = BTreeSet::new();
        if self.p.is_overlay() {
            return Ok(Vec::new());
        }
        for (key, value) in self.p.db.config_all()? {
            let base = key.split('@').next().unwrap_or("");
            if let Some(name) = base.strip_prefix("overlay.").and_then(|s| s.strip_suffix(".removed")) {
                let root: String = serde_json::from_str(&value)?;
                out.insert((name.to_string(), root));
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Free the states of a removed cache overlay: no line of it is kept, so its states go, except
    /// its empty first state. Like the states of a deleted line, they go at gc (docs/cache-overlays.md).
    /// The caller holds the project lock.
    fn free_removed_overlay(&self, ctx: &Ctx, name: &str, root: &str) -> Result<()> {
        if !self.p.store.project_dir(&format!("{}%{name}", self.p.name))?.exists() {
            return Ok(());
        }
        let orepo = self.overlay_repo(name)?;
        let _lock = orepo.p.lock_maintenance()?;
        self.drop_overlay_lines(&_lock, ctx, &orepo, name, &orepo.p.db.lines()?)?;
        let mut deleted = Vec::new();
        for (id, _) in orepo.p.db.present_states()? {
            if id != root && orepo.p.delete_state(&id)? {
                deleted.push(id);
            }
        }
        if !deleted.is_empty() {
            let mut rec = crate::model::DraftRecord::new("gc");
            rec.data = serde_json::json!({"deleted": deleted, "overlay": name, "removed": true});
            orepo.commit_record(&_lock, ctx, rec)?;
        }
        Ok(())
    }

    /// Delete the cache overlay lines (`line-<id>`) of deleted project lines: a deleted line keeps
    /// no caches (docs/cache-overlays.md). Their states go at once (`apply_history`). Returns the overlay
    /// and the line name of each deleted overlay line. The caller holds the project lock.
    pub fn drop_orphan_cache_lines(&self, ctx: &Ctx) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        if self.p.is_overlay() {
            return Ok(out);
        }
        self.free_removed_overlays(ctx)?;
        for name in self.overlay_names()? {
            if self.overlay_info(&name)?.is_none_or(|i| i.mode != crate::overlay::Mode::Follow) {
                continue;
            }
            // An overlay that is not on this machine has no lines to delete here.
            if !self.p.store.project_dir(&format!("{}%{name}", self.p.name))?.exists() {
                continue;
            }
            let orepo = self.overlay_repo(&name)?;
            let dropped = {
                let _lock = orepo.p.lock_maintenance()?;
                let orphans = self.orphan_cache_lines(&orepo)?;
                self.drop_overlay_lines(&_lock, ctx, &orepo, &name, &orphans)?
            };
            // Their states go at once: `history` keeps only the heads of the overlay lines that stay
            // and the states that lines show (it takes the overlay's lock itself).
            if !dropped.is_empty() {
                self.apply_history(ctx, &name)?;
            }
            out.extend(dropped);
        }
        Ok(out)
    }

    /// Free the states of the cache overlays that `overlay remove` removed. The caller holds the
    /// project lock.
    pub fn free_removed_overlays(&self, ctx: &Ctx) -> Result<()> {
        for (name, root) in self.removed_overlays()? {
            self.free_removed_overlay(ctx, &name, &root)?;
        }
        Ok(())
    }

    /// The lines of the overlay project `orepo` whose line of the project is gone. It only reads.
    pub fn orphan_cache_lines(&self, orepo: &Repo) -> Result<Vec<Line>> {
        let mut out = Vec::new();
        for ol in orepo.p.db.lines()? {
            if crate::overlay::orphan_overlay_line(&ol, &self.p.db)? {
                out.push(ol);
            }
        }
        Ok(out)
    }

    /// Delete these lines of the overlay project `orepo`. Returns the overlay and line names. The
    /// caller holds the locks of the project and of the overlay project.
    pub fn drop_overlay_lines(
        &self,
        locked: &crate::store::LockedProject<'_>,
        ctx: &Ctx,
        orepo: &Repo,
        name: &str,
        lines: &[Line],
    ) -> Result<Vec<(String, String)>> {
        locked.check(&orepo.p)?;
        let mut out = Vec::new();
        for ol in lines {
            let mut rec = crate::model::DraftRecord::new("line.delete");
            rec.lines.insert(
                ol.id.clone(),
                LineChange {
                    transition: crate::model::LineTransition::Delete { before: Some(orepo.line_state(ol, &ol.head)) },
                    working_before: None,
                    working_after: None,
                },
            );
            rec.data = serde_json::json!({"name": ol.name});
            orepo.commit_record(locked, ctx, rec)?;
            out.push((name.to_string(), ol.name.clone()));
        }
        Ok(out)
    }

    /// The cache overlay of `folder`, made when missing (from `empty`, a prepared empty tree, if given). The caller holds
    /// the project lock.
    pub(crate) fn ensure_cache_overlay(
        &self,
        locked: &crate::store::LockedProject<'_>,
        ctx: &Ctx,
        folder: &str,
        empty: Option<&crate::repo::PreparedEmptyTree>,
    ) -> Result<String> {
        if let Some(n) = self.folder_overlay_of(folder)? {
            self.sync_cache_readers(ctx, &n);
            return Ok(n);
        }
        let name = cache_overlay_name(folder, &crate::model::cache_platform());
        if self.overlay_info(&name)?.is_some() {
            bail!("overlay '{name}' exists and does not hold folder {folder}");
        }
        // The project setting `cache.key-files` gives new cache overlays their key files.
        let key_files = self.p.config_value("cache.key-files")?.filter(|v| v.is_array());
        crate::overlay::create::make_overlay(
            locked,
            ctx,
            self,
            &name,
            &self.cache_readers(&name)?,
            Mode::Follow,
            false,
            &cache_props(),
            Some(folder),
            key_files.as_ref(),
            None,
            empty,
        )?;
        Ok(name)
    }

    /// The cache overlay of `folder` in the view of overlay `x`, made when missing (docs/overlays.md section 1,
    /// caches per view): a folder overlay with the cache properties and `view=<x>`, whose readers are the
    /// readers of `x` (not the trusted machines), hidden when `x` is hidden. The caller holds the project lock.
    fn ensure_view_cache_overlay(
        &self,
        locked: &crate::store::LockedProject<'_>,
        ctx: &Ctx,
        folder: &str,
        x: &str,
    ) -> Result<String> {
        locked.check(&self.p)?;
        for (n, f, v) in self.view_cache_overlays()? {
            if f == folder && v == x {
                return Ok(n);
            }
        }
        let name = format!("{}.view.{x}", cache_overlay_name(folder, &crate::model::cache_platform()));
        crate::store::check_name("overlay", &name)?;
        if self.overlay_info(&name)?.is_some() {
            bail!("overlay '{name}' exists and does not hold folder {folder} of the view of {x}");
        }
        let info = self.need_overlay(x)?;
        let policy = crate::access::Policy::load(&self.overlay_project(x)?);
        let readers: Vec<String> =
            policy.access.iter().filter(|(_, r)| **r >= crate::access::Role::Reader).map(|(k, _)| k.clone()).collect();
        let key_files = self.p.config_value("cache.key-files")?.filter(|v| v.is_array());
        crate::overlay::create::make_overlay(
            locked,
            ctx,
            self,
            &name,
            &readers,
            Mode::Follow,
            info.hidden,
            &cache_props(),
            Some(folder),
            key_files.as_ref(),
            None,
            None,
        )?;
        let mut rec = crate::model::DraftRecord::new("config");
        rec.data = serde_json::json!({"config": {format!("overlay.{name}.{}", crate::overlay::VIEW): x}});
        if info.hidden {
            let orepo = self.overlay_repo(&name)?;
            let lock = orepo.p.lock_maintenance()?;
            orepo.commit_record(&lock, ctx, rec)?;
        } else {
            self.commit_record(locked, ctx, rec)?;
        }
        Ok(name)
    }

    /// The readers of cache overlay `name` besides its owner: the machines this project trusts (this
    /// machine included), so that store copies and peer sync give caches only to them. A limited
    /// machine reads it while its trust lasts and when the trust names it (docs/ci-trust.md). Local
    /// users take a cache by the rules of `usable_cache`.
    fn cache_readers(&self, name: &str) -> Result<Vec<String>> {
        let terms = self.p.trust_terms(&[])?;
        let now = crate::ids::now_ms();
        Ok(crate::store_remote::overlays::trusted_keys(self)?
            .into_keys()
            .filter(|m| terms.get(m).is_none_or(|t| t.live(now) && t.reads(name)))
            .map(|m| format!("machine:{m}"))
            .collect())
    }

    /// Add machines that the project trusts since the cache overlay was made to its readers. Only a
    /// key manager of the overlay may; elsewhere the readers stay, and the next save on a manager
    /// adds them. A failure leaves the readers as they were.
    pub(crate) fn sync_cache_readers(&self, ctx: &Ctx, name: &str) {
        let r = (|| -> Result<()> {
            let orepo = self.overlay_repo(name)?;
            let have: BTreeSet<String> = orepo
                .policy()
                .access
                .iter()
                .filter(|(_, r)| **r >= crate::access::Role::Reader)
                .map(|(p, _)| p.clone())
                .collect();
            let want = self.cache_readers(name)?;
            if want.iter().all(|m| have.contains(m)) || !orepo.is_admin(ctx) {
                return Ok(());
            }
            crate::overlay_managers::of(self, name)?.require(&ctx.store.machine.id)?;
            let info = self.need_overlay(name)?;
            // Machines whose trust ended leave the list (their key slots stay until a new epoch, docs/ci-trust.md).
            let terms = self.p.trust_terms(&[])?;
            let now = crate::ids::now_ms();
            let ended = |p: &str| p.strip_prefix("machine:").and_then(|m| terms.get(m)).is_some_and(|t| !t.live(now));
            let mut readers: Vec<String> =
                have.into_iter().filter(|p| *p != format!("user:{}", info.owner) && !ended(p)).collect();
            for m in want {
                if !readers.contains(&m) {
                    readers.push(m);
                }
            }
            let _lock = orepo.p.lock_maintenance()?;
            let mut record = crate::model::DraftRecord::new("overlay.readers");
            record.data = serde_json::json!({"config":{"access": crate::overlay::create::access_map(info.owner, &readers)}});
            orepo.commit_record(&_lock, ctx, record).map(|_| ()).map_err(anyhow::Error::from)
        })();
        if let Err(e) = r {
            eprintln!("warning: overlay '{name}': readers not updated: {e:#}");
        }
    }

    /// The user a new cache state records as its maker (`cache_by`): the caller, or the line owner when root
    /// saves an owner's line (the owner's tools made the files; root may act for any user, so the cache is
    /// trusted no wider than the owner's own).
    pub(crate) fn cache_maker(&self, ctx: &Ctx, line: &Line) -> u32 {
        if ctx.caller.uid == 0 {
            self.owner_ids(line).0
        } else {
            ctx.caller.uid
        }
    }

    /// Save the nested layers at `paths` of the line's working folder as new states of their
    /// cache overlays, on the overlay line of this line. `shared`: saved on a protected line, so
    /// lines of other users may take them. The caller holds the project lock. Returns the folder,
    /// the overlay and the new state of each. `recorded`: the receipts that the save recorded for them.
    pub fn save_cache_overlays(
        &self,
        locked: &crate::store::LockedProject<'_>,
        ctx: &Ctx,
        line: &Line,
        paths: &[String],
        shared: bool,
        project_state: &str,
        recorded: &crate::source_times::Recorded,
    ) -> Result<Vec<(String, String, String)>> {
        locked.check(&self.p)?;
        self.save_cache_overlays_in(
            locked,
            ctx,
            line,
            line,
            &self.working(line),
            &self.working(line),
            paths,
            shared,
            project_state,
            true,
            recorded,
        )
    }

    /// Save to `line` from `build`'s context at `w` (a check copy may have a different source head).
    #[allow(clippy::too_many_arguments)]
    pub fn save_cache_overlays_in(
        &self,
        locked: &crate::store::LockedProject<'_>,
        ctx: &Ctx,
        line: &Line,
        build: &Line,
        w: &Path,
        at: &Path,
        paths: &[String],
        shared: bool,
        project_state: &str,
        probe_host: bool,
        recorded: &crate::source_times::Recorded,
    ) -> Result<Vec<(String, String, String)>> {
        locked.check(&self.p)?;
        let mut out = Vec::new();
        // A cache built in the view of an overlay X holds compiled private code (docs/overlays.md section 1,
        // caches per view): it goes to the cache of that view, which only readers of X read.
        let view = self.line_view_top(line)?;
        for p in paths {
            let cp = self.cache_dir(line, w, p)?;
            if recorded.read_only(&cp) || !crate::fs::host().namespace.managed(&cp) {
                continue;
            }
            let Some(_cache) = self.cache_folder(build, &build.head, w, p)? else { continue };
            let provenance = self.provenance(p, w, at)?;
            anyhow::ensure!(Provenance::read(&cp).as_ref() == Some(&provenance),
                "cache {p}: missing or incompatible location provenance; output left intact. Stop builds, discard this cache, declare its exact path regenerable with a literal rule or config entry, and rerun Layr before rebuilding; a wildcard alone cannot initialize an absent folder");
            let name = match &view {
                Some(x) => self.ensure_view_cache_overlay(locked, ctx, p, x)?,
                None => self.ensure_cache_overlay(locked, ctx, p, None)?,
            };
            let info = self.need_overlay(&name)?;
            let orepo = self.overlay_repo(&name)?;
            let CacheKey { key, parts, tools, .. } = self.cache_key_at(ctx, &name, w, at, build.owner, probe_host)?;
            let id = ids::new_id();
            {
                let _lock = orepo.p.lock_maintenance()?;
                let ol = self.ensure_build_line(&_lock, ctx, &orepo, &name, &info, line, &info.root)?;
                let dst = orepo.p.state_path(&id);
                let (captured, started) = ctx.captures.snapshot_since(&cp, &dst)?;
                // Output that a build wrote after the receipts were recorded (a first build during the save), or a
                // folder put in its place, has not the receipt of this save: it is not saved (docs/cache-overlays.md,
                // section 20).
                if !recorded.kept(&cp, &dst)? {
                    captured.discard()?;
                    self.decided(line, p, Op::Save, Action::NotSaved, Cause::LateOutput);
                    let name = &line.name;
                    eprintln!("warning: cache {p} of line {name} got output after its source times were recorded; not saved");
                    continue;
                }
                // Test only (tests/t301-merge-selects-caches.sh): a build writes between the capture and the record.
                if let Err(e) = crate::repo::save_barrier("cached") {
                    return Err(captured.abort(e));
                }
                let sub = crate::fs::host().namespace.info(&dst)?;
                let mut st = orepo.state_record(
                    ctx,
                    id.clone(),
                    StateKind::Commit,
                    vec![ol.head.clone()],
                    &format!("cache {p} of line {}", line.name),
                    Some(&ol),
                    sub.uuid,
                );
                // The capture's start: a named save reuses this part only when the folder did not change since.
                st.time = started;
                st.cache_by = Some(self.cache_maker(ctx, line));
                st.cache_shared = shared;
                st.cache_platform = Some(key);
                st.cache_key_parts = parts;
                st.cache_tools = tools;
                st.cache_of = Some(project_state.to_string());
                let rec = captured_at(crate::overlay::overlay_move("commit", &ol, &id, vec![st]), started);
                if let Err(e) = orepo.commit_record(&_lock, ctx, rec) {
                    if !matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
                        captured.release();
                    }
                    return Err(e.into());
                }
                captured.release();
            }
            self.after_overlay_move(ctx, &name);
            self.note_copies(line, p, &id);
            out.push((p.clone(), name, id));
        }
        Ok(out)
    }

    /// A state of overlay `name` that a line of `uid` may show: on this machine, saved on this
    /// platform, and made by `uid` or on a protected line (a cache holds code that review does not
    /// see). The empty first state is no cache.
    fn usable_cache(&self, orepo: &Repo, root: &str, id: &str, uid: u32, key: &CacheKey, protected: bool) -> Result<bool> {
        // A part whose native copy was retired is here as objects: a read builds the copy again (`state_root`).
        if id == root || !cache_readable(orepo, id)? {
            return Ok(false);
        }
        let Some(st) = orepo.p.db.state(id)? else { return Ok(false) };
        let allowed = uid == 0 || st.cache_shared || st.cache_by == Some(uid) || !protected;
        Ok(allowed && key.fits(st.cache_platform.as_deref(), &st.cache_key_parts))
    }

    /// Whether overlay `name` has `trust=protected`: a line takes a part that another user saved
    /// only from a protected line (docs/overlays.md, section 1a, slice 6). A folder overlay without
    /// the property is protected, as every cache overlay was before the property.
    pub fn trust_protected(&self, name: &str) -> Result<bool> {
        Ok(self.overlay_props(name)?.trust != Some(crate::overlay::Trust::Readers))
    }

    /// Says why a line takes no cache of overlay `name` (folder `folder`) from the line `from`: the
    /// newest cache of that line on this platform was made with other key parts (`ours`).
    fn report_key_miss(&self, name: &str, folder: &str, from: &Source, uid: u32, key: &CacheKey) -> bool {
        let Source::Line(l) = from else { return false };
        let found = (|| -> Result<Option<(String, Option<String>, BTreeMap<String, String>)>> {
            let info = self.need_overlay(name)?;
            let orepo = self.overlay_repo(name)?;
            let Some(ol) = crate::overlay::find_overlay_line(&orepo.p.db, &info, l)? else { return Ok(None) };
            let Some(st) = orepo.p.db.state(&ol.head)? else { return Ok(None) };
            let allowed = uid == 0 || st.cache_shared || st.cache_by == Some(uid) || !self.trust_protected(name)?;
            let same_platform = st.cache_platform.as_deref().is_some_and(|p| !other_platform(Some(p)));
            Ok((ol.head != info.root && allowed && same_platform && !st.cache_key_parts.is_empty())
                .then_some((ol.head, st.cache_platform, st.cache_key_parts)))
        })();
        // A key that the admission check accepts (a portable cache of another place) is no difference.
        if let Ok(Some((id, platform, theirs))) = found {
            let differ = key_differences(&key.parts, &theirs);
            if !differ.is_empty() && !key.fits(platform.as_deref(), &theirs) {
                eprintln!(
                    "layr: {folder}: the cache of line {} is not taken (state {}): the key differs in {}",
                    l.name,
                    ids::short(&id),
                    differ.join(", ")
                );
                return true;
            }
        }
        false
    }

    /// The cache state of overlay `name` that a line of `uid` takes: the newest cache of the
    /// source line, or for a state the cache of the nearest ancestor (the state itself first):
    /// the newest cache saved with that state (`cache_of`), else the newest cache of the line that
    /// made it. A state imported from git has no line, so without `cache_of` the walk would reach
    /// an old state of some line and take its old cache.
    pub fn cache_source(&self, name: &str, from: &Source, uid: u32, key: &CacheKey) -> Result<Option<String>> {
        let info = self.need_overlay(name)?;
        let orepo = self.overlay_repo(name)?;
        let protected = self.trust_protected(name)?;
        if let Source::ExactState(wanted, target_line, expected) = from {
            let own_line = match self.p.db.line_by_id(target_line)? {
                Some(l) => crate::overlay::find_overlay_line(&orepo.p.db, &info, &l)?.map(|ol| ol.id),
                None => None,
            };
            for (id, of) in orepo.p.db.cache_states_known()? {
                if expected.is_some_and(|value| value != id.as_str()) {
                    continue;
                }
                let Some(cache) = orepo.p.db.state(&id)? else { continue };
                // The target's own saved cache is not a new remote candidate.
                if own_line.is_some()
                    && cache.line == own_line
                    && orepo.p.db.state_machine(&id)?.as_deref() == Some(self.p.store.machine.id.as_str())
                {
                    continue;
                }
                if !cache.cache_shared || !self.usable_cache(&orepo, &info.root, &id, uid, key, protected)? {
                    continue;
                }
                if of == *wanted {
                    return Ok(Some(id));
                }
                let Some(saved) = self.p.db.state(&of)? else { continue };
                if saved.kind != crate::model::StateKind::Auto || saved.parents.first().map(String::as_str) != Some(*wanted) {
                    continue;
                }
                // An automatic save can include unsaved changes. Only a matching source tree is safe.
                let head = self.state_src(wanted)?;
                let saved = match self.state_src(&of) {
                    Ok(saved) => saved,
                    Err(e) => {
                        eprintln!("layr: cache {} skipped: source state unavailable: {e:#}", ids::short(&id));
                        continue;
                    }
                };
                let mut different = false;
                for change in crate::changes::candidates(&head, &saved)? {
                    if crate::changes::really_changed(&head, &saved, &change)? {
                        different = true;
                        break;
                    }
                }
                if !different {
                    return Ok(Some(id));
                }
            }
            return Ok(None);
        }
        let of_line = |line_id: &str| -> Result<Option<String>> {
            let Some(line) = self.p.db.line_by_id(line_id)? else { return Ok(None) };
            let Some(ol) = crate::overlay::find_overlay_line(&orepo.p.db, &info, &line)? else { return Ok(None) };
            // If another machine moved this overlay line ahead of `ol.head`, prefer that newer head.
            let mut best = ol.head.clone();
            if let Some(foreign) = orepo.p.db.foreign_line_head(&ol.id, &orepo.p.store.machine.id)? {
                if foreign != best
                    && orepo.is_ancestor(&best, &foreign).unwrap_or(false)
                    && self.usable_cache(&orepo, &info.root, &foreign, uid, key, protected)?
                {
                    best = foreign;
                }
            }
            Ok(self.usable_cache(&orepo, &info.root, &best, uid, key, protected)?.then_some(best))
        };
        // The newest usable cache saved with each project state. `save --overlays` on a line with
        // no named change saves with an automatic state over the head: that cache counts for the
        // head too.
        let mut saved_with: std::collections::HashMap<String, String> = Default::default();
        // The project states that each usable cache state counts for.
        let mut counts_for: std::collections::HashMap<String, Vec<String>> = Default::default();
        for (id, of) in orepo.p.db.cache_states_known()? {
            if !self.usable_cache(&orepo, &info.root, &id, uid, key, protected)? {
                continue;
            }
            if let Some(st) = self.p.db.state(&of)? {
                if st.kind == crate::model::StateKind::Auto {
                    if let Some(parent) = st.parents.first() {
                        saved_with.entry(parent.clone()).or_insert_with(|| id.clone());
                        counts_for.entry(id.clone()).or_default().push(parent.clone());
                    }
                }
            }
            counts_for.entry(id.clone()).or_default().push(of.clone());
            saved_with.entry(of).or_insert(id);
        }
        let start = match from {
            Source::Line(l) => {
                if let Some(s) = of_line(&l.id)? {
                    // The line's own cache was built at an older head, and a protected line or a check
                    // runner (CI) saved a shared cache with the head itself: that one fits the head better.
                    // A user's cache of an unprotected line at the same head does not count (t14).
                    let shared = |id: &&String| orepo.p.db.state(id).ok().flatten().is_some_and(|st| st.cache_shared);
                    let at_head = saved_with
                        .get(&l.head)
                        .filter(shared)
                        .filter(|_| !counts_for.get(&s).is_some_and(|of| of.contains(&l.head)));
                    return Ok(Some(at_head.cloned().unwrap_or(s)));
                }
                l.head.clone()
            }
            Source::State(s) => s.to_string(),
            Source::ExactState(_, _, _) => unreachable!(),
        };
        const SEARCH: usize = 200;
        let mut seen = BTreeSet::new();
        let mut q = std::collections::VecDeque::from([start]);
        while let Some(id) = q.pop_front() {
            if seen.len() >= SEARCH || !seen.insert(id.clone()) {
                continue;
            }
            // The newest part saved with the state: a named save, a check or a CI job of it.
            if let Some(s) = saved_with.get(&id) {
                return Ok(Some(s.clone()));
            }
            let Some(rec) = self.p.db.state(&id)? else { continue };
            // The part that the state names on this overlay (`save -m`, slice 6): an unchanged
            // folder names a part saved with an older state.
            if let Some(part) = rec.parts.get(name) {
                if self.usable_cache(&orepo, &info.root, part, uid, key, protected)? {
                    return Ok(Some(part.clone()));
                }
            }
            if let Some(l) = &rec.line {
                if let Some(s) = of_line(l)? {
                    return Ok(Some(s));
                }
            }
            q.extend(rec.parents);
        }
        Ok(None)
    }

    /// The cache folders of `line` with no cache saved with its head: a cache in the working folder whose
    /// newest saved state on this line's overlay line was saved with another state, or no state was saved.
    /// `save --overlays` with no named change saves with an automatic state over the head: that counts, unless the
    /// save ran with no build (`set_unbuilt`). A damaged folder counts: the follow build repairs it first (the save
    /// refuses it until then).
    pub fn caches_behind_head(&self, line: &Line) -> Result<Vec<String>> {
        let w = self.working(line);
        let damaged = self.damaged_folders(line)?;
        let unbuilt = self.unbuilt_file(line).exists();
        let mut out = Vec::new();
        for (name, folder) in self.folder_overlays()? {
            if damaged.contains(&folder) {
                out.push(folder);
                continue;
            }
            if !self.cache_dir(line, &w, &folder).is_ok_and(|p| crate::fs::host().namespace.managed(&p)) {
                continue;
            }
            // An overlay that is not on this machine has no cache here to save, as for `has_overlay_here`. Before, it
            // failed each follow pass of a new clone ("project 'layr%folder-….macos-aarch64' not found", studio
            // 2026-11-26), and the release job stopped on "main does not follow the cloud".
            let Ok(orepo) = self.overlay_repo(&name) else { continue };
            let ol = crate::overlay::find_overlay_line(&orepo.p.db, &self.need_overlay(&name)?, line)?;
            let of = match ol {
                Some(ol) => orepo.p.db.state(&ol.head)?.and_then(|s| s.cache_of),
                None => None,
            };
            let saved = match of {
                _ if unbuilt => false,
                Some(of) if of == line.head => true,
                Some(of) => {
                    self.p.db.state(&of)?.is_some_and(|st| st.kind == StateKind::Auto && st.parents.first() == Some(&line.head))
                }
                None => false,
            };
            if !saved {
                out.push(folder);
            }
        }
        Ok(out)
    }

    /// Put the cache overlays into the new working folder `w` of `line` (made from `start`, or
    /// from the line `source`): each folder overlay whose folder the ignore rules ignore gets a
    /// writable snapshot of its cache state unless the state holds files there (it replaces an old
    /// cache of the state), and the line gets an
    /// overlay line at that state. Returns the folders that got a cache.
    /// Whether this machine has the overlay `name` of the cache folder `folder`; prints why not.
    fn has_overlay_here(&self, name: &str, folder: &str) -> bool {
        match self.overlay_repo(name) {
            Ok(_) => true,
            Err(e) => {
                eprintln!(
                    "layr: no cache for {folder}: overlay {name} is not on this machine ({e:#}); a trusted reader gets it at the next fetch"
                );
                false
            }
        }
    }

    pub fn take_caches(&self, ctx: &Ctx, line: &Line, start: &str, source: Option<&Line>, w: &Path) -> Result<Vec<String>> {
        let mut taken = Vec::new();
        for (name, folder, sid, placed) in self.place_caches(ctx, line, start, source, w, &self.working(line), true)? {
            let info = self.need_overlay(&name)?;
            let orepo = self.overlay_repo(&name)?;
            let _lock = orepo.p.lock_maintenance()?;
            let ol = self.ensure_build_line(&_lock, ctx, &orepo, &name, &info, line, &sid)?;
            // A line of the same name that an earlier line left starts again at the cache it takes.
            if ol.head != sid {
                let rec = captured_at(crate::overlay::overlay_move("line.create", &ol, &sid, Vec::new()), placed);
                orepo.commit_record(&_lock, ctx, rec)?;
            }
            taken.push(folder);
        }
        Ok(taken)
    }

    /// The caches of a folder `w` that only lives for one command (a check copy): as `take_caches`,
    /// without overlay lines, so the copy writes no record. Returns the folders that got a cache.
    pub fn copy_caches(
        &self,
        ctx: &Ctx,
        line: &Line,
        start: &str,
        w: &Path,
        at: &Path,
        probe: bool,
    ) -> Result<Vec<String>> {
        Ok(self.place_caches(ctx, line, start, None, w, at, probe)?.into_iter().map(|(_, folder, ..)| folder).collect())
    }

    /// The writable cache snapshots of `take_caches` in `w`: overlay name, folder, cache state and the time (ms) its copy
    /// began. The tracked files then get the source times of the placed caches (docs/cache-overlays.md, section 20).
    #[allow(clippy::too_many_arguments)]
    fn place_caches(
        &self,
        ctx: &Ctx,
        line: &Line,
        start: &str,
        source: Option<&Line>,
        w: &Path,
        at: &Path,
        probe: bool,
    ) -> Result<Vec<(String, String, String, i64)>> {
        let mut taken = Vec::new();
        // Only what this call places is in the line's folders now (a daemon thread serves many commands).
        PLACED.with(|p| p.borrow_mut().retain(|(id, _), _| *id != line.id));
        if self.p.is_overlay() {
            return Ok(taken);
        }
        // The receipts that the placed copies' admission checked; output without one gives no file an older time.
        let (mut receipts, mut backdate) = (Vec::new(), true);
        let (overlays, views) = (self.folder_overlays()?, self.view_cache_overlays()?);
        if overlays.is_empty() && views.is_empty() {
            return Ok(taken);
        }
        // The start state (its caches are read) and the source head stay for the command.
        let mut held = vec![start];
        held.extend(source.map(|s| s.head.as_str()));
        self.hold(self.pin(&held)?);
        let ignored = Rules::new(w);
        let (uid, gid) = self.owner_ids(line);
        // The folders of the caches of `main`, and of the views that the line's path holds.
        let mut folders = overlays;
        let (path, _) = self.cache_view_path(line)?;
        for (n, f, v) in views {
            if path.contains(&v) && !folders.iter().any(|(_, x)| *x == f) {
                folders.push((n, f));
            }
        }
        for (name, folder) in folders {
            // Versioned files win: a folder that the start state, the stage or a layer holds files in comes from them
            // (`cache_folder`). Otherwise the cache below replaces what the folder holds now: an old cache of the
            // state (`states/<id>@<folder>`, applied before), else the line would start with that stale copy.
            if !ignored.ignored(&folder, true) || !self.applies_in(&name, &folder, w)? {
                continue;
            }
            let Some(cache) = self.cache_folder(line, start, w, &folder)? else { continue };
            // This freshly materialized copy belongs to the command, not to a live build.
            self.cold_cache(&cache, at, CacheAccess::Prepared, uid, gid)?;
            // A machine that does not read the overlay (no key here yet) starts this folder cold.
            if !self.has_overlay_here(&name, &folder) {
                self.decided(line, &folder, Op::Take, Action::StartedCold, Cause::OverlayMissing);
                continue;
            }
            let from = match source {
                Some(s) => Source::Line(s),
                None => Source::State(start),
            };
            // The cache of the view of the line (docs/overlays.md section 1, caches per view), else of the
            // nearest view below it whose key fits, else of `main`. The view of `main` takes only the cache of
            // `main`.
            let mut found = None;
            let mut missing = false;
            for cand in self.cache_chain(line, &path, &folder)? {
                if !self.has_overlay_here(&cand, &folder) {
                    missing = true;
                    continue;
                }
                let key = self.cache_key_at(ctx, &cand, w, at, uid, probe)?;
                if let Some(sid) = self.cache_source(&cand, &from, uid, &key)? {
                    found = Some((cand, sid, key.tools));
                    break;
                }
            }
            let Some((name, sid, reader)) = found else {
                let key = self.cache_key_at(ctx, &name, w, at, uid, probe)?;
                let differs = self.report_key_miss(&name, &folder, &from, uid, &key);
                let cause = if differs { Cause::KeyMismatch } else if missing { Cause::OverlayMissing } else { Cause::NoDonor };
                self.decided(line, &folder, Op::Take, Action::StartedCold, cause);
                continue;
            };
            let orepo = self.overlay_repo(&name)?;
            orepo.hold(orepo.pin(&[sid.as_str()])?);
            if !cache_here(&orepo, &sid, &folder)? {
                self.decided(line, &folder, Op::Take, Action::StartedCold, Cause::Evicted);
                continue;
            }
            let _t =
                crate::trace::named(|| format!("take_caches {folder} of line {} from state {sid} (line {})", line.name, line.id));
            // A fast line keeps the tree in its cache root and shows it with a link (`fast_cache`).
            let fast = crate::fast_cache::root_for(self, line, w).is_some();
            let base = if fast { crate::fast_cache::ensure_root(self, line)? } else { w.to_path_buf() };
            let cp = fsutil::safe_join(&base, &folder)?;
            if cp.symlink_metadata().is_ok() {
                fsutil::remove_entry(&base, &folder)?;
            }
            if fast && fsutil::safe_join(w, &folder)?.symlink_metadata().is_ok() {
                fsutil::remove_entry(w, &folder)?;
            }
            fsutil::make_parents(&base, &folder, Some((uid, gid)))?;
            let placed = ids::now_ms();
            let uniform = crate::fs::cache(&orepo.state_root(&sid)?, &cp)?;
            let (source_owner, captured) = made_by(&orepo, &sid)?;
            crate::repo::give_cache_tree(&cp, uniform == layr_fs_core::OwnerLayout::Uniform, source_owner, uid, gid)?;
            if fast {
                crate::fast_cache::link(w, &folder, &cp, uid, gid)?;
            }
            crate::cache_limit::used(&orepo, &sid);
            // As in a take (`pull_caches`): sources that the copy saw with other bytes get a time after its save, and a
            // copy whose sources cannot be checked starts cold.
            match self.admit_supplied(line, &folder, &name, w, &cp, captured) {
                Ok(receipt) => receipts.extend(receipt),
                Err((problem, receipt)) => {
                    eprintln!("layr: cache {folder}: starts cold: source file times not set: {}", problem.detail);
                    // Its receipt still gives newer times, never older ones (`Pulled::Refused`).
                    if let Some(receipt) = receipt {
                        receipts.push(receipt);
                        backdate = false;
                    }
                    self.cold_cache(&cache, at, CacheAccess::Prepared, uid, gid)?;
                    self.journal(line, &folder, Op::Take, Action::StartedCold, None, |e| e.with(Some(&problem)));
                    continue;
                }
            }
            let writer = orepo.p.db.state(&sid)?.map(|st| st.cache_tools).unwrap_or_default();
            PLACED.with(|p| p.borrow_mut().insert((line.id.clone(), folder.clone()), (writer, reader)));
            taken.push((name, folder, sid, placed));
        }
        // The new files have the time of the checkout; the ones the caches were built from get their time back.
        if !taken.is_empty() {
            let newer_only = || backdate.then(Vec::new);
            if let Err(e) = crate::source_times::apply_receipts(w, &receipts.iter().collect::<Vec<_>>(), &newer_only) {
                eprintln!("warning: source file times of the caches not set: {e:#}");
                let not_set = |f: &String| self.decided(line, f, Op::SourceTimes, Action::TimesNotSet, Cause::TimesNotSet);
                taken.iter().for_each(|(_, f, ..)| not_set(f));
            }
        }
        Ok(taken)
    }

    /// Bring the caches of `from` into the line (`merge` of a line, docs/cache-overlays.md, section 5): each folder
    /// takes one whole cache, never a mix. The choice is made from the records and one bounded read of the live
    /// folder, before any file of the incoming cache is read:
    /// - a cold folder (absent, or only its marker and `.layr-times`) takes the incoming cache;
    /// - a folder whose saved cache already holds the incoming one stays;
    /// - a folder whose saved cache is older than the incoming one (an ancestor) or was made with another key takes
    ///   the incoming cache when nothing in it changed since that save and no process writes to it;
    /// - else the folder keeps its own cache (`Pulled::Kept`).
    /// The caller holds no project lock: each folder takes its cache overlay's lock only. Folders in `skip` keep their
    /// caches (a follow pass takes each folder from one line only).
    pub fn pull_caches(&self, ctx: &Ctx, line: &Line, from: &Source, skip: &BTreeSet<String>) -> Result<Vec<(String, Pulled)>> {
        let mut out = Vec::new();
        if self.p.is_overlay() {
            return Ok(out);
        }
        let source_head = match from {
            Source::Line(l) => l.head.clone(),
            Source::State(s) | Source::ExactState(s, _, _) => s.to_string(),
        };
        self.hold(self.pin(&[line.head.as_str(), source_head.as_str()])?);
        self.prepare_cache_locations(line)?;
        let w = self.working(line);
        let (uid, gid) = self.owner_ids(line);
        // The caches of `main`, and the caches of the views that the path of the line holds (docs/overlays.md
        // section 1, caches per view): a merge takes the cache of a view only in a line that shows it.
        let mut list = self.folder_overlays()?;
        let path: Vec<String> = self.layers(line)?.into_iter().map(|l| l.overlay).collect();
        for (n, f, v) in self.view_cache_overlays()? {
            if path.contains(&v) && self.owner_reads(&n, line.owner).unwrap_or(false) {
                list.push((n, f));
            }
        }
        for (name, folder) in list {
            if skip.contains(&folder) || !self.applies_in(&name, &folder, &w)? || !self.has_overlay_here(&name, &folder) {
                continue;
            }
            let Some(_cache) = self.cache_folder(line, &line.head, &w, &folder)? else { continue };
            let fast = crate::fast_cache::root_for(self, line, &w).is_some();
            let base = if fast { crate::fast_cache::ensure_root(self, line)? } else { w.clone() };
            let cp = fsutil::safe_join(&base, &folder)?;
            let populated = holds_output(&cp)?;
            let key = self.cache_key(ctx, &name, &w, uid)?;
            let info = self.need_overlay(&name)?;
            let orepo = self.overlay_repo(&name)?;
            let ours = crate::overlay::find_overlay_line(&orepo.p.db, &info, line)?;
            let ours = ours.map(|ol| placed_here(&orepo, ol, &info.root)).transpose()?;
            let head = ours.as_ref().map_or(info.root.clone(), |ol| ol.head.clone());
            let since = ours.as_ref().map(|ol| saved_at(&orepo, ol, &cp)).transpose()?.flatten();
            // A plain fetch takes only the records of a cache overlay: the cache comes now, and only when the folder
            // takes it by its record (a kept folder fetches nothing).
            let wanted = match from {
                Source::Line(l) => crate::overlay::find_overlay_line(&orepo.p.db, &info, l)?
                    .map(|ol| ol.head)
                    .filter(|id| !cache_readable(&orepo, id).unwrap_or(true))
                    .map(|id| self.pick(&orepo, &info.root, &head, &id, &key, &cp, populated.then_some(since)))
                    .transpose()?
                    .is_some_and(|pick| pick == Pick::Take)
                    .then_some(Some(*l)),
                Source::State(_) => (!populated).then_some(None),
                Source::ExactState(..) => None,
            };
            if let Some(source) = wanted {
                crate::store_remote::fetch_caches_on_demand(ctx, self, &source_head, source, true, Some(&folder));
            }
            // A key that differs is one candidate's: a follow pass tries the next (only the terminal says it).
            let Some(sid) = self.cache_source(&name, from, uid, &key)? else {
                self.report_key_miss(&name, &folder, from, uid, &key);
                continue;
            };
            // A cold folder restores its own cache when that one is newer and usable (an exact restore takes the state
            // it asked for).
            let own = !populated
                && !matches!(from, Source::ExactState(..))
                && head != info.root
                && (head == sid || orepo.is_ancestor(&sid, &head)?)
                && self.usable_cache(&orepo, &info.root, &head, uid, &key, self.trust_protected(&name)?)?;
            let sid = if own { head.clone() } else { sid };
            orepo.hold(orepo.pin(&[sid.as_str()])?);
            match self.pick(&orepo, &info.root, &head, &sid, &key, &cp, populated.then_some(since))? {
                Pick::Take => {}
                Pick::Current => {
                    out.push((folder, Pulled::Current));
                    continue;
                }
                Pick::Keep => {
                    out.push((folder, Pulled::Kept));
                    continue;
                }
            }
            if !cache_here(&orepo, &sid, &folder)? {
                continue;
            }
            let incoming = orepo.state_root(&sid)?;
            crate::cache_limit::used(&orepo, &sid);
            let (source_owner, captured) = made_by(&orepo, &sid)?;
            let wanted = self.provenance(&folder, &w, &w)?;
            let have = Provenance::read(&incoming);
            // Test only (tests/t301-merge-selects-caches.sh): `LAYR_TEST_CACHE_TAKE_FAIL=<folder>` fails its take here.
            anyhow::ensure!(
                std::env::var_os("LAYR_TEST_CACHE_TAKE_FAIL").is_none_or(|f| f != folder.as_str()),
                "cache {folder}: injected failure"
            );
            anyhow::ensure!(
                have.as_ref().is_some_and(|have| wanted.fits(have)),
                "cache {folder}: incoming cache has no compatible live provenance; output left intact"
            );
            // The tree's own marker, not only its record, must be allowed here: output of another place only when the
            // folder takes foreign output (`CacheKey::fits`).
            if !key.allow_foreign && have.as_ref().is_some_and(|have| have.location != wanted.location) {
                continue;
            }
            // One private copy next to the live folder, relocated there when it was built at another place (a
            // failing hook must not reset or damage the live output), then moved into place.
            let root = base.join(format!(".layr-cache-take-{}", ids::new_id()));
            std::fs::create_dir(&root)?;
            fsutil::chown_nofollow(&root, uid, gid)?;
            let staged = crate::repo::Temp::existing(root.clone())?;
            let path = fsutil::safe_join(&root, &folder)?;
            fsutil::make_parents(&root, &folder, Some((uid, gid)))?;
            let owners = crate::fs::cache(&incoming, &path)?;
            crate::repo::give_cache_tree(&path, owners == layr_fs_core::OwnerLayout::Uniform, source_owner, uid, gid)?;
            if have.as_ref() != Some(&wanted) {
                let tree = crate::tree::Tree::open(&root)?;
                let prune = self.overlay_props(&name)?.prune;
                let adapter = crate::cache_hook::adapter_for(prune.as_deref(), &fsutil::safe_join(&w, &folder)?);
                let setting = adapter.map(|a| a.spec().name).or(prune.as_deref());
                // A refused relocation takes nothing: the folder stays as it is, and the other folders go on.
                let writer = orepo.p.db.state(&sid)?.map(|st| st.cache_tools).unwrap_or_default();
                let (open, pair) = (|| tree.open_folder(&folder), (writer, key.tools.clone()));
                if let Some(problem) = relocate_copy(Ok(setting), &folder, &path, open, &wanted, uid, gid, &pair)? {
                    let action = if populated { Action::KeptLive } else { Action::StartedCold };
                    self.journal(line, &folder, Op::Take, action, None, |e| e.with(Some(&problem)));
                    // One candidate's: a follow pass tries the next for this folder (only the terminal says it).
                    eprintln!("layr: cache {folder}: not taken: its relocation failed; live output left intact");
                    continue;
                }
            }
            // The caller holds the line lock: the line's head stays, and a folder that became versioned is no cache.
            let now = self.line(&line.id)?;
            if self.cache_folder(&now, &now.head, &w, &folder)?.is_none() {
                return Err(error(ErrorKind::Failed, format!("error: {folder} holds files of the line's head; it is no cache")));
            }
            fsutil::make_parents(&base, &folder, Some((uid, gid)))?;
            // Files that the incoming cache saw with other bytes get a time after its save before the cache is
            // installed, so its build sees them: a failure later in this pull must not leave it looking current
            // (docs/cache-overlays.md, section 20). Older times wait for `apply_source_times`.
            let receipt = match self.admit_supplied(line, &folder, &name, &w, &path, captured) {
                Ok(receipt) => receipt,
                Err((problem, receipt)) => {
                    let detail = &problem.detail;
                    eprintln!("layr: cache {folder}: not taken: source file times not set: {detail}; live output left intact");
                    let action = if populated { Action::KeptLive } else { Action::StartedCold };
                    self.journal(line, &folder, Op::Take, action, None, |e| e.with(Some(&problem)));
                    out.push((folder, Pulled::Refused(receipt)));
                    continue;
                }
            };
            // The old output waits next to the folder until the overlay line moved; a failure leaves it there.
            let old = base.join(format!(".layr-cache-old-{}", ids::new_id()));
            {
                let _lock = orepo.p.lock_maintenance()?;
                let ol = self.ensure_build_line(&_lock, ctx, &orepo, &name, &info, line, &info.root)?;
                let ol = placed_here(&orepo, ol, &info.root)?;
                // A save of the folder, output written since the choice, or a build that runs now keeps it: the next
                // merge decides again.
                let unchanged = ol.head == head
                    && match populated {
                        true => saved_at(&orepo, &ol, &cp)?.is_some_and(|t| unchanged(&orepo, &head, &cp, t).unwrap_or(false)),
                        false => !holds_output(&cp)? && !writes_now(&cp)?,
                    };
                if !unchanged {
                    out.push((folder, Pulled::Kept));
                    continue;
                }
                // The old output moves aside whole and comes back when a later step fails; a crash between the two
                // moves leaves the folder absent, which the next take fills.
                if cp.symlink_metadata().is_ok() {
                    fsutil::rename_tree(&cp, &old)?;
                }
                let placed = (|| -> crate::db::PublishResult<()> {
                    fsutil::rename_tree(&path, &cp)?;
                    if fast {
                        crate::fast_cache::link(&w, &folder, &cp, uid, gid)?;
                    }
                    if ol.head != sid {
                        crate::overlay::move_overlay_line(&_lock, &orepo, ctx, TAKE_OP, &ol, &sid, Vec::new())?;
                    }
                    Ok(())
                })();
                if let Err(e) = placed {
                    let back = matches!(e, crate::db::CommitResolution::NotCommitted(_))
                        && (|| -> Result<()> {
                            if cp.symlink_metadata().is_ok() {
                                fsutil::rename_tree(&cp, &path)?;
                            }
                            if old.symlink_metadata().is_ok() {
                                fsutil::rename_tree(&old, &cp)?;
                            }
                            Ok(())
                        })()
                        .is_ok();
                    let e = anyhow::Error::from(e);
                    return Err(match back || old.symlink_metadata().is_err() {
                        true => e,
                        false => e.context(format!("cache {folder}: its old output is kept at {}", old.display())),
                    });
                }
            }
            if old.symlink_metadata().is_ok() {
                self.p.trash(&old)?;
            }
            self.after_overlay_move(ctx, &name);
            self.relocate_caches(line, std::slice::from_ref(&folder), &w, CacheAccess::Live)?;
            drop(staged);
            out.push((folder, Pulled::Taken(sid, receipt)));
            // Test only (tests/t301-merge-selects-caches.sh): the folder changes before the source times are set.
            crate::repo::save_barrier("taken")?;
        }
        Ok(out)
    }

    /// What a live cache folder at `cp`, whose overlay line is at `head`, does with the incoming cache `sid`
    /// (`pull_caches`). `populated`: the folder holds output, saved at `since` (`saved_at`). Reads the records and the
    /// folder's entries, never the incoming files.
    #[allow(clippy::too_many_arguments)]
    fn pick(
        &self,
        orepo: &Repo,
        root: &str,
        head: &str,
        sid: &str,
        key: &CacheKey,
        cp: &Path,
        populated: Option<Option<i64>>,
    ) -> Result<Pick> {
        let Some(since) = populated else { return Ok(Pick::Take) };
        let (Some(saved), Some(since)) = (orepo.p.db.state(head)?.filter(|_| head != root), since) else {
            return Ok(Pick::Keep);
        };
        let fits = key.fits(saved.cache_platform.as_deref(), &saved.cache_key_parts);
        if fits && (head == sid || orepo.is_ancestor(sid, head)?) {
            return Ok(Pick::Current);
        }
        let replaceable = !fits || orepo.is_ancestor(head, sid)?;
        Ok(if replaceable && unchanged(orepo, head, cp, since)? { Pick::Take } else { Pick::Keep })
    }

    /// After `pull_caches`: when a folder took a cache, the tracked files get the times that the taken caches saw
    /// (docs/cache-overlays.md, section 20), from the receipts that the take checked (`source_times::admit`), not the
    /// files in the folders now. A file gets an older time only when every cache folder of the line with output took a
    /// cache with a receipt or has a tool that does not compare that file by time (the overlay setting `timed-files`
    /// names the files it does, else its adapter): a folder that kept its own output may have been built from other
    /// bytes than its receipt says, so its tool's files with other bytes only get a newer time. The first folder
    /// that keeps all files from older times is logged, with the reason.
    pub fn apply_source_times(&self, ctx: &Ctx, line: &Line, pulled: &[(String, Pulled)]) {
        // The folders whose take checked a receipt: any other folder with output (kept, or taken from an older layr
        // without a receipt) may have been built from other bytes.
        let mut covered = Vec::new();
        let mut receipts = Vec::new();
        let mut refused = None;
        for (folder, p) in pulled {
            match p {
                Pulled::Taken(_, receipt) => {
                    covered.extend(receipt.as_ref().map(|_| folder));
                    receipts.extend(receipt);
                }
                // A refused cache's receipt gives newer times only.
                Pulled::Refused(receipt) => {
                    refused = refused.or(receipt.as_ref().map(|_| folder));
                    receipts.extend(receipt);
                }
                Pulled::Current | Pulled::Kept => {}
            }
        }
        // The folders that took a cache: a decision about all files is recorded for them.
        let taken: Vec<&String> = pulled.iter().filter(|(_, p)| matches!(p, Pulled::Taken(..))).map(|(f, _)| f).collect();
        if receipts.is_empty() || taken.is_empty() {
            return;
        }
        let w = self.working(line);
        // The files whose time the tool of a folder with output compares, by device and inode. Err: any, and why; an error, a folder that
        // names none (no setting, no adapter list) and a named path outside `w` count as such.
        let vetoed = |why: String| Problem::new(Cause::OlderTimesVetoed, why);
        let timed = |f: &String| -> std::result::Result<Vec<(u64, u64)>, Problem> {
            let text = |e: anyhow::Error| vetoed(format!("{e:#}"));
            if !holds_output(&self.cache_dir(line, &w, f).map_err(text)?).map_err(text)? {
                return Ok(Vec::new());
            }
            let path = fsutil::safe_join(&w, f).map_err(text)?;
            // The overlay that supplies the output declares the files, else names the adapter.
            let supplier = self.supplying_overlay(line, f).map_err(text)?;
            let declared = supplier.as_deref().map(|name| self.timed_files(name)).transpose().map_err(text)?.flatten();
            let files = match declared {
                Some(files) => files.iter().map(|p| w.join(p)).collect(),
                None => {
                    let prune = supplier.map(|name| self.overlay_props(&name)).transpose().map_err(text)?.and_then(|p| p.prune);
                    let adapter = crate::cache_hook::adapter_for(prune.as_deref(), &path)
                        .filter(|adapter| adapter.spec().gates.iter().any(|row| row.op == layr_adapter::Op::Timed));
                    let why = "it kept its output, and no overlay setting timed-files or adapter names the files its tool compares by time";
                    let adapter = adapter.ok_or_else(|| vetoed(why.into()))?;
                    // The tool that reads the folder next; its state's bytes are the writer's evidence (`timed`).
                    let reader = crate::cache_hook::reader_tools(ctx, adapter, &path, line.owner);
                    let permit = layr_adapter::gate(adapter.spec(), layr_adapter::Op::Timed, &reader, &reader)?;
                    adapter.timed(&permit, &path)?
                }
            };
            let inside = |p: &PathBuf| p.starts_with(&w) && p.components().all(|c| c != std::path::Component::ParentDir);
            if !files.iter().all(inside) {
                return Err(vetoed("its tool compares a file out of the line by time".into()));
            }
            // By device and inode (`apply_receipts`); one that is not there names no file.
            use std::os::unix::fs::MetadataExt;
            let mut ids = Vec::with_capacity(files.len());
            for p in &files {
                match std::fs::metadata(p) {
                    Ok(m) => ids.push((m.dev(), m.ino())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(vetoed(format!("{}: {e}", p.display()))),
                }
            }
            Ok(ids)
        };
        // The files that get newer times only; None: all files (a refused receipt, folders that cannot be listed).
        let newer_only = || {
            // `folder`: the folder that keeps all files from older times.
            let veto = |folder: &str, problem: Problem| {
                eprintln!(
                    "layr: source times: {folder}: {}; files with other bytes than a cache saw keep newer times",
                    problem.detail
                );
                self.journal(line, folder, Op::SourceTimes, Action::NewerTimes, None, |e| e.with(Some(&problem)));
                None
            };
            if let Some(f) = refused {
                return veto(f, vetoed("its cache was refused".into()));
            }
            let (folders, _) = match self.line_cache_paths(line) {
                Ok(paths) => paths,
                Err(e) => return veto(taken[0], vetoed(format!("the cache folders cannot be listed: {e:#}"))),
            };
            let mut files = Vec::new();
            for f in folders.iter().filter(|f| !covered.contains(f)) {
                match timed(f) {
                    Ok(more) => files.extend(more),
                    Err(problem) => return veto(f, problem),
                }
            }
            Some(files)
        };
        if let Err(e) = crate::source_times::apply_receipts(&w, &receipts, &newer_only) {
            eprintln!("warning: source file times of the caches not set: {e:#}");
            taken.iter().for_each(|f| self.decided(line, f, Op::SourceTimes, Action::TimesNotSet, Cause::TimesNotSet));
        }
    }

    /// The build hook (`warm`) for `folder` of `line`, as a follow pass runs it: the adapter of its overlay (the
    /// `prune` property names it) builds the project's standard commands into the folder as the line's owner, and
    /// removes what a build that succeeded no longer needs. A damaged folder is repaired first. The folder is marked
    /// damaged while the worker runs, so a save never takes output that a stopped build left (also when this process
    /// goes); the mark goes when the outcome says the folder is consistent. A decision that fell short goes to the
    /// journal. Never fails: returns whether the build ran to its end (a skipped or partial sweep leaves a consistent
    /// build worth saving), and whether its cleanup has nothing left to retry.
    pub fn warm_cache_folder(&self, ctx: &Ctx, line: &Line, folder: &str) -> (bool, bool) {
        if !self.repair_cache_folder(ctx, line, folder) {
            return (false, false);
        }
        let done = (|| -> Result<crate::cache_hook::Done> {
            let path = fsutil::safe_join(&self.working(line), folder)?;
            let (setting, _line) = (self.folder_prune(folder)?, self.prune_lock(line)?);
            let _t = crate::trace::named(|| format!("warm {folder} of line {}", line.name));
            // Under the line lock: a mark that another pass left since the repair above is not ours to clear.
            anyhow::ensure!(!self.damaged_folders(line)?.contains(folder), "marked damaged meanwhile; the next pass repairs it");
            // The overlay whose readers may see the decision, as it was when the build began.
            let scope = self.journal_scope(line, folder);
            // Marked only when a worker will start: a no-op stopped here leaves no mark that nothing could repair.
            let adapter = layr_adapter::resolve(crate::cache_hook::registered(), setting.as_deref(), &path);
            if self.owner_ids(line).0 != 0 && adapter.is_ok() {
                self.set_damaged(line, folder, true).context("cannot mark the folder damaged while it builds")?;
            }
            let done = self.run_hook(ctx, line, crate::cache_hook::Mode::Warm, setting, &path, crate::cache_hook::WARM_LIMIT);
            // The outcome decides, also for a worker that started without the mark above.
            self.set_damaged(line, folder, done.outcome.uncertain()).context("cannot record the state of the folder")?;
            let action = match &done.outcome {
                Outcome::Done { .. } | Outcome::Disabled(_) => return Ok(done),
                outcome if outcome.uncertain() => Action::MarkedDamaged,
                outcome if outcome.built() => Action::Built,
                _ => Action::NotBuilt,
            };
            let (adapter, restore, problem) = (done.adapter.clone(), done.outcome.restore(), done.outcome.problem());
            self.journal(line, folder, Op::Warm, action, Some(scope), |e| Entry { adapter, restore, ..e }.with(problem));
            Ok(done)
        })();
        match done {
            // A sweep that ran in part or not at all for a build that failed is to be retried; a skipped one removed
            // nothing and has nothing to retry.
            Ok(done) => (done.outcome.built(), !matches!(done.outcome, Outcome::Partial { .. } | Outcome::Failed { .. })),
            Err(e) => {
                eprintln!("layr: build {folder}: not built: {e:#}");
                (false, false)
            }
        }
    }

    /// The overlay whose readers may see a decision about `folder` of `line`: on a line in a view, the cache overlay
    /// of that view, where its saves go (a view's first build has none yet: unknown); else the overlay that supplies
    /// the folder. Err: no scope can be established.
    fn fact_scope(&self, line: &Line, folder: &str) -> Result<Option<String>> {
        // A line being made has its view as a hint only: its scope is not known yet.
        anyhow::ensure!(!self.cache_view_path(line)?.1, "the view of line {} is not recorded yet", line.name);
        let Some(view) = self.line_view_top(line)? else { return self.supplying_overlay(line, folder) };
        match self.view_cache_overlays()?.into_iter().find(|(_, f, v)| f == folder && *v == view) {
            Some((name, ..)) => Ok(Some(name)),
            None => bail!("the view of line {} has no cache of {folder} yet", line.name),
        }
    }

    /// Records a decision about `folder` of `line` with one reason.
    fn decided(&self, line: &Line, folder: &str, op: Op, action: Action, cause: Cause) {
        self.journal(line, folder, op, action, None, |e| Entry { cause: Some(cause), ..e });
    }

    /// After a merge landed in `line` (`landed`): a folder that kept its own output (none of `taken`) while the merge
    /// changed a file that a recipe of its name protects or reads (any adapter's: the change can remove the file that
    /// detected it) is named and journaled (`recipe.install-required`): its install may not fit. Nothing is installed.
    pub(crate) fn install_required(&self, line_id: &str, taken: &[String]) {
        let Some(changed) = LANDED.with(|l| l.borrow_mut().remove(line_id)).filter(|c| !c.is_empty()) else { return };
        let found = || -> Result<()> {
            let line = &self.line(line_id)?;
            let (w, (folders, _)) = (self.working(line), self.line_cache_paths(line)?);
            for f in folders.iter().filter(|f| !taken.contains(f)) {
                let (root, name) = f.rsplit_once('/').map_or(("", f.as_str()), |(root, name)| (root, name));
                let specs = crate::cache_hook::registered().iter().map(|a| a.spec()).filter(|spec| spec.folder == name);
                let files: Vec<&str> = specs
                    .filter_map(|spec| spec.recipe.as_ref())
                    .flat_map(|r| r.protect.iter().chain(r.inputs))
                    .copied()
                    .collect();
                let input = |path: &String| match root {
                    "" => files.contains(&path.as_str()),
                    _ => path.strip_prefix(root).and_then(|p| p.strip_prefix('/')).is_some_and(|rel| files.contains(&rel)),
                };
                let Some(path) = changed.iter().find(|path| input(path)) else { continue };
                if holds_output(&self.cache_dir(line, &w, f)?)? {
                    eprintln!("layr: {f}: install required: {path} changed, and the folder kept its own output");
                    self.decided(line, f, Op::Merge, Action::KeptLive, Cause::InstallRequired);
                }
            }
            Ok(())
        };
        if let Err(e) = found() {
            eprintln!("layr: the check for installs that a merge left behind failed: {e:#}");
        }
    }

    /// Records each way other than a clone in which the new blobs of the saved cache state `id` of `folder` of `line`
    /// got their bytes (`objstore::copied`).
    pub(crate) fn note_copies(&self, line: &Line, folder: &str, id: &str) {
        use layr_objects::{fsx::Fallback, fsx::Made, Ingest};
        for copied in crate::objstore::copied(id) {
            let cause = match copied {
                Ingest::Made(Made::Copy(Fallback::CrossDevice)) => Cause::CloneCrossDevice,
                Ingest::Made(_) => Cause::CloneUnsupported,
                Ingest::Streamed => Cause::Streamed,
            };
            self.decided(line, folder, Op::Save, Action::Copied, cause);
        }
    }

    /// Records a decision about `folder` of `line` (`cache_journal`). Its readers are those of `scope`, the overlay
    /// (root, name) that a long operation took when it began; None: the folder's overlay now (`journal_scope`). A
    /// decision without an overlay is not kept: no row is open to every project reader. `f` sets the other fields.
    fn journal(&self, line: &Line, folder: &str, op: Op, action: Action, scope: Option<Scope>, f: impl FnOnce(Entry) -> Entry) {
        let Some(entry) = Entry::new(&line.id, folder, op, action, None).map(f) else { return };
        match scope.unwrap_or_else(|| self.journal_scope(line, folder)) {
            Ok((root, name)) => note(&self.p, Entry { overlay: Some(name), overlay_root: Some(root), ..entry }),
            Err(e) => eprintln!("layr: cache decision not recorded ({e:#}): {}", entry.text()),
        }
    }

    /// The overlay whose readers may see a decision about `folder` of `line` (`fact_scope`): its root and name.
    fn journal_scope(&self, line: &Line, folder: &str) -> Scope {
        let name = self.fact_scope(line, folder)?.context("the folder has no cache overlay")?;
        Ok((self.need_overlay(&name)?.root, name))
    }

    /// The cache hook `mode` on the cache folder `path` of `line`, as its owner, with the scratch folder of the hooks
    /// (`hook_scratch`). Its log line is printed.
    fn run_hook(
        &self,
        ctx: &Ctx,
        line: &Line,
        mode: crate::cache_hook::Mode,
        setting: Option<String>,
        path: &Path,
        limit: std::time::Duration,
    ) -> crate::cache_hook::Done {
        let uid = self.owner_ids(line).0;
        let own = crate::cache_hook::owner_request(ctx, uid);
        let done = crate::cache_hook::run_mode(mode, setting.as_deref(), path, (uid, own), limit, &self.hook_scratch());
        if !done.log.is_empty() {
            let verb = if mode == crate::cache_hook::Mode::Warm { "build" } else { "repair" };
            eprintln!("layr: {verb} {}", done.log);
        }
        done
    }

    /// The caller must identify private preparation copies explicitly; live rejections never delete output.
    pub fn relocate_caches(&self, line: &Line, folders: &[String], root: &Path, access: CacheAccess) -> Result<()> {
        self.relocate_folders(line, folders, root, &self.working(line), access)
    }

    pub fn relocate_folders(
        &self,
        line: &Line,
        folders: &[String],
        root: &Path,
        working: &Path,
        access: CacheAccess,
    ) -> Result<()> {
        if self.p.is_overlay() {
            return Ok(());
        }
        let (uid, gid) = self.owner_ids(line);
        // A fast line keeps its cache trees apart, each shown by a link (`fast_cache`).
        let fast_root = crate::fast_cache::root_for(self, line, root);
        for folder in folders {
            let Some(cache) = self.cache_folder(line, &line.head, root, folder)? else { continue };
            if let Some(croot) = &fast_root {
                self.relocate_fast(line, folder, root, croot, working, access, uid, gid)?;
                continue;
            }
            let path = fsutil::safe_join(root, folder)?;
            let meta = path.symlink_metadata();
            if meta.as_ref().is_ok_and(|m| !m.is_dir()) {
                continue;
            }
            if meta.is_err() && access == CacheAccess::Live && root != working {
                continue; // Move preflight: establish missing caches only at the final location.
            }
            let tree = crate::tree::Tree::open(root)?;
            let wanted = self.provenance(folder, root, working)?;
            let have = tree.open_folder(folder).ok().and_then(|dir| Provenance::read_at(&dir));
            if have.as_ref() == Some(&wanted) {
                continue;
            }
            if access == CacheAccess::Live || !have.as_ref().is_some_and(|have| wanted.fits(have)) {
                self.cold_cache(&cache, working, access, uid, gid)?;
                // A folder without a marker only got its first one; output of another place started cold. A move's
                // preflight changes nothing (the move records the reset at the destination).
                if have.is_some() && !(access == CacheAccess::Live && root != working) {
                    self.decided(line, folder, Op::Relocate, Action::StartedCold, Cause::LocationMismatch);
                }
                continue;
            }
            // Only a compatible private preparation copy reaches this relocation path.
            let Some(setting) = self.relocation_for(line, folder, root, &path) else {
                self.cold_cache(&cache, working, access, uid, gid)?;
                continue;
            };
            let setting = setting.as_ref().map(Option::as_deref);
            let pair = placed(line, folder);
            if let Some(problem) = relocate_copy(setting, folder, &path, || tree.open_folder(folder), &wanted, uid, gid, &pair)? {
                eprintln!("layr: {folder}: relocation failed; starting cold");
                self.cold_cache(&cache, working, access, uid, gid)?;
                self.journal(line, folder, Op::Relocate, Action::StartedCold, None, |e| e.with(Some(&problem)));
            }
        }
        Ok(())
    }

    /// `relocate_folders` for the cache `folder` of fast line `line`, whose trees live under
    /// `croot`: the tree carries the provenance, the line a link to it. A plain folder at the path
    /// waits for `fast_cache::settle`; a missing one gets a cold tree; a tree without provenance
    /// (made by this line before provenance existed) gets it.
    #[allow(clippy::too_many_arguments)]
    fn relocate_fast(
        &self,
        line: &Line,
        folder: &str,
        root: &Path,
        croot: &Path,
        working: &Path,
        access: CacheAccess,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        let w = self.working(line);
        let tree_path = fsutil::safe_join(croot, folder)?;
        let wanted = self.provenance(folder, root, working)?;
        if !crate::fast_cache::is_link(&w, folder, &tree_path) {
            match fsutil::safe_join(&w, folder)?.symlink_metadata() {
                // A plain folder that a tool made at the path: as for a classic line, only a
                // private copy may replace it (a live build may write in it).
                Ok(m) if m.is_dir() => {
                    anyhow::ensure!(access == CacheAccess::Prepared, "cache {folder}: incompatible or missing location provenance; cannot exclude active builds; output left intact. Stop builds and remove the cache folder. Before rebuilding, declare this exact folder regenerable (a literal .layrattributes rule or the regenerable config list), then rerun Layr to establish cold output; a wildcard alone cannot initialize an absent folder");
                    fsutil::remove_entry(&w, folder)?;
                }
                Ok(_) => return Ok(()),
                Err(_) if access == CacheAccess::Live && root != working => return Ok(()),
                Err(_) => {}
            }
            return self.cold_fast(line, folder, &wanted, uid, gid);
        }
        // Through the folder's descriptor, as the other readers: a FIFO in place of the marker
        // must not block the command.
        let have = crate::fsutil::open_dir_nofollow(&tree_path).ok().and_then(|dir| Provenance::read_at(&dir));
        if have.as_ref() == Some(&wanted) {
            return Ok(());
        }
        let Some(have) = have else {
            let dir = crate::fsutil::open_dir_nofollow(&tree_path)?;
            return preserve_directory_mtime(&dir, || wanted.write(&dir, uid, gid));
        };
        anyhow::ensure!(access == CacheAccess::Prepared, "cache {folder}: incompatible or missing location provenance; cannot exclude active builds; output left intact. Stop builds and remove the cache folder. Before rebuilding, declare this exact folder regenerable (a literal .layrattributes rule or the regenerable config list), then rerun Layr to establish cold output; a wildcard alone cannot initialize an absent folder");
        let project_folder = fsutil::safe_join(root, folder)?;
        let Some(setting) = wanted.fits(&have).then(|| self.relocation_for(line, folder, root, &project_folder)).flatten() else {
            return self.cold_fast(line, folder, &wanted, uid, gid);
        };
        let setting = setting.as_ref().map(Option::as_deref);
        let (open, pair) = (|| crate::fsutil::open_dir_nofollow(&tree_path), placed(line, folder));
        let Some(problem) = relocate_copy(setting, folder, &tree_path, open, &wanted, uid, gid, &pair)? else { return Ok(()) };
        eprintln!("layr: {folder}: relocation failed; starting cold");
        self.cold_fast(line, folder, &wanted, uid, gid)?;
        self.journal(line, folder, Op::Relocate, Action::StartedCold, None, |e| e.with(Some(&problem)));
        Ok(())
    }

    /// A new empty cache tree for `folder` of fast line `line`, with its provenance and its link.
    /// An old tree goes first (a moved link keeps it, `fast_cache::free_tree`).
    fn cold_fast(&self, line: &Line, folder: &str, wanted: &Provenance, uid: u32, gid: u32) -> Result<()> {
        let w = self.working(line);
        let croot = crate::fast_cache::ensure_root(self, line)?;
        let tree_path = fsutil::safe_join(&croot, folder)?;
        if tree_path.symlink_metadata().is_ok() {
            crate::fast_cache::free_tree(self, line, &w, &tree_path)?;
        }
        crate::repo::make_cache(&croot, folder, uid, gid)?;
        let dir = crate::fsutil::open_dir_nofollow(&tree_path)?;
        wanted.write(&dir, uid, gid)?;
        crate::fast_cache::link(&w, folder, &tree_path, uid, gid)
    }

    /// The adapter setting that relocates the cache `folder` of `line` (at `project_folder` in `root`), as
    /// `relocation_setting` gives it; None when the folder's output may not come from another place
    /// (`cache_allows_foreign`), so the folder starts cold.
    fn relocation_for(&self, line: &Line, folder: &str, root: &Path, project_folder: &Path) -> Option<Result<Option<String>>> {
        let setting = self.relocation_setting(line, folder, project_folder);
        let adapter = |s: &Option<String>| crate::cache_hook::adapter_for(s.as_deref(), project_folder);
        let foreign = setting.as_ref().map_or(true, |s| self.cache_allows_foreign(folder, root, project_folder, adapter(s)));
        foreign.then_some(setting)
    }

    /// Use the settings of the part this line took, including a view-only cache or a fallback
    /// from a lower view (`supplying_overlay`).
    fn relocation_setting(&self, line: &Line, folder: &str, project_folder: &Path) -> Result<Option<String>> {
        let setting =
            self.supplying_overlay(line, folder)?.map(|name| self.overlay_props(&name)).transpose()?.and_then(|p| p.prune);
        if setting.as_deref().is_none_or(|name| name == "none") {
            Ok(crate::cache_hook::adapter_for(None, project_folder).map(|adapter| adapter.spec().name.to_owned()))
        } else {
            Ok(setting)
        }
    }

    /// The overlay whose part `folder` of `line` holds: the first of its cache chain (a view-only cache, or a fallback
    /// from a lower view) with a part on the line, else the folder overlay of `folder`. An empty overlay line supplied
    /// no output.
    fn supplying_overlay(&self, line: &Line, folder: &str) -> Result<Option<String>> {
        let (path, hinted) = self.cache_view_path(line)?;
        for name in self.cache_chain(line, &path, folder)? {
            // A copy of a view (`hint_view`) has no overlay lines: the first cache of its chain is the one it took.
            if hinted {
                return Ok(Some(name));
            }
            let info = self.need_overlay(&name)?;
            let orepo = self.overlay_repo(&name)?;
            if crate::overlay::find_overlay_line(&orepo.p.db, &info, line)?.is_some_and(|part| part.head != info.root) {
                return Ok(Some(name));
            }
        }
        self.folder_overlay_of(folder)
    }

    /// The overlays of the view of `line`, and whether they come from `hint_view`: the view of a line that
    /// `line new` makes is recorded with the line, and a copy of `layr try` has no line; until then the
    /// overlays are the hint.
    fn cache_view_path(&self, line: &Line) -> Result<(Vec<String>, bool)> {
        let path: Vec<String> = self.layers(line)?.into_iter().map(|l| l.overlay).collect();
        if !path.is_empty() {
            return Ok((path, false));
        }
        let hint = VIEW_HINT.with(|h| h.borrow().get(&line.id).cloned()).unwrap_or_default();
        let hinted = !hint.is_empty();
        Ok((hint, hinted))
    }

    /// The `prune` property of the folder overlay of `folder`. None: no overlay, or it names no adapter.
    fn folder_prune(&self, folder: &str) -> Result<Option<String>> {
        Ok(self.folder_overlay_of(folder)?.map(|name| self.overlay_props(&name)).transpose()?.and_then(|p| p.prune))
    }

    /// `admit_copy` for a copy that the overlay `name` supplies. A supplier that declares `timed-files=[]` has a tool
    /// that compares no file by time: its copy gives no times (no bump, no rows, no floor), and its folder counts as
    /// covered through that declaration (`apply_source_times`).
    /// A declaration that is no list of paths in the line times the supplier in full, and doctor names it.
    fn admit_supplied(&self, line: &Line, folder: &str, name: &str, w: &Path, cp: &Path, captured: i64) -> Admitted {
        let untimed = self.timed_files(name).unwrap_or_else(|_| {
            self.decided(line, folder, Op::SourceTimes, Action::NewerTimes, Cause::TimedInvalid);
            None
        });
        let cache_root = crate::fast_cache::root_for(self, line, w);
        admit_copy(w, cp, captured, untimed.is_some_and(|files| files.is_empty()), cache_root.as_deref())
    }

    /// The files of the line that the tool of a folder compares by time, as the overlay `name` that supplies its
    /// output declares them (`overlay.<name>.timed-files`, paths in the line; `[]`: none). None: no declaration.
    fn timed_files(&self, name: &str) -> Result<Option<Vec<String>>> {
        let Some(value) = self.overlay_setting(&name, "timed-files")? else { return Ok(None) };
        let files: Vec<String> =
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("overlay.{name}.timed-files is no list of paths"))?;
        for f in &files {
            anyhow::ensure!(
                !f.is_empty() && fsutil::check_rel(f).is_ok(),
                "overlay.{name}.timed-files names {f:?}, no path in the line"
            );
        }
        Ok(Some(files))
    }

    /// Repairs `folder` of `line` when an interrupted build left it damaged (`CacheAdapter::repair`); it stays
    /// marked (and saves skip it) until the repair succeeds. A build alone cannot tell a whole folder from one with
    /// missing files. A save and the follow build call it first. Returns whether the folder is whole.
    pub(crate) fn repair_cache_folder(&self, ctx: &Ctx, line: &Line, folder: &str) -> bool {
        let whole = (|| -> Result<bool> {
            // Marks that cannot be read count as damage: the folder is not whole.
            if !self.damaged_folders(line).context("the damaged marks cannot be read")?.contains(folder) {
                return Ok(true);
            }
            // The line lock is held while the hook runs. The project (store) lock is not: no caller holds it here.
            let (setting, _line) = (self.folder_prune(folder)?, self.prune_lock(line)?);
            let root = self.working(line);
            let tree = crate::tree::Tree::open(&root)?;
            let provenance = self.provenance(folder, &root, &root)?;
            anyhow::ensure!(
                Provenance::read_at(&tree.open_folder(folder)?).as_ref() == Some(&provenance),
                "missing or incompatible location provenance; output left intact"
            );
            let path = fsutil::safe_join(&root, folder)?;
            let scope = self.journal_scope(line, folder);
            let done = self.run_hook(ctx, line, crate::cache_hook::Mode::Repair, setting, &path, crate::cache_hook::HOOK_LIMIT);
            let adapter = done.adapter.clone();
            // Only a repair that ran makes the folder whole (its cleanup may have failed: a partial one); a disabled one (the
            // hook off) keeps the mark.
            if !matches!(done.outcome, Outcome::Done { .. } | Outcome::Partial { .. }) {
                let (restore, problem) = (done.outcome.restore(), done.outcome.problem());
                let more = |e| Entry { adapter, restore, ..e }.with(problem);
                self.journal(line, folder, Op::Repair, Action::MarkedDamaged, Some(scope), more);
                // A repair that changed nothing (the hook off, no adapter, a refusal before any change) leaves the folder as
                // it was, its provenance too: the next repair can run.
                let ours = tree.open_folder(folder).ok().filter(|dir| Provenance::read_at(dir).as_ref() == Some(&provenance));
                let changed = matches!(done.outcome, Outcome::Failed { restore: Restore::Confirmed | Restore::Uncertain, .. });
                if let Some(dir) = ours.filter(|_| changed) {
                    fsutil::unlink_at(&dir, PROVENANCE);
                    eprintln!("layr: repair {folder} failed; output is unknown and left intact. Stop builds and remove the cache folder, then rerun Layr to initialize cold output before rebuilding");
                }
                return Ok(false);
            }
            // A successful repair built output here, even when the installer replaced its directory.
            let (uid, gid) = self.owner_ids(line);
            tree.open_folder(folder)
                .and_then(|dir| provenance.write(&dir, uid, gid))
                .map_err(|e| anyhow::anyhow!("{e:#}; stop builds and remove the cache folder before rebuilding"))?;
            self.set_damaged(line, folder, false).context("cannot clear the damaged state")?;
            let cause = done.outcome.problem().map(|p| p.cause);
            self.journal(line, folder, Op::Repair, Action::Repaired, Some(scope), |e| Entry { adapter, cause, ..e });
            Ok(true)
        })();
        whole.unwrap_or_else(|e| {
            eprintln!("layr: repair {folder}: {e:#}");
            false
        })
    }

    /// The folder for the temporary copies of the cache hooks: on the store's volume, outside every work tree.
    fn hook_scratch(&self) -> PathBuf {
        self.p.work_dir().join("cache-hooks")
    }

    /// The lock of one line for the cache hook. The hooks of a line run one at a time. It is the line lock
    /// (`Project::line_lock`): a command that already holds it in this process takes it again without waiting.
    fn prune_lock(&self, line: &Line) -> Result<crate::store::LineLeaseSet> {
        self.p.line_lock(&line.id, &line.name)
    }

    /// The cache folders of `line` that an interrupted hook left damaged. A save skips them: a repair and a prune of
    /// the folder that succeed clear its mark.
    pub fn damaged_folders(&self, line: &Line) -> Result<BTreeSet<String>> {
        match std::fs::read(self.damaged_file(line)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// The mark of a followed line whose caches were saved with no build after its head moved (a local merge):
    /// `caches_behind_head` counts its cache folders, so the next follow pass builds and saves them.
    fn unbuilt_file(&self, line: &Line) -> PathBuf {
        self.p.meta_dir().join("line-locks").join(format!("{}.unbuilt", line.id))
    }

    pub fn set_unbuilt(&self, line: &Line, unbuilt: bool) -> Result<()> {
        let path = self.unbuilt_file(line);
        if unbuilt {
            return crate::fsutil::atomic_write(&path, line.head.as_bytes(), 0o600);
        }
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    fn damaged_file(&self, line: &Line) -> PathBuf {
        self.p.meta_dir().join("line-locks").join(format!("{}.damaged", line.id))
    }

    /// Marks `folder` damaged, or clears its mark. The caller holds the line's prune lock.
    fn set_damaged(&self, line: &Line, folder: &str, damaged: bool) -> Result<()> {
        let mut all = self.damaged_folders(line)?;
        let changed = if damaged { all.insert(folder.to_string()) } else { all.remove(folder) };
        if !changed {
            return Ok(());
        }
        let path = self.damaged_file(line);
        if all.is_empty() {
            let gone = |e: std::io::Error| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e.into()) };
            return std::fs::remove_file(&path).or_else(gone);
        }
        crate::fsutil::atomic_write(&path, &serde_json::to_vec(&all)?, 0o600)
    }

    /// Free the caches of the lines whose work is now in `into` (docs/cache-overlays.md, section 22): `sources`,
    /// or every line of this machine when None. A merge took their caches into `into` before, so the caches move
    /// instead of being copied. Returns the names of the freed lines, and a message for each line that an error
    /// kept. A line that is not merged, has unsaved changes or runs a build keeps its caches.
    pub fn free_merged_caches(&self, ctx: &Ctx, into: &Line, sources: Option<Vec<Line>>) -> (Vec<String>, Vec<String>) {
        let (mut freed, mut errors) = (Vec::new(), Vec::new());
        let sources = match sources.map(Ok).unwrap_or_else(|| self.lines()) {
            Ok(lines) => lines,
            Err(e) => return (freed, vec![format!("{e:#}")]),
        };
        for line in sources {
            let name = line.name.clone();
            match self.free_if_merged(ctx, into, line) {
                Ok(true) => freed.push(name),
                Ok(false) => {}
                Err(e) => errors.push(format!("caches of line '{name}' not freed: {e:#}")),
            }
        }
        (freed, errors)
    }

    /// `free_merged_caches` for one line. True when its caches were freed.
    fn free_if_merged(&self, ctx: &Ctx, into: &Line, line: Line) -> Result<bool> {
        let line = self.localize(line)?;
        if line.id == into.id || line.machine != self.p.store.machine.id || self.p.is_overlay() {
            return Ok(false);
        }
        // Only a merge into the line's target frees it: `line.<name>.upstream`, else `main` (docs/review.md). A merge
        // of main into a work line does not free the caches of main.
        let target = match self.p.config_value(&format!("line.{}.upstream", line.name))? {
            Some(serde_json::Value::String(name)) => name,
            _ => "main".to_string(),
        };
        if target != into.name || target == line.name {
            return Ok(false);
        }
        let w = self.working(&line);
        if !w.is_dir() {
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        if crate::views::of(self, &line).is_some() {
            return Ok(false);
        }
        // A line that lives on keeps its caches: a protected line, or a line that follows a remote branch.
        if self.policy().rule_for(&line.name).is_some() || crate::cmd::follow_engine::target(self, &line)?.is_some() {
            return Ok(false);
        }
        let folders = self.held_cache_folders(&line)?;
        if folders.is_empty() {
            return Ok(false);
        }
        // A line with no save of its own has no work to merge: a new line can build in its folder now.
        if self.p.db.line_states(&line.id, StateKind::Commit)?.is_empty() {
            return Ok(false);
        }
        if self.authorize_line(ctx, &line, crate::repo::LineOp::Manage).is_err() {
            return Ok(false);
        }
        let into = self.line(&into.id)?;
        self.hold(self.pin(&[line.head.as_str(), into.head.as_str()])?);
        if !crate::cmd::mergecmd::changes_contained(self, &into, &line.head)? {
            return Ok(false);
        }
        let crate::store::LockAttempt::Acquired(_line_lock) = self.p.try_line_lock(&line.id, &line.name)? else {
            return Ok(false);
        };
        if !crate::cmd::branch::unsaved_paths(self, &line)?.is_empty() {
            return Ok(false);
        }
        for (_, folder) in &folders {
            if writes_now(&fsutil::safe_join(&w, folder)?)? {
                return Ok(false);
            }
        }
        let _lock = self.p.lock_maintenance()?;
        if self.line(&line.id)?.head != line.head {
            return Ok(false);
        }
        for (name, folder) in &folders {
            // The folder first: when a later step fails, the saved state stays, and the next merge tries again.
            self.p.trash(&fsutil::safe_join(&w, folder)?)?;
            // The line on the overlay goes with its states: the overlay keeps no part for a line without its line
            // there (`history_kept`). `into` keeps what the merge took.
            if self.p.store.project_dir(&format!("{}%{name}", self.p.name))?.exists() {
                let info = self.need_overlay(name)?;
                let orepo = self.overlay_repo(name)?;
                let _olock = orepo.p.lock_maintenance()?;
                if let Some(ol) = crate::overlay::find_overlay_line(&orepo.p.db, &info, &line)? {
                    self.drop_overlay_lines(&_olock, ctx, &orepo, name, &[ol])?;
                }
            }
            self.apply_history(ctx, name)?;
        }
        Ok(true)
    }

    /// The cache overlays of `line` that hold something: files in the folder, or a saved state of the line.
    fn held_cache_folders(&self, line: &Line) -> Result<Vec<(String, String)>> {
        let w = self.working(line);
        let mut out = Vec::new();
        for (name, folder) in self.folder_overlays()? {
            let Some(info) = self.overlay_info(&name)? else { continue };
            // A folder overlay of no platform can hold files that no build makes again.
            if info.platform.is_none() {
                continue;
            }
            let files = std::fs::read_dir(fsutil::safe_join(&w, &folder)?).is_ok_and(|mut d| d.next().is_some());
            let saved = || -> Result<bool> {
                Ok(self.p.store.project_dir(&format!("{}%{name}", self.p.name))?.exists()
                    && crate::overlay::find_overlay_line(&self.overlay_repo(&name)?.p.db, &info, line)?
                        .is_some_and(|ol| ol.head != info.root))
            };
            if (files || saved()?) && self.folder_kind(line, &folder)? == FolderIn::Cache {
                out.push((name, folder));
            }
        }
        Ok(out)
    }
}

/// Relocates the private cache copy `path` of `folder` (its directory opened by `open`) to the place of `wanted`: the
/// old marker goes first, keeping the directory's time, then the adapter that `setting` names runs (`pair`: the tools
/// that wrote the copy and those of the line that takes it), and on success the new marker is published. A problem:
/// the relocation failed or was refused, and the copy is not to be used.
#[allow(clippy::too_many_arguments)]
fn relocate_copy(
    setting: std::result::Result<Option<&str>, &anyhow::Error>,
    folder: &str,
    path: &Path,
    open: impl Fn() -> Result<std::fs::File>,
    wanted: &Provenance,
    uid: u32,
    gid: u32,
    pair: &(Tools, Tools),
) -> Result<Option<Problem>> {
    use crate::cache_hook::Relocation;
    let dir = open()?;
    preserve_directory_mtime(&dir, || Ok(rustix::fs::unlinkat(&dir, PROVENANCE, rustix::fs::AtFlags::empty())?))?;
    let outcome = match setting {
        // Nothing to relocate (an adapter fails on a folder without its output).
        _ if !holds_output(path)? => Relocation::Reused { changed: false },
        Ok(setting) => {
            let done = crate::cache_hook::relocate(setting, path, &wanted.location.target, uid, pair);
            if !done.log.is_empty() {
                eprintln!("layr: relocate {}", done.log);
            }
            done.outcome
        }
        Err(e) => {
            eprintln!("layr: relocate {folder}: not relocated: {e:#}");
            Relocation::Cold(Problem::new(Cause::RelocationFailed, format!("{e:#}")))
        }
    };
    match outcome {
        Relocation::Reused { changed } => publish_relocated(&open()?, wanted, uid, gid, changed).map(|()| None),
        Relocation::Cold(problem) => Ok(Some(problem)),
    }
}

/// Whether the live cache folder `cp` holds nothing that its save `head` at `since` (ms, `saved_at`) lacks: no entry
/// written or changed since but a file with the bytes that the head's native tree has at its path
/// (`Changed::Written`), and no build that writes now (`writes_now`).
fn unchanged(orepo: &Repo, head: &str, cp: &Path, since: i64) -> Result<bool> {
    let saved = orepo.p.state_path(head);
    Ok(!crate::repo::folder_changed_since(cp, since, crate::repo::Changed::Written(&saved)) && !writes_now(cp)?)
}

/// Whether a process writes to the live cache folder `dir` now: a build that any adapter sees (`CacheAdapter::busy`,
/// whatever the folder's name), or any writer that `busy::writer_of` sees.
fn writes_now(dir: &Path) -> Result<bool> {
    Ok(crate::cache_hook::busy(dir) || crate::busy::writer_of(dir)?.is_some())
}

/// The record operation of a whole-folder take (`pull_caches`). An older layr recorded a union as `merge`.
const TAKE_OP: &str = "cache.take";

/// The key in the data of the record of a cache save (`commit`) or a new line (`line.create`) for the time (ms) the
/// capture or the copy of the folder began (`saved_at`).
const CAPTURED: &str = "captured";

/// Who made the cache state `sid` (unknown: None), and when it was captured (ms): its state's time, which is the
/// capture's start since the capture time was recorded (an older layr's is later, which only adds forward times).
/// Unknown: now.
fn made_by(orepo: &Repo, sid: &str) -> Result<(Option<u32>, i64)> {
    Ok(orepo.p.db.state(sid)?.map_or_else(|| (None, ids::now_ms()), |st| (st.cache_by, st.time)))
}

/// `rec`, the record of a cache save or a new line, with the time its capture or copy began.
pub(crate) fn captured_at(mut rec: crate::model::DraftRecord, started: i64) -> crate::model::DraftRecord {
    rec.data[CAPTURED] = started.into();
    rec
}

/// The overlay line `ol` at the head that this machine placed last (the root: none yet). A fetch moves `ol.head` to
/// another machine's head; the folder here still holds this machine's.
fn placed_here(orepo: &Repo, ol: Line, root: &str) -> Result<Line> {
    let here = &orepo.p.store.machine.id;
    let head = orepo.p.db.line_heads(&ol.id)?.into_iter().find(|(m, _)| m == here).map_or_else(|| root.to_owned(), |(_, h)| h);
    Ok(Line { head, ..ol })
}

/// The time after which a change in the live cache folder `cp` of the overlay line `ol` is output that its saved
/// cache lacks, from the record of this machine that put the head into the folder whole: the record's time for a take
/// (`cache.take`), which moves the copy into place just before; for a new line (`line.create`), the time its copy began
/// (`CAPTURED`; the record's time for an older layr); for a save (`commit`) of
/// this folder, whose head records the folder's own build location (a save-back of a check records the check's), the
/// time its capture began (`CAPTURED`): a build may write between the capture and the record, also before the lock
/// when the capture was prepared. None when no such record is among the newest ones, for a save of an older layr
/// (no capture time), or for another record (a union of an older layr kept files that no save has): the folder is
/// then kept.
fn saved_at(orepo: &Repo, ol: &Line, cp: &Path) -> Result<Option<i64>> {
    const RECENT: usize = 64;
    let here = &orepo.p.store.machine.id;
    let Some(record) = orepo.p.db.records(RECENT)?.into_iter().filter(|r| &r.machine == here).find(|r| {
        r.lines.get(&ol.id).is_some_and(|change| {
            change.after().is_some_and(|a| a.head == ol.head) && change.before().is_none_or(|b| b.head != ol.head)
        })
    }) else {
        return Ok(None);
    };
    Ok(match record.op.as_str() {
        TAKE_OP => Some(record.time),
        // A watcher can write into the new line's folder while its source times are set, before the record.
        "line.create" => Some(record.data.get(CAPTURED).and_then(serde_json::Value::as_i64).unwrap_or(record.time)),
        "commit" => {
            let built = orepo.p.db.state(&ol.head)?.and_then(|st| Provenance::parse(st.cache_key_parts.get("location")?.as_bytes()));
            let here = built.is_some_and(|built| Provenance::read(cp).is_some_and(|here| here.location == built.location));
            record.data.get(CAPTURED).and_then(serde_json::Value::as_i64).filter(|_| here)
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_folder_with_only_its_marker_goes_and_output_stays() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("layr-cache-marker-{}", crate::ids::new_id()));
        let (uid, gid) = (rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw());
        for folder in ["empty", "output"] {
            std::fs::create_dir_all(root.join(folder))?;
            let tree = crate::tree::Tree::open(&root)?;
            let dir = tree.open_folder(folder)?;
            let marker = Provenance { location: BuildLocation::new(&root, folder)?, mobility: CacheMobility::Portable };
            marker.write(&dir, uid, gid)?;
            assert!(!holds_output(&root.join(folder))?);
            let read = cold_marker(&dir).expect("a marker that parses");
            assert_eq!(read.as_ref(), Some(&marker));
            if folder == "output" {
                // A writer wins between the check and the retirement.
                std::fs::write(root.join(folder).join("built"), "build output")?;
                assert!(!retire_cold(&tree, folder, &dir, read, uid, gid)?);
                assert_eq!(Provenance::read_at(&dir), Some(marker));
                assert!(root.join(folder).join("built").is_file());
            } else {
                assert!(retire_cold(&tree, folder, &dir, read, uid, gid)?);
                assert!(!root.join(folder).exists());
            }
        }
        // A marker that does not parse, cannot be read or is no file keeps its folder; no marker is cold.
        let tree = crate::tree::Tree::open(&root)?;
        for (folder, make) in [("garbled", 0), ("unreadable", 1), ("fifo", 2), ("none", 3)] {
            std::fs::create_dir_all(root.join(folder))?;
            let marker = root.join(folder).join(PROVENANCE);
            match make {
                0 => std::fs::write(&marker, b"{")?,
                1 => {
                    std::fs::write(&marker, b"{}")?;
                    std::fs::set_permissions(&marker, std::os::unix::fs::PermissionsExt::from_mode(0o000))?;
                }
                2 => assert!(std::process::Command::new("mkfifo").arg(&marker).status()?.success()),
                _ => {}
            }
            let read = cold_marker(&tree.open_folder(folder)?);
            // Root reads a mode-000 file: there the unreadable case only parses as nothing.
            assert_eq!(read.is_some(), make == 3, "{folder}");
        }
        assert_eq!(std::fs::read(root.join("garbled").join(PROVENANCE))?, b"{");
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    use crate::overlay::folder_path;

    #[test]
    fn private_cold_cache_discards_unknown_output() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-cold-cache-{}", ids::new_id()));
        std::fs::create_dir(&root)?;
        let _cleanup = crate::repo::Temp::plain(root.clone());
        let store = crate::store::Store::open(&root.join("store"))?;
        if !crate::fs::host().namespace.supported(&store.root) {
            return Ok(());
        }
        let dir = store.project_dir("cold-cache")?;
        std::fs::create_dir_all(dir.join("meta/db"))?;
        let p = crate::store::Project {
            lease: Default::default(),
            store: &store,
            name: "cold-cache".into(),
            dir: dir.clone(),
            id: ids::new_id(),
            db: crate::db::Db::open(&crate::store::db_file(&dir))?,
        };
        let repo = Repo { restore_from_remote: true, p, ctx: None };
        let working = dir.join("working");
        std::fs::create_dir_all(working.join("target"))?;
        let working_cleanup = crate::repo::Temp::existing(working.clone())?;
        std::fs::write(working.join("target/unknown"), "old output")?;
        let cache = CacheFolder { root: &working, relative: "target", fast: None };
        repo.cold_cache(
            &cache,
            &working,
            CacheAccess::Prepared,
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        )?;
        assert!(!working.join("target/unknown").exists());
        assert_eq!(Provenance::read(&working.join("target")), Some(repo.provenance("target", &working, &working)?));
        working_cleanup.discard()?;
        Ok(())
    }

    fn location_key(workspace: &str, target: &str, mobility: CacheMobility) -> CacheKey {
        let provenance = Provenance { location: BuildLocation::new(Path::new(workspace), target).unwrap(), mobility };
        let parts = BTreeMap::from([("location".into(), serde_json::to_string(&provenance).unwrap())]);
        CacheKey { key: platform_key_of(&parts), parts, allow_foreign: true, tools: Default::default() }
    }

    #[test]
    fn cache_locations_require_both_absolute_workspace_and_target_identity() {
        let key = location_key("/lines/main", "target", CacheMobility::LocationBound);
        assert!(key.fits(Some(&key.key), &key.parts));
        for other in [
            location_key("/lines/new", "target", CacheMobility::LocationBound),
            location_key("/lines/main", "other-target", CacheMobility::LocationBound),
        ] {
            assert_ne!(key.key, other.key);
            assert!(!key.fits(Some(&other.key), &other.parts));
        }
        assert!(!key.fits(Some(&key.key), &BTreeMap::new()), "even an equal legacy key is cold");
        let malformed = BTreeMap::from([("location".into(), "{}".into())]);
        assert!(!key.fits(Some(&key.key), &malformed));
        assert!(BuildLocation::new(Path::new("relative"), "target").is_err());
    }

    #[test]
    fn provenance_resolution_rejects_every_cache_path_symlink() {
        let root = std::env::temp_dir().join(format!("layr-provenance-{}", crate::ids::new_id()));
        std::fs::create_dir_all(root.join("outside/target")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/target"), root.join("target")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("linked")).unwrap();
        let tree = crate::tree::Tree::open(&root).unwrap();
        for folder in ["target", "linked/target"] {
            assert!(tree.open_folder(folder).is_err(), "{folder} must not reach the marker writer");
        }
        assert!(!root.join("outside/target").join(PROVENANCE).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn provenance_validation_and_write_keep_the_resolved_descriptor() {
        let root = std::env::temp_dir().join(format!("layr-provenance-{}", crate::ids::new_id()));
        std::fs::create_dir_all(root.join("parent/target")).unwrap();
        std::fs::create_dir_all(root.join("outside/target")).unwrap();
        let tree = crate::tree::Tree::open(&root).unwrap();
        let dir = tree.open_folder("parent/target").unwrap();
        let provenance =
            Provenance { location: BuildLocation::new(&root, "parent/target").unwrap(), mobility: CacheMobility::LocationBound };
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        provenance.write(&dir, uid, gid).unwrap();
        assert_eq!(Provenance::read_at(&dir), Some(provenance.clone()));
        std::fs::rename(root.join("parent"), root.join("original")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("parent")).unwrap();
        provenance.write(&dir, uid, gid).unwrap();
        assert_eq!(Provenance::read(&root.join("original/target")), Some(provenance));
        assert!(!root.join("outside/target").join(PROVENANCE).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_marker_arriving_after_the_missing_check_is_never_replaced() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("layr-marker-race-{}", crate::ids::new_id()));
        std::fs::create_dir_all(root.join("target")).unwrap();
        let dir = crate::tree::Tree::open(&root).unwrap().open_folder("target").unwrap();
        let wanted =
            Provenance { location: BuildLocation::new(&root, "target").unwrap(), mobility: CacheMobility::LocationBound };
        let foreign = Provenance {
            location: BuildLocation::new(Path::new("/foreign"), "target").unwrap(),
            mobility: CacheMobility::LocationBound,
        };
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        assert!(Provenance::read_at(&dir).is_none());
        // A concurrent restore publishes its marker after the caller's check, before the write.
        foreign.write(&dir, uid, gid).unwrap();
        let marker = root.join("target").join(PROVENANCE);
        let bytes = std::fs::read(&marker).unwrap();
        let before = std::fs::metadata(&marker).unwrap();
        assert!(wanted.write(&dir, uid, gid).unwrap_err().to_string().contains("conflicting location provenance"));
        assert_eq!(std::fs::read(&marker).unwrap(), bytes);
        foreign.write(&dir, uid, gid).unwrap();
        let after = std::fs::metadata(&marker).unwrap();
        assert_eq!(before.ino(), after.ino(), "a matching marker is not rewritten");
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_eq!(std::fs::read_dir(root.join("target")).unwrap().count(), 1, "temporary files are removed");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relocation_counts_changed_output() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-relocation-times-{}", ids::new_id()));
        std::fs::create_dir(&root)?;
        let (uid, gid) = (rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw());
        for (folder, changed) in [("unchanged", false), ("stale", true)] {
            let path = root.join(folder);
            std::fs::create_dir(&path)?;
            let dir = std::fs::File::open(&path)?;
            let provenance = Provenance { location: BuildLocation::new(&root, folder)?, mobility: CacheMobility::Portable };
            fsutil::set_mtime(&dir, 10, 123)?;
            assert!(!crate::repo::folder_changed_since(&path, 20_000, crate::repo::Changed::Modified));
            publish_relocated(&dir, &provenance, uid, gid, changed)?;
            assert_eq!(Provenance::read_at(&dir), Some(provenance));
            assert_eq!(crate::repo::folder_changed_since(&path, 20_000, crate::repo::Changed::Modified), changed);
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn only_a_file_written_again_with_the_saved_bytes_is_no_change() -> Result<()> {
        use crate::repo::{folder_changed_since, Changed};
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, Instant};

        let root = std::env::temp_dir().join(format!("layr-written-again-{}", ids::new_id()));
        let (live, saved) = (root.join("live"), root.join("saved"));
        let mtime = |path: &Path, seconds| fsutil::set_mtime(&std::fs::File::open(path)?, seconds, 0);
        for dir in [&live, &saved] {
            std::fs::create_dir_all(dir.join("d"))?;
            std::fs::write(dir.join("d/x"), "same")?;
            std::fs::write(dir.join("t"), "top")?;
            std::fs::write(dir.join("d/h"), "linked")?;
            std::fs::hard_link(dir.join("d/h"), dir.join("d/h2"))?;
            mtime(&dir.join("d/h"), 10)?;
            mtime(&dir.join("d"), 10)?;
        }
        let ctime_ms = |path: &Path| -> Result<i64> {
            let m = std::fs::metadata(path)?;
            Ok(m.ctime() * 1_000 + m.ctime_nsec() / 1_000_000)
        };
        // The last setup change in live was to d. Wait until the filesystem can stamp later changes past it.
        let since = ctime_ms(&live.join("d"))? + 1;
        let probe = saved.join("t");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            std::fs::write(&probe, "top")?;
            let observed = ctime_ms(&probe)?;
            if observed >= since {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "fixture ctime {observed} did not reach cutoff {since}");
            std::thread::sleep(Duration::from_millis(1));
        }
        let write_recent = |path: &Path, bytes: &str| {
            std::fs::write(path, bytes)?;
            mtime(path, since / 1_000 + 1)
        };
        let changed = || folder_changed_since(&live, since, Changed::Written(&saved));
        let unsaved = || folder_changed_since(&live, since, Changed::Written(&root.join("none")));
        // An inherited ACL or a filesystem without the metadata operations cannot prove a rewrite equivalent.
        let check_rewrite = |paths: &[&str], why: &str| -> Result<()> {
            #[cfg(target_os = "linux")]
            let unverified = paths.iter().try_fold(false, |unverified, path| -> Result<bool> {
                use rustix::io::Errno;
                let metadata = |dir: &Path| -> Result<_> {
                    let f = std::fs::File::open(dir.join(path))?;
                    match (rustix::fs::flistxattr_query(&f), rustix::fs::ioctl_getflags(&f)) {
                        (Ok(0), Ok(flags)) => Ok(Some(flags)),
                        (Ok(_) | Err(Errno::NOTSUP), Ok(_) | Err(Errno::NOTTY | Errno::NOTSUP)) => Ok(None),
                        (Err(err), _) | (_, Err(err)) => Err(err.into()),
                    }
                };
                Ok(unverified || !matches!((metadata(&live)?, metadata(&saved)?), (Some(l), Some(s)) if l == s))
            })?;
            #[cfg(not(target_os = "linux"))]
            let unverified = {
                let _ = paths;
                false
            };
            assert_eq!(changed(), unverified, "{why} (metadata unverified: {unverified})");
            Ok(())
        };
        assert!(!changed() && !unsaved(), "nothing changed");
        std::fs::write(live.join(crate::source_times::FILE), "local receipt")?;
        assert!(!changed(), "a receipt that is present on only one side is not build output");
        std::fs::remove_file(live.join("t"))?;
        assert!(changed() && unsaved(), "a file deleted at the top, with and without the saved tree");
        write_recent(&live.join("t"), "top")?;
        check_rewrite(&["t"], "the saved bytes written again at the top")?;
        mtime(&live.join("d/x"), 10)?;
        assert!(changed(), "a new inode time alone is a change");
        mtime(&saved.join("d/x"), 10)?;
        check_rewrite(&["t", "d/x"], "a new inode time with the saved time and bytes (a build linked it again)")?;
        std::fs::write(live.join("d/x"), "diff")?;
        mtime(&live.join("d/x"), 10)?;
        assert!(changed(), "other bytes with the saved time");
        write_recent(&live.join("d/x"), "same")?;
        check_rewrite(&["t", "d/x"], "the saved bytes written again")?;
        assert!(unsaved(), "no saved tree: any write is a change");
        std::fs::hard_link(live.join("d/x"), root.join("link"))?;
        assert!(changed(), "a second link");
        std::fs::hard_link(saved.join("d/x"), root.join("saved-link"))?;
        assert!(changed(), "the saved link count, but a name outside the folder");
        std::fs::remove_file(root.join("link"))?;
        std::fs::remove_file(root.join("saved-link"))?;
        mtime(&live.join("d/h"), 10)?;
        check_rewrite(&["t", "d/x", "d/h"], "both names of a file with two links, each the saved one's")?;
        for (bytes, why) in [("diff", "other bytes"), ("longer", "another length")] {
            write_recent(&live.join("d/x"), bytes)?;
            assert!(changed(), "{why}");
        }
        write_recent(&live.join("d/x"), "same")?;
        std::fs::remove_file(saved.join("d/x"))?;
        assert!(changed(), "no saved file");
        std::fs::write(saved.join("d/x"), "same")?;
        check_rewrite(&["t", "d/x", "d/h"], "the saved file is back")?;
        std::fs::write(live.join("d/y"), "new")?;
        std::fs::remove_file(live.join("d/y"))?;
        assert!(changed(), "a folder with the saved names and a new time that is not the saved folder (here a copy)");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn output_detection_ignores_only_the_exact_root_marker() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-output-marker-{}", ids::new_id()));
        std::fs::create_dir_all(root.join("nested"))?;
        let old = |path: &Path| fsutil::set_mtime(&std::fs::File::open(path)?, 10, 0);
        old(&root.join("nested"))?;
        std::fs::write(root.join(PROVENANCE), "metadata")?;
        old(&root)?;
        assert!(!crate::repo::folder_changed_since(&root, 20_000, crate::repo::Changed::Modified));
        for path in [root.join("nested").join(PROVENANCE), root.join(format!("{PROVENANCE}.tmp")), root.join("output")] {
            std::fs::write(&path, "output")?;
            old(path.parent().unwrap())?;
            assert!(crate::repo::folder_changed_since(&root, 20_000, crate::repo::Changed::Modified), "{} is output", path.display());
            std::fs::remove_file(&path)?;
            old(path.parent().unwrap())?;
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn only_explicit_portability_on_both_sides_allows_another_location() {
        let key = location_key("/work", "target", CacheMobility::Portable);
        let other = location_key("/lines/new", "build", CacheMobility::Portable);
        assert!(key.fits(Some(&other.key), &other.parts));
        let bound = location_key("/work", "target", CacheMobility::LocationBound);
        assert!(!key.fits(Some(&bound.key), &bound.parts));
        assert!(!bound.fits(Some(&key.key), &key.parts));
        assert!(!key.fits(Some(&key.key), &BTreeMap::new()));
        for location in [
            BuildLocation { workspace: "relative".into(), target: "relative/target".into() },
            BuildLocation { workspace: "/work".into(), target: "/foreign/target".into() },
            BuildLocation { workspace: "/work".into(), target: "/work/../foreign".into() },
        ] {
            let malformed = Provenance { location, mobility: CacheMobility::Portable };
            let parts = BTreeMap::from([("location".into(), serde_json::to_string(&malformed).unwrap())]);
            assert!(!key.fits(Some(&key.key), &parts), "portable provenance still requires a valid location");
        }
    }

    #[test]
    fn folder_paths_and_cache_names() {
        assert_eq!(folder_path("target/").unwrap(), "target");
        assert_eq!(folder_path("web/node_modules").unwrap(), "web/node_modules");
        for bad in ["", "/abs", "a/../b", "./x", ".git", ".git/x", "a//b"] {
            assert!(folder_path(bad).is_err(), "{bad}");
        }
        assert_eq!(cache_overlay_name("target", "macos-aarch64"), "target.macos-aarch64");
        assert_eq!(cache_overlay_name("web/node_modules", "linux-x86_64"), "web.node_modules.linux-x86_64");
        let odd = cache_overlay_name("a b/c", "linux-x86_64");
        assert!(odd.starts_with("folder-") && odd.ends_with(".linux-x86_64"), "{odd}");
        let platform = format!("platform={}", crate::model::cache_platform());
        assert_eq!(cache_props().describe(), ["history=last", "quiet", "merge=union-theirs", &platform, "trust=protected"]);
    }

    #[test]
    fn a_copy_with_output_and_no_receipt_is_not_admitted() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-admit-copy-{}", std::process::id()));
        let (w, cp) = (root.join("w"), root.join("copy"));
        std::fs::create_dir_all(&w)?;
        std::fs::create_dir_all(&cp)?;
        std::fs::write(cp.join(PROVENANCE), "{}")?;
        assert_eq!(admit_copy(&w, &cp, 0, false, None).map_err(|(e, _)| e)?, None, "only a marker: nothing to check");
        std::fs::write(cp.join("out"), "built")?;
        let e = admit_copy(&w, &cp, 0, false, None).unwrap_err().0.to_string();
        assert!(e.contains("records no source file times"), "{e}");
        assert!(admit_copy(&w, &cp, 0, true, None).is_err(), "a supplier that compares no file by time needs its receipt too");
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn an_unknown_toolchain_is_no_difference() {
        let parts = |t: &str, env: &str| {
            let mut parts = location_key("/work", "target", CacheMobility::LocationBound).parts;
            parts.extend([("toolchain".to_string(), t.to_string()), ("env:CC".to_string(), env.to_string())]);
            parts
        };
        assert!(key_differences(&parts("aa", "x"), &parts("-", "x")).is_empty(), "root without rustc");
        assert_eq!(key_differences(&parts("aa", "x"), &parts("bb", "x")), ["toolchain"]);
        assert_eq!(key_differences(&parts("-", "x"), &parts("-", "y")), ["env:CC"]);
        let mut theirs = parts("aa", "x");
        theirs.insert("toolchain:pnpm".into(), "-".into());
        assert_eq!(key_differences(&parts("aa", "x"), &theirs), ["toolchain:pnpm"], "a donor of an unknown pnpm");
        assert_eq!(key_differences(&theirs, &theirs), ["toolchain:pnpm"], "two unknown versions of pnpm");
        theirs.insert("toolchain:pnpm".into(), "bb".into());
        assert!(key_differences(&theirs, &theirs).is_empty(), "one known version");
        let ours = CacheKey {
            key: platform_key_of(&parts("aa", "x")),
            parts: parts("aa", "x"),
            allow_foreign: true,
            tools: Default::default(),
        };
        let base = crate::model::cache_platform();
        assert!(ours.fits(Some(&format!("{base}-0123456789abcdef")), &parts("-", "x")));
        assert!(!ours.fits(Some("plan9-mips-0123456789abcdef"), &parts("aa", "x")), "another platform");
        assert!(!ours.fits(Some(&base), &BTreeMap::new()), "an older state compares its whole key");
    }

    #[test]
    fn the_platform_key_names_the_key_files_and_their_content() {
        let w = std::env::temp_dir().join(format!("layr-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&w);
        std::fs::create_dir_all(&w).unwrap();
        let base = crate::model::cache_platform();
        assert_eq!(platform_key_of(&file_parts(&w, &[])), base);
        let files = vec!["Cargo.lock".to_string(), "rust-toolchain.toml".to_string()];
        let missing = platform_key_of(&file_parts(&w, &files));
        assert!(missing.starts_with(&format!("{base}-")) && missing.len() == base.len() + 17);
        std::fs::write(w.join("Cargo.lock"), "a").unwrap();
        let one = platform_key_of(&file_parts(&w, &files));
        assert_ne!(one, missing, "content counts");
        assert_eq!(one, platform_key_of(&file_parts(&w, &files)), "the key is stable");
        std::fs::write(w.join("Cargo.lock"), "b").unwrap();
        assert_ne!(one, platform_key_of(&file_parts(&w, &files)));
        assert!(!other_platform(Some(&base)));
        assert!(!other_platform(Some(&one)));
        assert!(!other_platform(None), "an old state names no platform");
        assert!(other_platform(Some("plan9-mips")));
        assert!(other_platform(Some(&format!("{base}x-0011"))));
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn legacy_foreign_platform_overlay_without_platform_is_skipped_on_save_overlays() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-legacy-foreign-{}", ids::new_id()));
        std::fs::create_dir_all(&root)?;
        let root = std::fs::canonicalize(&root)?;
        let result = (|| -> Result<()> {
            let caller = crate::ctx::Caller::from_uid(rustix::process::getuid().as_raw());
            let mut ctx = Ctx {
                store: crate::store::Store::open(&root)?,
                caller,
                cwd: root.clone(),
                env: Default::default(),
                out: std::cell::RefCell::new(Box::new(std::io::sink())),
                author: Default::default(),
                captures: Default::default(),
            };
            let run = |ctx: &Ctx, args: &[&str]| -> Result<()> {
                let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
                let code = crate::cmd::run(ctx, &owned)?;
                anyhow::ensure!(code == 0, "command {args:?} exited with {code}");
                Ok(())
            };
            run(&ctx, &["init", "p", "-q"])?;
            ctx.cwd = root.join("projects/p/lines/main");
            run(&ctx, &["line", "new", "work", "-q"])?;
            let work_dir = root.join("projects/p/lines/work");
            ctx.cwd = work_dir.clone();

            let host = crate::model::cache_platform();
            let foreign = if host.starts_with("macos-") { "linux-x86_64" } else { "macos-aarch64" };
            let legacy_name = format!("foo.{foreign}");

            // Create a legacy folder overlay WITHOUT `platform=` (simulating an older layr),
            // before any host-platform overlay exists, then remove its local overlay project
            // directory so it is absent locally (exact attar reproduction).
            {
                let repo = Repo::open(&ctx, "p")?;
                let lock = repo.p.lock_maintenance()?;
                let legacy_props = Props {
                    history: Some(1),
                    quiet: true,
                    merge: MergeKind::UnionTheirs,
                    prune: None,
                    platform: None,
                    trust: Some(crate::overlay::Trust::Protected),
                    secret_index: true,
                };
                crate::overlay::create::make_overlay(
                    &lock,
                    &ctx,
                    &repo,
                    &legacy_name,
                    &[],
                    Mode::Follow,
                    false,
                    &legacy_props,
                    Some("foo"),
                    None,
                    None,
                    None,
                )?;
                // While present locally, it is NOT skipped.
                assert!(!repo.skip_absent_legacy_foreign_overlay(&legacy_name, None));
            }
            let legacy_dir = ctx.store.project_dir(&format!("p%{legacy_name}"))?;
            crate::fs::remove(&legacy_dir)?;
            assert!(!legacy_dir.exists());

            // Now absent locally: `folder_overlays()` and `folder_overlay_of("foo")` skip it cleanly.
            {
                let repo = Repo::open(&ctx, "p")?;
                assert!(repo.folder_overlays()?.is_empty(), "absent legacy foreign overlay should be skipped");
                assert_eq!(repo.folder_overlay_of("foo")?, None);
            }

            // Mark `foo` regenerable, initialize a local `foo/` cache, and run `layr save --overlays`:
            // must succeed and create the host-platform overlay instead of crashing with
            // `fatal: project 'p%foo.<foreign>' not found`.
            std::fs::write(work_dir.join(".gitignore"), "foo/\n")?;
            std::fs::write(work_dir.join(".layrattributes"), "foo regenerable\n")?;
            run(&ctx, &["add", ".gitignore", ".layrattributes"])?;
            run(&ctx, &["save", "-m", "init", "-q"])?;
            {
                let repo = Repo::open(&ctx, "p")?;
                let line = repo.p.db.line_by_name("work")?.ok_or_else(|| anyhow::anyhow!("work line"))?;
                repo.initialize_missing_caches(&line)?;
                std::fs::write(work_dir.join("foo/artifact.o"), b"built")?;
            }
            run(&ctx, &["save", "--overlays", "-q"])?;

            let repo = Repo::open(&ctx, "p")?;
            let host_name = format!("foo.{host}");
            assert_eq!(repo.folder_overlay_of("foo")?.as_deref(), Some(host_name.as_str()));
            assert_eq!(repo.overlay_props(&host_name)?.platform.as_deref(), Some(host.as_str()));
            Ok(())
        })();
        let _ = crate::fs::remove(&root);
        result
    }
}
