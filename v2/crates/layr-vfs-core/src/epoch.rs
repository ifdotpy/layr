//! 1-millisecond stacked upper-layer epochs (`upper_0 -> upper_1 -> ...`) (ADR-0005).
//!
//! Upper dirty file contents live in immutable per-epoch directories under
//! `<state_dir>/epochs/e_<id>/files/u_<seq>` (always created `0o700` on disk so
//! logical read-only modes like `0o555` never cause host `EACCES`).
//!
//! - `checkpoint(label)` freezes the active epoch read-only, snapshots ONLY the
//!   `O(dirty)` overlay metadata in memory, and opens a fresh empty epoch directory
//!   in `< 1 ms` with zero file copies.
//! - Modifying a file from a frozen epoch CoW-clones (`reflink_file`) it into the
//!   active epoch, leaving the frozen checkpoint 100% immutable.
//! - `rollback(epoch)` discards later epochs and restores the `O(dirty)` metadata
//!   snapshot in `< 1 ms` — recovering even after `rm -rf`.
//! - `fork_epochs_to(dst)` clones `<state_dir>/epochs` via `reflink_dir` (`clonefile`
//!   on macOS APFS / `FICLONE` on Linux) in `< 1 ms` CoW.

use crate::inode::LowerRef;
use crate::types::{VfsError, VfsResult};
use layr_objects::{reflink_dir, reflink_file};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Public metadata describing an epoch in a line's checkpoint stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpochInfo {
    pub epoch_id: u64,
    pub label: String,
    pub created_at: i64,
    pub frozen: bool,
}

/// Snapshot of one dirty/upper/modified entry at a checkpoint (`O(dirty)`).
#[derive(Clone, Debug)]
pub enum SnapshotEntryKind {
    UpperFile {
        upper_rel_path: String,
        upper_epoch: u64,
        size: u64,
        mode: u32,
        mtime: i64,
        mtime_nsec: u32,
    },
    LowerFileMeta {
        lower_ref: LowerRef,
        size: u64,
        mode: u32,
        mtime: i64,
        mtime_nsec: u32,
        has_explicit_mtime: bool,
    },
    Dir {
        mode: u32,
        mtime: i64,
        mtime_nsec: u32,
        in_upper: bool,
        has_explicit_mtime: bool,
        opaque: bool,
        whiteouts: HashSet<String>,
        lower_ref: Option<LowerRef>,
    },
    Symlink {
        target: String,
        mode: u32,
        mtime: i64,
        mtime_nsec: u32,
        in_upper: bool,
        is_managed_link: bool,
    },
}

#[derive(Clone, Debug)]
pub struct SnapshotEntry {
    pub rel_path: String,
    pub kind: SnapshotEntryKind,
}

/// Complete `O(dirty)` overlay metadata snapshot for a frozen checkpoint epoch.
#[derive(Clone, Debug)]
pub struct OverlaySnapshot {
    pub epoch_id: u64,
    pub label: String,
    pub created_at: i64,
    pub root_opaque: bool,
    pub root_whiteouts: HashSet<String>,
    pub root_mode: u32,
    pub root_mtime: i64,
    pub entries: Vec<SnapshotEntry>,
    pub dirty_paths: HashSet<String>,
}

/// Manages `<state_dir>/epochs/` directories, CoW upper files, and checkpoint snapshots.
#[derive(Debug)]
pub struct EpochManager {
    epochs_dir: PathBuf,
    active_epoch: u64,
    next_epoch_id: u64,
    next_file_seq: AtomicU64,
    /// Frozen checkpoint snapshots indexed by `epoch_id`.
    snapshots: BTreeMap<u64, OverlaySnapshot>,
    /// Set of epoch IDs whose backing files must remain immutable because at least one
    /// active checkpoint snapshot references them.
    frozen_epochs: HashSet<u64>,
}

