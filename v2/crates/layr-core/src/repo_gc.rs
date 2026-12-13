//! Cross-project fail-closed garbage collection and ephemeral run-directory sweeping (ADR-0002).

use crate::repo::Repo;
use anyhow::{bail, Result};
use layr_objects::{git_codec::git_tree_entries, EntryKind, GcReport, GitObjKind, GitOid, ObjectId, ObjectPool, Tree};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let barrier = Self::snapshot_barrier(home)?;
        barrier.lock()?;
        let mut live_blobs = HashSet::new();
        let mut live_git = HashSet::new();

        let (project_dirs, discovered_ok) = discover_project_dirs(&home.join("projects"));
        let (mut complete_blob_mark, mut complete_git_mark) = (discovered_ok, discovered_ok);
        for pdir in project_dirs {
            let pname = pdir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match Self::open_dir(home, pdir, pname).and_then(|r| {
                let res = r.collect_live_objects(&mut live_blobs, &mut live_git);
                r.sweep_orphan_run_dirs(grace);
                res
            }) {
                Ok((b_ok, g_ok)) => { complete_blob_mark &= b_ok; complete_git_mark &= g_ok; }
                Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
            }
        }
        complete_blob_mark &= collect_debug_snapshot_blobs(&home.join("debug_snapshots"), &pool, &mut live_blobs);
        pool.sweep_unreferenced_opts(&live_blobs, &live_git, grace, complete_blob_mark, complete_git_mark)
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

    /// Collect all live blob and Git OIDs reachable from refs, lines, open/queued changes,
    /// checkpoints, native Git dirs, and retained `op_log` entries. Returns `(blobs_complete, git_complete)`.
    pub fn collect_live_objects(
        &self,
        live_blobs: &mut HashSet<ObjectId>,
        live_git: &mut HashSet<GitOid>,
    ) -> Result<(bool, bool)> {
        let (mut complete_blob_mark, mut complete_git_mark) = (true, true);
        let keys = match self.layer_keys() {
            Ok(k) => k,
            Err(_) => { complete_blob_mark = false; BTreeMap::new() }
        };
        self.db.read(|conn| {
            let mut roots: Vec<(String, String)> = Vec::new();
            let mut q1 = conn.prepare("SELECT layer, target_oid FROM refs")?;
            for row in q1.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? { roots.push(row?); }
            let mut line_paths: Vec<PathBuf> = Vec::new();
            let mut q2 = conn.prepare("SELECT name, path, storage_id, is_attached, layer_heads_json, pending_from_heads_json FROM lines")?;
            for row in q2.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)? != 0, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?)))? {
                let (name, p, sid, is_att, h, pending) = row?;
                line_paths.push(if self.is_managed_line_parts(&name, &p, sid.as_deref(), is_att) { self.project_dir.join("lines").join(&name) } else { PathBuf::from(p) });
                match serde_json::from_str::<BTreeMap<String, String>>(&h) {
                    Ok(map) => roots.extend(map),
                    Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
                }
                if let Some(p) = pending {
                    match serde_json::from_str::<BTreeMap<String, String>>(&p) {
                        Ok(map) => roots.extend(map),
                        Err(_) => { complete_blob_mark = false; complete_git_mark = false; }
                    }
                }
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
            let mut mark_input = |(tree, heads): (String, BTreeMap<String, String>)| -> Result<()> {
                complete_git_mark &= collect_git_tree_oids(&self.pool, &GitOid::from_hex(&tree)?, live_git);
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
            let mut visited = HashSet::new();
            while let Some((layer, oid)) = roots.pop() {
                if !visited.insert((layer.clone(), oid.clone())) { continue; }
                let Some(c) = self.get_commit(&oid)? else {
                    if self.layer_uses_git_objects(&layer) || oid.len() == 40 { complete_git_mark = false; } else { complete_blob_mark = false; }
                    continue;
                };
                for p in &c.parents { roots.push((layer.clone(), p.clone())); }
                if self.layer_uses_git_objects(&layer) || c.oid.len() == 40 {
                    if let Ok(go) = GitOid::from_hex(&c.oid) { live_git.insert(go); } else { complete_git_mark = false; }
                    match GitOid::from_hex(&c.tree_id) {
                        Ok(gt) => if !collect_git_tree_oids(&self.pool, &gt, live_git) { complete_git_mark = false; },
                        Err(_) => complete_git_mark = false,
                    }
                } else {
                    if let Ok(po) = ObjectId::from_hex(&c.oid) { live_blobs.insert(po); }
                    if let Ok(pt) = ObjectId::from_hex(&c.tree_id) {
                        live_blobs.insert(pt);
                        let ok = self.get_private_object_any_key(&layer, "tree", &pt, keys.get(&layer)).ok()
                            .and_then(|raw| Tree::decode(&raw).ok())
                            .map(|t| live_blobs.extend(t.entries.values().filter_map(|e| e.object_id)))
                            .is_some();
                        if !ok { complete_blob_mark = false; }
                    }
                }
            }
            let mut q5 = conn.prepare("SELECT tree_id FROM cache_entries")?;
            for r in q5.query_map([], |r| r.get::<_, String>(0))? {
                if let Ok(tid) = ObjectId::from_hex(&r?) && self.pool.blob_path(&tid).exists()
                    && !collect_cache_tree_oids(&self.pool, &tid, live_blobs, &mut visited_cache_trees)
                {
                    complete_blob_mark = false;
                }
            }
            let mut q6 = conn.prepare("SELECT object_id FROM action_cache UNION ALL SELECT object_id FROM run_logs
                UNION ALL SELECT value FROM run_logs, json_each(report, '$.artifacts')")?;
            for r in q6.query_map([], |r| r.get::<_, String>(0))? {
                if let Ok(oid) = ObjectId::from_hex(&r?) && self.pool.blob_path(&oid).exists() {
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
            complete_git_mark &= mark_native_git_roots(&self.project_dir, &line_paths, live_git);
            Ok(())
        })?;
        Ok((complete_blob_mark, complete_git_mark))
    }
}

fn read_active_mount_points() -> Option<HashSet<PathBuf>> {
    #[allow(unused_mut)]
    let mut out = HashSet::new();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStringExt;
        for line in fs::read("/proc/self/mountinfo").ok()?.split(|&b| b == b'\n') {
            let Some(mp) = line.split(|&b| b == b' ').filter(|s| !s.is_empty()).nth(4) else { continue; };
            let (mut buf, mut i) = (Vec::with_capacity(mp.len()), 0);
            while i < mp.len() {
                if mp[i] == b'\\' && i + 3 < mp.len()
                    && let Ok(v) = std::str::from_utf8(&mp[i + 1..i + 4]).ok().and_then(|s| u8::from_str_radix(s, 8).ok()).ok_or(())
                { buf.push(v); i += 4; } else { buf.push(mp[i]); i += 1; }
            }
            out.insert(PathBuf::from(std::ffi::OsString::from_vec(buf)));
        }
    }
    Some(out)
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
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        if !meta.file_type().is_symlink() && (meta.dev() != expected_dev || mounts.contains(dir)) {
            bail!("refusing to remove mount point {}", dir.display());
        }
        return Ok(fs::remove_file(dir)?);
    }
    if meta.dev() != expected_dev || mounts.contains(dir) {
        bail!("refusing to remove mount point {}", dir.display());
    }
    for entry in fs::read_dir(dir)? { remove_dir_same_dev(&entry?.path(), expected_dev, mounts)?; }
    Ok(fs::remove_dir(dir)?)
}

