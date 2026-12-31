//! Cross-project fail-closed garbage collection and ephemeral run-directory sweeping (ADR-0002).

use crate::db::ProjectDb;
use crate::layer::MAIN_LAYER;
use crate::model::{LineRecord, WriteActivity};
use crate::repo::{LayerHeads, Repo};
use anyhow::{Result, bail};
use layr_objects::{
    EntryKind, GcReport, GcSweepPlan, GitObjKind, GitOid, ObjectId, ObjectPool, Tree,
    fsutil::{lstat_opt, opt_io},
    git_codec::git_tree_entries_with,
};
use serde_json::{Map, Value, from_str};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

fn is_plain_dir(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn is_plain_file(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn is_stopped(stop: Option<&AtomicBool>) -> bool {
    stop.is_some_and(|s| s.load(Ordering::Relaxed))
}

fn is_layr_project_dir(dir: &Path) -> bool {
    let db = dir.join("meta.sqlite");
    is_plain_file(&db) && ProjectDb::probe_layr_project_db(&db) == Some(true)
}

fn sweep_repos(repos: Vec<Repo>, grace: Duration) {
    for r in repos {
        r.sweep_orphan_run_dirs(grace);
        let _ = r.sweep_trash();
    }
}

fn remove_dir_checked(path: &Path, expected_dev: u64, mounts: &HashSet<PathBuf>) -> Result<()> {
    #[cfg(unix)]
    if !remove_dir_safe_inner(path, Some(expected_dev), mounts, None) {
        bail!("could not safely remove {} (mount point, project database, or I/O error)", path.display());
    }
    #[cfg(not(unix))]
    {
        let _ = (expected_dev, mounts);
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

/// Dedicated per-project staging directory for O(1) deferred deletion by `layr host` / `layr gc`.
pub const TRASH_DIR: &str = ".layr-trash";

/// Canonicalize `project_dir` (following a symlinked project root) and validate that `sub` is a
/// non-symlink direct child directory inside it.
pub(crate) fn validated_subdir_under(project_dir: &Path, sub: &str) -> Option<(PathBuf, PathBuf)> {
    let canon_proj = fs::canonicalize(project_dir).ok().filter(|p| p.is_dir())?;
    let dir = canon_proj.join(sub);
    let canon_dir = is_plain_dir(&dir).then(|| fs::canonicalize(&dir).ok()).flatten()?;
    (canon_dir.parent() == Some(canon_proj.as_path())).then_some((canon_proj, canon_dir))
}

fn try_lock_run_file(lock_path: &Path, run: &str) -> std::result::Result<Option<fs::File>, String> {
    opt_io(fs::File::options().read(true).write(true).open(lock_path))
        .map_err(|e| format!("cannot open runs/.{run}.lock: {e}"))?
        .map(|f| f.try_lock().map(|()| f).map_err(|_| format!("run lock runs/.{run}.lock is held")))
        .transpose()
}

fn older_than_grace(meta: &fs::Metadata, now: SystemTime, grace: Duration) -> bool {
    meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= grace)
}

// A probe can release its pin after read_dir, even with the snapshot barrier held.
// Other I/O errors must still stop collection before anything is swept.
fn open_run_pin(entry: &fs::DirEntry) -> std::io::Result<Option<fs::File>> {
    opt_io(entry.file_type().and_then(|kind| kind.is_file().then(|| fs::File::open(entry.path())).transpose()))
        .map(Option::flatten)
}

impl Repo {
    /// Fail-closed cross-project garbage collection across `<home>/projects/`.
    /// Sweeps unreferenced BLAKE3 blobs or Git objects ONLY when every reachable root set
    /// for that store was enumerated completely without I/O, permission, or key errors.
    pub fn gc_all_projects(home: impl AsRef<Path>, grace: Duration) -> Result<GcReport> {
        Self::gc_all_projects_with_pins(home, grace, &HashSet::new(), &HashSet::new())
    }

    /// Collect all live blob and Git roots across `<home>/projects/` plus `debug_snapshots`
    /// and caller-supplied pins under the exclusive GC barrier, returning the filesystem clock cutoff.
    pub fn collect_all_projects_live_objects(
        home: impl AsRef<Path>,
        grace: Option<Duration>,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<(HashSet<ObjectId>, HashSet<GitOid>, bool, bool, SystemTime)> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let barrier = pool.snapshot_barrier()?;
        barrier.lock()?;
        let (live_blobs, live_git, complete_blob_mark, complete_git_mark, repos_to_sweep) =
            Self::mark_projects_locked(home, &pool, grace, pinned_blobs, pinned_git)?;
        let cutoff = pool.fs_clock_cutoff(grace.unwrap_or(Duration::from_secs(1)))?;
        drop(barrier);
        if let Some(g) = grace {
            sweep_repos(repos_to_sweep, g);
        }
        Ok((live_blobs, live_git, complete_blob_mark, complete_git_mark, cutoff))
    }

    fn mark_projects_locked(
        home: &Path,
        pool: &ObjectPool,
        grace: Option<Duration>,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<(HashSet<ObjectId>, HashSet<GitOid>, bool, bool, Vec<Repo>)> {
        // Refresh the shared pack index once under the exclusive GC barrier to avoid per-project reloads.
        pool.reload_git_packs_if_changed();
        let (mut live_blobs, mut live_git, mut visited_trees) = (pinned_blobs.clone(), pinned_git.clone(), HashSet::new());
        let (project_dirs, discovered_ok) = discover_project_dirs(&home.join("projects"));
        if !discovered_ok {
            eprintln!(
                "warning: GC could not inspect all project directories under {} (pool sweep paused for safety)",
                home.join("projects").display()
            );
        }
        let (mut b_all, mut g_all, mut repos_to_sweep) = (discovered_ok, discovered_ok, Vec::new());
        for pdir in project_dirs {
            let pname = pdir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let r = match Self::open_dir(home, pdir, pname.clone()) {
                Ok(r) if !r.db.skip_for_sweep("GC") => r,
                res => {
                    if let Err(e) = res {
                        eprintln!("warning: GC skipped project '{pname}' (pool sweep paused for safety): {e:#}");
                    }
                    (b_all, g_all) = (false, false);
                    continue;
                }
            };
            let (b_ok, g_ok) = r
                .collect_live_objects_visited(pool, true, &mut live_blobs, &mut live_git, &mut visited_trees)
                .unwrap_or((false, false));
            b_all &= b_ok;
            g_all &= g_ok;
            if grace.is_some() {
                repos_to_sweep.push(r);
            }
        }
        b_all &= collect_debug_snapshot_blobs(&home.join("debug_snapshots"), pool, &mut live_blobs);
        Ok((live_blobs, live_git, b_all, g_all, repos_to_sweep))
    }

    pub fn plan_gc_all_projects_with_pins(
        home: impl AsRef<Path>,
        grace: Duration,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<GcSweepPlan> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let (b, g, b_ok, g_ok, cutoff) = Self::collect_all_projects_live_objects(home, Some(grace), pinned_blobs, pinned_git)?;
        pool.plan_sweep_unreferenced_at(&b, &g, cutoff, grace, b_ok, g_ok)
    }

    pub fn gc_all_projects_with_pins(
        home: impl AsRef<Path>,
        grace: Duration,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<GcReport> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let mut repos_to_sweep = Vec::new();
        let rep = pool.sweep_with_mark(grace, || {
            let (b, g, b_ok, g_ok, repos) = Self::mark_projects_locked(home, &pool, Some(grace), pinned_blobs, pinned_git)?;
            repos_to_sweep = repos;
            Ok((b, g, b_ok, g_ok))
        })?;
        sweep_repos(repos_to_sweep, grace);
        Ok(rep)
    }

    pub fn prune_corrupt_cache_entries(
        home: impl AsRef<Path>,
        grace: Duration,
        pinned_blobs: &HashSet<ObjectId>,
    ) -> Result<usize> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let cutoff = crate::now_unix().saturating_sub(grace.as_secs().min(i64::MAX as u64) as i64);
        let mut pruned = 0usize;
        for pdir in discover_project_dirs(&home.join("projects")).0 {
            let db_path = pdir.join("meta.sqlite");
            if !db_path.is_file() {
                continue;
            }
            let pname = pdir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let Ok(db) = ProjectDb::open_existing(&db_path) else {
                continue;
            };
            if db.skip_for_sweep("corrupt cache prune") {
                continue;
            }
            let bad: Vec<_> = db
                .read(|conn| {
                    let mut stmt =
                        conn.prepare("SELECT rowid, commit_oid, cache_name, tree_id FROM cache_entries WHERE created_at <= ?1")?;
                    Ok(stmt
                        .query_map([cutoff], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?)
                })
                .unwrap_or_default()
                .into_iter()
<<<<<<< ours
                .filter(|(_, _, _, hex)| {
                    ObjectId::from_hex(hex).is_err_and(|_| true)
                        || ObjectId::from_hex(hex).is_ok_and(|tid| {
                            !pinned_blobs.contains(&tid) && !cache_tree_objects_complete(&pool, &tid, &mut HashSet::new())
                        })
||||||| base
                .filter(|(_, _, _, hex)| match ObjectId::from_hex(hex) {
                    Ok(tid) => !pinned_blobs.contains(&tid) && !cache_tree_objects_complete(&pool, &tid, &mut HashSet::new()),
                    Err(_) => true,
=======
                .filter(|(_, _, _, hex)| match ObjectId::from_hex(hex) {
                    Ok(tid) => {
                        !pinned_blobs.contains(&tid)
                            && pool.has_blob(&tid)
                            && !cache_tree_objects_complete(&pool, &tid, &mut HashSet::new())
                    }
                    Err(_) => true,
>>>>>>> theirs
                })
                .collect();
            if bad.is_empty() {
                continue;
            }
            pruned += db.write(|tx| {
                let mut n = 0usize;
                for (rowid, commit_oid, cache_name, tree_id) in &bad {
                    if tx.execute(
                        "DELETE FROM cache_entries WHERE rowid = ?1 AND tree_id = ?2",
                        rusqlite::params![rowid, tree_id],
                    )? != 0
                    {
                        eprintln!(
                            "Background GC: pruned corrupt cache entry {pname}/{cache_name}@{} (missing objects)",
                            crate::short_oid(commit_oid)
                        );
                        n += 1;
                    }
                }
                Ok(n)
            })?;
        }
        Ok(pruned)
    }

    /// Best-effort cleanup of stale ephemeral `<project_dir>/runs/run-*` directories older than `grace`.
    /// Never removes runs marked `.keep`, runs containing any mount point (`st_dev` mismatch or
    /// Linux `/proc/self/mountinfo` bind mount), or runs whose `.<run_id>.lock` is held.
    pub fn sweep_orphan_run_dirs(&self, grace: Duration) {
        let Some(canon_runs) = self.validated_project_subdir("runs") else { return };
        let Some(mount_points) = read_active_mount_points() else {
            return;
        };
        #[cfg(unix)]
        let Some(runs_dev) = path_dev(&canon_runs) else { return };
        #[cfg(not(unix))]
        let runs_dev = 0;
        let now = SystemTime::now();
        let Ok(rd) = fs::read_dir(&canon_runs) else { return };
        for entry in rd.flatten() {
            let (path, name_os) = (entry.path(), entry.file_name());
            let name = name_os.to_string_lossy();
            let Ok(meta) = path.symlink_metadata() else { continue };
            if name.starts_with(".run-") && name.ends_with(".log") {
                if meta.is_file()
                    && older_than_grace(&meta, now, grace)
                    && fs::File::open(&path).is_ok_and(|f| f.try_lock().is_ok())
                {
                    for ext in ["log", "cancel", "result", "result.tmp"] {
                        let _ = fs::remove_file(path.with_extension(ext));
                    }
                }
                continue;
            }
            if !name.starts_with("run-")
                || !meta.is_dir()
                || canon_runs.join(format!(".{name}.keep")).exists()
                || dir_contains_project_db(&path)
                || !older_than_grace(&meta, now, grace)
            {
                continue;
            }
            let lock_path = canon_runs.join(format!(".{name}.lock"));
            let Ok(held_lock) = try_lock_run_file(&lock_path, &name) else {
                continue;
            };
            #[cfg(unix)]
            if dir_contains_mount_or_other_dev(&path, runs_dev, &mount_points) {
                continue;
            }
            let removed = remove_dir_checked(&path, runs_dev, &mount_points).is_ok();
            drop(held_lock);
            if removed {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }

    /// Scan once each native line that has no recorded write activity, so sibling `status` can fold
    /// it when it is inactive. Lines from before the record existed have none until they are scanned.
    /// A busy workspace or a pending workspace operation is left for a later sweep.
    pub fn backfill_write_activity(&self, dry_run: bool) -> Result<ActivityBackfill> {
        let mut report = ActivityBackfill { dry_run, ..Default::default() };
        let scannable = |l: &LineRecord| l.mount_kind == "native" && Path::new(&l.path).is_dir();
        for line in self.list_lines()? {
            if !scannable(&line) || line.write_activity != WriteActivity::Unrecorded {
                continue;
            }
            report.lines.push(line.name.clone());
            if dry_run {
                continue;
            }
            let scan = || -> std::result::Result<WriteActivity, String> {
                let _lock = self.try_lock_line_workspace(&line.name).map_err(|_| "workspace is busy".to_owned())?;
                let cur = self.get_line(&line.name).map_err(|e| format!("{e:#}"))?.ok_or("line was closed")?;
                if !scannable(&cur) {
                    return Err("the line changed before the scan".into());
                }
                if cur.write_activity != WriteActivity::Unrecorded {
                    return Ok(cur.write_activity);
                }
                if cur.pending_workspace_op {
                    return Err("a workspace operation is pending".into());
                }
                self.effective_layers_for_line(Path::new(&cur.path))
                    .and_then(|layers| self.scan_layers(&cur, &layers))
                    .map_err(|e| format!("{e:#}"))?;
                let after = self.get_line(&cur.name).map_err(|e| format!("{e:#}"))?.ok_or("line was closed")?;
                if after.write_activity == WriteActivity::Unrecorded {
                    return Err("the line changed during the scan".into());
                }
                Ok(after.write_activity)
            };
            match scan() {
                Ok(WriteActivity::Recorded(_)) => report.recorded.push(line.name),
                Ok(WriteActivity::Untrusted) => report.untrusted.push(line.name),
                Ok(WriteActivity::Unrecorded) => {}
                Err(why) => {
                    report.unrecorded.insert(line.name, why);
                }
            }
        }
        Ok(report)
    }

    /// Remove state that a finished run left behind after its `runs/run-X` dir is gone:
    /// `caches/run-X`, `vfs-state/run-X` and `git/run-X.git`. A dir is removed only when
    /// `runs/run-X` does not exist, nobody holds `runs/.run-X.lock`, no line uses the name,
    /// the dir is older than `grace`, and no visible process has its current directory,
    /// executable or an open file under it. With `dry_run`, nothing is removed.
    pub fn sweep_orphan_run_state(&self, grace: Duration, dry_run: bool) -> Result<RunStateSweep> {
        self.db.ensure_schema_not_newer("the run-state sweep")?;
        let mut report = RunStateSweep { dry_run, ..Default::default() };
        let Ok(canon_proj) = fs::canonicalize(&self.project_dir) else { return Ok(report) };
        let mut candidates = Vec::new();
        for (sub, suffix) in [("caches", ""), ("vfs-state", ""), ("git", ".git")] {
            let Some(root) = self.validated_project_subdir(sub) else { continue };
            let Ok(rd) = fs::read_dir(&root) else { continue };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(run) = name.strip_suffix(suffix).filter(|r| r.strip_prefix("run-").is_some_and(|id| !id.is_empty()))
                else {
                    continue;
                };
                candidates.push((root.clone(), format!("{sub}/{name}"), entry.path(), run.to_owned()));
            }
        }
        if candidates.is_empty() {
            return Ok(report);
        }
        let storage_keys: HashSet<String> =
            self.list_lines_with_archived()?.into_iter().flat_map(|l| [l.storage_key().to_owned(), l.name]).collect();
        let referenced = self.referenced_cache_scopes(dry_run)?;
        let runs = canon_proj.join("runs");
        let Some(mount_points) = read_active_mount_points() else { bail!("cannot read active mount points") };
        let held = crate::proc_paths::held_paths();
        let now = SystemTime::now();
        for (root, rel, path, run) in candidates {
            let Ok(meta) = path.symlink_metadata() else { continue };
            let res = (|| -> std::result::Result<Option<u64>, String> {
                if !meta.is_dir() {
                    return Err("not a plain directory".into());
                }
                if lstat_opt(&runs.join(&run)).map_err(|e| format!("cannot check runs/{run}: {e}"))?.is_some() {
                    return Ok(None);
                }
                if referenced.contains(&run) || storage_keys.contains(&run) {
                    return Err(format!("line '{run}' uses this name"));
                }
                let _lock = try_lock_run_file(&runs.join(format!(".{run}.lock")), &run)?;
                if !older_than_grace(&meta, now, grace) {
                    return Err("newer than the grace period".into());
                }
                let held = held.as_deref().ok_or("cannot list process paths on this platform")?;
                if let Some(h) = crate::proc_paths::first_held_under(held, &path) {
                    return Err(format!("in use: pid {} has {} {}", h.pid, h.kind, h.path.display()));
                }
                if dir_contains_project_db(&path) {
                    return Err("contains a project database".into());
                }
                let dev = path_dev(&root).unwrap_or(0);
                #[cfg(unix)]
                if dir_contains_mount_or_other_dev(&path, dev, &mount_points) {
                    return Err("contains a mount point or unreadable directory".into());
                }
                let bytes = dir_apparent_bytes(&path);
                if !dry_run {
                    remove_dir_checked(&path, dev, &mount_points).map_err(|e| format!("remove failed: {e:#}"))?;
                }
                Ok(Some(bytes))
            })();
            match res {
                Ok(Some(bytes)) => {
                    report.freed_bytes += bytes;
                    report.removed.push(RunStateRemoved { path: rel, bytes });
                }
                Ok(None) => {}
                Err(reason) => report.skipped.push(RunStateSkip { path: rel, reason }),
            }
        }
        Ok(report)
    }

    /// Remove queued `<project_dir>/.layr-trash/*` entries one at a time in a single bottom-up
    /// pass, preserving any mount point, unrelated file, or nested Layr project database.
    pub fn sweep_trash(&self) -> usize {
        let Some((canon_proj, trash)) = validated_subdir_under(&self.project_dir, TRASH_DIR) else {
            return 0;
        };
        sweep_trash_dir(&canon_proj, &trash, None, None)
    }

    /// Sweep `<home>/projects/*/.layr-trash` across validated Layr projects without opening SQLite.
    /// Checks `stop` between entries and directories so host shutdown never blocks, and tracks
    /// persistently undeletable entries in `failed` to avoid busy-looping.
    pub fn sweep_all_projects_trash(
        home: impl AsRef<Path>,
        stop: Option<&AtomicBool>,
        mut failed: Option<&mut HashSet<PathBuf>>,
    ) -> usize {
        let mut removed = 0;
        for entry in fs::read_dir(home.as_ref().join("projects")).into_iter().flatten().flatten() {
            if is_stopped(stop) {
                break;
            }
            if let Some((canon_pdir, canon_trash)) = validated_subdir_under(&entry.path(), TRASH_DIR) {
                removed += sweep_trash_dir(&canon_pdir, &canon_trash, stop, failed.as_deref_mut());
            }
        }
        removed
    }

    #[cfg(test)]
    pub(crate) fn collect_live_objects(
        &self,
        live_blobs: &mut HashSet<ObjectId>,
        live_git: &mut HashSet<GitOid>,
    ) -> Result<(bool, bool)> {
        self.collect_live_objects_visited(&self.pool, false, live_blobs, live_git, &mut HashSet::new())
    }

    /// Collect all live blob and Git OIDs reachable from refs, lines, open/queued changes,
    /// checkpoints, native Git dirs, and retained `op_log` entries. Returns `(blobs_complete, git_complete)`.
    fn collect_live_objects_visited(
        &self,
        pool: &ObjectPool,
        pinned: bool,
        live_blobs: &mut HashSet<ObjectId>,
        live_git: &mut HashSet<GitOid>,
        visited_trees: &mut HashSet<GitOid>,
    ) -> Result<(bool, bool)> {
        let (mut complete_blob_mark, mut complete_git_mark) = (true, true);
        let keys = self.layer_keys().unwrap_or_else(|_| {
            complete_blob_mark = false;
            BTreeMap::new()
        });
        self.db.read(|conn| {
            // A newer Layr may keep roots this version does not read (for example archived lines).
            let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version > crate::db::CURRENT_SCHEMA_VERSION {
                (complete_blob_mark, complete_git_mark) = (false, false);
                return Ok(());
            }
            let mut roots: Vec<(String, String)> = Vec::new();
            let mut git_layers: HashSet<String> = HashSet::from([MAIN_LAYER.to_string()]);
            each_row(conn, "SELECT name, visibility FROM layers", |r| {
                let (name, vis): (String, String) = r.try_into()?;
                if crate::LayerVisibility::from_str(&vis).is_git_backed() {
                    git_layers.insert(name);
                }
                Ok(())
            })?;
            each_row(conn, "SELECT layer, target_oid FROM refs", |r| {
                roots.push(r.try_into()?);
                Ok(())
            })?;
            let mut line_paths: Vec<PathBuf> = Vec::new();
            let mut archived_paths: Vec<Vec<PathBuf>> = Vec::new();
            each_row(
                conn,
                "SELECT name, path, storage_id, is_attached, layer_heads_json, pending_from_heads_json FROM lines",
                |r| {
                    let (name, p, sid, is_att, h, pending): (String, String, Option<String>, bool, String, Option<String>) =
                        r.try_into()?;
                    line_paths.push(if self.is_managed_line_parts(&name, &p, sid.as_deref(), is_att) {
                        self.project_dir.join("lines").join(&name)
                    } else {
                        PathBuf::from(p)
                    });
                    for raw in [Some(h), pending].into_iter().flatten() {
                        match from_str::<LayerHeads>(&raw) {
                            Ok(map) => roots.extend(map),
                            Err(_) => (complete_blob_mark, complete_git_mark) = (false, false),
                        }
                    }
                    Ok(())
                },
            )?;
            // Archived lines keep their heads, pending heads and Git dirs (index, reflog) as roots.
            match Self::read_archive(&self.project_dir, conn) {
                Ok(archived) => {
                    for a in archived {
                        archived_paths.push(self.archived_workspace_candidates(&a));
                        roots.extend(a.record.layer_heads);
                        roots.extend(a.pending_heads.unwrap_or_default());
                    }
                }
                Err(_) => (complete_blob_mark, complete_git_mark) = (false, false),
            }
            each_row(conn, "SELECT head_oid, source_head_oid FROM changes WHERE status IN ('open', 'queued')", |r| {
                let (h, s): (String, Option<String>) = r.try_into()?;
                roots.extend([Some(h), s].into_iter().flatten().filter(|s| !s.is_empty()).map(|s| (MAIN_LAYER.into(), s)));
                Ok(())
            })?;
            each_row(conn, "SELECT before_json, after_json FROM op_log", |r| {
                for snap_s in [r.get::<_, String>(0)?, r.get::<_, String>(1)?] {
                    match Self::parse_op_snapshot(&snap_s) {
                        Ok((rs, ls)) => {
                            roots.extend(rs.into_iter().map(|r| (r.layer, r.target_oid)));
                            roots.extend(ls.into_iter().flat_map(|l| l.layer_heads));
                        }
                        Err(_) => (complete_blob_mark, complete_git_mark) = (false, false),
                    }
                }
                Ok(())
            })?;
            if !collect_checkpoint_roots(&self.project_dir.join("checkpoints"), &mut roots) {
                (complete_blob_mark, complete_git_mark) = (false, false);
            }
            let mut git_root_trees: HashSet<GitOid> = HashSet::new();
            let mut mark_input = |(tree, heads): (String, LayerHeads)| -> Result<()> {
                git_root_trees.insert(GitOid::from_hex(&tree)?);
                roots.extend(heads);
                Ok(())
            };
            each_row(conn, "SELECT work_input FROM run_logs WHERE work_input IS NOT NULL", |r| {
                mark_input(from_str(&r.get::<_, String>(0)?)?)
            })?;
            let mut visited_cache_trees = HashSet::new();
            match lstat_opt(&self.project_dir.join("runs")) {
                Ok(None) => {}
                Ok(Some(m)) if m.is_dir() => match self.validated_project_subdir("runs") {
                    Some(runs) => {
                        for entry in fs::read_dir(runs)? {
                            let entry = entry?;
                            let name = entry.file_name();
                            let name = name.to_string_lossy();
                            let cache = name.starts_with(".cache-");
                            if !(cache || name.starts_with(".tree-")) {
                                continue;
                            }
                            let Some(file) = open_run_pin(&entry)? else { continue };
                            if file.try_lock().is_ok() {
                                let _ = fs::remove_file(entry.path()); // Owner exited without dropping the pin.
                                continue;
                            }
                            if cache {
                                for id in serde_json::from_reader::<_, Vec<ObjectId>>(file)? {
                                    if !collect_cache_tree_oids(&self.pool, &id, live_blobs, &mut visited_cache_trees) {
                                        complete_blob_mark = false;
                                    }
                                }
                            } else {
                                mark_input(serde_json::from_reader(file)?)?;
                            }
                        }
                    }
                    None => (complete_blob_mark, complete_git_mark) = (false, false),
                },
                _ => (complete_blob_mark, complete_git_mark) = (false, false),
            }
            let mut commits_map: HashMap<String, (String, String, bool)> = HashMap::new();
            each_row(conn, "SELECT oid, tree_id, parents_json, raw_git IS NOT NULL FROM commits", |r| {
                commits_map.insert(r.get(0)?, (r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0));
                Ok(())
            })?;
            let mut visited = HashSet::new();
            let mut visited_git_commits: HashSet<GitOid> = HashSet::new();
            while let Some((layer, oid)) = roots.pop() {
                if !visited.insert((layer.clone(), oid.clone())) {
                    continue;
                }
                let entry = commits_map.get(&oid);
                let has_raw_git = entry.is_some_and(|(_, _, rg)| *rg);
                let is_git = git_layers.contains(&layer)
                    || oid.len() == 40
                    || has_raw_git
                    || GitOid::from_hex(&oid).is_ok_and(|go| pool.has_git(&go));
                let Some((tree_id, parents_s, _)) = entry else {
                    if !is_git {
                        complete_blob_mark = false;
                        continue;
                    }
                    match GitOid::from_hex(&oid).ok().and_then(|go| pool.peel_git_tag_chain(&go, pinned, false).ok().flatten()) {
                        Some((tags, target, GitObjKind::Commit)) if !tags.is_empty() => {
                            live_git.extend(tags);
                            roots.push((layer.clone(), target.to_hex()));
                        }
                        Some((tags, target, kind @ (GitObjKind::Tree | GitObjKind::Blob))) => {
                            live_git.extend(tags);
                            live_git.insert(target);
                            if kind == GitObjKind::Tree {
                                git_root_trees.insert(target);
                            }
                        }
                        _ => complete_git_mark = false,
                        if oid.len() == 64 && self.git_hash_algo() == layr_objects::GitHashAlgo::Sha256 {
                            complete_git_mark = false;
                        }
                    }
                    continue;
                };
<<<<<<< ours
                let parents_ok = serde_json::from_str::<Vec<String>>(parents_s)
                    .map(|ps| roots.extend(ps.into_iter().map(|p| (layer.clone(), p))))
                    .is_ok();
                if !parents_ok {
                    (complete_blob_mark, complete_git_mark) = (false, false);
                }
||||||| base
                let parents_ok = match serde_json::from_str::<Vec<String>>(parents_s) {
                    Ok(parents) => {
                        for p in parents {
                            roots.push((layer.clone(), p));
                        }
                        true
                    }
                    Err(_) => {
                        (complete_blob_mark, complete_git_mark) = (false, false);
                        false
                    }
                };
=======
                let parents_ok = match from_str::<Vec<String>>(parents_s) {
                    Ok(parents) => {
                        for p in parents {
                            roots.push((layer.clone(), p));
                        }
                        true
                    }
                    Err(_) => {
                        (complete_blob_mark, complete_git_mark) = (false, false);
                        false
                    }
                };
>>>>>>> theirs
                if is_git {
                    if let Ok(go) = GitOid::from_hex(&oid) {
                        live_git.insert(go);
                        if let Ok(gt) = GitOid::from_hex(tree_id) {
                            git_root_trees.insert(gt);
                            if parents_ok {
                                visited_git_commits.insert(go);
                            }
                        } else {
                            complete_git_mark = false;
                        }
<<<<<<< ours
                    } else {
                        complete_git_mark = false;
                    }
                } else {
                    live_blobs.extend(ObjectId::from_hex(&oid).ok());
                    if let Ok(pt) = ObjectId::from_hex(tree_id) {
                        live_blobs.insert(pt);
                        complete_blob_mark &= self
||||||| base
                        _ => complete_git_mark = false,
                    }
                } else {
                    if let Ok(po) = ObjectId::from_hex(&oid) {
                        live_blobs.insert(po);
                    }
                    if let Ok(pt) = ObjectId::from_hex(tree_id) {
                        live_blobs.insert(pt);
                        let ok = self
=======
                        _ => complete_git_mark = false,
                    }
                } else {
                    mark_hex_blob(&oid, live_blobs, &mut complete_blob_mark, |_| true);
                    if let Some(pt) = mark_hex_blob(tree_id, live_blobs, &mut complete_blob_mark, |_| true)
                        && self
>>>>>>> theirs
                            .get_private_object_any_key(&layer, "tree", &pt, keys.get(&layer))
                            .ok()
                            .and_then(|raw| Tree::decode(&raw).ok())
                            .map(|t| live_blobs.extend(t.entries.values().filter_map(|e| e.object_id)))
<<<<<<< ours
                            .is_some();
||||||| base
                            .is_some();
                        if !ok {
                            complete_blob_mark = false;
                        }
=======
                            .is_none()
                    {
                        complete_blob_mark = false;
>>>>>>> theirs
                    }
                }
            }
            complete_git_mark &= collect_git_tree_oids_parallel(pool, pinned, &git_root_trees, live_git, visited_trees);
            each_row(conn, "SELECT tree_id FROM cache_entries", |r| {
                if let Some(tid) = mark_hex_blob(&r.get::<_, String>(0)?, live_blobs, &mut complete_blob_mark, |_| false)
                    && self.pool.has_blob(&tid)
                    && !collect_cache_tree_oids(&self.pool, &tid, live_blobs, &mut visited_cache_trees)
                {
                    complete_blob_mark = false;
                }
                Ok(())
            })?;
            each_row(
                conn,
                "SELECT object_id FROM action_cache UNION ALL SELECT object_id FROM run_logs
                UNION ALL SELECT value FROM run_logs, json_each(report, '$.artifacts')",
                |r| {
                    mark_hex_blob(&r.get::<_, String>(0)?, live_blobs, &mut complete_blob_mark, |id| self.pool.has_blob(id));
                    Ok(())
                },
            )?;
            each_row(conn, "SELECT blobs_json FROM attachments", |r| {
                match from_str::<Vec<String>>(&r.get::<_, String>(0)?) {
                    Ok(list) => {
                        for s in &list {
                            mark_hex_blob(s, live_blobs, &mut complete_blob_mark, |_| true);
                        }
                    }
                    Err(_) => complete_blob_mark = false,
                }
                Ok(())
            })?;
            complete_git_mark &= mark_native_git_roots(
                &self.project_dir,
                &line_paths,
                &archived_paths,
                live_git,
                complete_git_mark,
                &visited_git_commits,
            );
            Ok(())
        })?;
        Ok((complete_blob_mark, complete_git_mark))
    }
}

fn mark_hex_blob(
    hex: &str,
    live: &mut HashSet<ObjectId>,
    ok: &mut bool,
    keep: impl FnOnce(&ObjectId) -> bool,
) -> Option<ObjectId> {
    match ObjectId::from_hex(hex) {
        Ok(id) => {
            if keep(&id) {
                live.insert(id);
            }
            Some(id)
        }
        Err(_) => {
            *ok = false;
            None
        }
    }
}

/// Run `on_row` on each row of `sql` as it is read. The first failure stops the query.
fn each_row(conn: &rusqlite::Connection, sql: &str, mut on_row: impl FnMut(&rusqlite::Row<'_>) -> Result<()>) -> Result<()> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        on_row(row)?;
    }
    Ok(())
}

/// Result of [`Repo::backfill_write_activity`]: native lines with no recorded write activity.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ActivityBackfill {
    pub dry_run: bool,
    /// Lines that had no record (with `dry_run`, the lines a run would scan).
    pub lines: Vec<String>,
    pub recorded: Vec<String>,
    /// Recorded as untrusted: the file times cannot be trusted, so the line always counts as active.
    pub untrusted: Vec<String>,
    /// Line -> why it still has no record (busy, pending, closed, or the scan failed).
    pub unrecorded: LayerHeads,
}

/// Result of [`Repo::sweep_orphan_run_state`]. Paths are relative to the project dir.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct RunStateSweep {
    pub dry_run: bool,
    pub removed: Vec<RunStateRemoved>,
    pub skipped: Vec<RunStateSkip>,
    pub freed_bytes: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RunStateRemoved {
    pub path: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RunStateSkip {
    pub path: String,
    pub reason: String,
}

/// Apparent size of the files under `dir` (symlinks are not followed).
fn dir_apparent_bytes(dir: &Path) -> u64 {
    let (mut total, mut stack) = (0, vec![dir.to_path_buf()]);
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if let Ok(m) = p.symlink_metadata() {
                if m.is_dir() {
                    stack.push(p);
                } else {
                    total += m.len();
                }
            }
        }
    }
    total
}

fn read_active_mount_points() -> Option<HashSet<PathBuf>> {
    layr_objects::mountinfo::read().ok().map(|rows| rows.into_iter().map(|r| r.mount_point).collect())
}

#[cfg(unix)]
fn dir_contains_mount_or_other_dev(dir: &Path, expected_dev: u64, mounts: &HashSet<PathBuf>) -> bool {
    let Ok(meta) = dir.symlink_metadata() else {
        return true;
    };
    if meta.is_symlink() {
        return false;
    }
    if meta.dev() != expected_dev || mounts.contains(dir) {
        return true;
    }
    meta.is_dir()
        && fs::read_dir(dir)
            .map_or(true, |rd| rd.flatten().any(|e| dir_contains_mount_or_other_dev(&e.path(), expected_dev, mounts)))
}

fn is_trash_entry_name(name: &str) -> bool {
    name.split_once('-').is_some_and(|(hex, kind)| {
        hex.len() == 32
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && matches!(kind, "line" | "cache" | "vfs-state" | "git" | "checkpoints")
    })
}

/// Atomically move `target` into `<project_dir>/.layr-trash/<uuid7>-<kind>` in O(1).
pub(crate) fn move_to_trash(project_dir: &Path, target: &Path, kind: &str) -> bool {
    let _ = fs::create_dir(project_dir.join(TRASH_DIR));
    let Some((cp, ct)) = validated_subdir_under(project_dir, TRASH_DIR) else {
        return false;
    };
    #[cfg(unix)]
    if path_dev(&cp).is_none_or(|d| path_dev(&ct) != Some(d)) {
        return false;
    }
    !dir_has_direct_project_db(&ct) && fs::rename(target, ct.join(format!("{}-{kind}", uuid::Uuid::now_v7().simple()))).is_ok()
}

/// Remove `target` synchronously in one bottom-up pass, failing closed on unreadable mount tables
/// or cross-device / mounted roots while preserving nested Layr project DBs.
pub(crate) fn remove_dir_safe_preserving_dbs(target: &Path) -> bool {
    let Some(mounts) = read_active_mount_points() else {
        return false;
    };
    let expected_dev = target.parent().and_then(path_dev);
    (expected_dev.is_some() || cfg!(not(unix))) && remove_dir_safe_inner(target, expected_dev, &mounts, None)
}

/// The filesystem of `p` itself. Always `None` where there are no device numbers.
fn path_dev(p: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        p.symlink_metadata().ok().map(|m| m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        None
    }
}

fn sweep_trash_dir(
    project_dir: &Path,
    trash: &Path,
    stop: Option<&AtomicBool>,
    mut failed: Option<&mut HashSet<PathBuf>>,
) -> usize {
    if dir_has_direct_project_db(trash) {
        return 0;
    }
    let Ok(rd) = fs::read_dir(trash) else {
        return 0;
    };
    let entries: Vec<PathBuf> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (e.file_type().is_ok_and(|ft| ft.is_dir())
                && is_trash_entry_name(&e.file_name().to_string_lossy())
                && !failed.as_ref().is_some_and(|f| f.contains(&p)))
            .then_some(p)
        })
        .collect();
    if entries.is_empty() || !is_layr_project_dir(project_dir) {
        return 0;
    }
    // Only parse /proc/self/mountinfo when there are actual trash directories to sweep.
    let Some(mounts) = read_active_mount_points().filter(|m| !m.contains(trash)) else {
        return 0;
    };
    let expected_dev = path_dev(project_dir);
    if path_dev(trash) != expected_dev || (cfg!(unix) && expected_dev.is_none()) {
        return 0;
    }
    let mut removed = 0;
    for p in entries {
        if is_stopped(stop) {
            break;
        }
        if remove_dir_safe_inner(&p, expected_dev, &mounts, stop) {
            removed += 1;
        } else if !is_stopped(stop)
            && let Some(ref mut f) = failed
        {
            f.insert(p);
        }
        std::thread::yield_now();
    }
    removed
}

pub(crate) fn dir_has_direct_project_db(dir: &Path) -> bool {
    let db = dir.join("meta.sqlite");
    is_plain_file(&db) && !matches!(ProjectDb::probe_layr_project_db(&db), Some(false))
}

/// Single-pass bottom-up safe remover. Returns `true` if removed, `false` if preserved, cancelled,
/// or an I/O error prevented safe removal. Always preserves mount points and Layr project DBs.
fn remove_dir_safe_inner(path: &Path, expected_dev: Option<u64>, mounts: &HashSet<PathBuf>, stop: Option<&AtomicBool>) -> bool {
    if is_stopped(stop) {
        return false;
    }
    let Ok(opt_meta) = lstat_opt(path) else {
        return false;
    };
    let Some(meta) = opt_meta else {
        return true;
    };
    #[cfg(unix)]
<<<<<<< ours
    if !meta.is_symlink() && (mounts.contains(path) || (meta.is_dir() && expected_dev.is_some_and(|d| meta.dev() != d))) {
||||||| base
    if !meta.is_symlink()
        && (mounts.contains(path)
            || (meta.is_dir() && {
                use std::os::unix::fs::MetadataExt;
                expected_dev.is_some_and(|d| meta.dev() != d)
            }))
    {
=======
    if !meta.is_symlink() && (mounts.contains(path) || (meta.is_dir() && { expected_dev.is_some_and(|d| meta.dev() != d) })) {
>>>>>>> theirs
        return false;
    }
    #[cfg(not(unix))]
    let _ = (expected_dev, mounts);
    #[cfg(windows)]
    if !meta.is_symlink() && meta.permissions().readonly() {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
    if !meta.is_dir() {
        return opt_io(fs::remove_file(path)).is_ok();
    }
    if dir_has_direct_project_db(path) {
        return false;
    }
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700
            && let Ok(dir_f) = layr_objects::fsutil::open_nofollow(path, false, true)
            && dir_f.set_permissions(fs::Permissions::from_mode(mode | 0o700)).is_ok()
            && dir_has_direct_project_db(path)
        {
            return false;
        }
    }
    let Ok(rd) = fs::read_dir(path) else {
        return false;
    };
    let mut kept = false;
    for entry in rd {
        if is_stopped(stop) {
            return false;
        }
        kept |= entry.map_or(true, |e| !remove_dir_safe_inner(&e.path(), expected_dev, mounts, stop));
    }
    !kept && opt_io(fs::remove_dir(path)).is_ok()
}

/// Returns `true` if `dir` or any non-symlink descendant directory contains a Layr `meta.sqlite`
/// (iterative, unbounded depth, fail-closed: unreadable directories conservatively return `true`).
pub fn dir_contains_project_db(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if dir_has_direct_project_db(&d) {
            return true;
        }
        let Ok(rd) = fs::read_dir(&d) else {
            return true;
        };
        for entry in rd {
            let Ok((p, ft)) = entry.and_then(|e| Ok((e.path(), e.file_type()?))) else {
                return true;
            };
            if ft.is_dir() {
                stack.push(p);
            }
        }
    }
    false
}

/// Iterative, unbounded-depth fail-closed discovery of all Layr project directories containing a
/// valid Layr `meta.sqlite`. Finds every legacy nested v2.6.4 project (including under `lines/`,
/// `caches/`, `runs/`, `vfs-state/`, `_unpacked/`, or dot-prefixed names) while ignoring unrelated
/// app `meta.sqlite` files and workspace file symlinks (e.g. inside kept runs).
pub fn discover_project_dirs(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut complete = true;
    let mut visited = HashSet::new();
    #[cfg(unix)]
    let mut visited_ino: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let mut stack: Vec<(PathBuf, bool, bool)> = vec![(root.to_path_buf(), false, true)];
    while let Some((dir, inside_project, is_root)) = stack.pop() {
        let rd = match opt_io(fs::read_dir(&dir)) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        for entry in rd {
            let Ok((ft, e)) = entry.and_then(|e| Ok((e.file_type()?, e))) else {
                complete = false;
                continue;
            };
            let p = e.path();
            if ft.is_symlink() {
                if is_root
                    && let Ok(canon) = fs::canonicalize(&p)
                    && canon.is_dir()
                    && is_layr_project_dir(&canon)
                {
                    #[cfg(unix)]
<<<<<<< ours
                    {
                        let Ok(cm) = fs::metadata(&canon) else {
                            complete = false;
                            continue;
                        };
                        if let Some(prev) = visited_ino.insert((cm.dev(), cm.ino()), canon.clone()) {
                            let Ok(pc) = fs::canonicalize(&prev) else {
                                complete = false;
                                continue;
                            };
                            visited.insert(pc);
                        }
                    }
                    if visited.insert(canon.clone()) {
||||||| base
                    let new_ino = fs::metadata(&canon)
                        .ok()
                        .map(|cm| {
                            use std::os::unix::fs::MetadataExt;
                            visited_ino.insert((cm.dev(), cm.ino()))
                        })
                        .unwrap_or(true);
                    #[cfg(not(unix))]
                    let new_ino = true;
                    if visited.insert(canon.clone()) && new_ino {
=======
                    let new_ino = fs::metadata(&canon).ok().map(|cm| visited_ino.insert((cm.dev(), cm.ino()))).unwrap_or(true);
                    #[cfg(not(unix))]
                    let new_ino = true;
                    if visited.insert(canon.clone()) && new_ino {
>>>>>>> theirs
                        out.push(canon.clone());
                        stack.push((canon, true, false));
                    }
                    continue;
                }
                if (!inside_project && fs::metadata(&p).is_ok_and(|tm| tm.is_dir()))
                    || ProjectDb::probe_layr_project_db(&p.join("meta.sqlite")) != Some(false)
                {
                    complete = false;
                }
                continue;
            }
            if !ft.is_dir() {
                continue;
            }
            #[cfg(unix)]
<<<<<<< ours
            match e
                .metadata()
                .ok()
                .and_then(|m| dedup_dir_by_inode(&p, (m.dev(), m.ino()), &mut visited_ino, &mut visited, |x| fs::canonicalize(x)))
            {
                Some(true) => {}
                Some(false) => continue,
                None => {
                    complete = false;
                    continue;
||||||| base
            if let Ok(m) = e.metadata() {
                use std::os::unix::fs::MetadataExt;
                if !visited_ino.insert((m.dev(), m.ino())) {
                    // Confirm canonical path on inode collision so filesystems with non-unique
                    // inodes never silently skip a distinct project during GC.
                    if fs::canonicalize(&p).ok().is_none_or(|c| !visited.insert(c)) {
                        continue;
                    }
=======
            if let Ok(m) = e.metadata()
                && !visited_ino.insert((m.dev(), m.ino()))
            {
                // Confirm canonical path on inode collision so filesystems with non-unique
                // inodes never silently skip a distinct project during GC.
                if fs::canonicalize(&p).ok().is_none_or(|c| !visited.insert(c)) {
                    continue;
>>>>>>> theirs
                }
            }
            #[cfg(not(unix))]
            match fs::canonicalize(&p) {
                Ok(canon) if !visited.insert(canon) => continue,
                Ok(_) => {}
                Err(_) => {
                    complete = false;
                    continue;
                }
            }
            let db_path = p.join("meta.sqlite");
            let verdict = match lstat_opt(&db_path) {
                Ok(Some(sm)) if sm.is_file() => ProjectDb::probe_layr_project_db(&db_path),
                Ok(None) => Some(false),
                _ => None,
            };
            if verdict == Some(true) {
                out.push(p.clone());
            } else if verdict.is_none() {
                complete = false;
            }
            stack.push((p, verdict == Some(true) || inside_project, false));
        }
    }
    (out, complete)
}

/// Deduplicate directories by `(dev, ino)` without calling `canonicalize` on the common path.
/// Returns `Some(true)` to visit, `Some(false)` to skip, or `None` when `canonicalize` fails
/// on an inode collision so GC fails closed instead of silently skipping a project.
#[cfg(unix)]
fn dedup_dir_by_inode(
    path: &Path,
    ino_key: (u64, u64),
    visited_ino: &mut HashMap<(u64, u64), PathBuf>,
    visited: &mut HashSet<PathBuf>,
    mut canon: impl FnMut(&Path) -> std::io::Result<PathBuf>,
) -> Option<bool> {
    match visited_ino.entry(ino_key) {
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert(path.to_path_buf());
            Some(true)
        }
        std::collections::hash_map::Entry::Occupied(o) => {
            visited.insert(canon(o.get()).ok()?);
            Some(visited.insert(canon(path).ok()?))
        }
    }
}

fn collect_checkpoint_roots(ckpt_dir: &Path, roots: &mut Vec<(String, String)>) -> bool {
    match lstat_opt(ckpt_dir) {
        Ok(Some(m)) if m.is_dir() => {}
        Ok(None) => return true,
        _ => return false,
    }
    let Ok(lines_rd) = fs::read_dir(ckpt_dir) else {
        return false;
    };
    let mut complete = true;
    let mut ingest = |p: &Path| -> bool {
        if !is_plain_file(p) {
            return false;
        }
        let Some(map) = fs::read_to_string(p).ok().and_then(|r| from_str::<Map<String, Value>>(&r).ok()) else {
            return false;
        };
        match map.get("base_heads") {
            None | Some(Value::Null) => true,
            Some(Value::Object(obj)) => {
                for (l, o) in obj {
                    let Some(s) = o.as_str() else {
                        return false;
                    };
                    if !s.is_empty() {
                        roots.push((l.clone(), s.to_string()));
                    }
                }
                true
            }
            _ => false,
        }
    };
    for le in lines_rd {
        let Ok(lp) = le.map(|e| e.path()) else {
            complete = false;
            continue;
        };
        let Ok(lm) = lp.symlink_metadata() else {
            complete = false;
            continue;
        };
        if lm.is_symlink() || !lm.is_dir() {
            complete &= !lm.is_symlink();
            continue;
        }
        let Ok(rd) = fs::read_dir(&lp) else {
            complete = false;
            continue;
        };
        for e in rd {
            let Ok(p) = e.map(|e| e.path()) else {
                complete = false;
                continue;
            };
            let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if (fname.starts_with("e_") || fname.starts_with("v_")) && fname.ends_with(".meta.json") {
                complete &= ingest(&p);
            } else if fname.starts_with("e_") && is_plain_dir(&p) {
                let leg = p.join(".checkpoint.json");
                complete &= matches!(lstat_opt(&leg), Ok(None)) || matches!(lstat_opt(&leg), Ok(Some(_)) if ingest(&leg));
            }
        }
    }
    complete
}

/// Recursively walk `dir` without following symlinks, calling `on_file` for every regular file.
/// Returns `true` if `dir` does not exist or every entry is a directory or passes `on_file`.
fn walk_dir_files_checked(dir: &Path, mut on_file: impl FnMut(&fs::DirEntry) -> bool) -> bool {
    match lstat_opt(dir) {
        Ok(None) => return true,
        Ok(Some(m)) if m.is_dir() => {}
        _ => return false,
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            return false;
        };
        for entry in rd {
            let Ok((e, ft)) = entry.and_then(|e| {
                let ft = e.file_type()?;
                Ok((e, ft))
            }) else {
                return false;
            };
            if ft.is_dir() {
                stack.push(e.path());
            } else if !ft.is_file() || !on_file(&e) {
                return false;
            }
        }
    }
    true
}

/// The registrations in `<common>/worktrees`. `None` if any entry is neither a plain directory nor
/// the `.DS_Store` file that macOS adds.
fn registered_worktrees(common: &Path) -> Option<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(common.join("worktrees")).ok()? {
        let entry = entry.ok()?;
        let (path, kind) = (entry.path(), entry.file_type().ok()?);
        if path.ends_with(".DS_Store") && kind.is_file() {
            continue;
        }
        if !kind.is_dir() {
            return None;
        }
        dirs.push(path);
    }
    Some(dirs)
}

/// Return `false` if `dir` (e.g. `.git/logs` or `.git/refs`) contains any symlink or unreadable
/// entry — native `git rev-list --reflog` silently skips symlinked reflog directories.
fn git_metadata_dir_safe(dir: &Path) -> bool {
    walk_dir_files_checked(dir, |_| true)
}

fn valid_registration(dir: &Path) -> bool {
    for name in ["HEAD", "commondir", "gitdir", "index"] {
        match lstat_opt(&dir.join(name)) {
            Ok(Some(m)) if m.is_file() => {}
            Ok(None) if name == "index" => {}
            _ => return false,
        }
    }
    fs::read_to_string(dir.join("HEAD")).is_ok_and(|s| crate::git_store::parse_worktree_head(&s).is_ok())
        && fs::read_to_string(dir.join("commondir")).is_ok_and(|s| s.trim() == "../..")
        && fs::read_to_string(dir.join("gitdir")).is_ok_and(|s| !s.trim().is_empty())
}

/// Pure-Rust proof that every ref, reflog, HEAD, and index object `git rev-list --objects --all
/// --indexed-objects --reflog` would emit for `dg` is already in `live_git` (whose full commit &
/// tree closures were already marked when `db_git_complete` is true). Fails closed (returns `false`)
/// on reflogs, reftables, annotated tags, unknown commits, staged non-live blobs, or parse errors.
fn native_git_roots_already_marked(
    dg: &Path,
    is_common: bool,
    live_git: &HashSet<GitOid>,
    visited_git_commits: &HashSet<GitOid>,
) -> bool {
    let visited = |hex: &str| GitOid::from_hex(hex).is_ok_and(|o| visited_git_commits.contains(&o));
    let logs_ok = |d: &Path| {
        walk_dir_files_checked(d, |e| {
            if e.file_name().to_str().is_none_or(|n| n.ends_with(".lock")) {
                return false;
            }
            let Ok(raw) = fs::read_to_string(e.path()) else {
                return false;
            };
            raw.lines().filter(|l| !l.trim().is_empty()).all(|line| {
                let mut toks = line.split_whitespace();
                let (Some(old_s), Some(new_s)) = (toks.next(), toks.next()) else {
                    return false;
                };
                [old_s, new_s].into_iter().all(|s| visited(s) || GitOid::from_hex(s).is_ok_and(|o| o.is_zero()))
            })
        })
    };
    let head_ok = |d: &Path| {
        fs::read_to_string(d.join("HEAD")).is_ok_and(|raw| raw.trim().starts_with("ref: refs/") || visited(raw.trim()))
    };
    let index_ok = |d: &Path| match lstat_opt(&d.join("index")) {
        Ok(None) => true,
        Ok(Some(m)) if m.is_file() => crate::git_index::read_git_index(d)
            .is_some_and(|dec| !dec.has_obj_ext && dec.entries.iter().all(|e| e.is_gitlink() || live_git.contains(&e.oid))),
        _ => false,
    };
    if dg.join("reftable").symlink_metadata().is_ok()
        || dg.join("info/grafts").symlink_metadata().is_ok()
        || (!is_common && (dg.join("worktrees").symlink_metadata().is_ok() || dg.join("commondir").symlink_metadata().is_ok()))
        || !logs_ok(&dg.join("logs"))
        || !head_ok(dg)
        || !index_ok(dg)
    {
        return false;
    }
    let refs_ok = walk_dir_files_checked(&dg.join("refs"), |e| {
        e.file_name().to_str().is_some_and(|n| !n.ends_with(".lock"))
            && fs::read_to_string(e.path()).is_ok_and(|raw| visited(raw.trim()))
    });
    if !refs_ok {
        return false;
    }
    // Check `packed-refs` if present (reject peeled `^` tags so annotated tags fall back to Git).
    let packed = dg.join("packed-refs");
    let packed_ok = match lstat_opt(&packed) {
        Ok(None) => true,
        Ok(Some(m)) if m.is_file() => fs::read_to_string(&packed).is_ok_and(|raw| {
            raw.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .all(|line| !line.starts_with('^') && line.split_whitespace().next().is_some_and(visited))
        }),
        _ => false,
    };
    packed_ok
        && (!is_common
            || registered_worktrees(dg)
                .is_some_and(|dirs| dirs.iter().all(|p| logs_ok(&p.join("logs")) && head_ok(p) && index_ok(p))))
}

/// `archived_paths` holds, per archived line, the folders that may hold its workspace. Every
/// candidate `.git` that exists is marked. The mark is incomplete when none exists or one has no
/// `HEAD`, so the line's index and reflog objects are never swept on a guess.
fn mark_native_git_roots(
    project_dir: &Path,
    line_paths: &[PathBuf],
    archived_paths: &[Vec<PathBuf>],
    live_git: &mut HashSet<GitOid>,
    db_git_complete: bool,
    visited_git_commits: &HashSet<GitOid>,
) -> bool {
    let mut complete = true;
    let mut git_dirs: Vec<PathBuf> = line_paths.iter().map(|lp| lp.join(".git")).collect();
    for group in archived_paths {
        let found: Vec<PathBuf> = group.iter().map(|p| p.join(".git")).filter(|g| g.symlink_metadata().is_ok()).collect();
        if found.is_empty()
            || found.iter().any(|g| crate::resolve_line_git_dir(g.parent().unwrap()).map_or(true, |d| !d.join("HEAD").is_file()))
        {
            complete = false;
        }
        git_dirs.extend(found);
    }
    // A disconnected mount has no visible .git. Registered worktrees remain
    // roots even then, and while archive/restore is between its two locations.
    let common = project_dir.join("common.git");
    let registrations = common.join("worktrees").canonicalize().ok();
    if !matches!(lstat_opt(&common), Ok(None)) {
        if !is_plain_dir(&common) || !is_plain_dir(&common.join("worktrees")) {
            return false;
        }
        let Some(worktrees) = registered_worktrees(&common) else {
            return false;
        };
        if !worktrees.iter().all(|dir| valid_registration(dir)) {
            return false;
        }
        git_dirs.push(common.clone());
        git_dirs.extend(worktrees);
    }
    let proj_git = project_dir.join("git");
    match opt_io(fs::read_dir(&proj_git)) {
        Ok(Some(rd)) => {
            for entry in rd {
                match entry {
                    Ok(e) if e.path().extension().is_some_and(|x| x == "git") => git_dirs.push(e.path()),
                    Ok(_) => {}
                    Err(_) => complete = false,
                }
            }
        }
        Ok(None) => {}
        Err(_) => complete = false,
    }
    let legacy = proj_git.canonicalize().ok();
    let common_canon = common.canonicalize().ok();
    let mut seen = HashSet::new();
    for raw_dg in git_dirs {
        complete &= (|| -> bool {
            let dg = match opt_io(raw_dg.symlink_metadata()) {
                Ok(Some(m)) if m.is_symlink() => match raw_dg.canonicalize() {
                    Ok(dir)
                        if dir.is_dir()
                            && dir
                                .parent()
                                .is_some_and(|p| Some(p) == registrations.as_deref() || Some(p) == legacy.as_deref()) =>
                    {
                        dir
                    }
                    _ => return false,
                },
                Ok(Some(m)) if m.is_dir() => raw_dg,
                Ok(Some(m)) if m.is_file() => match crate::resolve_line_git_dir(raw_dg.parent().unwrap()) {
                    Ok(dir) if dir.parent() == registrations.as_deref() => dir,
                    _ => return false,
                },
                Ok(None) => return raw_dg.symlink_metadata().is_err(),
                _ => return false,
            };
            let canon = fs::canonicalize(&dg).unwrap_or_else(|_| dg.clone());
            let is_common = common_canon.as_ref() == Some(&canon);
            let registered = registrations.as_ref().is_some_and(|root| canon.parent() == Some(root));
            if !seen.insert(canon) {
                return true;
            }
            if !git_metadata_dir_safe(&dg.join("logs")) || !git_metadata_dir_safe(&dg.join("refs")) {
                return false;
            }
            let mut args = vec!["rev-list", "--objects", "--all", "--indexed-objects", "--reflog"];
            let head_p = dg.join("HEAD");
            match lstat_opt(&head_p) {
                Ok(Some(m)) if m.is_file() => match fs::read_to_string(&head_p) {
                    Ok(s) if GitOid::from_hex(s.trim()).is_ok() => args.push("HEAD"),
                    Ok(_) => {}
                    Err(_) => return false,
                },
                Ok(None) => return !(dg.join("index").exists() || dg.join("refs").exists()),
                _ => return false,
            }
            // Without --single-worktree Git includes every registered HEAD, index
            // and reflog in the common walk. Validate each directory above, but
            // avoid repeating that whole walk once per line.
            if registered {
                match opt_io(fs::read_dir(dg.join("refs"))) {
                    Ok(None) => return true,
                    Ok(Some(mut entries)) => match entries.next() {
                        None => return true,
                        Some(Ok(_)) => args.insert(2, "--single-worktree"),
                        Some(Err(_)) => return false,
                    },
                    Err(_) => return false,
                }
            }
            if db_git_complete && native_git_roots_already_marked(&dg, is_common, live_git, visited_git_commits) {
                return true;
            }
            let Ok(out) = crate::git::clean_git_cmd().arg("--no-replace-objects").arg("--git-dir").arg(&dg).args(&args).output()
            else {
                return false;
            };
            if !out.status.success() || !out.stderr.is_empty() {
                return false;
            }
            String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().next()).fold(true, |ok, tok| {
                GitOid::from_hex(tok).is_ok_and(|o| {
                    live_git.insert(o);
                    ok
                })
            })
        })();
    }
    complete
}

fn collect_git_tree_oids_parallel(
    pool: &ObjectPool,
    pinned: bool,
    roots: &HashSet<GitOid>,
    out: &mut HashSet<GitOid>,
    visited_trees: &mut HashSet<GitOid>,
) -> bool {
    use rayon::prelude::*;
    out.extend(roots);
    let mut frontier: Vec<GitOid> = roots.iter().copied().filter(|id| visited_trees.insert(*id)).collect();
    let mut batch = Vec::new();
    let mut complete = true;
    while !frontier.is_empty() {
        batch.clear();
        std::mem::swap(&mut batch, &mut frontier);
        let results: Vec<(bool, Vec<GitOid>, Vec<GitOid>)> = batch
            .par_iter()
            .map(|oid| {
                let res = if pinned { pool.get_git_object_pinned(oid) } else { pool.get_git_object(oid) };
                let Ok((GitObjKind::Tree, raw)) = res else {
                    return (false, Vec::new(), Vec::new());
                };
                let (mut subdirs, mut blobs) = (Vec::new(), Vec::new());
                for entry in git_tree_entries_with(oid.algo(), &raw) {
                    let Ok((_, id, mode)) = entry else {
                        return (false, subdirs, blobs);
                    };
                    match mode & 0o170000 {
                        0o040000 => subdirs.push(id),
                        0o160000 => {}
                        0o100000 | 0o120000 => blobs.push(id),
                        _ => return (false, subdirs, blobs),
                    }
                }
                (true, subdirs, blobs)
            })
            .collect();
        for (ok, subdirs, blobs) in results {
            if !ok {
                complete = false;
            }
            out.extend(blobs);
            for sub in subdirs {
                out.insert(sub);
                if visited_trees.insert(sub) {
                    frontier.push(sub);
                }
            }
        }
    }
    complete
}

fn walk_cache_tree(
    pool: &ObjectPool,
    id: &ObjectId,
    seen: &mut HashSet<ObjectId>,
    strict: bool,
    on_node: &mut dyn FnMut(&ObjectId, bool, &mut HashSet<ObjectId>) -> bool,
) -> bool {
    if !seen.insert(*id) {
        return true;
    }
    on_node(id, true, seen);
    let Some(tree) = pool.get_blob(id).ok().and_then(|raw| Tree::decode(&raw).ok()) else {
        return false;
    };
    let mut ok = true;
    for e in tree.entries.values() {
        let Some(sub) = e.object_id else { continue };
        let child = if e.kind == EntryKind::Dir {
            walk_cache_tree(pool, &sub, seen, strict, on_node)
        } else {
            on_node(&sub, false, seen)
        };
        if !child {
            if strict {
                return false;
            }
            ok = false;
        }
    }
    ok
}

fn collect_cache_tree_oids(
    pool: &ObjectPool,
    id: &ObjectId,
    out: &mut HashSet<ObjectId>,
    visited: &mut HashSet<ObjectId>,
) -> bool {
    walk_cache_tree(pool, id, visited, false, &mut |sub, is_dir, _| {
        if is_dir || pool.has_blob(sub) {
            out.insert(*sub);
        }
        true
    })
}

fn cache_tree_objects_complete(pool: &ObjectPool, id: &ObjectId, seen: &mut HashSet<ObjectId>) -> bool {
    walk_cache_tree(pool, id, seen, true, &mut |sub, is_dir, seen| is_dir || pool.verify_blob_closure(sub, seen).is_ok())
}

fn collect_debug_snapshot_blobs(dir: &Path, pool: &ObjectPool, live_blobs: &mut HashSet<ObjectId>) -> bool {
    let entries = match lstat_opt(dir) {
        Ok(None) => return true,
        Ok(Some(m)) if m.is_dir() => fs::read_dir(dir),
        _ => return false,
    };
    let Ok(mut entries) = entries else {
        return false;
    };
    let mut visited = HashSet::new();
    entries.all(|entry| {
        let Ok(entry) = entry else {
            return false;
        };
        let path = entry.path();
        if path.extension().is_none_or(|s| s != "json") {
            return true;
        }
        let Some(state) = path.file_stem().and_then(|s| ObjectId::from_hex(s.to_str()?).ok()) else {
            return false;
        };
        let Some(manifest) = entry
            .file_type()
            .is_ok_and(|t| t.is_file())
            .then(|| fs::read(path).ok().and_then(|raw| serde_json::from_slice::<Map<String, Value>>(&raw).ok()))
            .flatten()
        else {
            return false;
        };
        let Some(body) = manifest.get("body").and_then(Value::as_object) else {
            return false;
        };
        if pool.has_blob(&state) {
            live_blobs.insert(state);
        }
        ["overlay_tree_id", "capture_tree_id"].iter().all(|key| {
            let Some(value) = body.get(*key).filter(|v| !v.is_null()) else {
                return true;
            };
            value
                .as_str()
                .and_then(|s| ObjectId::from_hex(s).ok())
                .is_some_and(|id| !pool.has_blob(&id) || collect_cache_tree_oids(pool, &id, live_blobs, &mut visited))
        })
    })
}

#[test]
fn a_released_pin_can_disappear_during_enumeration() -> std::io::Result<()> {
    let dir = std::env::temp_dir().join(format!("pin-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&dir)?;
    let path = dir.join(".tree-test");
    fs::write(&path, "pin")?;
    let entry = fs::read_dir(&dir)?.next().unwrap()?;
    assert!(open_run_pin(&entry)?.is_some());
    fs::remove_file(path)?;
    assert!(open_run_pin(&entry)?.is_none());
    fs::remove_dir(dir)
}

#[test]
fn git_metadata_dir_safe_rejects_symlinked_reflog() {
    let base = std::env::temp_dir().join(format!("gc-sym-{}", uuid::Uuid::now_v7()));
    let logs = base.join("logs/refs");
    fs::create_dir_all(&logs).unwrap();
    assert!(git_metadata_dir_safe(&base.join("logs")));
    assert!(git_metadata_dir_safe(&base.join("absent")));
    let reg = base.join("reg-file");
    fs::write(&reg, b"x").unwrap();
    assert!(!git_metadata_dir_safe(&reg));
    #[cfg(unix)]
    {
        let ext = base.join("ext");
        fs::create_dir_all(&ext).unwrap();
        std::os::unix::fs::symlink(&ext, logs.join("heads")).unwrap();
        assert!(!git_metadata_dir_safe(&base.join("logs")), "symlinked reflog dir must fail closed");
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn gc_preserves_noncanonical_dir_mode_and_duplicate_tree_commit() {
    let dir = std::env::temp_dir().join(format!("gc-modes-{}", uuid::Uuid::now_v7()));
    let pool = ObjectPool::open(&dir).unwrap();
    let blob = pool.put_git_object(GitObjKind::Blob, b"nested-dir-data").unwrap();
    // Subtree with regular file
    let mut sub_raw = Vec::new();
    sub_raw.extend_from_slice(b"100644 x\0");
    sub_raw.extend_from_slice(blob.as_bytes());
    let sub_tree = pool.put_git_object(GitObjKind::Tree, &sub_raw).unwrap();
    // Root tree with noncanonical directory mode `40755`
    let mut root_raw = Vec::new();
    root_raw.extend_from_slice(b"40755 dir\0");
    root_raw.extend_from_slice(sub_tree.as_bytes());
    let root_tree = pool.put_git_object(GitObjKind::Tree, &root_raw).unwrap();
    let mut live = HashSet::new();
    // Pre-insert `sub_tree` in `live` as if previously encountered as a leaf — separate visited_trees must still walk it!
    live.insert(sub_tree);
    let ok = collect_git_tree_oids_parallel(&pool, false, &HashSet::from([root_tree]), &mut live, &mut HashSet::new());
    assert!(ok, "noncanonical 040755 dir mode must be traversed");
    assert!(live.contains(&sub_tree) && live.contains(&blob), "descendant blob under 040755 dir must be marked live");
    // Empty roots terminate immediately and return complete=true; missing tree fails closed.
    let mut empty_live = HashSet::new();
    assert!(collect_git_tree_oids_parallel(&pool, false, &HashSet::new(), &mut empty_live, &mut HashSet::new()));
    assert!(empty_live.is_empty());
    let missing_tree = GitOid::Sha1([0xEE; 20]);
    assert!(!collect_git_tree_oids_parallel(&pool, false, &HashSet::from([missing_tree]), &mut empty_live, &mut HashSet::new()));
    let _ = fs::remove_dir_all(&dir);
}

/// A Git repository of `files` committed files with `tag` in each body.
#[cfg(test)]
fn import_pack_source(dir: &Path, tag: &str, files: usize) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let out = crate::git::clean_git_cmd()
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    for i in 0..files {
        fs::write(dir.join(format!("f{i}.txt")), format!("{tag} {i}\n")).unwrap();
    }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", tag]);
    dir.join(".git")
}

#[cfg(test)]
fn import_pack_names(home: &Path) -> std::collections::BTreeSet<String> {
    fs::read_dir(home.join("objects/git/pack"))
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".idx").map(str::to_owned)).collect())
        .unwrap_or_default()
}

#[cfg(test)]
fn check_small_git_import(symlink_pack: bool, import: impl FnOnce(&Path, &ObjectPool, GitOid) -> Vec<GitOid>) {
    let base = std::env::temp_dir().join(format!("gc-small-import-{}", uuid::Uuid::now_v7()));
    let src = import_pack_source(&base.join("src"), "small", 1);
    let pool = ObjectPool::open(base.join("objects")).unwrap();
    let tip = GitOid::from_hex(&crate::git::resolve_git_head_checked(&src, None, None).unwrap().unwrap()).unwrap();
    pool.import_git_objects_packed(&src.join("objects"), &[tip], &|_, _| false).unwrap();
    let name = import_pack_names(&base).pop_first().unwrap();
    let pack = pool.git_objects_dir().join("pack").join(name).with_extension("pack");
    let grace = Duration::from_secs(3600);
    let files = [pack.with_extension("idx"), pack.clone()];
    for path in &files {
        fs::File::options().write(true).open(path).unwrap().set_modified(std::time::SystemTime::now() - grace * 2).unwrap();
    }
    #[cfg(unix)]
    if symlink_pack {
        let target = base.join("outside.pack");
        fs::rename(&pack, &target).unwrap();
        std::os::unix::fs::symlink(target, &pack).unwrap();
    }
    assert!(pool.has_git(&tip) && !pool.git_path(&tip).exists());
    let imported = import(&src, &pool, tip);
    assert_eq!(imported.iter().filter(|&&oid| oid == tip).count(), usize::from(symlink_pack));
    assert_eq!(pool.git_path(&tip).is_file(), symlink_pack);
    for path in files {
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap().elapsed().unwrap() >= grace, symlink_pack);
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn small_git_import_freshens_old_pack() {
    check_small_git_import(false, |src, pool, tip| crate::git::import_git_dir_objects(src, pool, &tip).unwrap().imported);
}

#[test]
fn batch_git_import_freshens_old_pack() {
    check_small_git_import(false, |src, pool, tip| crate::git::import_git_objects_batch(src, pool, &[tip, tip]).unwrap());
}

#[cfg(unix)]
#[test]
fn small_git_import_copies_from_source_when_pack_is_symlinked() {
    check_small_git_import(true, |src, pool, tip| crate::git::import_git_dir_objects(src, pool, &tip).unwrap().imported);
}

#[cfg(unix)]
#[test]
fn batch_git_import_copies_from_source_when_pack_is_symlinked() {
    check_small_git_import(true, |src, pool, tip| crate::git::import_git_objects_batch(src, pool, &[tip, tip]).unwrap());
}

/// Both a new pack and a fully deduplicated import must stay pinned until ref publication.
#[test]
fn gc_cannot_mark_while_an_import_result_is_held() {
    let base = std::env::temp_dir().join(format!("gc-import-pin-{}", uuid::Uuid::now_v7()));
    let home = base.join("home");
    let src = import_pack_source(&base.join("src"), "a", 150);
    let pool = ObjectPool::open(home.join("objects")).unwrap();
    let head = crate::git::clean_git_cmd().arg("--git-dir").arg(&src).args(["rev-parse", "HEAD"]).output().unwrap();
    assert!(head.status.success());
    let tip = GitOid::from_hex(String::from_utf8(head.stdout).unwrap().trim()).unwrap();
    for reused in [false, true] {
        let import = crate::git::import_git_dir_objects(&src, &pool, &tip).unwrap();
        assert_eq!(import.imported.is_empty(), reused);
        assert_eq!(import_pack_names(&home).len(), 1);
        let barrier = pool.snapshot_barrier().unwrap();
        assert!(matches!(barrier.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(import);
        barrier.try_lock().unwrap();
    }
    let _ = fs::remove_dir_all(&base);
}

/// GC removes the import pack of a deleted project and keeps a pack that another project still
/// reaches, even when that project's own import found every object already packed.
#[test]
fn gc_removes_unreachable_import_packs_only() {
    let base = std::env::temp_dir().join(format!("gc-import-packs-{}", uuid::Uuid::now_v7()));
    let home = base.join("home");
    let (src_a, src_b) = (import_pack_source(&base.join("a"), "a", 150), import_pack_source(&base.join("b"), "b", 150));
    let tip_a = {
        let pa = Repo::init(&home, "pa").unwrap();
        pa.import_from_git_dir(&src_a, "HEAD").unwrap()
    };
    let pack_a = import_pack_names(&home);
    assert_eq!(pack_a.len(), 1, "the first import must write one pack");
    Repo::init(&home, "pb").unwrap().import_from_git_dir(&src_b, "HEAD").unwrap();
    Repo::init(&home, "pc").unwrap().import_from_git_dir(&src_a, "HEAD").unwrap();
    let all = import_pack_names(&home);
    assert_eq!(all.len(), 2, "pc's import reuses pa's pack; pb adds one");

    // Nothing is unreachable yet.
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!((rep.git_packs_removed, rep.git_packs_kept.len()), (0, 0), "{rep:?}");
    assert_eq!(import_pack_names(&home), all);

    // Delete pa and pb: pb's pack goes, pa's pack stays because pc reaches every object in it.
    fs::remove_dir_all(home.join("projects/pa")).unwrap();
    fs::remove_dir_all(home.join("projects/pb")).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 1, "{rep:?}");
    assert!(rep.git_packs_kept.is_empty(), "{rep:?}");
    assert_eq!(import_pack_names(&home), pack_a);
    let leftover: Vec<_> = fs::read_dir(home.join("objects/git/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !pack_a.iter().any(|p| n.starts_with(p.as_str())))
        .collect();
    assert!(leftover.is_empty(), "files of the removed pack remain: {leftover:?}");
    let pc = Repo::open(&home, "pc").unwrap();
    assert_eq!(pc.pool.get_git_object(&tip_a).unwrap().0, GitObjKind::Commit);
    let line = pc.get_line("main").unwrap().unwrap();
    let fsck = crate::git::clean_git_cmd().current_dir(&line.path).args(["fsck", "--connectivity-only"]).output().unwrap();
    assert!(fsck.status.success(), "pc's line must stay complete: {}", String::from_utf8_lossy(&fsck.stderr));
    let _ = fs::remove_dir_all(&base);
}

/// GC keeps an import pack it cannot prove dead: incomplete reachability, a young pack, a
/// `.keep` file, an index that does not open, or a pack without an index.
#[test]
fn gc_keeps_import_packs_it_cannot_prove_dead() {
    let base = std::env::temp_dir().join(format!("gc-import-packs-keep-{}", uuid::Uuid::now_v7()));
    let home = base.join("home");
    let src = import_pack_source(&base.join("a"), "a", 150);
    Repo::init(&home, "pa").unwrap().import_from_git_dir(&src, "HEAD").unwrap();
    let names = import_pack_names(&home);
    let name = names.first().unwrap().clone();
    let pack_dir = home.join("objects/git/pack");
    fs::remove_dir_all(home.join("projects/pa")).unwrap();

    // A project whose database cannot be read makes Git reachability incomplete.
    #[cfg(unix)]
    {
        Repo::init(&home, "broken").unwrap();
        let db = home.join("projects/broken/meta.sqlite");
        fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).unwrap();
        let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
        assert_eq!(import_pack_names(&home), names);
        fs::remove_dir_all(home.join("projects/broken")).unwrap();
    }

    // Newer than the grace period.
    let rep = Repo::gc_all_projects(&home, Duration::from_secs(3600)).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "{rep:?}");

    // A `.keep` file.
    let keep = pack_dir.join(format!("{name}.keep"));
    fs::write(&keep, b"").unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
    assert!(rep.git_packs_kept.iter().any(|k| k.name == name && k.reason.contains(".keep")), "{rep:?}");
    fs::remove_file(&keep).unwrap();

    // An index that does not open.
    let idx = pack_dir.join(format!("{name}.idx"));
    let idx_bytes = fs::read(&idx).unwrap();
    fs::write(&idx, &idx_bytes[..idx_bytes.len() / 2]).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
    assert!(rep.git_packs_kept.iter().any(|k| k.name == name), "{rep:?}");
    assert!(pack_dir.join(format!("{name}.pack")).is_file());

    // A pack without an index.
    fs::remove_file(&idx).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert!(rep.git_packs_kept.iter().any(|k| k.name == name && k.reason.contains("no .idx")), "{rep:?}");
    assert!(pack_dir.join(format!("{name}.pack")).is_file());

    // With the index back and nothing else in the way, the pack goes.
    fs::write(&idx, &idx_bytes).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 1, "{rep:?}");
    assert!(import_pack_names(&home).is_empty() && !pack_dir.join(format!("{name}.pack")).exists());
    let _ = fs::remove_dir_all(&base);
}

/// A damaged index entry must not turn a live object into a dead pack. Here the pack holds
/// exactly one live object (a blob another project committed after the import), and one byte of
/// that object's ID in the index is flipped. GC must report the checksum failure.
#[test]
fn gc_keeps_import_pack_whose_index_entry_for_a_live_object_is_damaged() {
    let base = std::env::temp_dir().join(format!("gc-import-packs-idx-{}", uuid::Uuid::now_v7()));
    let home = base.join("home");
    let src = import_pack_source(&base.join("a"), "a", 150);
    Repo::init(&home, "pa").unwrap().import_from_git_dir(&src, "HEAD").unwrap();
    let pc = Repo::init(&home, "pc").unwrap();
    let line = pc.get_line("main").unwrap().unwrap();
    fs::write(Path::new(&line.path).join("x.txt"), "a 7\n").unwrap();
    pc.commit("main", crate::CommitOptions { message: "reuse one packed blob".into(), ..Default::default() }).unwrap();
    let blob = layr_objects::git_hash(GitObjKind::Blob, b"a 7\n");
    assert!(!pc.pool.git_path(&blob).try_exists().unwrap(), "commit should reuse the pack without a loose copy");
    assert!(pc.pool.has_git(&blob), "the blob must still be in the import pack");
    fs::remove_dir_all(home.join("projects/pa")).unwrap();
    // No native `.git` references (only the database walk marks the blob live), so the
    // pack's own index decides. A native `git rev-list` would fail on the damage and stop GC.
    fs::remove_file(Path::new(&line.path).join(".git")).unwrap();
    let _ = fs::remove_file(pc.common_git().join("refs/heads/main"));
    let _ = fs::remove_dir_all(pc.common_git().join("worktrees"));
    fs::create_dir_all(pc.common_git().join("worktrees")).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "pc still needs one object of the pack: {rep:?}");

    let name = import_pack_names(&home).into_iter().next().unwrap();
    let idx = home.join(format!("objects/git/pack/{name}.idx"));
    let mut bytes = fs::read(&idx).unwrap();
    let header = 8 + 256 * 4;
    let count = u32::from_be_bytes(bytes[header - 4..header].try_into().unwrap()) as usize;
    let at = (0..count).map(|i| header + i * 20).find(|&at| &bytes[at..at + 20] == blob.as_bytes()).unwrap();
    bytes[at + 19] ^= 0x01;
    fs::write(&idx, &bytes).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "a damaged index must keep the pack: {rep:?}");
    assert!(rep.git_packs_kept.iter().any(|k| k.name == name && k.reason.contains("checksum")), "{rep:?}");
    assert!(home.join(format!("objects/git/pack/{name}.pack")).is_file());
    let _ = fs::remove_dir_all(&base);
}

/// A project database from a newer Layr may hold roots this version cannot read, so GC keeps packs.
#[test]
fn gc_keeps_import_packs_when_a_project_database_is_newer() {
    let base = std::env::temp_dir().join(format!("gc-import-packs-newer-{}", uuid::Uuid::now_v7()));
    let home = base.join("home");
    let src = import_pack_source(&base.join("a"), "a", 150);
    Repo::init(&home, "pa").unwrap().import_from_git_dir(&src, "HEAD").unwrap();
    Repo::init(&home, "pz").unwrap();
    fs::remove_dir_all(home.join("projects/pa")).unwrap();
    let conn = rusqlite::Connection::open(home.join("projects/pz/meta.sqlite")).unwrap();
    conn.pragma_update(None, "user_version", crate::db::CURRENT_SCHEMA_VERSION + 1).unwrap();
    drop(conn);
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
    assert_eq!(import_pack_names(&home).len(), 1);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn gc_rejects_broken_registrations_and_foreign_symlinks() -> Result<()> {
    use std::os::unix::fs::symlink;
    let home = std::env::temp_dir().join(format!("gc-registration-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join("seed"), "base")?;
    repo.commit("main", crate::CommitOptions { message: "base".into(), ..Default::default() })?;
    let dg = crate::resolve_line_git_dir(&main)?;
    let complete = || {
        mark_native_git_roots(&repo.project_dir, std::slice::from_ref(&main), &[], &mut HashSet::new(), false, &HashSet::new())
    };
    assert!(complete());
    let mut accepted = Vec::new();
    for file in ["gitdir", "commondir", "HEAD", "index"] {
        let path = dg.join(file);
        let saved = home.join(file);
        fs::rename(&path, &saved)?;
        if file == "gitdir" {
            if complete() {
                accepted.push("missing gitdir");
            }
            fs::write(&path, "\n")?;
            if complete() {
                accepted.push("empty gitdir");
            }
            fs::remove_file(&path)?;
        }
        if file == "HEAD" {
            fs::write(&path, "broken\n")?;
            if complete() {
                accepted.push("corrupt HEAD");
            }
            fs::remove_file(&path)?;
        }
        symlink(&saved, &path)?;
        if complete() {
            accepted.push(file);
        }
        fs::remove_file(&path)?;
        fs::rename(saved, path)?;
    }
    let foreign = Repo::init(&home, "foreign")?;
    fs::remove_file(main.join(".git"))?;
    symlink(foreign.common_git(), main.join(".git"))?;
    if complete() {
        accepted.push("foreign");
    }
    fs::remove_dir_all(home)?;
    assert!(accepted.is_empty(), "{accepted:?}");
    Ok(())
}

#[test]
fn trash_sweep_and_safe_remove_invariants() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                let mut stack = vec![self.0.clone()];
                while let Some(d) = stack.pop() {
                    let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
                    if let Ok(rd) = fs::read_dir(&d) {
                        for e in rd.flatten() {
                            if e.file_type().is_ok_and(|ft| ft.is_dir()) {
                                stack.push(e.path());
                            }
                        }
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let home = std::env::temp_dir().join(format!("gc-trash-inv-{}", uuid::Uuid::now_v7()));
    let _cleanup = Cleanup(home.clone());
    fs::create_dir_all(&home).unwrap();
    let repo = Repo::init(&home, "app").unwrap();

    // Mount table sanity (Linux reads /proc/self/mountinfo and must contain `/`).
    #[cfg(target_os = "linux")]
    assert!(read_active_mount_points().unwrap().contains(Path::new("/")));

    // Exact trash entry name validation.
    let hex32 = "0123456789abcdef0123456789abcdef";
    for kind in ["line", "cache", "vfs-state", "git", "checkpoints"] {
        assert!(is_trash_entry_name(&format!("{hex32}-{kind}")));
    }
    for bad in [
        format!("{}-line", &hex32[..31]),
        format!("{hex32}0-line"),
        format!("{}-line", "z".repeat(32)),
        format!("{hex32}-other"),
        hex32.to_string(),
    ] {
        assert!(!is_trash_entry_name(&bad), "must reject '{bad}'");
    }

    // move_to_trash + sweep_trash + sweep_all_projects_trash: valid entries (including 0555 subdir)
    // removed; invalid, regular file, symlink, nested Layr DB, and foreign projects preserved.
    let single_victim = repo.project_dir.join("single-victim");
    fs::create_dir_all(&single_victim).unwrap();
    assert!(move_to_trash(&repo.project_dir, &single_victim, "line"));
    assert_eq!(repo.sweep_trash(), 1);
    assert_eq!(repo.sweep_trash(), 0);

    let victim = repo.project_dir.join("victim-dir");
    let ro_sub = victim.join("ro");
    fs::create_dir_all(&ro_sub).unwrap();
    fs::write(ro_sub.join("a.txt"), b"data").unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o555)).unwrap();
    }
    assert!(move_to_trash(&repo.project_dir, &victim, "line"));

    let trash = repo.project_dir.join(TRASH_DIR);
    let unrelated_db_dir = trash.join(format!("{hex32}-cache"));
    fs::create_dir_all(&unrelated_db_dir).unwrap();
    fs::write(unrelated_db_dir.join("meta.sqlite"), b"not a sqlite database").unwrap();

    let nested_proj_dir = trash.join(format!("{}1-line", &hex32[..31]));
    let _nested_repo = Repo::init(nested_proj_dir.join("nested_home"), "nested").unwrap();
    fs::copy(nested_proj_dir.join("nested_home/projects/nested/meta.sqlite"), nested_proj_dir.join("meta.sqlite")).unwrap();

    // Direct remove_dir_safe_preserving_dbs returns true on clean dir and false on nested-DB dir.
    let clean_rm = home.join("clean-rm");
    fs::create_dir_all(&clean_rm).unwrap();
    assert!(remove_dir_safe_preserving_dbs(&clean_rm));
    assert!(!clean_rm.exists());
    assert!(!remove_dir_safe_preserving_dbs(&nested_proj_dir));
    assert!(nested_proj_dir.is_dir());

    let bad_name = trash.join("not-a-trash-entry");
    fs::create_dir_all(&bad_name).unwrap();
    let reg_file = trash.join(format!("{}2-git", &hex32[..31]));
    fs::write(&reg_file, b"keep-file").unwrap();

    // Foreign project root (not a genuine Layr DB) must never be swept.
    let foreign_trash = home.join("projects/foreign").join(TRASH_DIR).join(format!("{hex32}-line"));
    fs::create_dir_all(&foreign_trash).unwrap();
    fs::write(home.join("projects/foreign/meta.sqlite"), b"foreign").unwrap();

    // Pre-cancelled stop flag removes nothing and records no failures.
    let stop_now = AtomicBool::new(true);
    let mut failed = HashSet::new();
    assert_eq!(Repo::sweep_all_projects_trash(&home, Some(&stop_now), Some(&mut failed)), 0);
    assert!(failed.is_empty());

    // Live sweep removes moved victim + unrelated_db_dir, records nested_proj_dir in failed, and skips retry.
    let stop_false = AtomicBool::new(false);
    let canon_nested = fs::canonicalize(&nested_proj_dir).unwrap();
    assert_eq!(Repo::sweep_all_projects_trash(&home, Some(&stop_false), Some(&mut failed)), 2);
    assert!(!unrelated_db_dir.exists());
    assert!(nested_proj_dir.exists() && failed.contains(&canon_nested));
    assert!(bad_name.is_dir() && reg_file.is_file() && foreign_trash.is_dir());
    assert_eq!(Repo::sweep_all_projects_trash(&home, Some(&stop_false), Some(&mut failed)), 0);

    // Mode 0400 directory concealing a genuine Layr meta.sqlite must still be preserved after chmod 0700.
    #[cfg(unix)]
    {
        let hidden_db_dir = home.join("hidden-db-0400");
        fs::create_dir_all(&hidden_db_dir).unwrap();
        fs::copy(nested_proj_dir.join("meta.sqlite"), hidden_db_dir.join("meta.sqlite")).unwrap();
        fs::set_permissions(&hidden_db_dir, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(!remove_dir_safe_inner(&hidden_db_dir, path_dev(&home), &HashSet::new(), None));
        assert!(hidden_db_dir.join("meta.sqlite").is_file(), "0400 dir containing meta.sqlite must be preserved");
    }

    // Injected mount path & mismatched device ID are preserved by remove_dir_safe_inner and dir_contains_mount_or_other_dev.
    let mounted_root = home.join("mounted-root");
    let mounted_child = mounted_root.join("mnt");
    fs::create_dir_all(&mounted_child).unwrap();
    let fake_mounts = HashSet::from([mounted_child.clone()]);
    assert!(!remove_dir_safe_inner(&mounted_root, path_dev(&home), &fake_mounts, None));
    assert!(mounted_child.is_dir());
    #[cfg(unix)]
    {
        let dev = path_dev(&home).unwrap();
        let wrong_dev = dev.wrapping_add(1);
        assert!(!dir_contains_mount_or_other_dev(&mounted_root, dev, &HashSet::new()));
        assert!(!dir_contains_mount_or_other_dev(&reg_file, dev, &HashSet::new()));
        assert!(dir_contains_mount_or_other_dev(&mounted_root, dev, &fake_mounts));
        assert!(dir_contains_mount_or_other_dev(&mounted_root, wrong_dev, &HashSet::new()));
        assert!(!remove_dir_safe_inner(&mounted_root, Some(wrong_dev), &HashSet::new(), None));
        assert!(mounted_root.is_dir());
    }

    // Orphan `.run-*.log` + sidecars are cleaned and symlinked `run-*` is ignored by sweep_orphan_run_dirs.
    let runs = repo.project_dir.join("runs");
    fs::create_dir_all(&runs).unwrap();
    fs::write(runs.join(".run-old.log"), b"log").unwrap();
    fs::write(runs.join(".run-old.cancel"), b"1").unwrap();
    fs::write(runs.join(".run-old.result"), b"0").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&mounted_root, runs.join("run-sym")).unwrap();
    repo.sweep_orphan_run_dirs(Duration::ZERO);
    assert!(!runs.join(".run-old.log").exists());
    assert!(!runs.join(".run-old.cancel").exists());
    assert!(!runs.join(".run-old.result").exists());
    #[cfg(unix)]
    assert!(runs.join("run-sym").symlink_metadata().is_ok());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn gc_root_matrix_and_fail_closed_invariants() {
    let home = std::env::temp_dir().join(format!("gc-matrix-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(&home).unwrap();
    let repo = Repo::init(&home, "app").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

    // 1. Public commit + private layer commit + unmaterialized ref (not in native .git).
    repo.create_private_layer("secret", vec!["secret/**".into()]).unwrap();
    fs::write(main_dir.join("pub.txt"), b"public-live\n").unwrap();
    let pub_c = repo
        .commit("main", crate::CommitOptions { message: "pub".into(), layer: Some("main".into()), ..Default::default() })
        .unwrap();
    fs::create_dir_all(main_dir.join("secret")).unwrap();
    fs::write(main_dir.join("secret/k.txt"), b"private-live\n").unwrap();
    let priv_c = repo
        .commit("main", crate::CommitOptions { message: "priv".into(), layer: Some("secret".into()), ..Default::default() })
        .unwrap();

    // Unmaterialized git commit referenced ONLY in SQLite refs (not in native .git!).
    let only_db_blob = repo.pool.put_git_object(GitObjKind::Blob, b"db-ref-only-blob").unwrap();
    let mut db_tree_raw = Vec::new();
    db_tree_raw.extend_from_slice(b"100644 only.txt\0");
    db_tree_raw.extend_from_slice(only_db_blob.as_bytes());
    let only_db_tree = repo.pool.put_git_object(GitObjKind::Tree, &db_tree_raw).unwrap();
    let only_db_commit = repo
        .pool
        .put_git_object(
            GitObjKind::Commit,
            format!("tree {}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\ndb-only\n", only_db_tree.to_hex()).as_bytes(),
        )
        .unwrap();
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, conflict_paths_json, timestamp)
             VALUES(?1, 'main', 'chg-only', '[]', ?2, NULL, 'a', X'', 0, '[]', 1)",
            rusqlite::params![only_db_commit.to_hex(), only_db_tree.to_hex()],
        )?;
        tx.execute(
            "INSERT INTO refs(layer, name, target_oid, updated_at) VALUES('main', 'refs/heads/db-only', ?1, 1)",
            rusqlite::params![only_db_commit.to_hex()],
        )?;
        Ok(())
    }).unwrap();

    // Valid checkpoints (e_*.meta.json, v_*.meta.json, legacy e_*/.checkpoint.json) + debug snapshot.
    let ckpt_line = repo.project_dir.join("checkpoints/main");
    fs::create_dir_all(ckpt_line.join("e_legacy")).unwrap();
    fs::create_dir_all(ckpt_line.join("e_empty_legacy")).unwrap();
    fs::write(ckpt_line.join("e_1.meta.json"), format!(r#"{{"base_heads":{{"main":"{}","empty":""}}}}"#, pub_c[0].oid)).unwrap();
    fs::write(ckpt_line.join("v_1.meta.json"), r#"{"base_heads":null}"#).unwrap();
    fs::write(ckpt_line.join("e_legacy/.checkpoint.json"), format!(r#"{{"base_heads":{{"secret":"{}"}}}}"#, priv_c[0].oid))
        .unwrap();

    // Nested cache tree referenced by debug snapshot overlay_tree_id exercises recursive cache tree marking + completeness.
    let leaf_blob = repo.pool.put_blob(b"snap-leaf").unwrap();
    let mut sub_entries = BTreeMap::new();
    sub_entries.insert(
        "f".into(),
        layr_objects::TreeEntry {
            name: "f".into(),
            kind: EntryKind::File,
            object_id: Some(leaf_blob),
            git_oid: None,
            mode: 0o644,
            size: 9,
            mtime: 1,
            mtime_nsec: 0,
            epoch_mtime: false,
            symlink_target: None,
        },
    );
    let sub_cache_tree = repo.pool.put_blob(&Tree { entries: sub_entries }.encode().unwrap()).unwrap();
    let mut root_entries = BTreeMap::new();
    root_entries.insert(
        "sub".into(),
        layr_objects::TreeEntry {
            name: "sub".into(),
            kind: EntryKind::Dir,
            object_id: Some(sub_cache_tree),
            git_oid: None,
            mode: 0o755,
            size: 0,
            mtime: 1,
            mtime_nsec: 0,
            epoch_mtime: false,
            symlink_target: None,
        },
    );
    let root_cache_tree = repo.pool.put_blob(&Tree { entries: root_entries }.encode().unwrap()).unwrap();
    assert!(cache_tree_objects_complete(&repo.pool, &root_cache_tree, &mut HashSet::new()));

    let snap_blob = repo.pool.put_blob(b"debug-snapshot-state").unwrap();
    let snap_dir = home.join("debug_snapshots");
    fs::create_dir_all(&snap_dir).unwrap();
    fs::write(
        snap_dir.join(format!("{}.json", snap_blob.to_hex())),
        format!(r#"{{"body":{{"overlay_tree_id":"{}","capture_tree_id":null}}}}"#, root_cache_tree.to_hex()),
    )
    .unwrap();

    // Active open change row keeps referenced git objects alive.
    let chg_blob = repo.pool.put_git_object(GitObjKind::Blob, b"chg-live-blob").unwrap();
    let mut chg_tree_raw = Vec::new();
    chg_tree_raw.extend_from_slice(b"100644 c.txt\0");
    chg_tree_raw.extend_from_slice(chg_blob.as_bytes());
    let chg_tree = repo.pool.put_git_object(GitObjKind::Tree, &chg_tree_raw).unwrap();
    let chg_commit = repo
        .pool
        .put_git_object(
            GitObjKind::Commit,
            format!("tree {}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\nchg\n", chg_tree.to_hex()).as_bytes(),
        )
        .unwrap();
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, conflict_paths_json, timestamp)
             VALUES(?1, 'main', 'chg-2', '[]', ?2, NULL, 'a', X'', 0, '[]', 1)",
            rusqlite::params![chg_commit.to_hex(), chg_tree.to_hex()],
        )?;
        tx.execute(
            "INSERT INTO changes(id, change_id, target_ref, head_oid, source_head_oid, title, status, author_peer, created_at, updated_at)
             VALUES('c1', 'chg-2', 'refs/heads/main', ?1, ?1, 't', 'open', 'p1', 1, 1)",
            rusqlite::params![chg_commit.to_hex()],
        )?;
        Ok(())
    }).unwrap();

    let pinned_blob = repo.pool.put_blob(b"pinned-blob").unwrap();
    let pinned_git = repo.pool.put_git_object(GitObjKind::Blob, b"pinned-git").unwrap();
    let dead_blob = repo.pool.put_blob(b"dead-blob").unwrap();
    let dead_git = repo.pool.put_git_object(GitObjKind::Blob, b"dead-git").unwrap();
    let pins_b = HashSet::from([pinned_blob]);
    let pins_g = HashSet::from([pinned_git]);

    let plan = Repo::plan_gc_all_projects_with_pins(&home, Duration::ZERO, &pins_b, &pins_g).unwrap();
    assert!(
        plan.dead_blobs.iter().any(|(id, _, _)| id == &dead_blob) && !plan.dead_blobs.iter().any(|(id, _, _)| id == &pinned_blob)
    );
    assert!(
        plan.dead_git.iter().any(|(id, _, _)| id == &dead_git) && !plan.dead_git.iter().any(|(id, _, _)| id == &only_db_blob)
    );

    let rep = Repo::gc_all_projects_with_pins(&home, Duration::ZERO, &pins_b, &pins_g).unwrap();
    assert!(rep.deleted_objects >= 2, "{rep:?}");
    assert!(!repo.pool.has_blob(&dead_blob) && !repo.pool.has_git(&dead_git));
    assert!(repo.pool.has_blob(&pinned_blob) && repo.pool.has_blob(&snap_blob) && repo.pool.has_blob(&leaf_blob));
    assert!(repo.pool.has_git(&pinned_git) && repo.pool.has_git(&only_db_blob) && repo.pool.has_git(&chg_blob));
    assert!(repo.pool.has_blob(&ObjectId::from_hex(&priv_c[0].oid).unwrap()));

    // Non-dir checkpoints/debug_snapshots fail closed.
    let bad_file = home.join("not-a-dir");
    fs::write(&bad_file, b"x").unwrap();
    assert!(!collect_checkpoint_roots(&bad_file, &mut Vec::new()));
    assert!(!collect_debug_snapshot_blobs(&bad_file, &repo.pool, &mut HashSet::new()));

    // Native git roots: detached HEAD, relative gitdir pointer, non-.git sibling, and broken gitdir.
    let ng_proj = home.join("ng-proj");
    let bare_git = ng_proj.join("git/mirror.git");
    fs::create_dir_all(&bare_git).unwrap();
    fs::write(ng_proj.join("git/ignore.txt"), b"x").unwrap();
    assert!(crate::git::clean_git_cmd().args(["init", "--bare"]).arg(&bare_git).status().unwrap().success());
    let wt = ng_proj.join("wt");
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join(".git"), "gitdir: ../git/mirror.git\n").unwrap();
    assert!(mark_native_git_roots(&ng_proj, &[], &[], &mut HashSet::new(), false, &HashSet::new()));
    // Detached HEAD OID triggers explicit HEAD arg; broken/missing target fails closed.
    fs::write(bare_git.join("HEAD"), format!("{}\n", chg_commit.to_hex())).unwrap();
    assert!(!mark_native_git_roots(&ng_proj, &[], &[], &mut HashSet::new(), false, &HashSet::new()));
    fs::write(wt.join(".git"), "gitdir: ../git/nonexistent.git\n").unwrap();
    assert!(!mark_native_git_roots(&ng_proj, std::slice::from_ref(&wt), &[], &mut HashSet::new(), false, &HashSet::new()));
    fs::remove_file(bare_git.join("HEAD")).unwrap();
    fs::create_dir_all(bare_git.join("refs")).unwrap();
    assert!(!mark_native_git_roots(&ng_proj, &[], &[], &mut HashSet::new(), false, &HashSet::new()));

    // Corrupt checkpoint (invalid JSON or array base_heads) -> both stores fail closed!
    for bad_ckpt in [b"{corrupt".as_slice(), b"{\"base_heads\":[]}".as_slice(), b"[null]".as_slice()] {
        fs::write(ckpt_line.join("e_bad.meta.json"), bad_ckpt).unwrap();
        let (_, _, b_ok, g_ok, _) = Repo::collect_all_projects_live_objects(&home, None, &pins_b, &pins_g).unwrap();
        assert!(!b_ok && !g_ok, "malformed checkpoint must fail closed on both stores");
    }
    fs::remove_file(ckpt_line.join("e_bad.meta.json")).unwrap();

    // Corrupt debug snapshot (invalid JSON or array body) -> blob store fails closed while git mark stays complete!
    for bad_snap in [b"{corrupt".as_slice(), b"{\"body\":[null,null]}".as_slice(), b"[{\"body\":{}}]".as_slice()] {
        fs::write(snap_dir.join(format!("{}.json", snap_blob.to_hex())), bad_snap).unwrap();
        let (_, _, b_ok, g_ok, _) = Repo::collect_all_projects_live_objects(&home, None, &pins_b, &pins_g).unwrap();
        assert!(!b_ok && g_ok, "malformed debug snapshot must fail closed on blob store");
    }

    // discover_project_dirs: directory named meta.sqlite and symlinked dir outside project fail closed.
    let disc_root = home.join("disc");
    fs::create_dir_all(disc_root.join("p1/meta.sqlite")).unwrap();
    assert!(!discover_project_dirs(&disc_root).1);

    // dedup_dir_by_inode: canonicalize failure on inode collision fails closed instead of skipping.
    #[cfg(unix)]
    {
        let mut visited_ino = HashMap::new();
        let mut visited = HashSet::new();
        let p1 = Path::new("/projects/a");
        let p2 = Path::new("/projects/b");
        assert_eq!(dedup_dir_by_inode(p1, (1, 42), &mut visited_ino, &mut visited, |p| Ok(p.to_path_buf())), Some(true));
        // Same canonical path -> deduplicated skip.
        assert_eq!(dedup_dir_by_inode(p2, (1, 42), &mut visited_ino, &mut visited, |_| Ok(p1.to_path_buf())), Some(false));
        // Distinct canonical path on non-unique inode FS -> visited.
        assert_eq!(dedup_dir_by_inode(p2, (1, 42), &mut visited_ino, &mut visited, |p| Ok(p.to_path_buf())), Some(true));
        // Canonicalize failure on current or previous path -> None (fail closed).
        let p3 = Path::new("/projects/c");
        assert_eq!(
            dedup_dir_by_inode(p3, (1, 42), &mut visited_ino, &mut visited, |p| {
                if p == p3 {
                    Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
                } else {
                    Ok(p.to_path_buf())
                }
            }),
            None
        );
        assert_eq!(
            dedup_dir_by_inode(p3, (1, 42), &mut visited_ino, &mut visited, |p| {
                if p == p1 {
                    Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
                } else {
                    Ok(p.to_path_buf())
                }
            }),
            None
        );
    }

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn snap_survives_concurrent_zero_grace_gc() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let home = std::env::temp_dir().join(format!("layr-p0-gc-race-{}", uuid::Uuid::now_v7()));
    let _ = fs::remove_dir_all(&home);
    let repo = Repo::init(&home, "race").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    fs::write(main_dir.join("base.txt"), "base\n").unwrap();
    repo.commit("main", crate::CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
    for line in ["a", "b", "c"] {
        repo.line_new(line, None, None).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let gc_home = home.clone();
    let gc_stop = stop.clone();
    let gc_thread = std::thread::spawn(move || {
        let mut rounds = 0usize;
        while !gc_stop.load(Ordering::Relaxed) {
            Repo::gc_all_projects(&gc_home, Duration::ZERO).unwrap();
            rounds += 1;
        }
        rounds
    });

    let workers: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|line| {
            let h = home.clone();
            std::thread::spawn(move || {
                let r = Repo::open(&h, "race").unwrap();
                let dir = PathBuf::from(r.get_line(line).unwrap().unwrap().path);
                let mut oids = Vec::new();
                for i in 0..15 {
                    fs::write(dir.join(format!("{line}.txt")), format!("{line}-{i}\n")).unwrap();
                    let c =
                        r.commit(line, crate::CommitOptions { message: format!("{line}-{i}"), ..Default::default() }).unwrap();
                    oids.push(c[0].oid.clone());
                }
                oids
            })
        })
        .collect();

    let all_oids: Vec<Vec<String>> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    stop.store(true, Ordering::Relaxed);
    let gc_rounds = gc_thread.join().unwrap();
    assert!(gc_rounds >= 1, "expected at least one concurrent GC round");

    for (idx, oids) in all_oids.into_iter().enumerate() {
        let line = ["a", "b", "c"][idx];
        for (i, oid) in oids.into_iter().enumerate() {
            assert!(repo.pool.has_git(&GitOid::from_hex(&oid).unwrap()), "concurrent zero-grace GC deleted live commit {oid}");
            let entries = repo.read_commit_git_entries(&oid).unwrap();
            let leaf = entries.get(&format!("{line}.txt")).expect("committed file missing from tree");
            let (_, body) = repo.pool.get_git_object(&leaf.oid).unwrap();
            assert_eq!(body, format!("{line}-{i}\n").as_bytes());
        }
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn native_git_roots_fast_path_respects_extensions_worktrees_and_reflogs() {
    let run_git = |cwd: &Path, args: &[&str]| {
        let out = crate::git::clean_git_cmd().current_dir(cwd).args(args).output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let root = std::env::temp_dir().join(format!("layr-gc-fast-{}", uuid::Uuid::now_v7()));
    let _ = fs::remove_dir_all(&root);
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-q", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "t"]);
    run_git(&repo_dir, &["config", "user.email", "t@t"]);
    fs::write(repo_dir.join("a.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "a.txt"]);
    run_git(&repo_dir, &["commit", "-q", "-m", "base"]);
    let head = GitOid::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim()).unwrap();
    let blob_a = GitOid::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD:a.txt"]).trim()).unwrap();
    let tree_base = GitOid::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD^{tree}"]).trim()).unwrap();
    let dg = repo_dir.join(".git");
    let visited = HashSet::from([head]);
    let mut live = HashSet::from([head, tree_base, blob_a]);

    // 1. Native git commit writes `TREE` cache-tree extension -> fast path MUST fall back.
    assert!(!native_git_roots_already_marked(&dg, false, &live, &visited), "TREE ext must fall back");

    // 2. Pure-Rust Layr index (no TREE/REUC) -> fast path succeeds with 0 git spawns.
    let mut tree_map = BTreeMap::new();
    tree_map.insert("a.txt".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o100644, blob_a));
    fs::remove_file(dg.join("index")).unwrap();
    assert!(crate::git_index::write_git_index(&dg, &repo_dir, &tree_map, None).unwrap());
    assert!(native_git_roots_already_marked(&dg, false, &live, &visited), "clean Layr index must hit fast path");

    // 3. `git mv` + `git write-tree` creates a new cached tree in `TREE` ext -> fallback marks it.
    run_git(&repo_dir, &["mv", "a.txt", "b.txt"]);
    let new_tree = GitOid::from_hex(run_git(&repo_dir, &["write-tree"]).trim()).unwrap();
    assert!(!native_git_roots_already_marked(&dg, false, &live, &visited), "new TREE ext must fall back");
    assert!(mark_native_git_roots(&root, std::slice::from_ref(&repo_dir), &[], &mut live, true, &visited));
    assert!(live.contains(&new_tree), "GC fallback must mark TREE extension oid {new_tree}");
    run_git(&repo_dir, &["mv", "b.txt", "a.txt"]);
    fs::remove_file(dg.join("index")).unwrap();
    assert!(crate::git_index::write_git_index(&dg, &repo_dir, &tree_map, None).unwrap());
    assert!(native_git_roots_already_marked(&dg, false, &live, &visited));

    // 4. Standalone `worktrees/` on non-common `.git` -> fallback marks linked worktree objects.
    let wt_dir = root.join("wt");
    run_git(&repo_dir, &["worktree", "add", "-q", "--detach", wt_dir.to_str().unwrap(), "HEAD"]);
    fs::write(wt_dir.join("only_in_wt.txt"), "wt-only-secret\n").unwrap();
    run_git(&wt_dir, &["add", "only_in_wt.txt"]);
    let wt_blob = GitOid::from_hex(run_git(&wt_dir, &["hash-object", "only_in_wt.txt"]).trim()).unwrap();
    assert!(!live.contains(&wt_blob));
    assert!(!native_git_roots_already_marked(&dg, false, &live, &visited), "standalone worktree must fall back");
    assert!(mark_native_git_roots(&root, std::slice::from_ref(&repo_dir), &[], &mut live, true, &visited));
    assert!(live.contains(&wt_blob), "GC fallback must mark linked worktree staged blob");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn gc_marks_annotated_tags_and_fails_closed_on_unindexed_commits() {
    let home = std::env::temp_dir().join(format!("layr-gc-tag-mark-{}", uuid::Uuid::now_v7()));
    let _ = fs::remove_dir_all(&home);
    let repo = Repo::init(&home, "demo").unwrap();
    let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    fs::write(main.join("a.txt"), "v1\n").unwrap();
    let c = repo.commit("main", crate::CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
    let c_oid = GitOid::from_hex(&c[0].oid).unwrap();

    // 1. Annotated tag pointing to an indexed commit marks the tag and commit with complete_git_mark = true.
    let tag_raw = format!("object {c_oid}\ntype commit\ntag v1\ntagger T <t@e> 1 +0000\n\nrel\n");
    let tag_oid = repo.pool.put_git_object(GitObjKind::Tag, tag_raw.as_bytes()).unwrap();
    repo.set_ref("main", "refs/tags/v1", &tag_oid.to_hex(), false).unwrap();
    let (mut live_b, mut live_g) = (HashSet::new(), HashSet::new());
    let (_, git_complete) = repo.collect_live_objects(&mut live_b, &mut live_g).unwrap();
    assert!(git_complete, "indexed annotated tag must keep complete_git_mark = true");
    assert!(live_g.contains(&tag_oid) && live_g.contains(&c_oid));

    // 2. An unindexed commit referenced by a ref MUST fail closed (`complete_git_mark = false`) and never be swept.
    let unindexed_blob = repo.pool.put_git_object(GitObjKind::Blob, b"unindexed-only\n").unwrap();
    let unindexed_tree = repo
        .pool
        .put_git_object(
            GitObjKind::Tree,
            &layr_objects::encode_git_tree(&[layr_objects::GitTreeEntry {
                mode: 0o100644,
                name: "u.txt".into(),
                oid: unindexed_blob,
            }]),
        )
        .unwrap();
    let unindexed_commit = repo
        .pool
        .put_git_object(
            GitObjKind::Commit,
            format!("tree {unindexed_tree}\nauthor T <t@e> 1 +0000\ncommitter T <t@e> 1 +0000\n\nunindexed\n").as_bytes(),
        )
        .unwrap();
    repo.set_ref("main", "refs/heads/unindexed-only", &unindexed_commit.to_hex(), false).unwrap();
    let (mut live_b2, mut live_g2) = (HashSet::new(), HashSet::new());
    let (_, git_complete2) = repo.collect_live_objects(&mut live_b2, &mut live_g2).unwrap();
    assert!(!git_complete2, "unindexed commit in refs must set complete_git_mark = false");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn gc_sweeps_dead_sha256_objects_and_packs_and_keeps_deleted_git_layer_history() {
    let home = std::env::temp_dir().join(format!("layr-gc-sha256-{}", uuid::Uuid::now_v7()));
    let _ = fs::remove_dir_all(&home);
    let repo = Repo::init(&home, "demo256").unwrap();
    repo.configure_git_hash_algo(layr_objects::GitHashAlgo::Sha256).unwrap();
    let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    fs::write(main.join("live.txt"), "live-sha256\n").unwrap();
    let live_commits = repo.commit("main", crate::CommitOptions { message: "live".into(), ..Default::default() }).unwrap();
    let live_oid = GitOid::from_hex(&live_commits[0].oid).unwrap();
    assert_eq!(live_oid.algo(), layr_objects::GitHashAlgo::Sha256);

    // Add a git-backed layer, commit on it, then delete the layer while its commit remains in op_log.
    repo.create_git_layer("ext", vec!["ext/**".into()], None).unwrap();
    fs::create_dir_all(main.join("ext")).unwrap();
    fs::write(main.join("ext/secret.txt"), "from-git-layer\n").unwrap();
    let layer_cs = repo
        .commit("main", crate::CommitOptions { message: "ext commit".into(), layer: Some("ext".into()), ..Default::default() })
        .unwrap();
    let ext_commit = layer_cs.iter().find(|c| c.layer == "ext").expect("ext layer commit");
    let ext_oid = GitOid::from_hex(&ext_commit.oid).unwrap();
    let ext_blob = layr_objects::git_hash_with(layr_objects::GitHashAlgo::Sha256, GitObjKind::Blob, b"from-git-layer\n");
    assert_eq!(ext_oid.algo(), layr_objects::GitHashAlgo::Sha256);
    repo.db
        .write(|tx| {
            tx.execute("DELETE FROM layers WHERE name = 'ext' AND visibility = 'git'", [])?;
            Ok(())
        })
        .unwrap();

    // Plant a dead loose SHA-256 blob and a dead SHA-256 pack (via 100-object batch).
    let dead_loose =
        repo.pool.put_git_object_with(layr_objects::GitHashAlgo::Sha256, GitObjKind::Blob, b"dead-loose-256").unwrap();
    let dead_bodies: Vec<(GitOid, GitObjKind, Vec<u8>)> = (0..105)
        .map(|i| {
            let b = format!("dead-packed-256-payload-{i}").into_bytes();
            let o = layr_objects::git_hash_with(layr_objects::GitHashAlgo::Sha256, GitObjKind::Blob, &b);
            (o, GitObjKind::Blob, b)
        })
        .collect();
    let batch_refs: Vec<(GitOid, GitObjKind, &[u8])> = dead_bodies.iter().map(|(o, k, b)| (*o, *k, b.as_slice())).collect();
    repo.pool.put_git_objects_batch(&batch_refs).unwrap();
    let pack_dir = repo.pool.git_objects_dir_for(layr_objects::GitHashAlgo::Sha256).join("pack");
    let packs_before: Vec<_> =
        fs::read_dir(&pack_dir).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "pack")).collect();
    assert!(!packs_before.is_empty(), "batch must produce a SHA-256 pack");

    // Run GC with grace_secs = 0: dead SHA-256 loose + pack must be removed, live + deleted-layer op_log objects kept.
    let rep = Repo::gc_all_projects_with_pins(&home, Duration::ZERO, &HashSet::new(), &HashSet::new()).unwrap();
    assert!(rep.deleted_objects >= 1, "{rep:?}");
    assert!(!repo.pool.has_git(&dead_loose), "dead loose SHA-256 blob must be swept");
    assert!(!repo.pool.has_git(&dead_bodies[0].0), "dead packed SHA-256 blob must be swept");
    let packs_after: Vec<_> = fs::read_dir(&pack_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
        .collect();
    assert!(packs_after.is_empty(), "dead SHA-256 pack must be swept");
    assert!(repo.pool.has_git(&live_oid), "live SHA-256 commit must survive GC");
    assert!(repo.pool.has_git(&ext_oid), "deleted SHA-256 git layer commit in op_log must survive GC");
    assert!(repo.pool.has_git(&ext_blob), "deleted SHA-256 git layer blob in op_log must survive GC");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn gc_fails_closed_on_corrupt_hex_and_bad_runs_and_preserves_unhydrated_cache_rows() {
    let home = std::env::temp_dir().join(format!("layr-gc-failclosed-{}", uuid::Uuid::now_v7()));
    let _ = fs::remove_dir_all(&home);
    let repo = Repo::init(&home, "demo").unwrap();

    // Unhydrated remote-only cache entry (root tree blob absent locally) must NOT be pruned.
    let remote_tree = ObjectId::hash_tagged(b"RAW1", b"remote-only-cache-tree");
    repo.db
        .write(|tx| {
            tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
                 VALUES('c1', 'cargo', 'linux', 'x86_64', 'rustc', ?1, 1, 10, 1, 1, 'dir')",
                rusqlite::params![remote_tree.to_hex()],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(Repo::prune_corrupt_cache_entries(&home, Duration::ZERO, &HashSet::new()).unwrap(), 0);

    // Corrupt non-hex tree_id causes blob mark to fail closed.
    repo.db
        .write(|tx| {
            tx.execute("UPDATE cache_entries SET tree_id = 'not-valid-hex' WHERE cache_name = 'cargo'", [])?;
            Ok(())
        })
        .unwrap();
    let (mut lb, mut lg, mut vt) = (HashSet::new(), HashSet::new(), HashSet::new());
    let (b_ok, _) = repo.collect_live_objects_visited(&repo.pool, false, &mut lb, &mut lg, &mut vt).unwrap();
    assert!(!b_ok, "invalid hex in cache_entries must fail blob mark closed");

    // Non-directory `runs` path causes both blob and git marks to fail closed.
    repo.db
        .write(|tx| {
            tx.execute("DELETE FROM cache_entries", [])?;
            Ok(())
        })
        .unwrap();
    fs::write(repo.project_dir.join("runs"), b"not-a-dir").unwrap();
    let (b_ok2, g_ok2) = repo.collect_live_objects_visited(&repo.pool, false, &mut lb, &mut lg, &mut vt).unwrap();
    assert!(!b_ok2 && !g_ok2, "non-dir runs must fail closed");

    let _ = fs::remove_dir_all(&home);
}
