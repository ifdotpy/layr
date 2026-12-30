//! Coordinates background peer object GC with concurrent push/probe/write handlers.

use crate::util::run_blocking;
use anyhow::Result;
use layr_core::Repo;
use layr_objects::{DEFAULT_COMPACT_BUDGET_BYTES, DEFAULT_MIN_PACK_BLOBS, GcReport, GitOid, ObjectId, ObjectPool};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};

const DEFAULT_PIN_TTL: Duration = Duration::from_secs(1800);
const MAX_ACTIVE_UPLOAD_LEASE: Duration = Duration::from_secs(12 * 3600);
const OPPORTUNISTIC_PRUNE_INTERVAL: Duration = Duration::from_secs(300);
const UNLINK_BATCH_SIZE: usize = 256;

struct GcPins {
    blobs: HashMap<ObjectId, Instant>,
    git: HashMap<GitOid, Instant>,
    last_prune: Instant,
    last_activity: Instant,
    pin_ttl: Duration,
}

impl GcPins {
    fn prune(&mut self, now: Instant, ttl: Duration) {
        // Keep pins from an actively streaming upload alive until the upload goes idle for `ttl`
        // (bounded by `MAX_ACTIVE_UPLOAD_LEASE` so a stalled client cannot leak pins forever).
        let effective =
            if now.saturating_duration_since(self.last_activity) < ttl { ttl.max(MAX_ACTIVE_UPLOAD_LEASE) } else { ttl };
        self.blobs.retain(|_, at| now.saturating_duration_since(*at) < effective);
        self.git.retain(|_, at| now.saturating_duration_since(*at) < effective);
        self.last_prune = now;
    }
}

/// Shared read/write coordinator and short-lived object pin table for `PeerServer`.
pub struct GcCoordinator {
    lock: Arc<RwLock<()>>,
    pins: Arc<Mutex<GcPins>>,
    push_epoch: Arc<AtomicU64>,
    gc_serial: Arc<AsyncMutex<()>>,
}

impl Default for GcCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

fn retain_dead<K: Eq + std::hash::Hash>(dead: &mut Vec<(K, PathBuf, u64)>, live: Option<HashSet<K>>, kept_bytes: &mut u64) {
    match live {
        Some(set) => dead.retain(|(id, _, len)| {
            if set.contains(id) {
                *kept_bytes += *len;
                false
            } else {
                true
            }
        }),
        None => {
            *kept_bytes += dead.iter().map(|(_, _, l)| *l).sum::<u64>();
            dead.clear();
        }
    }
}

impl GcCoordinator {
    pub fn new() -> Self {
        Self {
            lock: Arc::new(RwLock::new(())),
            pins: Arc::new(Mutex::new(GcPins {
                blobs: HashMap::new(),
                git: HashMap::new(),
                last_prune: Instant::now(),
                last_activity: Instant::now(),
                pin_ttl: DEFAULT_PIN_TTL,
            })),
            push_epoch: Arc::new(AtomicU64::new(0)),
            gc_serial: Arc::new(AsyncMutex::new(())),
        }
    }

    /// Acquire a shared guard preventing concurrent GC unlinks during probe/upload/commit.
    pub async fn read_owned(&self) -> OwnedRwLockReadGuard<()> {
        self.lock.clone().read_owned().await
    }

    /// Serialize GC cycles against each other without blocking HTTP handlers.
    pub async fn lock_gc_serial(&self) -> OwnedMutexGuard<()> {
        self.gc_serial.clone().lock_owned().await
    }

    /// Record a metadata write so any in-flight non-blocking GC re-validates before unlinking.
    pub fn note_metadata_commit(&self) {
        self.push_epoch.fetch_add(1, Ordering::Release);
    }

    /// Snapshot current live pins (pruning entries older than `pin_ttl`) along with `push_epoch`.
    pub fn snapshot_pins(&self, pin_ttl: Duration) -> (u64, HashSet<ObjectId>, HashSet<GitOid>) {
        let epoch = self.push_epoch.load(Ordering::Acquire);
        let mut p = self.pins.lock().unwrap_or_else(|e| e.into_inner());
        p.pin_ttl = pin_ttl.max(DEFAULT_PIN_TTL);
        p.prune(Instant::now(), pin_ttl);
        (epoch, p.blobs.keys().copied().collect(), p.git.keys().copied().collect())
    }

