//! Cross-project fail-closed garbage collection and ephemeral run-directory sweeping (ADR-0002).

use crate::model::{LineRecord, WriteActivity};
use crate::repo::Repo;
use anyhow::{bail, Result};
use layr_objects::{git_codec::git_tree_entries, EntryKind, GcReport, GcSweepPlan, GitObjKind, GitOid, ObjectId, ObjectPool, Tree};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Dedicated per-project staging directory for O(1) deferred deletion by `layr host` / `layr gc`.
pub const TRASH_DIR: &str = ".layr-trash";

// A probe can release its pin after read_dir, even with the snapshot barrier held.
// Other I/O errors must still stop collection before anything is swept.
fn open_run_pin(entry: &fs::DirEntry) -> std::io::Result<Option<fs::File>> {
    match entry.file_type().and_then(|kind| kind.is_file().then(|| fs::File::open(entry.path())).transpose()) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

impl Repo {
    /// Serialize sweeping with publication of temporary tree roots, not with execution.
    pub fn snapshot_barrier(home: &Path) -> Result<fs::File> {
        Ok(fs::OpenOptions::new().create(true).read(true).append(true).open(home.join("objects/.snapshot.lock"))?)
    }

    /// Fail-closed cross-project garbage collection across `<home>/projects/`.
    /// Sweeps unreferenced BLAKE3 blobs or Git objects ONLY when every reachable root set
    /// for that store was enumerated completely without I/O, permission, or key errors.
    pub fn gc_all_projects(home: impl AsRef<Path>, grace: Duration) -> Result<GcReport> {
        Self::gc_all_projects_with_pins(home, grace, &HashSet::new(), &HashSet::new())
    }

    /// Collect all live blob and Git roots across `<home>/projects/` plus `debug_snapshots`
    /// and caller-supplied pins. Returns `(live_blobs, live_git, complete_blob_mark, complete_git_mark)`.
    pub fn collect_all_projects_live_objects(
        home: impl AsRef<Path>,
        grace: Option<Duration>,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<(HashSet<ObjectId>, HashSet<GitOid>, bool, bool)> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let barrier = Self::snapshot_barrier(home)?;
        barrier.lock()?;
        Self::mark_projects_locked(home, &pool, grace, pinned_blobs, pinned_git)
    }

    fn mark_projects_locked(
        home: &Path, pool: &ObjectPool, grace: Option<Duration>,
        pinned_blobs: &HashSet<ObjectId>, pinned_git: &HashSet<GitOid>,
    ) -> Result<(HashSet<ObjectId>, HashSet<GitOid>, bool, bool)> {
        let mut live_blobs: HashSet<ObjectId> = pinned_blobs.clone();
        let mut live_git: HashSet<GitOid> = pinned_git.clone();

        let (project_dirs, discovered_ok) = discover_project_dirs(&home.join("projects"));
        let (mut complete_blob_mark, mut complete_git_mark) = (discovered_ok, discovered_ok);
        for pdir in project_dirs {
            let pname = pdir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match Self::open_dir(home, pdir, pname).and_then(|r| {
                // A newer schema may hold roots this binary cannot read: mark nothing as
                // complete and touch nothing in that project.
                if r.db.skip_for_sweep("GC") { return Ok((false, false)); }
                let res = r.collect_live_objects(&mut live_blobs, &mut live_git);
                if let Some(g) = grace {
                    r.sweep_orphan_run_dirs(g);
                    let _ = r.sweep_trash();
                }
                res
            }) {
                Ok((b_ok, g_ok)) => { complete_blob_mark &= b_ok; complete_git_mark &= g_ok; }
                Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
            }
        }
        complete_blob_mark &= collect_debug_snapshot_blobs(&home.join("debug_snapshots"), pool, &mut live_blobs);
        Ok((live_blobs, live_git, complete_blob_mark, complete_git_mark))
    }

    /// Non-destructive cross-project GC planner: marks live objects across all projects and
    /// scans the pool without unlinking files yet, allowing `PeerServer` to keep serving
    /// concurrent HTTP handlers during marking and scanning.
    pub fn plan_gc_all_projects_with_pins(
        home: impl AsRef<Path>,
        grace: Duration,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<GcSweepPlan> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let (live_blobs, live_git, complete_blob_mark, complete_git_mark) =
            Self::collect_all_projects_live_objects(home, Some(grace), pinned_blobs, pinned_git)?;
        pool.plan_sweep_unreferenced_opts(&live_blobs, &live_git, grace, complete_blob_mark, complete_git_mark)
    }

    /// Fail-closed cross-project garbage collection that additionally treats `pinned_blobs`
    /// and `pinned_git` as live roots (e.g. objects verified or uploaded by in-flight peer pushes).
    pub fn gc_all_projects_with_pins(
        home: impl AsRef<Path>,
        grace: Duration,
        pinned_blobs: &HashSet<ObjectId>,
        pinned_git: &HashSet<GitOid>,
    ) -> Result<GcReport> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        pool.sweep_with_mark(grace, || Self::mark_projects_locked(home, &pool, Some(grace), pinned_blobs, pinned_git))
    }

    /// Prune `cache_entries` rows older than `grace` (and not pinned) whose backing `tree_id`
    /// or referenced blobs/chunks are missing from `<home>/objects`. Prevents a single corrupt
    /// entry from stalling fail-closed background GC indefinitely.
    pub fn prune_corrupt_cache_entries(
        home: impl AsRef<Path>,
        grace: Duration,
        pinned_blobs: &HashSet<ObjectId>,
    ) -> Result<usize> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let cutoff = crate::now_unix().saturating_sub(grace.as_secs().min(i64::MAX as u64) as i64);
        let (project_dirs, _) = discover_project_dirs(&home.join("projects"));
        let mut pruned = 0usize;
        for pdir in project_dirs {
            let db_path = pdir.join("meta.sqlite");
            if !db_path.is_file() { continue; }
            let pname = pdir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let Ok(db) = crate::ProjectDb::open_existing(&db_path) else { continue; };
            if db.skip_for_sweep("corrupt cache prune") { continue; }
            let rows: Vec<(i64, String, String, String, i64)> = db.read(|conn| {
                let mut stmt = conn.prepare("SELECT rowid, commit_oid, cache_name, tree_id, created_at FROM cache_entries")?;
                let out = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(out)
            }).unwrap_or_default();
            let mut bad_rowids = Vec::new();
            for (rowid, commit_oid, cache_name, tree_hex, created_at) in rows {
                if created_at > cutoff { continue; }
                let Ok(tid) = ObjectId::from_hex(&tree_hex) else {
                    bad_rowids.push((rowid, commit_oid, cache_name));
                    continue;
                };
                if pinned_blobs.contains(&tid) { continue; }
                let mut seen = HashSet::new();
                if !cache_tree_objects_complete(&pool, &tid, &mut seen) {
                    bad_rowids.push((rowid, commit_oid, cache_name));
                }
            }
            if bad_rowids.is_empty() { continue; }
            let deleted = db.write(|tx| {
                let mut n = 0usize;
                for (rowid, commit_oid, cache_name) in &bad_rowids {
                    if tx.execute("DELETE FROM cache_entries WHERE rowid = ?1", rusqlite::params![rowid])? > 0 {
                        eprintln!("Background GC: pruned corrupt cache entry {pname}/{cache_name}@{} (missing objects)", crate::short_oid(commit_oid));
                        n += 1;
                    }
                }
                Ok(n)
            })?;
            pruned += deleted;
        }
        Ok(pruned)
    }

    /// Best-effort cleanup of stale ephemeral `<project_dir>/runs/run-*` directories older than `grace`.
    /// Never removes runs marked `.keep`, runs containing any mount point (`st_dev` mismatch or
    /// Linux `/proc/self/mountinfo` bind mount), or runs whose `.<run_id>.lock` is held.
    pub fn sweep_orphan_run_dirs(&self, grace: Duration) {
        let Some(canon_runs) = self.validated_project_subdir("runs") else { return };
        let Ok(runs_meta) = fs::symlink_metadata(&canon_runs) else { return };
        let Some(mount_points) = read_active_mount_points() else { return; };
        #[cfg(unix)]
        let runs_dev = { use std::os::unix::fs::MetadataExt; runs_meta.dev() };
        let now = std::time::SystemTime::now();
        let Ok(rd) = fs::read_dir(&canon_runs) else { return };
        for entry in rd.flatten() {
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            if name.starts_with(".run-") && name.ends_with(".log") {
                if let Ok(meta) = fs::symlink_metadata(entry.path()) && meta.is_file()
                    && meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= grace)
                    && let Ok(f) = fs::File::open(entry.path()) && f.try_lock().is_ok() {
                    let _ = fs::remove_file(entry.path());
                    let _ = fs::remove_file(entry.path().with_extension("cancel"));
                    let _ = fs::remove_file(entry.path().with_extension("result"));
                    let _ = fs::remove_file(entry.path().with_extension("result.tmp"));
                }
                continue;
            }
            if !name.starts_with("run-") { continue; }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if meta.file_type().is_symlink() || !meta.is_dir()
                || canon_runs.join(format!(".{name}.keep")).exists()
                || dir_contains_project_db(&path)
            { continue; }
            let lock_path = canon_runs.join(format!(".{name}.lock"));
            let held_lock = if lock_path.is_file() {
                let Ok(f) = fs::OpenOptions::new().read(true).write(true).open(&lock_path) else { continue; };
                if f.try_lock().is_err() { continue; }
                Some(f)
            } else { None };
            if meta.modified().ok().and_then(|m| now.duration_since(m).ok()).unwrap_or_default() < grace { continue; }
            #[cfg(unix)]
            let safe = !dir_contains_mount_or_other_dev(&path, runs_dev, &mount_points);
            #[cfg(not(unix))]
            let safe = true;
            if safe {
                #[cfg(unix)]
                let removed = remove_dir_same_dev(&path, runs_dev, &mount_points).is_ok();
                #[cfg(not(unix))]
                let removed = fs::remove_dir_all(&path).is_ok();
                drop(held_lock);
                if removed { let _ = fs::remove_file(&lock_path); }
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
            if !scannable(&line) || line.write_activity != WriteActivity::Unrecorded { continue; }
            report.lines.push(line.name.clone());
            if dry_run { continue; }
            let skip = |report: &mut ActivityBackfill, why: &str| { report.unrecorded.insert(line.name.clone(), why.to_owned()); };
            let Ok(_lock) = self.try_lock_line_workspace(&line.name) else { skip(&mut report, "workspace is busy"); continue; };
            let Some(line) = self.get_line(&line.name)? else { skip(&mut report, "line was closed"); continue; };
            if !scannable(&line) { skip(&mut report, "the line changed before the scan"); continue; }
            // Another process can record the line between `list_lines` and here.
            match line.write_activity {
                WriteActivity::Recorded(_) => { report.recorded.push(line.name); continue; }
                WriteActivity::Untrusted => { report.untrusted.push(line.name); continue; }
                WriteActivity::Unrecorded => {}
            }
            if line.pending_workspace_op { skip(&mut report, "a workspace operation is pending"); continue; }
            if let Err(e) = self.effective_layers_for_line(Path::new(&line.path)).and_then(|layers| self.scan_layers(&line, &layers)) {
                skip(&mut report, &format!("{e:#}"));
                continue;
            }
            match self.get_line(&line.name)?.map(|l| l.write_activity) {
                None => skip(&mut report, "line was closed"),
                Some(WriteActivity::Unrecorded) => skip(&mut report, "the line changed during the scan"),
                Some(WriteActivity::Untrusted) => report.untrusted.push(line.name),
                Some(WriteActivity::Recorded(_)) => report.recorded.push(line.name),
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
                let Some(run) = name.strip_suffix(suffix).filter(|r| r.starts_with("run-") && r.len() > 4) else { continue };
                candidates.push((root.clone(), format!("{sub}/{name}"), entry.path(), run.to_owned()));
            }
        }
        let mut storage_keys: HashSet<String> = HashSet::new();
        for line in self.list_lines_with_archived()? {
            storage_keys.insert(line.storage_key().to_owned());
            storage_keys.insert(line.name);
        }
        // Prune work-slot stores belonging to closed/deleted lines.
        if let Some(caches) = self.validated_project_subdir("caches") && !dry_run {
            let slots_root = caches.join(crate::WORK_SLOTS_DIR);
            let locks = |dir: &Path| fs::read_dir(dir).and_then(|rd| rd.map(|e| e.map(|e| e.path())).collect::<std::io::Result<BTreeSet<_>>>())
                .ok().map(|paths| paths.into_iter().filter(|p| p.extension().is_some_and(|x| x == "lock")).collect::<BTreeSet<_>>());
            if fs::symlink_metadata(&slots_root).is_ok_and(|m| m.is_dir()) {
                for store in fs::read_dir(&slots_root).into_iter().flatten().flatten() {
                    let key = store.file_name().to_string_lossy().into_owned();
                    if storage_keys.contains(&key) || !store.file_type().is_ok_and(|ft| ft.is_dir()) { continue; }
                    let Some(listed) = locks(&store.path()) else { continue };
                    let held: Option<Vec<_>> = listed.iter()
                        .map(|p| {
                            if !fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) { return None; }
                            let mut opts = fs::OpenOptions::new();
                            opts.read(true).write(true);
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::OpenOptionsExt;
                                opts.custom_flags(libc::O_NOFOLLOW);
                            }
                            opts.open(p).ok().filter(|f| f.metadata().is_ok_and(|m| m.is_file()) && f.try_lock().is_ok())
                        }).collect();
                    if held.is_some() && locks(&store.path()).as_ref() == Some(&listed)
                        && !self.list_lines_with_archived()?.iter().any(|l| l.storage_key() == key || l.name == key)
                    {
                        let _ = fs::remove_dir_all(store.path());
                    }
                }
            }
        }
        if candidates.is_empty() { return Ok(report); }
        let referenced = self.referenced_cache_scopes(dry_run)?;
        let runs = canon_proj.join("runs");
        let Some(mount_points) = read_active_mount_points() else { bail!("cannot read active mount points") };
        let held = crate::proc_paths::held_paths();
        let now = std::time::SystemTime::now();
        for (root, rel, path, run) in candidates {
            let skip = |report: &mut RunStateSweep, reason: String| report.skipped.push(RunStateSkip { path: rel.clone(), reason });
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if meta.file_type().is_symlink() || !meta.is_dir() { skip(&mut report, "not a plain directory".into()); continue; }
            match fs::symlink_metadata(runs.join(&run)) {
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => { skip(&mut report, format!("cannot check runs/{run}: {e}")); continue; }
            }
            if referenced.contains(&run) || storage_keys.contains(&run) { skip(&mut report, format!("line '{run}' uses this name")); continue; }
            let lock_path = runs.join(format!(".{run}.lock"));
            let _lock = match fs::OpenOptions::new().read(true).write(true).open(&lock_path) {
                Ok(f) => {
                    if f.try_lock().is_err() { skip(&mut report, format!("run lock runs/.{run}.lock is held")); continue; }
                    Some(f)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => { skip(&mut report, format!("cannot open runs/.{run}.lock: {e}")); continue; }
            };
            let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok());
            if age.is_none_or(|a| a < grace) { skip(&mut report, "newer than the grace period".into()); continue; }
            let Some(held) = held.as_deref() else { skip(&mut report, "cannot list process paths on this platform".into()); continue; };
            if let Some(h) = crate::proc_paths::first_held_under(held, &path) {
                skip(&mut report, format!("in use: pid {} has {} {}", h.pid, h.kind, h.path.display()));
                continue;
            }
            if dir_contains_project_db(&path) { skip(&mut report, "contains a project database".into()); continue; }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let dev = fs::symlink_metadata(&root).map(|m| m.dev()).unwrap_or(0);
                if dir_contains_mount_or_other_dev(&path, dev, &mount_points) { skip(&mut report, "contains a mount point".into()); continue; }
            }
            let bytes = dir_apparent_bytes(&path);
            if !dry_run {
                #[cfg(unix)]
                let removed = {
                    use std::os::unix::fs::MetadataExt;
                    let dev = fs::symlink_metadata(&root).map(|m| m.dev()).unwrap_or(0);
                    remove_dir_same_dev(&path, dev, &mount_points)
                };
                #[cfg(not(unix))]
                let removed = fs::remove_dir_all(&path).map_err(anyhow::Error::from);
                if let Err(e) = removed { skip(&mut report, format!("remove failed: {e:#}")); continue; }
            }
            report.freed_bytes += bytes;
            report.removed.push(RunStateRemoved { path: rel, bytes });
        }
        Ok(report)
    }

    /// Remove queued `<project_dir>/.layr-trash/*` entries one at a time in a single bottom-up
    /// pass, preserving any mount point, unrelated file, or nested Layr project database.
    pub fn sweep_trash(&self) -> usize {
        let Ok(canon_proj) = fs::canonicalize(&self.project_dir) else { return 0; };
        let Some(trash) = self.validated_project_subdir(TRASH_DIR) else { return 0; };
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
        let projects = home.as_ref().join("projects");
        let Ok(rd) = fs::read_dir(&projects) else { return 0; };
        let mut removed = 0;
        for entry in rd.flatten() {
            if stop.is_some_and(|s| s.load(Ordering::Relaxed)) { break; }
            let pdir = entry.path();
            // Follow symlinked project roots (matching `discover_project_dirs`), never a symlinked
            // trash dir. Project DB validation happens lazily inside `sweep_trash_dir` only when
            // nonempty trash entries exist, keeping idle sweeps free of SQLite and mountinfo I/O.
            let Ok(canon_pdir) = fs::canonicalize(&pdir) else { continue; };
            if !canon_pdir.is_dir() { continue; }
            let trash = canon_pdir.join(TRASH_DIR);
            if !fs::symlink_metadata(&trash).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) { continue; }
            let Ok(canon_trash) = fs::canonicalize(&trash) else { continue; };
            if canon_trash.parent() != Some(canon_pdir.as_path()) { continue; }
            removed += sweep_trash_dir(&canon_pdir, &canon_trash, stop, failed.as_deref_mut());
        }
        removed
    }

    /// Collect all live blob and Git OIDs reachable from refs, lines, open/queued changes,
    /// checkpoints, native Git dirs, and retained `op_log` entries. Returns `(blobs_complete, git_complete)`.
    pub fn collect_live_objects(
        &self,
        live_blobs: &mut HashSet<ObjectId>,
        live_git: &mut HashSet<GitOid>,
    ) -> Result<(bool, bool)> {
        // A schema newer than this binary may hold roots it cannot read (archived lines were one).
        if self.db.schema_is_newer_than_binary()? { return Ok((false, false)); }
        let (mut complete_blob_mark, mut complete_git_mark) = (true, true);
        let keys = match self.layer_keys() {
            Ok(k) => k,
            Err(_) => { complete_blob_mark = false; BTreeMap::new() }
        };
        self.db.read(|conn| {
            // A newer Layr may keep roots this version does not read (for example archived lines).
            let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version > crate::db::CURRENT_SCHEMA_VERSION { complete_blob_mark = false; complete_git_mark = false; }
            let mut roots: Vec<(String, String)> = Vec::new();
            let mut git_layers: HashSet<String> = HashSet::from([crate::layer::MAIN_LAYER.to_string()]);
            let mut ql = conn.prepare("SELECT name, visibility FROM layers")?;
            for row in ql.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (name, vis) = row?;
                if crate::LayerVisibility::from_str(&vis).is_git_backed() { git_layers.insert(name); }
            }
            let mut q1 = conn.prepare("SELECT layer, target_oid FROM refs")?;
            for row in q1.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? { roots.push(row?); }
            let mut line_paths: Vec<PathBuf> = Vec::new();
            let mut archived_paths: Vec<Vec<PathBuf>> = Vec::new();
            let mut q2 = conn.prepare("SELECT name, path, storage_id, is_attached, layer_heads_json, pending_from_heads_json FROM lines")?;
            for row in q2.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)? != 0, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?)))? {
                let (name, p, sid, is_att, h, pending) = row?;
                line_paths.push(if self.is_managed_line_parts(&name, &p, sid.as_deref(), is_att) { self.project_dir.join("lines").join(&name) } else { PathBuf::from(p) });
                for raw in [Some(h), pending].into_iter().flatten() {
                    match serde_json::from_str::<BTreeMap<String, String>>(&raw) {
                        Ok(map) => roots.extend(map),
                        Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
                    }
                }
            }
            // Archived lines keep their heads, pending heads and Git dirs (index, reflog) as roots.
            match self.list_archived_lines_conn(conn) {
                Ok(archived) => for a in archived {
                    archived_paths.push(self.archived_workspace_candidates(&a));
                    roots.extend(a.record.layer_heads);
                    roots.extend(a.pending_heads.unwrap_or_default());
                },
                Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
            }
            let mut q3 = conn.prepare("SELECT head_oid, source_head_oid FROM changes WHERE status IN ('open', 'queued')")?;
            for row in q3.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
                let (h, s) = row?;
                if !h.is_empty() { roots.push((crate::layer::MAIN_LAYER.into(), h)); }
                if let Some(s) = s.filter(|s| !s.is_empty()) { roots.push((crate::layer::MAIN_LAYER.into(), s)); }
            }
            let mut q4 = conn.prepare("SELECT before_json, after_json FROM op_log")?;
            for row in q4.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (b, a) = row?;
                for snap_s in [b, a] {
                    match Self::parse_op_snapshot(&snap_s) {
                        Ok((rs, ls)) => {
                            roots.extend(rs.into_iter().map(|r| (r.layer, r.target_oid)));
                            roots.extend(ls.into_iter().flat_map(|l| l.layer_heads));
                        }
                        Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
                    }
                }
            }
            if !collect_checkpoint_roots(&self.project_dir.join("checkpoints"), &mut roots) {
                complete_git_mark = false;
                complete_blob_mark = false;
            }
            let mut git_root_trees: HashSet<GitOid> = HashSet::new();
            let mut mark_input = |(tree, heads): (String, BTreeMap<String, String>)| -> Result<()> {
                git_root_trees.insert(GitOid::from_hex(&tree)?);
                roots.extend(heads);
                Ok(())
            };
            let mut retained = conn.prepare("SELECT work_input FROM run_logs WHERE work_input IS NOT NULL")?;
            for input in retained.query_map([], |r| r.get::<_, String>(0))? {
                mark_input(serde_json::from_str(&input?)?)?;
            }
            let mut visited_cache_trees = HashSet::new();
            if let Some(runs) = self.validated_project_subdir("runs") {
                for entry in fs::read_dir(runs)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    let cache = name.starts_with(".cache-");
                    if !(cache || name.starts_with(".tree-")) { continue; }
                    let Some(file) = open_run_pin(&entry)? else { continue };
                    if file.try_lock().is_ok() {
                        let _ = fs::remove_file(entry.path()); // Owner exited without dropping the pin.
                        continue;
                    }
                    if cache {
                        for id in serde_json::from_reader::<_, Vec<ObjectId>>(file)? {
                            complete_blob_mark &= collect_cache_tree_oids(&self.pool, &id, live_blobs, &mut visited_cache_trees);
                        }
                    } else {
                        mark_input(serde_json::from_reader(file)?)?;
                    }
                }
            }
            let mut q_commit = conn.prepare("SELECT tree_id, parents_json FROM commits WHERE oid = ?1")?;
            let mut visited = HashSet::new();
            while let Some((layer, oid)) = roots.pop() {
                if !visited.insert((layer.clone(), oid.clone())) { continue; }
                let is_git = git_layers.contains(&layer) || oid.len() == 40;
                let row: Option<(String, String)> = match q_commit.query_row([&oid], |r| Ok((r.get(0)?, r.get(1)?))) {
                    Ok(r) => Some(r),
                    Err(rusqlite::Error::QueryReturnedNoRows) => None,
                    Err(e) => return Err(e.into()),
                };
                let Some((tree_id, parents_s)) = row else {
                    if is_git { complete_git_mark = false; } else { complete_blob_mark = false; }
                    continue;
                };
                match serde_json::from_str::<Vec<String>>(&parents_s) {
                    Ok(parents) => for p in parents { roots.push((layer.clone(), p)); },
                    Err(_) => { complete_git_mark = false; complete_blob_mark = false; }
                }
                if is_git {
                    match (GitOid::from_hex(&oid), GitOid::from_hex(&tree_id)) {
                        (Ok(go), Ok(gt)) => {
                            live_git.insert(go);
                            git_root_trees.insert(gt);
                        }
                        (Ok(go), Err(_)) => { live_git.insert(go); complete_git_mark = false; }
                        _ => complete_git_mark = false,
                    }
                } else {
                    if let Ok(po) = ObjectId::from_hex(&oid) { live_blobs.insert(po); }
                    if let Ok(pt) = ObjectId::from_hex(&tree_id) {
                        live_blobs.insert(pt);
                        let ok = self.get_private_object_any_key(&layer, "tree", &pt, keys.get(&layer)).ok()
                            .and_then(|raw| Tree::decode(&raw).ok())
                            .map(|t| live_blobs.extend(t.entries.values().filter_map(|e| e.object_id)))
                            .is_some();
                        if !ok { complete_blob_mark = false; }
                    }
                }
            }
            complete_git_mark &= collect_git_tree_oids_parallel(&self.pool, &git_root_trees, live_git);
            let mut q5 = conn.prepare("SELECT tree_id FROM cache_entries")?;
            for r in q5.query_map([], |r| r.get::<_, String>(0))? {
                if let Ok(tid) = ObjectId::from_hex(&r?) && self.pool.has_blob(&tid)
                    && !collect_cache_tree_oids(&self.pool, &tid, live_blobs, &mut visited_cache_trees)
                {
                    complete_blob_mark = false;
                }
            }
            let mut q6 = conn.prepare("SELECT object_id FROM action_cache UNION ALL SELECT object_id FROM run_logs
                UNION ALL SELECT value FROM run_logs, json_each(report, '$.artifacts')")?;
            for r in q6.query_map([], |r| r.get::<_, String>(0))? {
                if let Ok(oid) = ObjectId::from_hex(&r?) && self.pool.has_blob(&oid) {
                    live_blobs.insert(oid);
                }
            }
            let mut q7 = conn.prepare("SELECT blobs_json FROM attachments")?;
            for r in q7.query_map([], |r| r.get::<_, String>(0))? {
                match serde_json::from_str::<Vec<String>>(&r?) {
                    Ok(list) => live_blobs.extend(list.iter().filter_map(|s| ObjectId::from_hex(s).ok())),
                    Err(_) => complete_blob_mark = false,
                }
            }
            complete_git_mark &= mark_native_git_roots(&self.project_dir, &line_paths, &archived_paths, live_git);
            Ok(())
        })?;
        Ok((complete_blob_mark, complete_git_mark))
    }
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
    pub unrecorded: BTreeMap<String, String>,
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
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = fs::symlink_metadata(e.path()) else { continue };
            if m.is_dir() { stack.push(e.path()); } else { total += m.len(); }
        }
    }
    total
}

