//! Append-only immutable pack/slab storage (`objects/packs/pack-*.{pack,idx}`) for verified
//! non-private `RAW1` leaf blobs.
//!
//! Eliminates inode/open()/stat() overhead on large CI object pools (~1M loose blobs -> ~250
//! immutable 128 MiB packs) while remaining 100% backwards-compatible with loose `objects/blobs/`
//! files and lock-free concurrent readers (`pread` on cached open `Arc<File>` descriptors).

use crate::id::ObjectId;
use crate::pool::MIN_BLOB_FRAME_LEN;
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PACK_IDX_MAGIC: &[u8; 8] = b"LPK1\0\0\0\0";
const PACK_IDX_REC_LEN: usize = 44; // 32B ObjectId + 8B u64 offset + 4B u32 len

pub const PACK_TARGET_BYTES: u64 = 128 * 1024 * 1024;
pub const DEFAULT_COMPACT_BUDGET_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_MIN_PACK_BLOBS: usize = 256;

#[derive(Clone, Copy, Debug)]
struct PackLoc {
    pack_idx: usize,
    offset: u64,
    len: u32,
}

struct PackFile {
    name: String,
    file: Arc<File>,
    size_bytes: u64,
    mtime: SystemTime,
    entries: Vec<(ObjectId, u64, u32)>,
}

#[derive(Clone, Debug)]
pub struct PackGcCandidate {
    pub name: String,
    pub size_bytes: u64,
    pub live_bytes: u64,
    pub dead_ids: Vec<ObjectId>,
    pub surviving: Vec<(ObjectId, u64, u32)>,
    file: Arc<File>,
}

#[derive(Default)]
struct PackState {
    dir_mtime: Option<SystemTime>,
    idx_names: Vec<String>,
    packs: Vec<PackFile>,
    index: HashMap<ObjectId, PackLoc>,
    total_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct PackCompactReport {
    pub packs_written: usize,
    pub blobs_packed: u64,
    pub bytes_packed: u64,
    pub loose_removed: u64,
}

#[derive(Clone, Debug, Default)]
pub struct PackGcReport {
    pub scanned_objects: u64,
    pub deleted_objects: u64,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
    pub packs_removed: usize,
    pub packs_repacked: usize,
}

pub struct PackStore {
    root: PathBuf,
    tmp_dir: PathBuf,
    state: RwLock<PackState>,
}

impl PackStore {
    pub fn open(root: PathBuf, tmp_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&tmp_dir)?;
        Ok(Self::open_readonly(root, tmp_dir))
    }

    pub fn open_readonly(root: PathBuf, tmp_dir: PathBuf) -> Self {
        let store = Self { root, tmp_dir, state: RwLock::new(PackState::default()) };
        store.reload();
        store
    }

