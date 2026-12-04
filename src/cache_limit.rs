//! The byte limit of the cache storage of a project on this machine (docs/cache-overlays.md, "Byte limit of cache
//! storage"). The object store of each cache overlay, with its state folders, holds every cache that the records keep:
//! `history` bounds the states of a line, and nothing bounded the bytes. When the cache storage of the project here is
//! over the limit, `layr gc` and the hourly pass of the service drop the local copy of the caches that were used last
//! longest ago, until it fits. A dropped cache keeps its record: a command that takes it fetches it from a store
//! remote, or the folder starts cold. The newest cache of each line with a working folder here stays, and so does a
//! cache that a running command pinned.
use crate::cache_journal::Action;
use crate::repo::Repo;
use crate::store::Project;
use anyhow::{Context, Result};
use layr_adapter::Cause;
use layr_objects::{Id, Node, Store};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Project config key: a size (`50G`, `800M`, a number of bytes), or `off`.
pub(crate) const KEY: &str = "cache.local-limit";
/// The limit without a setting: 50 GiB.
pub(crate) const DEFAULT: u64 = 50 << 30;
/// The service checks a project at most once in this time.
const PERIOD_MS: i64 = 3_600_000;
/// Passes of one run: an estimate counts the file sizes of the trees, and a cold blob takes fewer bytes on disk.
const PASSES: usize = 4;

/// The limit that `value` sets: None for `off` or 0.
pub(crate) fn parse(value: &serde_json::Value) -> Result<Option<u64>> {
    let bad = || anyhow::anyhow!("{KEY} is a size such as 50G, 800M or a number of bytes, or off");
    let bytes = match value {
        serde_json::Value::Number(n) => n.as_u64().ok_or_else(bad)?,
        serde_json::Value::String(text) if text.trim() == "off" => 0,
        serde_json::Value::String(text) => parse_size(text).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    Ok((bytes > 0).then_some(bytes))
}

/// `50G`, `50GiB`, `800M`, `1T`, `4096`: binary units; K, M, G and T.
pub(crate) fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number.parse().ok()?;
    let shift = match unit.trim().to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return None,
    };
    number.checked_mul(1u64 << shift)
}

/// The limit of the project `repo`: its setting, else `DEFAULT`. A setting that does not parse counts as the default.
pub(crate) fn limit(repo: &Repo) -> Option<u64> {
    match repo.p.config_value(KEY).ok().flatten() {
        Some(value) => parse(&value).unwrap_or(Some(DEFAULT)),
        None => Some(DEFAULT),
    }
}

fn use_dir(p: &Project) -> std::path::PathBuf {
    p.meta_dir().join("cache-used")
}

/// Note that a command took the cache state `id` of the cache overlay `orepo` now: the limit drops the caches that
/// were used last longest ago first. A failure only loses the note.
pub(crate) fn used(orepo: &Repo, id: &str) {
    if !crate::model::is_uuid(id) {
        return;
    }
    let dir = use_dir(&orepo.p);
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(id);
    let touched = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).and_then(|file| {
        file.set_modified(std::time::SystemTime::now())?;
        Ok(())
    });
    let _ = touched;
}

/// The last use of a cache state in milliseconds: its note (`used`), else the time of its save.
fn last_use(p: &Project, id: &str, saved: i64) -> i64 {
    let noted = std::fs::metadata(use_dir(p).join(id))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    noted.max(saved)
}

/// Bytes on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Allocated(pub u64);

/// Bytes of file content (the sizes of blobs), whatever they take on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Logical(pub u64);

/// The disk bytes of the cache storage of the project here: the object stores and the state folders of all its cache
/// overlays, each extent once, also when a state, a hot blob, another overlay or a live line shares it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Footprint {
    Measured {
        /// Data at known places on disk, each place once.
        located: Allocated,
        /// Data without a disk location (inline, compressed or unplaced FIEMAP data), at its length, once per file of
        /// each snapshot: an upper bound of its disk bytes.
        unlocated: Allocated,
    },
    /// The scan of a folder failed: no bound.
    Unknown(String),
}

/// How a footprint compares with the limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
    Under,
    Over(Allocated),
    /// Only an upper estimate, or nothing known, is over the limit: no cache is dropped on that.
    Uncertain,
}