fn read_active_mount_points() -> Option<HashSet<PathBuf>> {
    layr_objects::mountinfo::read()
        .ok()
        .map(|rows| rows.into_iter().map(|r| r.mount_point).collect())
}

#[cfg(unix)]
fn dir_contains_mount_or_other_dev(dir: &Path, expected_dev: u64, mounts: &HashSet<PathBuf>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = fs::symlink_metadata(dir) else { return true; };
    if meta.file_type().is_symlink() { return false; }
    if meta.dev() != expected_dev || mounts.contains(dir) { return true; }
    if !meta.is_dir() { return false; }
    let Ok(rd) = fs::read_dir(dir) else { return true; };
    rd.flatten().any(|e| dir_contains_mount_or_other_dev(&e.path(), expected_dev, mounts))
}

#[cfg(unix)]
fn remove_dir_same_dev(dir: &Path, expected_dev: u64, mounts: &HashSet<PathBuf>) -> Result<()> {
    if !remove_dir_safe_inner(dir, Some(expected_dev), mounts, false, None)? {
        bail!("refusing to remove mount point {}", dir.display());
    }
    Ok(())
}

fn is_trash_entry_name(name: &str) -> bool {
    let Some((hex, kind)) = name.split_once('-') else { return false; };
    hex.len() == 32
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && matches!(kind, "line" | "cache" | "vfs-state" | "git" | "checkpoints")
}

