//! Shared attribution of physical allocation evidence to application parts.
use super::*;
#[cfg(any(target_os = "macos", feature = "overlayfs"))]
use crate::fsutil::Space;
use crate::fsutil::{ExtentKey, Held};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AllocationDomain([u8; 17]);
impl AllocationDomain {
    #[cfg(target_os = "linux")]
    pub(crate) fn native(id: [u8; 16]) -> Self {
        let mut bytes = [0; 17];
        bytes[1..].copy_from_slice(&id);
        Self(bytes)
    }
    pub(crate) fn device(id: u64) -> Self {
        let mut bytes = [0; 17];
        bytes[0] = 1;
        bytes[1..9].copy_from_slice(&id.to_le_bytes());
        Self(bytes)
    }
}
#[derive(Clone, Copy)]
pub(crate) enum Disappearance {
    Ignore,
    Report,
}
pub(crate) struct AllocationPart {
    pub path: PathBuf,
    pub disappearance: Disappearance,
}
#[derive(Default)]
pub(crate) struct PartSpace {
    pub own: u64,
    pub sole: u64,
}
pub(crate) struct AllocationReport {
    pub parts: Vec<Result<PartSpace>>,
    pub shared: u64,
    /// The part of the totals without a disk location (FIEMAP data that is inline, compressed or not yet placed): its
    /// length is not its disk bytes, and snapshots of one file count it once each. The rest is located data.
    pub unlocated: u64,
}
#[derive(Clone, Copy)]
enum References {
    Part(usize),
    Several,
}
struct Extent {
    references: References,
    bytes: u64,
}
impl Extent {
    fn add(&mut self, other: Self) {
        refer(&mut self.references, other.references);
        self.bytes = self.bytes.max(other.bytes);
    }
}
/// Whether a key names data at a known place on disk with its disk length.
fn located(key: &ExtentKey) -> bool {
    #[cfg(target_os = "linux")]
    if let ExtentKey::Unaddressed { .. } | ExtentKey::Encoded(_) = key {
        return false;
    }
    let _ = key;
    true
}
fn refer(references: &mut References, part: References) {
    *references = match (*references, part) {
        (References::Part(a), References::Part(b)) if a == b => References::Part(a),
        _ => References::Several,
    };
}
#[derive(Default)]
pub(crate) struct AllocationBatch {
    private: HashMap<usize, u64>,
    /// Data named by an identity (inline data, an APFS clone id): one size per key.
    shared: HashMap<(AllocationDomain, ExtentKey), Extent>,
    /// Data at a device address: the half-open range `start..end`. Ranges of one domain can overlap (a clone of part
    /// of an extent), so `finish` counts their union.
    ranges: HashMap<(AllocationDomain, u64, u64), References>,
}
impl AllocationBatch {
    pub(crate) fn add(&mut self, part: usize, domain: AllocationDomain, held: &Held) {
        *self.private.entry(part).or_default() += held.exclusive;
        for &(key, bytes) in held.shared {
            #[cfg(target_os = "linux")]
            if let ExtentKey::Disk(start) = key {
                let range = (domain, start, start.saturating_add(bytes));
                self.ranges.entry(range).and_modify(|r| refer(r, References::Part(part))).or_insert(References::Part(part));
                continue;
            }
            let extent = Extent { references: References::Part(part), bytes };
            match self.shared.entry((domain, key)) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(extent);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().add(extent),
            }
        }
    }
    fn merge(&mut self, other: Self) {
        for (part, bytes) in other.private {
            *self.private.entry(part).or_default() += bytes;
        }
        for (key, extent) in other.shared {
            match self.shared.entry(key) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(extent);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().add(extent),
            }
        }
        for (range, references) in other.ranges {
            self.ranges.entry(range).and_modify(|r| refer(r, references)).or_insert(references);
        }
    }
}