impl Footprint {
    fn fit(&self, limit: u64) -> Fit {
        match self {
            Self::Measured { located, .. } if located.0 > limit => Fit::Over(*located),
            Self::Measured { located, unlocated } if located.0.saturating_add(unlocated.0) <= limit => Fit::Under,
            Self::Measured { .. } | Self::Unknown(_) => Fit::Uncertain,
        }
    }
}

/// One cache overlay of the project.
struct Overlay<'a> {
    name: String,
    repo: Repo<'a>,
}

/// What a run did, or would do with `dry`.
pub(crate) struct Report {
    pub limit: u64,
    pub before: Footprint,
    /// The file bytes that only the dropped states named: the planner's estimate, not freed disk.
    pub estimate: Logical,
    /// Measured again after the states went; none for a dry run.
    pub after: Option<Footprint>,
    /// Overlay and state of each cache that went (would go).
    pub dropped: Vec<(String, String)>,
    /// Overlays that a running command used: they stay for the next run.
    pub busy: Vec<String>,
}

impl Report {
    /// Worth a line: something went (would go), the limit may be crossed and nothing went for that, or the live
    /// caches alone stay over it.
    pub(crate) fn notable(&self) -> bool {
        !self.dropped.is_empty() || self.before.fit(self.limit) == Fit::Uncertain || self.over_after()
    }

    /// Over the limit after the run: measured again, or (a dry run that would drop nothing) as before. What stays is
    /// live: only a higher limit helps.
    pub(crate) fn over_after(&self) -> bool {
        let left = match &self.after {
            Some(after) => after,
            None if self.dropped.is_empty() => &self.before,
            None => return false,
        };
        matches!(left.fit(self.limit), Fit::Over(_))
    }
}

/// The cache overlays of `repo` that have a project here.
fn overlays<'a>(repo: &Repo<'a>) -> Result<Vec<Overlay<'a>>> {
    let mut out = Vec::new();
    for name in repo.overlay_names()? {
        if !repo.cache_data_overlay(&name)? || !repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.try_exists()? {
            continue;
        }
        let orepo = repo.overlay_repo(&name).with_context(|| format!("open cache overlay {name}"))?;
        out.push(Overlay { name, repo: orepo });
    }
    Ok(out)
}

/// One scan of the object store and the state folders of every overlay (the accounting of `layr du --store`).
fn measure(repo: &Repo, overlays: &[Overlay]) -> Footprint {
    use crate::fs::accounting::{AllocationPart, Disappearance};
    let parts: Vec<AllocationPart> = overlays
        .iter()
        .flat_map(|o| [crate::objstore::dir(&o.repo.p), o.repo.p.dir.join("states"), o.repo.p.dir.join("deltas")])
        // A state that a command drops during the scan is gone, not an error.
        .map(|path| AllocationPart { path, disappearance: Disappearance::Ignore })
        .collect();
    let report = match crate::fs::host().accounting.allocations(&repo.p.store.root, &parts) {
        Ok(report) => report,
        Err(error) => return Footprint::Unknown(format!("{error:#}")),
    };
    let mut total = report.shared;
    for (part, space) in parts.iter().zip(report.parts) {
        match space {
            Ok(space) => total += space.own + space.sole,
            Err(error) => return Footprint::Unknown(format!("{}: {error:#}", part.path.display())),
        }
    }
    let unlocated = report.unlocated.min(total);
    Footprint::Measured { located: Allocated(total - unlocated), unlocated: Allocated(unlocated) }
}

/// A cache state that the limit may drop.
struct Candidate {
    used: i64,
    overlay: usize,
    id: String,
    /// The blobs of its tree and their sizes.
    blobs: HashSet<Id>,
}