/// Atomically move `target` into `<project_dir>/.layr-trash/<uuid7>-<kind>` in O(1).
pub(crate) fn move_to_trash(project_dir: &Path, target: &Path, kind: &str) -> bool {
    let trash = project_dir.join(TRASH_DIR);
    let _ = fs::create_dir(&trash);
    let (Ok(cp), Ok(tm)) = (fs::canonicalize(project_dir), fs::symlink_metadata(&trash)) else { return false; };
    if tm.file_type().is_symlink() || !tm.is_dir() { return false; }
    let Ok(ct) = fs::canonicalize(&trash) else { return false; };
    #[cfg(unix)]
    if path_dev(&cp).is_none_or(|d| path_dev(&ct) != Some(d)) { return false; }
    ct.parent() == Some(cp.as_path())
        && !dir_has_direct_project_db(&ct)
        && fs::rename(target, ct.join(format!("{}-{kind}", uuid::Uuid::now_v7().simple()))).is_ok()
}

/// Remove `target` synchronously in one bottom-up pass, failing closed on unreadable mount tables
/// or cross-device / mounted roots while preserving nested Layr project DBs.
pub(crate) fn remove_dir_safe_preserving_dbs(target: &Path) -> bool {
    let Some(mounts) = read_active_mount_points() else { return false; };
    #[cfg(unix)]
    let expected_dev = {
        let Some(parent) = target.parent() else { return false; };
        let Some(dev) = path_dev(parent) else { return false; };
        Some(dev)
    };
    #[cfg(not(unix))]
    let expected_dev = None;
    remove_dir_safe_inner(target, expected_dev, &mounts, true, None).unwrap_or(false)
}