impl EpochManager {
    pub fn open(state_dir: impl AsRef<Path>) -> VfsResult<Self> {
        let epochs_dir = state_dir.as_ref().join("epochs");
        ensure_owner_dir(&epochs_dir)?;
        let mgr = Self {
            epochs_dir,
            active_epoch: 0,
            next_epoch_id: 1,
            next_file_seq: AtomicU64::new(1),
            snapshots: BTreeMap::new(),
            frozen_epochs: HashSet::new(),
        };
        mgr.ensure_epoch_dir(0)?;
        Ok(mgr)
    }

    pub fn epochs_dir(&self) -> &Path {
        &self.epochs_dir
    }

    #[inline]
    pub fn active_epoch(&self) -> u64 {
        self.active_epoch
    }

    /// Observe an existing upper file path (e.g. `e_0/files/u_42`) during journal replay
    /// so future allocations never reuse an existing `u_<seq>` or `e_<id>`.
    pub fn observe_replayed_upper(&mut self, epoch: u64, rel_path: &str) {
        if epoch >= self.next_epoch_id {
            self.next_epoch_id = epoch.saturating_add(1);
        }
        if let Some(seq_str) = rel_path.rsplit('/').next().and_then(|s| s.strip_prefix("u_")) {
            if let Ok(seq) = seq_str.parse::<u64>() {
                self.next_file_seq
                    .fetch_max(seq.saturating_add(1), Ordering::AcqRel);
            }
        }
    }

    /// Return the absolute host path for a stored relative upper path (`e_<id>/files/u_<seq>`).
    pub fn resolve_upper_path(&self, rel_path: &str) -> PathBuf {
        self.epochs_dir.join(rel_path)
    }

    /// Allocate a brand-new unique relative upper file path inside an explicit `epoch`.
    pub fn alloc_upper_in_epoch(&self, epoch: u64) -> VfsResult<(u64, String, PathBuf)> {
        self.ensure_epoch_dir(epoch)?;
        let seq = self.next_file_seq.fetch_add(1, Ordering::AcqRel);
        let rel = format!("e_{epoch}/files/u_{seq}");
        let abs = self.epochs_dir.join(&rel);
        Ok((epoch, rel, abs))
    }

    /// Allocate a brand-new unique relative upper file path inside `active_epoch`.
    pub fn alloc_upper_rel_path(&self) -> VfsResult<(u64, String, PathBuf)> {
        self.alloc_upper_in_epoch(self.active_epoch)
    }

    /// CoW-clone an upper file from a frozen epoch into the active writable epoch.
    pub fn cow_clone_to_active(&self, src_rel_path: &str) -> VfsResult<(u64, String, PathBuf)> {
        let src_abs = self.resolve_upper_path(src_rel_path);
        let (epoch, dst_rel, dst_abs) = self.alloc_upper_rel_path()?;
        reflink_file(&src_abs, &dst_abs)?;
        ensure_owner_rw_file(&dst_abs)?;
        Ok((epoch, dst_rel, dst_abs))
    }

    /// True if `epoch_id` is frozen by a checkpoint and its files must NOT be mutated or deleted.
    #[inline]
    pub fn is_epoch_frozen(&self, epoch_id: u64) -> bool {
        self.frozen_epochs.contains(&epoch_id)
    }

    /// Return all frozen checkpoint snapshots in ascending `epoch_id` order.
    pub fn frozen_snapshots(&self) -> Vec<(u64, OverlaySnapshot)> {
        self.snapshots.iter().map(|(&id, s)| (id, s.clone())).collect()
    }

    /// Replace an existing frozen checkpoint snapshot (e.g. after one-time relocation copy-up).
    pub fn replace_frozen_snapshot(&mut self, epoch_id: u64, snap: OverlaySnapshot) {
        if self.snapshots.contains_key(&epoch_id) {
            self.snapshots.insert(epoch_id, snap);
        }
    }