/// The union of address ranges, cut where the set of parts that reference them changes: `credit` gets each piece with
/// the one part that references it, or `Several`.
fn united(ranges: HashMap<(AllocationDomain, u64, u64), References>, credit: &mut dyn FnMut(References, u64)) {
    let mut events: Vec<(AllocationDomain, u64, bool, References)> = Vec::with_capacity(ranges.len() * 2);
    for ((domain, start, end), references) in ranges {
        if start < end {
            events.push((domain, start, true, references));
            events.push((domain, end, false, references));
        }
    }
    events.sort_unstable_by_key(|(domain, at, _, _)| (domain.0, *at));
    let (mut open, mut several) = (HashMap::<usize, u32>::new(), 0u32);
    let mut last: Option<(AllocationDomain, u64)> = None;
    for (domain, at, starts, references) in events {
        if let Some((_, from)) = last.filter(|(d, from)| *d == domain && at > *from) {
            let piece = match (several, open.len()) {
                (0, 0) => None,
                (0, 1) => open.keys().next().map(|part| References::Part(*part)),
                _ => Some(References::Several),
            };
            if let Some(references) = piece {
                credit(references, at - from);
            }
        }
        last = Some((domain, at));
        match (references, starts) {
            (References::Several, true) => several += 1,
            (References::Several, false) => several -= 1,
            (References::Part(part), true) => *open.entry(part).or_default() += 1,
            (References::Part(part), false) => {
                if let std::collections::hash_map::Entry::Occupied(mut count) = open.entry(part) {
                    *count.get_mut() -= 1;
                    if *count.get() == 0 {
                        count.remove();
                    }
                }
            }
        }
    }
}
// A worker panic is propagated by the pool before a report can be returned. Recover guards
// during unwinding; finish also rejects poisoned counters instead of reporting partial totals.
pub(crate) fn measurement_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(crate) struct AllocationTally<'a> {
    parts: &'a [AllocationPart],
    errors: Mutex<HashMap<usize, anyhow::Error>>,
    batch: Mutex<AllocationBatch>,
}
impl<'a> AllocationTally<'a> {
    pub(crate) fn new(parts: &'a [AllocationPart]) -> Self {
        Self { parts, errors: Mutex::new(HashMap::new()), batch: Mutex::new(AllocationBatch::default()) }
    }
    pub(crate) fn commit(&self, batch: AllocationBatch) {
        measurement_lock(&self.batch).merge(batch);
    }
    pub(crate) fn accept(&self, part: usize, result: Result<AllocationBatch>) {
        match result {
            Ok(batch) => self.commit(batch),
            Err(error) if matches!(self.parts[part].disappearance, Disappearance::Ignore) && vanished(&error) => {}
            Err(error) => {
                measurement_lock(&self.errors).insert(part, error);
            }
        }
    }
    pub(crate) fn finish(self) -> Result<AllocationReport> {
        let batch = self.batch.into_inner().map_err(|_| anyhow::anyhow!("allocation scan interrupted"))?;
        let mut errors = self.errors.into_inner().map_err(|_| anyhow::anyhow!("allocation scan interrupted"))?;
        let mut parts: Vec<_> = (0..self.parts.len())
            .map(|part| match errors.remove(&part) {
                Some(error) => Err(error),
                None => Ok(PartSpace { own: *batch.private.get(&part).unwrap_or(&0), sole: 0 }),
            })
            .collect();
        let (mut shared, mut unlocated) = (0, 0);
        let mut credit = |references: References, bytes: u64| match references {
            References::Part(part)
                if parts.get_mut(part).is_some_and(|result| {
                    if let Ok(space) = result {
                        space.sole += bytes;
                        true
                    } else {
                        false
                    }
                }) => {}
            _ => shared += bytes,
        };
        for ((_, key), extent) in batch.shared {
            if !located(&key) {
                unlocated += extent.bytes;
            }
            credit(extent.references, extent.bytes);
        }
        united(batch.ranges, &mut credit);
        Ok(AllocationReport { parts, shared, unlocated })
    }
}
pub(crate) fn vanished(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        || error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT)
}
#[cfg(any(target_os = "macos", feature = "overlayfs"))]
pub(crate) fn parallel_spaces(paths: &[PathBuf], measure: fn(&Path) -> Result<Space>) -> Result<Vec<Result<Space>>> {
    let Some(width) = std::num::NonZeroUsize::new(paths.len()) else { return Ok(Vec::new()) };
    Ok(crate::pools::run(crate::pools::Priority::Background, crate::pools::Width::Items(width), || {
        use rayon::prelude::*;
        paths.par_iter().map(|path| measure(path)).collect()
    })?)
}
#[cfg(any(target_os = "macos", feature = "overlayfs"))]
pub(crate) fn directory_units(path: &Path) -> Result<Vec<PathBuf>> {
    let children = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    if !children.is_empty() && children.iter().all(|child| child.file_type().is_ok_and(|kind| kind.is_dir())) {
        Ok(children.into_iter().map(|child| child.path()).collect())
    } else {
        Ok(vec![path.to_path_buf()])
    }
}
pub(crate) fn domain_or_empty(
    path: &Path,
    probe: fn(&Path) -> std::io::Result<AllocationDomain>,
) -> std::io::Result<Option<AllocationDomain>> {
    match probe(path) {
        Ok(domain) => Ok(Some(domain)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
#[cfg(any(target_os = "macos", feature = "overlayfs"))]
pub(crate) fn directory_allocations(
    parts: &[AllocationPart],
    domain: fn(&Path) -> std::io::Result<AllocationDomain>,
    units: fn(&Path) -> Result<Vec<PathBuf>>,
    visit: fn(&Path, &mut dyn FnMut(&Held)) -> Result<()>,
) -> Result<AllocationReport> {
    let tally = AllocationTally::new(parts);
    let mut jobs = Vec::new();
    for (part, request) in parts.iter().enumerate() {
        let planned = (|| -> Result<_> {
            let Some(domain) = domain_or_empty(&request.path, domain)? else { return Ok(Vec::new()) };
            Ok(units(&request.path)?.into_iter().map(|path| (part, domain, path)).collect::<Vec<_>>())
        })();
        match planned {
            Ok(units) => jobs.extend(units),
            Err(error) => tally.accept(part, Err(error)),
        }
    }
    if let Some(width) = std::num::NonZeroUsize::new(jobs.len()) {
        crate::pools::run(crate::pools::Priority::Background, crate::pools::Width::Items(width), || {
            use rayon::prelude::*;
            jobs.into_par_iter().for_each(|(part, domain, path)| {
                let mut batch = AllocationBatch::default();
                let result = visit(&path, &mut |held| batch.add(part, domain, held)).map(|()| batch);
                tally.accept(part, result);
            })
        })?;
    }
    tally.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(id: u64) -> ExtentKey {
        // Identity keys (address ranges: `overlapping_address_ranges_count_their_union_per_part`).
        #[cfg(target_os = "linux")]
        {
            ExtentKey::Unaddressed { dev: 0, ino: id, offset: 0 }
        }
        #[cfg(target_os = "macos")]
        {
            ExtentKey::ApfsClone(id)
        }
    }
    #[test]
    fn attribution_deduplicates_extents_and_separates_allocation_domains() -> Result<()> {
        let parts = (0..3)
            .map(|index| AllocationPart { path: PathBuf::from(index.to_string()), disappearance: Disappearance::Report })
            .collect::<Vec<_>>();
        let tally = AllocationTally::new(&parts);
        let domain = AllocationDomain::device(1);
        for (part, domain, private, extents) in [
            (0, domain, 10, vec![(key(3), 100)]),
            (0, domain, 0, vec![(key(3), 80)]),
            (1, domain, 20, vec![(key(3), 80), (key(4), 40)]),
            (2, AllocationDomain::device(2), 5, vec![(key(3), 70)]),
        ] {
            let mut batch = AllocationBatch::default();
            batch.add(part, domain, &Held { alloc: 0, own: 0, exclusive: private, shared: &extents });
            tally.accept(part, Ok(batch));
        }
        let report = tally.finish()?;
        assert_eq!(report.shared, 100);
        let spaces =
            report.parts.into_iter().map(|space| space.map(|space| (space.own, space.sole))).collect::<Result<Vec<_>>>()?;
        assert_eq!(spaces, [(10, 0), (20, 40), (5, 70)]);
        Ok(())
    }
    /// FIEMAP ranges of one allocation that overlap count once (round-063 control: a 65,536-byte extent and a clone of
    /// its interior 32,768 bytes are 65,536 bytes, not 98,304).
    #[cfg(target_os = "linux")]
    #[test]
    fn overlapping_address_ranges_count_their_union_per_part() -> Result<()> {
        let parts = (0..2)
            .map(|index| AllocationPart { path: PathBuf::from(index.to_string()), disappearance: Disappearance::Report })
            .collect::<Vec<_>>();
        let measure = |files: &[(usize, AllocationDomain, u64, u64)]| -> Result<(Vec<(u64, u64)>, u64)> {
            let tally = AllocationTally::new(&parts);
            for &(part, domain, start, len) in files {
                let mut batch = AllocationBatch::default();
                let extents = [(ExtentKey::Disk(start), len)];
                batch.add(part, domain, &Held { alloc: len, own: 0, exclusive: 0, shared: &extents });
                tally.accept(part, Ok(batch));
            }
            let report = tally.finish()?;
            let spaces = report.parts.into_iter().map(|s| s.map(|s| (s.own, s.sole))).collect::<Result<Vec<_>>>()?;
            Ok((spaces, report.shared))
        };
        let one = AllocationDomain::device(1);
        // One part: an extent and a clone of its middle.
        assert_eq!(measure(&[(0, one, 0, 65536), (0, one, 16384, 32768)])?, (vec![(0, 65536), (0, 0)], 0));
        // Two parts: part 1 holds the first half of part 0's extent.
        assert_eq!(measure(&[(0, one, 0, 65536), (1, one, 0, 32768)])?, (vec![(0, 32768), (0, 0)], 32768));
        // Data without a disk location is counted apart: a snapshot of an inline file reports it again (round 064 review).
        let tally = AllocationTally::new(&parts);
        for (part, dev) in [(0, 1), (1, 2)] {
            let mut batch = AllocationBatch::default();
            let extents = [(ExtentKey::Unaddressed { dev, ino: 257, offset: 0 }, 4096)];
            batch.add(part, one, &Held { alloc: 4096, own: 0, exclusive: 0, shared: &extents });
            tally.accept(part, Ok(batch));
        }
        assert_eq!(tally.finish()?.unlocated, 8192);
        // Compressed data is named by its address but has no disk length: once per address, apart from the ranges.
        let tally = AllocationTally::new(&parts);
        for part in [0, 1] {
            let mut batch = AllocationBatch::default();
            let extents = [(ExtentKey::Encoded(4096), 65536), (ExtentKey::Disk(0), 8192)];
            batch.add(part, one, &Held { alloc: 0, own: 0, exclusive: 0, shared: &extents });
            tally.accept(part, Ok(batch));
        }
        let report = tally.finish()?;
        assert_eq!((report.unlocated, report.shared), (65536, 65536 + 8192));
        // The same address on two file systems is two extents.
        let two = AllocationDomain::device(2);
        assert_eq!(measure(&[(0, one, 0, 4096), (1, two, 0, 4096)])?, (vec![(0, 4096), (0, 4096)], 0));
        Ok(())
    }
    #[test]
    fn disappearing_parts_do_not_hide_permission_or_io_failures() -> Result<()> {
        let parts = [
            AllocationPart { path: PathBuf::from("trash"), disappearance: Disappearance::Ignore },
            AllocationPart { path: PathBuf::from("protected"), disappearance: Disappearance::Report },
        ];
        let tally = AllocationTally::new(&parts);
        tally.accept(0, Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()));
        tally.accept(1, Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into()));
        let report = tally.finish()?;
        assert!(report.parts[0].is_ok());
        assert!(report.parts[1].is_err());
        Ok(())
    }
}