fn path_dev(p: &Path) -> Option<u64> {
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; fs::symlink_metadata(p).ok().map(|m| m.dev()) }
    #[cfg(not(unix))]
    { let _ = p; None }
}

fn sweep_trash_dir(
    project_dir: &Path,
    trash: &Path,
    stop: Option<&AtomicBool>,
    mut failed: Option<&mut HashSet<PathBuf>>,
) -> usize {
    if dir_has_direct_project_db(trash) { return 0; }
    let Ok(rd) = fs::read_dir(trash) else { return 0; };
    let entries: Vec<PathBuf> = rd.flatten().filter_map(|e| {
        let name = e.file_name();
        let p = e.path();
        let is_dir = e.file_type().is_ok_and(|ft| !ft.is_symlink() && ft.is_dir());
        (is_dir && is_trash_entry_name(&name.to_string_lossy()) && !failed.as_ref().is_some_and(|f| f.contains(&p))).then_some(p)
    }).collect();
    if entries.is_empty() { return 0; }
    // Verify the owning root is a genuine Layr project before deleting anything.
    let db = project_dir.join("meta.sqlite");
    if !fs::symlink_metadata(&db).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        || crate::db::ProjectDb::probe_layr_project_db(&db) != Some(true)
    {
        return 0;
    }
    // Only parse /proc/self/mountinfo when there are actual trash directories to sweep.
    let Some(mounts) = read_active_mount_points() else { return 0; };
    if mounts.contains(trash) { return 0; }
    #[cfg(unix)]
    let expected_dev = {
        let Some(dev) = path_dev(project_dir) else { return 0; };
        if path_dev(trash) != Some(dev) { return 0; }
        Some(dev)
    };
    #[cfg(not(unix))]
    let expected_dev = { let _ = project_dir; None };
    let mut removed = 0;
    for p in entries {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) { break; }
        if remove_dir_safe_inner(&p, expected_dev, &mounts, true, stop).unwrap_or(false) {
            removed += 1;
        } else if !stop.is_some_and(|s| s.load(Ordering::Relaxed)) && let Some(ref mut f) = failed {
            f.insert(p);
        }
        std::thread::yield_now();
    }
    removed
}