    /// Freeze the current active epoch with `snapshot` and open a fresh writable epoch on top.
    /// Returns the frozen checkpoint epoch ID.
    pub fn push_checkpoint(&mut self, mut snapshot: OverlaySnapshot) -> VfsResult<u64> {
        let frozen_id = self.active_epoch;
        snapshot.epoch_id = frozen_id;
        self.frozen_epochs.insert(frozen_id);
        for e in &snapshot.entries {
            if let SnapshotEntryKind::UpperFile { upper_epoch, .. } = e.kind {
                self.frozen_epochs.insert(upper_epoch);
            }
        }
        self.snapshots.insert(frozen_id, snapshot);

        let new_active = self.next_epoch_id;
        self.next_epoch_id = self.next_epoch_id.saturating_add(1);
        self.active_epoch = new_active;
        self.ensure_epoch_dir(new_active)?;
        Ok(frozen_id)
    }

    /// Replay a journaled `EpochPush` with an explicit epoch ID.
    pub fn replay_push_checkpoint(&mut self, epoch_id: u64, mut snapshot: OverlaySnapshot) -> VfsResult<()> {
        snapshot.epoch_id = epoch_id;
        self.frozen_epochs.insert(epoch_id);
        for e in &snapshot.entries {
            if let SnapshotEntryKind::UpperFile { upper_epoch, .. } = e.kind {
                self.frozen_epochs.insert(upper_epoch);
            }
        }
        self.snapshots.insert(epoch_id, snapshot);
        let new_active = epoch_id.saturating_add(1);
        self.active_epoch = new_active;
        if new_active >= self.next_epoch_id {
            self.next_epoch_id = new_active.saturating_add(1);
        }
        self.ensure_epoch_dir(new_active)?;
        Ok(())
    }

    /// Roll back to `target_epoch`, discarding snapshots newer than `target_epoch` and
    /// opening a fresh writable epoch on top (while keeping `target_epoch` frozen so it
    /// can be rolled back to again!).
    pub fn rollback(&mut self, target_epoch: u64) -> VfsResult<(OverlaySnapshot, u64)> {
        let snap = self
            .snapshots
            .get(&target_epoch)
            .cloned()
            .ok_or_else(|| VfsError::InvalidInput(format!("unknown epoch {target_epoch}")))?;

        // Discard snapshots strictly newer than target_epoch
        let stale_epochs: Vec<u64> = self
            .snapshots
            .keys()
            .copied()
            .filter(|&e| e > target_epoch)
            .collect();
        for e in &stale_epochs {
            self.snapshots.remove(e);
            self.frozen_epochs.remove(e);
            let _ = fs::remove_dir_all(self.epochs_dir.join(format!("e_{e}")));
        }

        // Remove the discarded active epoch if it was never frozen
        let old_active = self.active_epoch;
        if old_active > target_epoch && !self.frozen_epochs.contains(&old_active) {
            let _ = fs::remove_dir_all(self.epochs_dir.join(format!("e_{old_active}")));
        }

        let new_active = self.next_epoch_id;
        self.next_epoch_id = self.next_epoch_id.saturating_add(1);
        self.active_epoch = new_active;
        self.ensure_epoch_dir(new_active)?;
        Ok((snap, new_active))
    }

    /// Ensure `active_epoch` is at least `epoch` (used after journal replay when a rolled-back
    /// active epoch wrote files in a higher epoch ID than the last surviving frozen checkpoint).
    pub fn ensure_active_epoch_at_least(&mut self, epoch: u64) -> VfsResult<()> {
        if epoch > self.active_epoch && !self.frozen_epochs.contains(&epoch) {
            self.active_epoch = epoch;
            if epoch >= self.next_epoch_id {
                self.next_epoch_id = epoch.saturating_add(1);
            }
            self.ensure_epoch_dir(epoch)?;
        }
        Ok(())
    }