/// The cache states of the overlay `o` (index `at`) that may go, with their blobs, and the number of kept states
/// that name each blob of the overlay with its size.
fn candidates(
    repo: &Repo,
    o: &Overlay,
    at: usize,
    lines: &[crate::model::Line],
    counts: &mut References,
) -> Result<Vec<Candidate>> {
    let Some(info) = repo.overlay_info(&o.name)? else { return Ok(Vec::new()) };
    let db = &o.repo.p.db;
    // The pins of commands that are gone keep nothing.
    crate::free::release_dead_pins(&o.repo.p)?;
    // The active cache head(s) of each line whose working folder is here: the folder is a clone of it
    // (including this machine's local head in `line_heads` and the part named by `line.head`, so active
    // live caches are never evicted even when a single large cache exceeds `cache.local-limit`).
    let mut live: BTreeSet<String> = BTreeSet::from([info.root.clone()]);
    for line in lines {
        if repo.working(line).exists() {
            if let Some(ol) = crate::overlay::find_overlay_line(db, &info, line)? {
                live.insert(ol.head);
                if let Ok(heads) = db.line_heads(&ol.id) {
                    if let Some((_, local_head)) = heads.into_iter().find(|(m, _)| m == &o.repo.p.store.machine.id) {
                        live.insert(local_head);
                    }
                }
            }
            if let Ok(Some(st)) = repo.p.db.state(&line.head) {
                if let Some(part) = st.parts.get(&o.name) {
                    live.insert(part.clone());
                }
            }
        }
    }
    let store = if crate::objstore::exists(&o.repo.p) { Some(crate::objstore::open_existing(&o.repo.p)?) } else { None };
    let blobs_of = |id: &str| -> Result<Option<(HashSet<Id>, HashMap<Id, u64>)>> {
        let Some(store) = &store else { return Ok(None) };
        let Some(refs) = store.state_ref(id)? else { return Ok(None) };
        Ok(Some(tree_blobs(store, &refs.tree)?))
    };
    // Every kept state with objects here names its blobs: a blob goes only with the last of them.
    for id in db.kept_state_ids()? {
        if let Some((_, sizes)) = blobs_of(&id)? {
            for (blob, size) in sizes {
                counts.entry((at, blob)).or_insert((0, size)).0 += 1;
            }
        }
    }
    let mut out = Vec::new();
    for (id, time) in db.cache_limit_candidates()? {
        if live.contains(&id) {
            continue;
        }
        let Some(state) = db.state(&id)? else { continue };
        if state.kind == crate::model::StateKind::Auto {
            continue;
        }
        let objects = blobs_of(&id)?;
        if objects.is_none() && !o.repo.p.has_state(&id) {
            continue;
        }
        let blobs = objects.map(|(blobs, _)| blobs).unwrap_or_default();
        out.push(Candidate { used: last_use(&o.repo.p, &id, time), overlay: at, id, blobs });
    }
    Ok(out)
}

/// The references of kept states to each blob of an overlay (`(overlay, blob)`), with the blob's size.
type References = HashMap<(usize, Id), (u32, u64)>;

/// Take away the references of one state of the overlay `overlay` to `blobs`: the sizes of the blobs whose last
/// reference that was.
fn release(references: &mut References, overlay: usize, blobs: &HashSet<Id>) -> u64 {
    let mut frees = 0;
    for blob in blobs {
        if let Some((count, size)) = references.get_mut(&(overlay, *blob)) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                frees += *size;
            }
        }
    }
    frees
}

/// The file blobs below the tree `root` and their sizes.
fn tree_blobs(store: &Store, root: &Id) -> Result<(HashSet<Id>, HashMap<Id, u64>)> {
    let (mut blobs, mut sizes, mut seen) = (HashSet::new(), HashMap::new(), HashSet::new());
    let mut pending = vec![*root];
    while let Some(tree) = pending.pop() {
        if !seen.insert(tree) {
            continue;
        }
        for entry in store.get_tree(&tree)?.entries {
            match entry.node {
                Node::Dir { tree } => pending.push(tree),
                Node::File { blob, size } => {
                    blobs.insert(blob);
                    sizes.insert(blob, size);
                }
                Node::Symlink { .. } => {}
            }
        }
    }
    Ok((blobs, sizes))
}