pub(crate) fn dir_has_direct_project_db(dir: &Path) -> bool {
    let db = dir.join("meta.sqlite");
    fs::symlink_metadata(&db).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        && !matches!(crate::db::ProjectDb::probe_layr_project_db(&db), Some(false))
}

pub(crate) fn remove_git_tree(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use anyhow::Context;
        let dev = path.parent().and_then(path_dev).context("missing Git tree parent")?;
        let mounts = read_active_mount_points().context("cannot read mounts for Git cleanup")?;
        remove_dir_same_dev(path, dev, &mounts)
    }
    #[cfg(not(unix))]
    {
        if !remove_dir_safe_inner(path, None, &HashSet::new(), false, None)? {
            bail!("cannot remove Git tree {}", path.display());
        }
        Ok(())
    }
}

/// Single-pass bottom-up safe remover. Returns `Ok(true)` if removed, `Ok(false)` if preserved or cancelled.
fn remove_dir_safe_inner(
    path: &Path,
    expected_dev: Option<u64>,
    mounts: &HashSet<PathBuf>,
    keep_dbs: bool,
    stop: Option<&AtomicBool>,
) -> Result<bool> {
    if stop.is_some_and(|s| s.load(Ordering::Relaxed)) { return Ok(false); }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
    };
    #[cfg(unix)]
    if !meta.file_type().is_symlink() && (mounts.contains(path) || (meta.is_dir() && { use std::os::unix::fs::MetadataExt; expected_dev.is_some_and(|d| meta.dev() != d) })) {
        return Ok(false);
    }
    #[cfg(not(unix))]
    let _ = (expected_dev, mounts);
    #[cfg(windows)]
    if !keep_dbs && !meta.is_symlink() && meta.permissions().readonly() {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e.into()),
        };
    }
    if keep_dbs && dir_has_direct_project_db(path) { return Ok(false); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700
            && let Ok(dir_f) = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(path)
        {
            let _ = dir_f.set_permissions(fs::Permissions::from_mode(mode | 0o700));
        }
    }
    let Ok(rd) = fs::read_dir(path) else { return if keep_dbs { Ok(false) } else { Err(anyhow::anyhow!("read_dir {}", path.display())) }; };
    let mut kept = false;
    for entry in rd {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) { return Ok(false); }
        let Ok(e) = entry else { if keep_dbs { kept = true; continue; } return Err(anyhow::anyhow!("read entry {}", path.display())); };
        match remove_dir_safe_inner(&e.path(), expected_dev, mounts, keep_dbs, stop) {
            Ok(true) => {}
            Ok(false) => kept = true,
            Err(_) if keep_dbs => kept = true,
            Err(err) => return Err(err),
        }
    }
    if kept { return Ok(false); }
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) if keep_dbs => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Returns `true` if `dir` or any non-symlink descendant directory contains a Layr `meta.sqlite`
/// (iterative, unbounded depth, fail-closed: unreadable directories conservatively return `true`).
pub fn dir_contains_project_db(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if dir_has_direct_project_db(&d) { return true; }
        let Ok(rd) = fs::read_dir(&d) else { return true; };
        for entry in rd {
            let Ok(e) = entry else { return true; };
            let Ok(ft) = e.file_type() else { return true; };
            if !ft.is_symlink() && ft.is_dir() { stack.push(e.path()); }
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
    let mut stack: Vec<(PathBuf, bool, bool)> = vec![(root.to_path_buf(), false, true)];
    while let Some((dir, inside_project, is_root)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => { complete = false; continue; }
        };
        for entry in rd {
            let Ok(e) = entry else { complete = false; continue; };
            let p = e.path();
            let Ok(ft) = e.file_type() else { complete = false; continue; };
            if ft.is_symlink() {
                if is_root
                    && let Ok(canon) = fs::canonicalize(&p)
                    && canon.is_dir()
                    && fs::symlink_metadata(canon.join("meta.sqlite")).is_ok_and(|sm| !sm.file_type().is_symlink() && sm.is_file())
                    && crate::db::ProjectDb::probe_layr_project_db(&canon.join("meta.sqlite")) == Some(true)
                {
                    if visited.insert(canon.clone()) {
                        out.push(canon.clone());
                        stack.push((canon, true, false));
                    }
                    continue;
                }
                if (!inside_project && fs::metadata(&p).is_ok_and(|tm| tm.is_dir()))
                    || crate::db::ProjectDb::probe_layr_project_db(&p.join("meta.sqlite")) != Some(false)
                {
                    complete = false;
                }
                continue;
            }
            if !ft.is_dir() { continue; }
            if let Ok(canon) = fs::canonicalize(&p) && !visited.insert(canon) { continue; }
            let db_path = p.join("meta.sqlite");
            let is_proj = match fs::symlink_metadata(&db_path) {
                Ok(sm) if !sm.file_type().is_symlink() && sm.is_file() => {
                    match crate::db::ProjectDb::probe_layr_project_db(&db_path) {
                        Some(true) => { out.push(p.clone()); true }
                        Some(false) => false,
                        None => { complete = false; false }
                    }
                }
                Ok(_) => { complete = false; false }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => { complete = false; false }
            };
            stack.push((p, is_proj || inside_project, false));
        }
    }
    (out, complete)
}