    /// Replay a journaled `EpochRollback` deterministically.
    pub fn replay_rollback(
        &mut self,
        target_epoch: u64,
        new_active_epoch: u64,
    ) -> VfsResult<OverlaySnapshot> {
        let snap = self
            .snapshots
            .get(&target_epoch)
            .cloned()
            .ok_or_else(|| VfsError::InvalidInput(format!("unknown epoch {target_epoch}")))?;
        let stale: Vec<u64> = self
            .snapshots
            .keys()
            .copied()
            .filter(|&e| e > target_epoch)
            .collect();
        for e in stale {
            self.snapshots.remove(&e);
            self.frozen_epochs.remove(&e);
        }
        self.active_epoch = new_active_epoch;
        if new_active_epoch >= self.next_epoch_id {
            self.next_epoch_id = new_active_epoch.saturating_add(1);
        }
        self.ensure_epoch_dir(new_active_epoch)?;
        Ok(snap)
    }

    /// List all frozen checkpoints + the current active epoch.
    pub fn list_epochs(&self) -> Vec<EpochInfo> {
        let mut out: Vec<EpochInfo> = self
            .snapshots
            .values()
            .map(|s| EpochInfo {
                epoch_id: s.epoch_id,
                label: s.label.clone(),
                created_at: s.created_at,
                frozen: true,
            })
            .collect();
        out.push(EpochInfo {
            epoch_id: self.active_epoch,
            label: "active".to_string(),
            created_at: 0,
            frozen: false,
        });
        out
    }

    /// Clone all epochs CoW to `dst_state_dir/epochs` (`< 1 ms` via APFS `clonefile` / Linux `FICLONE`).
    pub fn fork_epochs_to(&self, dst_state_dir: &Path) -> VfsResult<()> {
        let dst_epochs = dst_state_dir.join("epochs");
        reflink_dir(&self.epochs_dir, &dst_epochs)?;
        Ok(())
    }

    /// Expire all rollback checkpoint snapshots on a live base switch without deleting
    /// upper files that may still be referenced by active overlay inodes or open handles.
    pub fn expire_checkpoints(&mut self) {
        self.snapshots.clear();
    }

    /// Clear all epochs and restart cleanly at epoch 0 (used on `switch_base(..., reset_upper = true)`).
    pub fn reset_all(&mut self) -> VfsResult<()> {
        if self.epochs_dir.is_dir() {
            for entry in fs::read_dir(&self.epochs_dir)? {
                let entry = entry?;
                let p = entry.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        self.snapshots.clear();
        self.frozen_epochs.clear();
        // Keep epoch IDs and `next_file_seq` strictly monotonic so late kernel `FORGET` of a
        // detached pre-reset inode can never collide with or unlink a post-reset upper file.
        let fresh = self.next_epoch_id;
        self.next_epoch_id = fresh.saturating_add(1);
        self.active_epoch = fresh;
        self.ensure_epoch_dir(fresh)?;
        Ok(())
    }

    pub fn ensure_epoch_dir(&self, epoch_id: u64) -> VfsResult<PathBuf> {
        let dir = self.epochs_dir.join(format!("e_{epoch_id}")).join("files");
        ensure_owner_dir(&dir)?;
        Ok(dir)
    }

    /// Clone in-memory epoch snapshots and counters for `fork_state`.
    pub fn clone_for_fork(&self, dst_state_dir: &Path) -> VfsResult<Self> {
        self.fork_epochs_to(dst_state_dir)?;
        let dst_epochs = dst_state_dir.join("epochs");
        let forked = Self {
            epochs_dir: dst_epochs,
            active_epoch: self.active_epoch,
            next_epoch_id: self.next_epoch_id,
            next_file_seq: AtomicU64::new(self.next_file_seq.load(Ordering::Acquire)),
            snapshots: self.snapshots.clone(),
            frozen_epochs: self.frozen_epochs.clone(),
        };
        forked.ensure_epoch_dir(forked.active_epoch)?;
        Ok(forked)
    }
}

/// Ensure a host directory exists with owner `0o700` permissions (never `0o555`!).
pub fn ensure_owner_dir(path: &Path) -> VfsResult<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Ensure a host upper file is owner-readable/writable (`0o600`), independent of logical VFS mode.
pub fn ensure_owner_rw_file(path: &Path) -> VfsResult<()> {
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}