/// Returns `true` if `dir` or any non-symlink descendant directory contains a Layr `meta.sqlite`
/// (iterative, unbounded depth, fail-closed: unreadable directories conservatively return `true`).
pub fn dir_contains_project_db(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let db = d.join("meta.sqlite");
        if fs::symlink_metadata(&db).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            match crate::db::ProjectDb::probe_layr_project_db(&db) {
                Some(true) | None => return true,
                Some(false) => {}
            }
        }
        let Ok(rd) = fs::read_dir(&d) else { return true; };
        for entry in rd {
            let Ok(e) = entry else { return true; };
            let Ok(ft) = e.file_type() else { return true; };
            if !ft.is_symlink() && ft.is_dir() {
                stack.push(e.path());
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

fn mark_native_git_roots(project_dir: &Path, line_paths: &[PathBuf], live_git: &mut HashSet<GitOid>) -> bool {
    let mut complete = true;
    let mut git_dirs: Vec<PathBuf> = line_paths.iter().map(|lp| lp.join(".git")).collect();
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
    let mut seen = HashSet::new();
    for raw_dg in git_dirs {
        let dg = match fs::metadata(&raw_dg) {
            Ok(m) if m.is_dir() => raw_dg,
            Ok(m) if m.is_file() => {
                let Ok(txt) = fs::read_to_string(&raw_dg) else { complete = false; continue; };
                let Some(target) = txt.lines().next().and_then(|l| l.trim().strip_prefix("gitdir:")).map(str::trim) else {
                    complete = false; continue;
                };
                let resolved = if Path::new(target).is_absolute() {
                    PathBuf::from(target)
                } else {
                    raw_dg.parent().unwrap_or(Path::new(".")).join(target)
                };
                if !fs::metadata(&resolved).is_ok_and(|rm| rm.is_dir()) { complete = false; continue; }
                resolved
            }
            Ok(_) => { complete = false; continue; }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&raw_dg).is_ok() { complete = false; }
                continue;
            }
            Err(_) => { complete = false; continue; }
        };
        let canon = fs::canonicalize(&dg).unwrap_or_else(|_| dg.clone());
        if !seen.insert(canon) { continue; }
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
        match crate::git::clean_git_cmd().arg("--no-replace-objects").arg("--git-dir").arg(&dg).args(&args).output() {
            Ok(out) if out.status.success() => {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    if let Some(tok) = line.split_whitespace().next() && let Ok(o) = GitOid::from_hex(tok) {
                        live_git.insert(o);
                    }
                }
            }
            _ => complete = false,
        }
    }
    complete
}

fn collect_git_tree_oids(pool: &ObjectPool, oid: &GitOid, out: &mut HashSet<GitOid>) -> bool {
    if !out.insert(*oid) { return true; }
    let Ok((GitObjKind::Tree, raw)) = pool.get_git_object(oid) else { return false; };
    let mut complete = true;
    for entry in git_tree_entries(&raw) {
        let Ok((_, id, mode)) = entry else { return false; };
        if mode == 0o040000 { complete &= collect_git_tree_oids(pool, &id, out); }
        else if mode != 0o160000 { out.insert(id); }
    }
    complete
}

fn collect_cache_tree_oids(pool: &ObjectPool, id: &ObjectId, out: &mut HashSet<ObjectId>, visited: &mut HashSet<ObjectId>) -> bool {
    if !visited.insert(*id) { return true; }
    out.insert(*id);
    if !pool.blob_path(id).exists() { return false; }
    let Ok(raw) = pool.get_blob(id) else { return false; };
    let Ok(tree) = Tree::decode(&raw) else { return false; };
    let mut complete = true;
    for e in tree.entries.values() {
        if let Some(sub) = e.object_id {
            if e.kind == EntryKind::Dir { complete &= collect_cache_tree_oids(pool, &sub, out, visited); }
            else if pool.blob_path(&sub).exists() { out.insert(sub); }
        }
    }
    complete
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