fn collect_checkpoint_roots(ckpt_dir: &Path, roots: &mut Vec<(String, String)>) -> bool {
    let cm = match fs::symlink_metadata(ckpt_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if cm.file_type().is_symlink() || !cm.is_dir() { return false; }
    let Ok(lines_rd) = fs::read_dir(ckpt_dir) else { return false; };
    let mut complete = true;
    let mut ingest = |p: &Path| -> bool {
        let Ok(m) = fs::symlink_metadata(p) else { return false; };
        if m.file_type().is_symlink() || !m.is_file() { return false; }
        let Ok(v) = fs::read_to_string(p).ok().and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok()).ok_or(()) else { return false; };
        match v.get("base_heads") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Object(obj)) => {
                for (l, o) in obj {
                    let Some(s) = o.as_str() else { return false; };
                    if !s.is_empty() { roots.push((l.clone(), s.to_string())); }
                }
            }
            _ => return false,
        }
        true
    };
    for le in lines_rd {
        let Ok(le) = le else { complete = false; continue; };
        let lp = le.path();
        let Ok(lm) = fs::symlink_metadata(&lp) else { complete = false; continue; };
        if lm.file_type().is_symlink() { complete = false; continue; }
        if !lm.is_dir() { continue; }
        match fs::read_dir(&lp) {
            Ok(rd) => for e in rd {
                let Ok(e) = e else { complete = false; continue; };
                let p = e.path();
                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if (fname.starts_with("e_") || fname.starts_with("v_")) && fname.ends_with(".meta.json") { complete &= ingest(&p); }
                else if fname.starts_with("e_") && fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
                    let leg = p.join(".checkpoint.json");
                    match fs::symlink_metadata(&leg) {
                        Ok(_) => complete &= ingest(&leg),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => complete = false,
                    }
                }
            },
            Err(_) => complete = false,
        }
    }
    complete
}

/// Return `false` if `dir` (e.g. `.git/logs` or `.git/refs`) contains any symlink or unreadable
/// entry — native `git rev-list --reflog` silently skips symlinked reflog directories.
fn git_metadata_dir_safe(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        _ => return false,
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else { return false };
        for entry in rd {
            let Ok(e) = entry else { return false };
            let Ok(ft) = e.file_type() else { return false };
            if ft.is_symlink() { return false; }
            if ft.is_dir() { stack.push(e.path()); }
            else if !ft.is_file() { return false; }
        }
    }
    true
}

fn valid_registration(dir: &Path) -> bool {
    for name in ["HEAD", "commondir", "gitdir", "index"] {
        match dir.join(name).symlink_metadata() {
            Ok(m) if m.is_file() => {}
            Err(e) if name == "index" && e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return false,
        }
    }
    fs::read_to_string(dir.join("HEAD")).is_ok_and(|s| crate::git_store::parse_worktree_head(&s).is_ok())
        && fs::read_to_string(dir.join("commondir")).is_ok_and(|s| s.trim() == "../..")
        && fs::read_to_string(dir.join("gitdir")).is_ok_and(|s| !s.trim().is_empty())
}