    pub fn reload(&self) {
        let dir_mtime = fs::metadata(&self.root).ok().and_then(|m| m.modified().ok());
        let mut packs = Vec::new();
        let mut index = HashMap::new();
        let mut total_bytes = 0u64;
        let Ok(rd) = fs::read_dir(&self.root) else { return };
        let mut idx_files: Vec<PathBuf> =
            rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "idx")).collect();
        idx_files.sort();
        let idx_names: Vec<String> =
            idx_files.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        for idx_path in idx_files {
            let Some(stem) = idx_path.file_stem().and_then(|s| s.to_str()) else { continue };
            let pack_path = self.root.join(format!("{stem}.pack"));
            let (Ok(file), Ok(meta), Ok(idx_bytes)) = (File::open(&pack_path), fs::metadata(&pack_path), fs::read(&idx_path))
            else {
                continue;
            };
            let Some(body) = idx_bytes.strip_prefix(PACK_IDX_MAGIC) else { continue };
            if !body.len().is_multiple_of(PACK_IDX_REC_LEN) {
                continue;
            }
            let pack_len = meta.len();
            let pack_idx = packs.len();
            let recs = body.as_chunks::<PACK_IDX_REC_LEN>().0;
            let mut entries = Vec::with_capacity(recs.len());
            for rec in recs {
                let id = ObjectId(rec[0..32].try_into().unwrap());
                let offset = u64::from_le_bytes(rec[32..40].try_into().unwrap());
                let len = u32::from_le_bytes(rec[40..44].try_into().unwrap());
                if (len as u64) < MIN_BLOB_FRAME_LEN || offset.saturating_add(len as u64) > pack_len {
                    break;
                }
                entries.push((id, offset, len));
            }
            if entries.len() != recs.len() {
                continue;
            }
            for &(id, offset, len) in &entries {
                index.entry(id).or_insert(PackLoc { pack_idx, offset, len });
            }
            packs.push(PackFile {
                name: stem.to_string(),
                file: Arc::new(file),
                size_bytes: pack_len,
                mtime: meta.modified().unwrap_or(UNIX_EPOCH),
                entries,
            });
            total_bytes += pack_len;
        }
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = PackState { dir_mtime, idx_names, packs, index, total_bytes };
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, PackState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn refresh_if_changed(&self) -> bool {
        let cur = fs::metadata(&self.root).ok().and_then(|m| m.modified().ok());
        let cur_names = match fs::read_dir(&self.root) {
            Ok(rd) => {
                let mut names: Vec<String> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "idx"))
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .collect();
                names.sort();
                Some(names)
            }
            Err(_) => None,
        };
        let unchanged = {
            let st = self.read_state();
            st.dir_mtime == cur && cur_names.as_deref() == Some(st.idx_names.as_slice())
        };
        if unchanged {
            return false;
        }
        self.reload();
        true
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.read_state().index.contains_key(id)
    }

    /// Refresh the backing `.pack` file's mtime when `id` is already packed, so concurrent GC
    /// sees the pack as freshly referenced. Reloads and returns `false` if the pack vanished.
    pub fn touch_pack_if_contains(&self, id: &ObjectId) -> bool {
        let paths = {
            let st = self.read_state();
            st.index.get(id).map(|loc| {
                let name = &st.packs[loc.pack_idx].name;
                (self.root.join(format!("{name}.idx")), self.root.join(format!("{name}.pack")))
            })
        };
        let Some((idx_p, pack_p)) = paths else { return false };
        let touched = idx_p.is_file() && crate::pool::touch_mtime(&pack_p);
        if !touched {
            self.reload();
        }
        touched
    }

    pub fn stats(&self) -> (u64, u64) {
        let st = self.read_state();
        (st.index.len() as u64, st.total_bytes)
    }

    pub fn all_ids(&self) -> HashSet<ObjectId> {
        self.read_state().index.keys().copied().collect()
    }

    pub fn read_frame(&self, id: &ObjectId) -> Option<Result<Vec<u8>>> {
        let (file, offset, len) = {
            let st = self.read_state();
            let loc = *st.index.get(id)?;
            (st.packs[loc.pack_idx].file.clone(), loc.offset, loc.len as usize)
        };
        Some(read_exact_at_file(&file, offset, len))
    }

    pub fn write_pack(&self, items: &[(ObjectId, Vec<u8>)]) -> Result<String> {
        if items.is_empty() {
            bail!("cannot write empty pack");
        }
        let stem = format!(
            "pack-{}-{}-{:08x}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
            std::process::id(),
            rand::random::<u32>()
        );
        let tmp_pack = self.tmp_dir.join(format!("{stem}.pack.tmp"));
        let tmp_idx = self.tmp_dir.join(format!("{stem}.idx.tmp"));
        let dst_pack = self.root.join(format!("{stem}.pack"));
        let dst_idx = self.root.join(format!("{stem}.idx"));

        let mut idx_buf = Vec::with_capacity(PACK_IDX_MAGIC.len() + items.len() * PACK_IDX_REC_LEN);
        idx_buf.extend_from_slice(PACK_IDX_MAGIC);
        {
            let mut pf = File::create(&tmp_pack).context("create temp pack")?;
            let mut offset = 0u64;
            for (id, frame) in items {
                let len = u32::try_from(frame.len()).context("blob exceeds u32 pack length")?;
                pf.write_all(frame).context("write pack frame")?;
                idx_buf.extend_from_slice(&id.0);
                idx_buf.extend_from_slice(&offset.to_le_bytes());
                idx_buf.extend_from_slice(&len.to_le_bytes());
                offset = offset.saturating_add(len as u64);
            }
            pf.flush()?;
            pf.sync_all().context("fsync temp pack")?;
        }
        {
            let mut idxf = File::create(&tmp_idx).context("create temp pack idx")?;
            idxf.write_all(&idx_buf).context("write temp pack idx")?;
            idxf.sync_all().context("fsync temp pack idx")?;
        }
        if let Err(e) = fs::rename(&tmp_pack, &dst_pack).and_then(|()| fs::rename(&tmp_idx, &dst_idx)) {
            // The names are unique to this call, so nothing here belongs to another writer.
            for path in [&tmp_pack, &tmp_idx, &dst_pack] {
                let _ = fs::remove_file(path);
            }
            return Err(e.into());
        }
        crate::git_pack::sync_dir(&self.root)?;
        self.reload();
        Ok(stem)
    }

    /// Pack live non-private loose `RAW1` blobs into immutable ~128 MiB packs (bounded by
    /// `budget_bytes`), then unlink the redundant loose copies once their pack is published.
    pub fn compact_loose_raw_blobs(
        &self,
        blobs_dir: &Path,
        live_blobs: &HashSet<ObjectId>,
        budget_bytes: u64,
        min_count: usize,
    ) -> Result<PackCompactReport> {
        self.refresh_if_changed();
        let mut candidates: Vec<(ObjectId, PathBuf, u64)> = Vec::new();
        let mut total_cand_bytes = 0u64;
        {
            let st = self.read_state();
            for &id in live_blobs {
                if st.index.contains_key(&id) {
                    continue;
                }
                let path = blobs_dir.join(id.bucket()).join(id.to_hex());
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if meta.file_type().is_symlink() || !meta.is_file() || meta.len() < MIN_BLOB_FRAME_LEN {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Never pack mode-0600 private E2EE blobs into shared packfiles.
                    if (meta.permissions().mode() & 0o077) == 0 {
                        continue;
                    }
                }
                let len = meta.len();
                if budget_bytes > 0 && total_cand_bytes.saturating_add(len) > budget_bytes && !candidates.is_empty() {
                    break;
                }
                total_cand_bytes = total_cand_bytes.saturating_add(len);
                candidates.push((id, path, len));
            }
        }
        if candidates.len() < min_count {
            return Ok(PackCompactReport::default());
        }

        let mut report = PackCompactReport::default();
        let mut cur_items: Vec<(ObjectId, Vec<u8>)> = Vec::new();
        let mut cur_paths: Vec<PathBuf> = Vec::new();
        let mut cur_bytes = 0u64;

        let mut flush_pack = |items: &mut Vec<(ObjectId, Vec<u8>)>, paths: &mut Vec<PathBuf>, bytes: &mut u64| -> Result<()> {
            if items.is_empty() {
                return Ok(());
            }
            self.write_pack(items)?;
            report.packs_written += 1;
            report.blobs_packed += items.len() as u64;
            report.bytes_packed += std::mem::take(bytes);
            report.loose_removed += paths.drain(..).filter(|p| fs::remove_file(p).is_ok()).count() as u64;
            items.clear();
            Ok(())
        };

        for (id, path, _) in candidates {
            let Ok(mut f) = File::open(&path) else { continue };
            let mut magic = [0u8; 4];
            if f.read_exact(&mut magic).is_err() || &magic != b"RAW1" {
                continue;
            }
            let mut frame = Vec::new();
            frame.extend_from_slice(&magic);
            if f.read_to_end(&mut frame).is_err() || (frame.len() as u64) < MIN_BLOB_FRAME_LEN {
                continue;
            }
            let flen = frame.len() as u64;
            if !cur_items.is_empty() && cur_bytes.saturating_add(flen) > PACK_TARGET_BYTES {
                flush_pack(&mut cur_items, &mut cur_paths, &mut cur_bytes)?;
            }
            cur_items.push((id, frame));
            cur_paths.push(path);
            cur_bytes = cur_bytes.saturating_add(flen);
        }
        flush_pack(&mut cur_items, &mut cur_paths, &mut cur_bytes)?;
        Ok(report)
    }

    /// Read-only phase of packfile GC: scans loaded packs without mutating disk and returns
    /// base counters for untouched packs plus drop/repack candidates for lock-coordinated commit.
    pub fn plan_gc_packs_at(
        &self,
        live_blobs: &HashSet<ObjectId>,
        cutoff: SystemTime,
        grace: Duration,
    ) -> (PackGcReport, Vec<PackGcCandidate>) {
        self.refresh_if_changed();
        let threshold = cutoff.checked_sub(grace);
        let st = self.read_state();
        let mut report = PackGcReport::default();
        let mut candidates = Vec::new();
        for p in &st.packs {
            let mtime = fs::metadata(self.root.join(format!("{}.pack", p.name))).and_then(|m| m.modified()).unwrap_or(p.mtime);
            let old_enough = threshold.is_some_and(|t| mtime < t);
            let (mut surviving, mut dead_ids, mut dead_b) = (Vec::new(), Vec::new(), 0u64);
            for &(id, off, len) in &p.entries {
                if live_blobs.contains(&id) {
                    surviving.push((id, off, len));
                } else {
                    dead_ids.push(id);
                    dead_b += len as u64;
                }
            }
            report.scanned_objects += surviving.len() as u64 + dead_ids.len() as u64;
            let live_bytes: u64 = surviving.iter().map(|(_, _, l)| *l as u64).sum();
            if !old_enough || dead_ids.is_empty() || (!surviving.is_empty() && dead_b <= live_bytes) {
                report.kept_bytes += p.size_bytes;
                continue;
            }
            candidates.push(PackGcCandidate {
                name: p.name.clone(),
                size_bytes: p.size_bytes,
                live_bytes,
                dead_ids,
                surviving,
                file: p.file.clone(),
            });
        }
        (report, candidates)
    }

    /// Additive lock-free repack helper: writes surviving frames of `cand` into a new immutable
    /// packfile without removing the old pack. Returns `Ok(true)` when ready to unlink the old pack.
    pub fn write_repack_candidate(&self, cand: &PackGcCandidate) -> Result<bool> {
        if cand.surviving.is_empty() {
            return Ok(true);
        }
        let mut items = Vec::with_capacity(cand.surviving.len());
        for &(id, off, len) in &cand.surviving {
            let Ok(frame) = read_exact_at_file(&cand.file, off, len as usize) else {
                return Ok(false);
            };
            items.push((id, frame));
        }
        Ok(self.write_pack(&items).is_ok())
    }

    /// Unlink `{name}.{idx,pack}` ONLY if its `.pack` mtime is still `< threshold` under the
    /// exclusive GC barrier. Shared by CLI GC and `PeerServer` coordinator GC.
    pub fn remove_pack_if_stale(&self, name: &str, threshold: Option<SystemTime>, barrier_path: &Path) -> Result<bool> {
        let barrier = fs::OpenOptions::new().create(true).read(true).append(true).open(barrier_path)?;
        barrier.lock()?;
        let stale = threshold.is_some_and(|t| {
            fs::metadata(self.root.join(format!("{name}.pack"))).and_then(|m| m.modified()).is_ok_and(|m| m < t)
        });
        if !stale {
            return Ok(false);
        }
        let _ = fs::remove_file(self.root.join(format!("{name}.idx")));
        let _ = fs::remove_file(self.root.join(format!("{name}.pack")));
        Ok(true)
    }

    /// Reclaim dead space inside packfiles: drops 100%-dead packs strictly older than `cutoff - grace`,
    /// repacking >50%-dead packs into fresh immutable packs before removing old ones under `barrier_path`.
    pub fn gc_packs_at(
        &self,
        live_blobs: &HashSet<ObjectId>,
        cutoff: SystemTime,
        grace: Duration,
        barrier_path: &Path,
    ) -> Result<PackGcReport> {
        let (mut report, candidates) = self.plan_gc_packs_at(live_blobs, cutoff, grace);
        let threshold = cutoff.checked_sub(grace);
        let mut changed = false;
        for cand in candidates {
            if self.write_repack_candidate(&cand)? && self.remove_pack_if_stale(&cand.name, threshold, barrier_path)? {
                report.deleted_objects += cand.dead_ids.len() as u64;
                if cand.surviving.is_empty() {
                    report.freed_bytes += cand.size_bytes;
                    report.packs_removed += 1;
                } else {
                    report.freed_bytes += cand.size_bytes.saturating_sub(cand.live_bytes);
                    report.kept_bytes += cand.live_bytes;
                    report.packs_repacked += 1;
                }
                changed = true;
            } else {
                report.kept_bytes += cand.size_bytes;
            }
        }
        if changed {
            self.reload();
        }
        Ok(report)
    }
}