    /// Pin verified or freshly stored objects until metadata commit or pin TTL expiry.
    pub fn pin_objects(&self, blobs: &[ObjectId], git: &[GitOid]) {
        if blobs.is_empty() && git.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
        pins.last_activity = now;
        if now.saturating_duration_since(pins.last_prune) >= OPPORTUNISTIC_PRUNE_INTERVAL {
            let ttl = pins.pin_ttl;
            pins.prune(now, ttl);
        }
        for &id in blobs {
            pins.blobs.insert(id, now);
        }
        for &oid in git {
            pins.git.insert(oid, now);
        }
    }

    fn metadata_changed_since(&self, epoch: u64) -> bool {
        self.push_epoch.load(Ordering::Acquire) != epoch
    }

    /// Mark live objects again after a metadata commit, returning the epoch the result is valid for.
    /// A side is `None` when its scan was incomplete, so nothing on that side may be treated as dead.
    async fn recheck_live(
        &self,
        home: &Path,
        pin_ttl: Duration,
    ) -> Result<(u64, Option<HashSet<ObjectId>>, Option<HashSet<GitOid>>)> {
        let (epoch, pinned_blobs, pinned_git) = self.snapshot_pins(pin_ttl);
        let h = home.to_path_buf();
        run_blocking("GC recheck", move || {
            let (blobs, git, blobs_ok, git_ok, _) =
                Repo::collect_all_projects_live_objects(&h, None, &pinned_blobs, &pinned_git)?;
            let live_blobs =
                if blobs_ok { ObjectPool::open(h.join("objects")).ok().and_then(|p| p.expand_live_blobs(&blobs)) } else { None };
            Ok((epoch, live_blobs, git_ok.then_some(git)))
        })
        .await
    }

    #[cfg(test)]
    pub async fn run_nonblocking_sweep(&self, home: &Path, grace: Duration, pin_ttl: Duration) -> Result<GcReport> {
        self.run_nonblocking_sweep_with_pool(home, None, grace, pin_ttl).await
    }