/// `archived_paths` holds, per archived line, the folders that may hold its workspace. Every
/// candidate `.git` that exists is marked. The mark is incomplete when none exists or one has no
/// `HEAD`, so the line's index and reflog objects are never swept on a guess.
fn mark_native_git_roots(
    project_dir: &Path,
    line_paths: &[PathBuf],
    archived_paths: &[Vec<PathBuf>],
    live_git: &mut HashSet<GitOid>,
) -> bool {
    let mut complete = true;
    let mut git_dirs: Vec<PathBuf> = line_paths.iter().map(|lp| lp.join(".git")).collect();
    for group in archived_paths {
        let found: Vec<PathBuf> = group.iter().map(|p| p.join(".git")).filter(|g| fs::symlink_metadata(g).is_ok()).collect();
        if found.is_empty() || found.iter().any(|g| crate::resolve_line_git_dir(g.parent().unwrap()).map_or(true, |d| !d.join("HEAD").is_file())) { complete = false; }
        git_dirs.extend(found);
    }
    // A disconnected mount has no visible .git. Registered worktrees remain
    // roots even then, and while archive/restore is between its two locations.
    let common = project_dir.join("common.git");
    let registrations = common.join("worktrees").canonicalize().ok();
    if !matches!(common.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        if !common.symlink_metadata().is_ok_and(|m| m.is_dir()) || !common.join("worktrees").symlink_metadata().is_ok_and(|m| m.is_dir()) { return false; }
        git_dirs.push(common.clone());
        let Ok(entries) = fs::read_dir(common.join("worktrees")) else { return false; };
        for entry in entries {
            let Ok(entry) = entry else { return false; };
            let dir = entry.path();
            if dir.ends_with(".DS_Store") && entry.file_type().is_ok_and(|t| t.is_file()) { continue; }
            if !entry.file_type().is_ok_and(|t| t.is_dir()) || !valid_registration(&dir) { return false; }
            git_dirs.push(dir);
        }
    }
    let proj_git = project_dir.join("git");
    match fs::read_dir(&proj_git) {
        Ok(rd) => {
            for entry in rd {
                match entry {
                    Ok(e) if e.path().extension().is_some_and(|x| x == "git") => git_dirs.push(e.path()),
                    Ok(_) => {}
                    Err(_) => complete = false,
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => complete = false,
    }
    let legacy = proj_git.canonicalize().ok();
    let mut seen = HashSet::new();
    for raw_dg in git_dirs {
        let dg = match raw_dg.symlink_metadata() {
            Ok(m) if m.is_symlink() => match raw_dg.canonicalize() {
                Ok(dir) if dir.is_dir() && dir.parent().is_some_and(|p| Some(p) == registrations.as_deref() || Some(p) == legacy.as_deref()) => dir,
                _ => { complete = false; continue; }
            },
            Ok(m) if m.is_dir() => raw_dg,
            Ok(m) if m.is_file() => match crate::resolve_line_git_dir(raw_dg.parent().unwrap()) {
                Ok(dir) if dir.parent() == registrations.as_deref() => dir,
                _ => { complete = false; continue; }
            },
            Ok(_) => { complete = false; continue; }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&raw_dg).is_ok() { complete = false; }
                continue;
            }
            Err(_) => { complete = false; continue; }
        };
        let canon = fs::canonicalize(&dg).unwrap_or_else(|_| dg.clone());
        let registered = registrations.as_ref().is_some_and(|root| canon.parent() == Some(root));
        if !seen.insert(canon) { continue; }
        if !git_metadata_dir_safe(&dg.join("logs")) || !git_metadata_dir_safe(&dg.join("refs")) {
            complete = false;
            continue;
        }
        let mut args = vec!["rev-list", "--objects", "--all", "--indexed-objects", "--reflog"];
        let head_p = dg.join("HEAD");
        match fs::symlink_metadata(&head_p) {
            Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
                match fs::read_to_string(&head_p) {
                    Ok(s) if GitOid::from_hex(s.trim()).is_ok() => args.push("HEAD"),
                    Ok(_) => {}
                    Err(_) => { complete = false; continue; }
                }
            }
            Ok(_) => { complete = false; continue; }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if dg.join("index").exists() || dg.join("refs").exists() { complete = false; }
                continue;
            }
            Err(_) => { complete = false; continue; }
        }
        // Without --single-worktree Git includes every registered HEAD, index
        // and reflog in the common walk. Validate each directory above, but
        // avoid repeating that whole walk once per line.
        if registered {
            match fs::read_dir(dg.join("refs")) {
                Ok(mut entries) => match entries.next() {
                    None => continue,
                    Some(Ok(_)) => args.insert(2, "--single-worktree"),
                    Some(Err(_)) => return false,
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            }
        }
        match crate::git::clean_git_cmd().arg("--no-replace-objects").arg("--git-dir").arg(&dg).args(&args).output() {
            Ok(out) if out.status.success() && out.stderr.is_empty() => {
                for line in String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.trim().is_empty()) {
                    if let Some(tok) = line.split_whitespace().next() && let Ok(o) = GitOid::from_hex(tok) {
                        live_git.insert(o);
                    } else {
                        complete = false;
                    }
                }
            }
            _ => complete = false,
        }
    }
    complete
}