/// Bring the cache storage of `repo` under its limit (`limit`). With `dry`, only report what would go. With `wait`,
/// wait for the locks of each overlay (`layr gc`); else an overlay that a command uses stays for the next run.
/// None: no limit, or no cache overlay here. Caches go only while a measured footprint is over the limit.
pub(crate) fn enforce(repo: &Repo, dry: bool, wait: bool) -> Result<Option<Report>> {
    let Some(limit) = limit(repo) else { return Ok(None) };
    let all = overlays(repo)?;
    if all.is_empty() {
        return Ok(None);
    }
    let mut footprint = measure(repo, &all);
    let mut report =
        Report { limit, before: footprint.clone(), estimate: Logical(0), after: None, dropped: Vec::new(), busy: Vec::new() };
    let lines = repo.lines()?;
    let mut gone: BTreeSet<(usize, String)> = BTreeSet::new();
    for _ in 0..PASSES {
        let Fit::Over(current) = footprint.fit(limit) else { break };
        // The estimate of what each cache frees: the sizes of the blobs that no other kept state names.
        let mut counts = HashMap::new();
        let mut list = Vec::new();
        for (at, o) in all.iter().enumerate() {
            list.extend(
                candidates(repo, o, at, &lines, &mut counts)?.into_iter().filter(|c| !gone.contains(&(at, c.id.clone()))),
            );
        }
        list.sort_by(|a, b| (a.used, &a.id).cmp(&(b.used, &b.id)));
        // The references before the choice: the estimate counts a blob when the states that went held its last ones.
        let mut held = counts.clone();
        let mut freed = 0u64;
        let mut picked = Vec::new();
        for c in list {
            if current.0.saturating_sub(freed) <= limit {
                break;
            }
            let frees = release(&mut counts, c.overlay, &c.blobs);
            freed += frees;
            // A folder whose bytes are unknown (it may share every extent): drop it alone, then measure again.
            let unknown = frees == 0 && all[c.overlay].repo.p.has_state(&c.id);
            picked.push(c);
            if unknown {
                break;
            }
        }
        // A cache whose blobs all stay (newer caches that stay name them) and that has no folder frees nothing: it
        // stays. Two caches that share a blob both go when the blob must.
        let mut chosen: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        let mut blobs_of: HashMap<(usize, String), HashSet<Id>> = HashMap::new();
        for c in picked {
            let frees = all[c.overlay].repo.p.has_state(&c.id)
                || c.blobs.iter().any(|blob| counts.get(&(c.overlay, *blob)).is_some_and(|(count, _)| *count == 0));
            if std::env::var_os("LAYR_TRACE").is_some() {
                eprintln!("trace cache limit: {} {} used {} frees {frees}", all[c.overlay].name, c.id, c.used);
            }
            if frees {
                chosen.entry(c.overlay).or_default().push(c.id.clone());
                blobs_of.insert((c.overlay, c.id), c.blobs);
            }
        }
        if chosen.is_empty() {
            break;
        }
        let before = report.dropped.len();
        for (at, ids) in chosen {
            let o = &all[at];
            let dropped = if dry {
                ids
            } else {
                match drop_caches(&o.repo, &ids, wait)? {
                    Some(dropped) => dropped,
                    None => {
                        report.busy.push(o.name.clone());
                        continue;
                    }
                }
            };
            for id in dropped {
                if let Some(blobs) = blobs_of.get(&(at, id.clone())) {
                    report.estimate.0 += release(&mut held, at, blobs);
                }
                report.dropped.push((o.name.clone(), id.clone()));
                gone.insert((at, id));
            }
        }
        // Nothing went (every overlay was busy): the next run tries again.
        if report.dropped.len() == before {
            break;
        }
        if dry {
            // A dry run frees nothing: the estimate is its answer.
            break;
        }
        footprint = measure(repo, &all);
    }
    if !dry {
        // Over the limit by an upper estimate or an unknown measure: no cache went for that (docs section 25).
        if footprint.fit(limit) == Fit::Uncertain {
            let cause = if matches!(footprint, Footprint::Unknown(_)) { Cause::LimitUnreadable } else { Cause::LimitUncertain };
            let names = all.iter().map(|o| o.name.as_str());
            crate::cache_journal::note_storage(repo, names, crate::cache_journal::Op::Limit, Action::Withheld, cause);
        }
        report.after = Some(footprint);
        for o in &all {
            forget_notes(&o.repo.p);
        }
    }
    report.busy.sort();
    report.busy.dedup();
    Ok(Some(report))
}