    /// Non-blocking cross-project GC sweep: mark & scan run without holding the handler write
    /// lock, and dead files / packs are unlinked in small batches under brief write locks after
    /// re-checking `pins` and `push_epoch`.
    pub async fn run_nonblocking_sweep_with_pool(
        &self,
        home: &Path,
        shared_pool: Option<&ObjectPool>,
        grace: Duration,
        pin_ttl: Duration,
    ) -> Result<GcReport> {
        let (mut epoch_before, pb, pg) = self.snapshot_pins(pin_ttl);
        let h_plan = home.to_path_buf();
        let plan = run_blocking("GC plan task", move || Repo::plan_gc_all_projects_with_pins(&h_plan, grace, &pb, &pg)).await?;
        let mut report = GcReport { scanned_objects: plan.scanned_objects, kept_bytes: plan.kept_bytes, ..Default::default() };
        let cutoff = plan.cutoff;
        let threshold = cutoff.checked_sub(grace);
        let pool = match shared_pool {
            Some(p) => p.clone(),
            None => ObjectPool::open(home.join("objects"))?,
        };
        let (mut dead_blobs, mut dead_git, mut expanded_live) = (plan.dead_blobs, plan.dead_git, plan.expanded_live_blobs);
        while !dead_blobs.is_empty() || !dead_git.is_empty() {
            if self.metadata_changed_since(epoch_before) {
                let (next_epoch, live_b, live_g) = self.recheck_live(home, pin_ttl).await?;
                expanded_live = live_b.clone();
                retain_dead(&mut dead_blobs, live_b, &mut report.kept_bytes);
                retain_dead(&mut dead_git, live_g, &mut report.kept_bytes);
                epoch_before = next_epoch;
                if dead_blobs.is_empty() && dead_git.is_empty() {
                    break;
                }
            }
            // Probe `.snapshot.lock` outside `self.lock` so a slow CLI holder never stalls peer handlers.
            let p_probe = pool.clone();
            let busy =
                run_blocking("GC barrier probe", move || p_probe.snapshot_barrier().map(|f| f.try_lock().is_err())).await?;
            if busy {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            let guard = self.lock.clone().write_owned().await;
            if self.metadata_changed_since(epoch_before) {
                continue;
            }
            let (_, live_pb, live_pg) = self.snapshot_pins(pin_ttl);
            let bn = dead_blobs.len().min(UNLINK_BATCH_SIZE);
            let gn = dead_git.len().min(UNLINK_BATCH_SIZE.saturating_sub(bn));
            let (bb, gb): (Vec<_>, Vec<_>) = (dead_blobs.drain(..bn).collect(), dead_git.drain(..gn).collect());
            let p_rm = pool.clone();
            let (del, freed, kept) = run_blocking("GC unlink batch", move || {
                let _guard = guard;
                let (d1, f1, k1) = p_rm.unlink_dead_batched(bb, threshold, &live_pb)?;
                let (d2, f2, k2) = p_rm.unlink_dead_batched(gb, threshold, &live_pg)?;
                Ok((d1 + d2, f1 + f2, k1 + k2))
            })
            .await?;
            report.deleted_objects += del;
            report.freed_bytes += freed;
            report.kept_bytes += kept;
            tokio::task::yield_now().await;
        }
        // Re-verify live blob closure if any metadata commit occurred during planning or unlinking.
        if expanded_live.is_some() && self.metadata_changed_since(epoch_before) {
            (epoch_before, expanded_live, _) = self.recheck_live(home, pin_ttl).await?;
        }
        if let Some(mut live) = expanded_live {
            live.extend(self.snapshot_pins(pin_ttl).1);
            let (p_plan, live_plan) = (pool.clone(), live.clone());
            let (base_rep, candidates) =
                run_blocking("GC pack plan", move || Ok(p_plan.plan_gc_packs_at(&live_plan, cutoff, grace))).await?;
            report.scanned_objects += base_rep.scanned_objects;
            report.kept_bytes += base_rep.kept_bytes;
            let mut removed_any = false;
            for cand in candidates {
                if self.metadata_changed_since(epoch_before) {
                    report.kept_bytes += cand.size_bytes;
                    continue;
                }
                let (p_repack, cand_ref) = (pool.clone(), cand.clone());
                let repack_ok = run_blocking("GC pack repack", move || p_repack.write_repack_candidate(&cand_ref)).await?;
                if !repack_ok {
                    report.kept_bytes += cand.size_bytes;
                    continue;
                }
                let guard = self.lock.clone().write_owned().await;
                let (_, live_pb, _) = self.snapshot_pins(pin_ttl);
                let removed =
                    if !self.metadata_changed_since(epoch_before) && !cand.dead_ids.iter().any(|id| live_pb.contains(id)) {
                        let (p_rm, name) = (pool.clone(), cand.name.clone());
                        run_blocking("GC pack unlink", move || {
                            let _guard = guard;
                            p_rm.remove_pack_if_stale(&name, threshold)
                        })
                        .await?
                    } else {
                        drop(guard);
                        false
                    };
                if removed {
                    report.deleted_objects += cand.dead_ids.len() as u64;
                    report.freed_bytes +=
                        if cand.surviving.is_empty() { cand.size_bytes } else { cand.size_bytes.saturating_sub(cand.live_bytes) };
                    if !cand.surviving.is_empty() {
                        report.kept_bytes += cand.live_bytes;
                    }
                    removed_any = true;
                } else {
                    report.kept_bytes += cand.size_bytes;
                }
                tokio::task::yield_now().await;
            }
            let p_comp = pool.clone();
            run_blocking("GC pack compact", move || {
                if removed_any {
                    p_comp.reload_packs();
                }
                let _ = p_comp.compact_loose_raw_blobs(&live, DEFAULT_COMPACT_BUDGET_BYTES, DEFAULT_MIN_PACK_BLOBS);
                Ok(())
            })
            .await?;
        }
        Ok(report)
    }

    /// Run a blocking GC cycle exclusively against probe/upload/commit handlers,
    /// passing all currently pinned blob and Git OIDs younger than `pin_ttl`.
    #[cfg(test)]
    pub async fn run_exclusive<F, R>(&self, pin_ttl: Duration, f: F) -> Result<R>
    where
        F: FnOnce(&HashSet<ObjectId>, &HashSet<GitOid>) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let guard = self.lock.clone().write_owned().await;
        let (_, pinned_blobs, pinned_git) = self.snapshot_pins(pin_ttl);
        run_blocking("GC task", move || {
            let _guard = guard;
            f(&pinned_blobs, &pinned_git)
        })
        .await
    }
}