fn collect_git_tree_oids_parallel(pool: &ObjectPool, roots: &HashSet<GitOid>, out: &mut HashSet<GitOid>) -> bool {
    use rayon::prelude::*;
    let mut visited_trees: HashSet<GitOid> = HashSet::with_capacity(roots.len());
    let mut frontier: Vec<GitOid> = roots
        .iter()
        .copied()
        .filter(|id| {
            out.insert(*id);
            visited_trees.insert(*id)
        })
        .collect();
    let mut complete = true;
    while !frontier.is_empty() {
        let results: Vec<(bool, Vec<GitOid>, Vec<GitOid>)> = frontier
            .par_iter()
            .map(|oid| {
                let Ok((GitObjKind::Tree, raw)) = pool.get_git_object(oid) else {
                    return (false, Vec::new(), Vec::new());
                };
                let (mut subdirs, mut blobs) = (Vec::new(), Vec::new());
                for entry in git_tree_entries(&raw) {
                    let Ok((_, id, mode)) = entry else { return (false, subdirs, blobs); };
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
        frontier.clear();
        for (ok, subdirs, blobs) in results {
            complete &= ok;
            out.extend(blobs);
            for sub in subdirs {
                out.insert(sub);
                if visited_trees.insert(sub) { frontier.push(sub); }
            }
        }
    }
    complete
}

fn collect_cache_tree_oids(pool: &ObjectPool, id: &ObjectId, out: &mut HashSet<ObjectId>, visited: &mut HashSet<ObjectId>) -> bool {
    if !visited.insert(*id) { return true; }
    out.insert(*id);
    if !pool.has_blob(id) { return false; }
    let Ok(raw) = pool.get_blob(id) else { return false; };
    let Ok(tree) = Tree::decode(&raw) else { return false; };
    let mut complete = true;
    for e in tree.entries.values() {
        if let Some(sub) = e.object_id {
            if e.kind == EntryKind::Dir { complete &= collect_cache_tree_oids(pool, &sub, out, visited); }
            else if pool.has_blob(&sub) { out.insert(sub); }
        }
    }
    complete
}

fn cache_tree_objects_complete(pool: &ObjectPool, id: &ObjectId, seen: &mut HashSet<ObjectId>) -> bool {
    if !seen.insert(*id) { return true; }
    let Ok(raw) = pool.get_blob(id) else { return false; };
    let Ok(tree) = Tree::decode(&raw) else { return false; };
    for e in tree.entries.values() {
        let Some(sub) = e.object_id else { continue; };
        if e.kind == EntryKind::Dir {
            if !cache_tree_objects_complete(pool, &sub, seen) { return false; }
        } else if pool.collect_blob_closure(&sub, seen).is_err() {
            return false;
        }
    }
    true
}

fn collect_debug_snapshot_blobs(dir: &Path, pool: &ObjectPool, live_blobs: &mut HashSet<ObjectId>) -> bool {
    let entries = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Ok(m) if m.is_dir() => fs::read_dir(dir),
        _ => return false,
    };
    let Ok(mut entries) = entries else { return false; };
    let mut visited = HashSet::new();
    entries.all(|entry| {
        let Ok(entry) = entry else { return false; };
        let path = entry.path();
        if path.extension().is_none_or(|s| s != "json") { return true; }
        let Some(state) = path.file_stem().and_then(|s| ObjectId::from_hex(s.to_str()?).ok()) else { return false; };
        if !entry.file_type().is_ok_and(|t| t.is_file()) { return false; }
        let Ok(raw) = fs::read(path) else { return false; };
        let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&raw) else { return false; };
        let Some(body) = manifest["body"].as_object() else { return false; };
        if pool.has_blob(&state) { live_blobs.insert(state); }
        ["overlay_tree_id", "capture_tree_id"].iter().all(|key| {
            let Some(value) = body.get(*key).filter(|v| !v.is_null()) else { return true; };
            let Some(id) = value.as_str().and_then(|s| ObjectId::from_hex(s).ok()) else { return false; };
            !pool.has_blob(&id) || collect_cache_tree_oids(pool, &id, live_blobs, &mut visited)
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
    sub_raw.extend_from_slice(&blob.0);
    let sub_tree = pool.put_git_object(GitObjKind::Tree, &sub_raw).unwrap();
    // Root tree with noncanonical directory mode `40755`
    let mut root_raw = Vec::new();
    root_raw.extend_from_slice(b"40755 dir\0");
    root_raw.extend_from_slice(&sub_tree.0);
    let root_tree = pool.put_git_object(GitObjKind::Tree, &root_raw).unwrap();
    let mut live = HashSet::new();
    // Pre-insert `sub_tree` in `live` as if previously encountered as a leaf — separate visited_trees must still walk it!
    live.insert(sub_tree);
    let ok = collect_git_tree_oids_parallel(&pool, &HashSet::from([root_tree]), &mut live);
    assert!(ok, "noncanonical 040755 dir mode must be traversed");
    assert!(live.contains(&sub_tree) && live.contains(&blob), "descendant blob under 040755 dir must be marked live");
    let _ = fs::remove_dir_all(&dir);
}

/// A Git repository of `files` committed files with `tag` in each body.
#[cfg(test)]
fn import_pack_source(dir: &Path, tag: &str, files: usize) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let out = crate::git::clean_git_cmd().current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    for i in 0..files { fs::write(dir.join(format!("f{i}.txt")), format!("{tag} {i}\n")).unwrap(); }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", tag]);
    dir.join(".git")
}

#[cfg(test)]
fn import_pack_names(home: &Path) -> BTreeSet<String> {
    fs::read_dir(home.join("objects/git/pack")).map(|rd| rd.flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".idx").map(str::to_owned)).collect()).unwrap_or_default()
}

#[cfg(test)]
fn check_small_git_import(symlink_pack: bool, import: impl FnOnce(&Path, &ObjectPool, GitOid) -> Vec<GitOid>) {
    let base = std::env::temp_dir().join(format!("gc-small-import-{}", uuid::Uuid::now_v7()));
    let src = import_pack_source(&base.join("src"), "small", 1);
    let pool = ObjectPool::open(base.join("objects")).unwrap();
    let tip = GitOid::from_hex(&crate::git::resolve_git_head_checked(&src).unwrap().unwrap()).unwrap();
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
        let barrier = Repo::snapshot_barrier(&home).unwrap();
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
    let leftover: Vec<_> = fs::read_dir(home.join("objects/git/pack")).unwrap().flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !pack_a.iter().any(|p| n.starts_with(p.as_str()))).collect();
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
        use std::os::unix::fs::PermissionsExt;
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
    // No native `.git` (an offline line): only the database walk marks the blob live, so the
    // pack's own index decides. A native `git rev-list` would fail on the damage and stop GC.
    fs::remove_file(Path::new(&line.path).join(".git")).unwrap();
    fs::remove_dir_all(pc.common_git()).unwrap();
    let rep = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
    assert_eq!(rep.git_packs_removed, 0, "pc still needs one object of the pack: {rep:?}");

    let name = import_pack_names(&home).into_iter().next().unwrap();
    let idx = home.join(format!("objects/git/pack/{name}.idx"));
    let mut bytes = fs::read(&idx).unwrap();
    let header = 8 + 256 * 4;
    let count = u32::from_be_bytes(bytes[header - 4..header].try_into().unwrap()) as usize;
    let at = (0..count).map(|i| header + i * 20).find(|&at| bytes[at..at + 20] == blob.0).unwrap();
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
    let complete = || mark_native_git_roots(&repo.project_dir, std::slice::from_ref(&main), &[], &mut HashSet::new());
    assert!(complete());
    let mut accepted = Vec::new();
    for file in ["gitdir", "commondir", "HEAD", "index"] {
        let path = dg.join(file);
        let saved = home.join(file);
        fs::rename(&path, &saved)?;
        if file == "gitdir" {
            if complete() { accepted.push("missing gitdir"); }
            fs::write(&path, "\n")?;
            if complete() { accepted.push("empty gitdir"); }
            fs::remove_file(&path)?;
        }
        if file == "HEAD" {
            fs::write(&path, "broken\n")?;
            if complete() { accepted.push("corrupt HEAD"); }
            fs::remove_file(&path)?;
        }
        symlink(&saved, &path)?;
        if complete() { accepted.push(file); }
        fs::remove_file(&path)?;
        fs::rename(saved, path)?;
    }
    let foreign = Repo::init(&home, "foreign")?;
    fs::remove_file(main.join(".git"))?;
    symlink(foreign.common_git(), main.join(".git"))?;
    if complete() { accepted.push("foreign"); }
    fs::remove_dir_all(home)?;
    assert!(accepted.is_empty(), "{accepted:?}");
    Ok(())
}