fn read_exact_at_file(file: &File, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut buf, offset).context("pread pack frame")?;
    }
    #[cfg(not(unix))]
    {
        use std::io::Seek;
        let mut f = file.try_clone()?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        f.read_exact(&mut buf)?;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::encode_blob_frame;

    #[test]
    fn refresh_detects_same_count_repack_and_gc_handles_duplicate_packs_and_missing_idx() {
        let dir = std::env::temp_dir().join(format!("layr-pack-hardening-{}", rand::random::<u64>()));
        let _ = fs::remove_dir_all(&dir);
        let store = PackStore::open(dir.join("packs"), dir.join("tmp")).unwrap();
        let frame_a = encode_blob_frame(b"RAW1", b"alpha-payload").unwrap();
        let id_a = ObjectId::hash_tagged(b"RAW1", b"alpha-payload");
        let frame_b = encode_blob_frame(b"RAW1", b"beta-payload").unwrap();
        let id_b = ObjectId::hash_tagged(b"RAW1", b"beta-payload");

        let stem1 = store.write_pack(&[(id_a, frame_a.clone())]).unwrap();
        // Write a second pack containing the same live object id_a.
        let stem2 = store.write_pack(&[(id_a, frame_a.clone())]).unwrap();
        assert_ne!(stem1, stem2);
        // Duplicate pack with live id_a must NOT be planned as 100%-dead.
        let live: HashSet<ObjectId> = [id_a].into_iter().collect();
        let (_, cands) = store.plan_gc_packs_at(&live, SystemTime::now() + Duration::from_secs(60), Duration::ZERO);
        assert!(cands.is_empty(), "live duplicate pack must not be dropped as dead: {cands:?}");

        // If .idx disappears while .pack still exists, touch_pack_if_contains must return false and reload.
        fs::remove_file(dir.join("packs").join(format!("{stem1}.idx"))).unwrap();
        fs::remove_file(dir.join("packs").join(format!("{stem2}.idx"))).unwrap();
        assert!(!store.touch_pack_if_contains(&id_a));
        let _ = fs::remove_file(dir.join("packs").join(format!("{stem1}.pack")));
        let _ = fs::remove_file(dir.join("packs").join(format!("{stem2}.pack")));

        // Replace one pack with a differently named pack (same idx count) and verify refresh_if_changed detects it.
        let p1 = store.write_pack(&[(id_a, frame_a)]).unwrap();
        let reader = PackStore::open_readonly(dir.join("packs"), dir.join("tmp"));
        assert!(reader.contains(&id_a));
        let p2 = store.write_pack(&[(id_b, frame_b)]).unwrap();
        fs::remove_file(dir.join("packs").join(format!("{p1}.idx"))).unwrap();
        fs::remove_file(dir.join("packs").join(format!("{p1}.pack"))).unwrap();
        assert_ne!(p1, p2);
        assert!(reader.refresh_if_changed());
        assert!(reader.contains(&id_b));
        assert!(!reader.contains(&id_a));
        let _ = fs::remove_dir_all(&dir);
    }
}