/// Remove the use notes of the states that are not kept.
fn forget_notes(p: &Project) {
    let Ok(kept) = p.db.kept_state_ids() else { return };
    let Ok(entries) = std::fs::read_dir(use_dir(p)) else { return };
    for entry in entries.flatten() {
        if !kept.contains(entry.file_name().to_string_lossy().as_ref()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Drop the local copy of the cache states `ids` of the cache overlay `orepo`: their folders, their objects, and the
/// packed objects that only they named. Their records stay. A state that a reader pinned stays: the states are
/// reserved first (`Db::reserve_trees`), and a reader that pins one later is refused until it is gone. The object store
/// is pruned with the exclusive lease, as `objstore::maintain` does. Returns the states that went; None when a command
/// holds the overlay or its object store (without `wait`, also its lock).
fn drop_caches(orepo: &Repo, ids: &[String], wait: bool) -> Result<Option<Vec<String>>> {
    let p = &orepo.p;
    // The reservations of a command that stopped are finished first.
    crate::retention::drop_trees(orepo, &[])?;
    let Some(_preparation) = crate::objstore::try_preparation_exclusive(p)? else { return Ok(None) };
    let Some(_maintenance) = crate::objstore::maintenance_lock(p, !wait || p.holds_lock())? else { return Ok(None) };
    let _lock = if p.holds_lock() {
        None
    } else if wait {
        Some(p.lock_maintenance()?)
    } else {
        match p.try_lock()? {
            crate::store::LockAttempt::Acquired(lock) => Some(lock),
            crate::store::LockAttempt::Busy => return Ok(None),
        }
    };
    let holder = crate::free::self_holder();
    let reserved = p.db.reserve_trees(ids, &holder)?;
    let pruned = (|| -> Result<bool> {
        let store = if crate::objstore::exists(p) {
            match Store::try_open_for_prune(&crate::objstore::dir(p), layr_objects::Keying::Plain)? {
                Some(store) => Some(store),
                None => return Ok(false),
            }
        } else {
            None
        };
        let folders: Vec<String> = reserved.iter().filter(|id| p.has_state(id)).cloned().collect();
        p.delete_states(&folders);
        #[allow(unused_mut)]
        if let Some(mut store) = store {
            #[cfg(target_os = "macos")]
            {
                store.clone_hook = Some(crate::sys::apfs_unseal_fd);
            }
            let mut keep = p.db.kept_state_ids()?;
            for id in &reserved {
                keep.remove(id);
            }
            let mapped = crate::gitpack::mapped_blobs(p)?;
            let plan = store.plan_maintenance_keeping(&keep, &mapped, &[], layr_objects::store::MaintenanceLimit::UNLIMITED)?;
            if let Some(what) = plan.damaged.first() {
                eprintln!("warning: cache limit: {}: objects that cannot be read stay: {what} (see layr fsck)", p.name);
            }
            store.prune_planned(&plan)?;
            store.compact_packs(&keep, &mapped).context("compact the packs of the dropped caches")?;
            store.finish_prune()?;
        }
        Ok(true)
    })();
    // What went, also after an error: a state is gone when it has no folder and no objects here.
    let objects = crate::objstore::exists(p).then(|| crate::objstore::open_existing(p)).transpose();
    let mut gone = Vec::new();
    if let Ok(objects) = &objects {
        for id in &reserved {
            let held = objects.as_ref().is_some_and(|store| store.state_ref(id).map_or(true, |r| r.is_some()));
            if !p.has_state(id) && !held {
                gone.push(id.clone());
            }
        }
    }
    drop(objects);
    p.db.release_trees(&reserved, &gone, &holder)?;
    Ok(pruned?.then_some(gone))
}

/// The hourly pass of the service for a project (`objstore::periodic`): at most once an hour, it brings the cache
/// storage under the limit without waiting for a lock, and logs what went.
pub(crate) fn periodic(repo: &Repo) {
    let stamp = repo.p.meta_dir().join("cache-limit-checked");
    let now = crate::ids::now_ms();
    let last = std::fs::read_to_string(&stamp).ok().and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    if now.saturating_sub(last) < PERIOD_MS {
        return;
    }
    #[cfg(feature = "overlayfs")]
    let backend = crate::overlayfs::NonBlocking::new();
    let result = enforce(repo, false, false);
    #[cfg(feature = "overlayfs")]
    if backend.contended() {
        return;
    }
    let _ = crate::fsutil::atomic_write(&stamp, now.to_string().as_bytes(), 0o600);
    match result {
        Ok(Some(report)) if report.notable() => eprintln!("layr: {}: {}", repo.p.name, summary(&report, false)),
        Ok(_) => {}
        Err(error) => eprintln!("layr: cache limit ({}): {error:#}", repo.p.name),
    }
}

fn footprint_text(footprint: &Footprint) -> String {
    let size = crate::byte_size::human_size;
    match footprint {
        Footprint::Measured { located, unlocated } if unlocated.0 == 0 => size(located.0),
        Footprint::Measured { located, unlocated } => {
            format!("{} (and up to {} without a disk location)", size(located.0), size(unlocated.0))
        }
        Footprint::Unknown(error) => format!("unknown ({error})"),
    }
}

/// One line about a run: `cache storage 61.2 GiB here, over the limit 50.0 GiB (cache.local-limit): dropped 3 cache
/// state(s) used longest ago (their own files 9.1 GiB), now 47.9 GiB`. The footprint counts each extent once; the
/// files of the dropped states are the planner's estimate; `now` is measured again.
pub(crate) fn summary(report: &Report, dry: bool) -> String {
    let size = crate::byte_size::human_size;
    let before = footprint_text(&report.before);
    if report.before.fit(report.limit) == Fit::Uncertain {
        return format!(
            "cache storage {before} here, the limit {} ({KEY}) may be crossed: no cache state dropped on an estimate",
            size(report.limit)
        );
    }
    let raise = format!("raise it with 'layr config {KEY} <size>' (or 'off')");
    let mut line = if report.dropped.is_empty() && report.over_after() {
        format!(
            "warning: cache storage {} here exceeds the limit {} ({KEY}), but active live line head caches were kept intact; {raise}",
            footprint_text(report.after.as_ref().unwrap_or(&report.before)),
            size(report.limit)
        )
    } else {
        let verb = if dry { "would drop" } else { "dropped" };
        let mut line = format!(
            "cache storage {before} here, over the limit {} ({KEY}): {verb} {} cache state(s) used longest ago (their own files {})",
            size(report.limit),
            report.dropped.len(),
            size(report.estimate.0)
        );
        if let Some(after) = &report.after {
            line.push_str(&format!(", now {}", footprint_text(after)));
        }
        if report.over_after() {
            line.push_str(&format!("; active live line head caches remain over the limit — {raise}"));
        }
        line
    };
    if !report.busy.is_empty() {
        line.push_str(&format!("; in use, for the next run: {}", report.busy.join(", ")));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blob counts for the estimate only when the states that went held its last references: when a pin keeps the
    /// first of two states that share it, dropping the second frees nothing.
    #[test]
    fn a_shared_blob_counts_when_its_last_reference_goes() {
        let (shared, own) = (Id([1; 32]), Id([2; 32]));
        let references: References = HashMap::from([((0, shared), (2, 100)), ((0, own), (1, 7))]);
        let second = HashSet::from([shared, own]);
        let mut only_second = references.clone();
        assert_eq!(release(&mut only_second, 0, &second), 7);
        let mut both = references;
        assert_eq!(release(&mut both, 0, &HashSet::from([shared])) + release(&mut both, 0, &second), 107);
    }

    #[test]
    fn a_limit_is_a_size_or_off() {
        use serde_json::json;
        assert_eq!(parse(&json!("50G")).unwrap(), Some(50 << 30));
        assert_eq!(parse(&json!("50GiB")).unwrap(), Some(50 << 30));
        assert_eq!(parse(&json!("800M")).unwrap(), Some(800 << 20));
        assert_eq!(parse(&json!("1t")).unwrap(), Some(1 << 40));
        assert_eq!(parse(&json!(4096)).unwrap(), Some(4096));
        assert_eq!(parse(&json!("4096")).unwrap(), Some(4096));
        assert_eq!(parse(&json!("off")).unwrap(), None);
        assert_eq!(parse(&json!(0)).unwrap(), None);
        for bad in [json!("lots"), json!("5X"), json!(-1), json!(true), json!("G")] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn summary_warns_actionably_when_active_live_caches_exceed_limit() {
        let gib = |n: u64| Footprint::Measured { located: Allocated(n << 30), unlocated: Allocated(0) };
        let report = Report {
            limit: 50 << 30,
            before: gib(64),
            estimate: Logical(0),
            after: Some(gib(64)),
            dropped: Vec::new(),
            busy: Vec::new(),
        };
        assert!(report.notable());
        let text = summary(&report, false);
        assert!(text.contains("cache.local-limit"), "{text}");
        assert!(text.contains("layr config cache.local-limit <size>"), "{text}");
        assert!(text.contains("kept intact"), "{text}");

        let partial = Report {
            limit: 50 << 30,
            before: gib(80),
            estimate: Logical(16 << 30),
            after: Some(gib(64)),
            dropped: vec![("o".into(), "s".into())],
            busy: Vec::new(),
        };
        assert!(partial.notable());
        let text = summary(&partial, false);
        assert!(text.contains("dropped 1 cache state(s)"), "{text}");
        assert!(text.contains("layr config cache.local-limit <size>"), "{text}");
    }
}
