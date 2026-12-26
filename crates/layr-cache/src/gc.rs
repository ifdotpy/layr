//! Ownership and reachability-based build cache GC (no arbitrary size cap required).

use crate::adapters::{dir_disk_usage, raw_toolchain, ORIGIN_VERSION};
use crate::store::{
    cache_entry_from_row, delete_cache_key_tx, probe_unpacked_lock_noncreating, remove_path_any,
    remove_unpacked_if_unused, CacheEntryRecord, CacheManager, ENTRY_COLUMNS,
    EVICT_PROTECT_RECENT_SECS,
};
use anyhow::Result;
use layr_core::{now_unix, Repo};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Result of running ownership/reachability-based cache GC (`CacheManager::gc_unreachable`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReachableGcReport {
    pub mode: String,
    pub dry_run: bool,
    pub active_lines: usize,
    pub root_commits: usize,
    pub kept_cache_entries: usize,
    pub kept_cache_bytes: u64,
    pub evicted_cache_entries: usize,
    pub evicted_cache_bytes: u64,
    pub cleaned_unpacked_dirs: usize,
    pub cleaned_unpacked_bytes: u64,
    pub removed_orphan_line_dirs: usize,
    pub removed_orphan_line_bytes: u64,
    pub removed_orphan_work_slots: usize,
    pub removed_orphan_work_slot_bytes: u64,
    pub action_cache_entries: usize,
    pub action_cache_bytes: u64,
    pub freed_bytes: u64,
    #[serde(default)]
    pub in_use_skipped: Vec<String>,
}

type EntryKey = (String, String, String, String, String);

fn entry_key(r: &CacheEntryRecord) -> EntryKey {
    (r.commit_oid.clone(), r.cache_name.clone(), r.os.clone(), r.arch.clone(), r.toolchain.clone())
}

struct DbReachPlan {
    active_lines: usize,
    root_commits: usize,
    active_storage_keys: HashSet<String>,
    kept_entries: usize,
    kept_bytes: u64,
    evicted: Vec<CacheEntryRecord>,
    remaining_tree_ids: HashSet<String>,
    leased_only_trees: HashSet<String>,
    action_cache_entries: usize,
    action_cache_bytes: u64,
}

fn plan_reachable_entries(
    conn: &rusqlite::Connection,
    leased_trees: &HashSet<String>,
    recent_cutoff: Option<i64>,
) -> Result<DbReachPlan> {
    let mut root_commits: BTreeSet<String> = BTreeSet::new();
    let mut rollback_heads: BTreeSet<String> = BTreeSet::new();
    let mut active_storage_keys: HashSet<String> = HashSet::new();
    let mut active_lines = 0usize;

    {
        let mut stmt = conn.prepare(
            // Archived lines keep their caches. json_extract keeps SQL types, so a missing or
            // mistyped column fails the row read and the whole GC (fail closed).
            "SELECT name, layer_heads_json, pending_from_heads_json, storage_id, 0 FROM lines
             UNION ALL SELECT name, json_extract(row_json, '$.layer_heads_json'),
                json_extract(row_json, '$.pending_from_heads_json'), json_extract(row_json, '$.storage_id'), 1
             FROM archived_lines",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })?;
        for row in rows {
            let (name, heads_json, pending_json, storage_id, archived) = row?;
            if !archived { active_lines += 1; }
            if let Some(sid) = storage_id { active_storage_keys.insert(sid); }
            active_storage_keys.insert(name.clone());
            for raw in [Some(heads_json), pending_json].into_iter().flatten() {
                let map: BTreeMap<String, String> = serde_json::from_str(&raw)?;
                if name == layr_core::MAIN_LAYER && let Some(h) = map.get(layr_core::MAIN_LAYER) {
                    rollback_heads.insert(h.clone());
                }
                root_commits.extend(map.into_values());
            }
        }
    }

    if let Some(main_ref_oid) = conn
        .query_row(
            "SELECT target_oid FROM refs WHERE layer = 'main' AND name = 'refs/heads/main'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        rollback_heads.insert(main_ref_oid.clone());
        root_commits.insert(main_ref_oid);
    }

    // Protect immediate parent commit(s) of `main` for 1-step rollback.
    for head in rollback_heads {
        if let Some(parents_json) = conn
            .query_row("SELECT parents_json FROM commits WHERE oid = ?1", params![head], |r| r.get::<_, String>(0))
            .optional()?
            && let Ok(parents) = serde_json::from_str::<Vec<String>>(&parents_json)
        {
            root_commits.extend(parents);
        }
    }

    let rows: Vec<CacheEntryRecord> = conn
        .prepare(&format!("SELECT {ENTRY_COLUMNS} FROM cache_entries"))?
        .query_map([], cache_entry_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let (ac_count, ac_bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(MAX(bytes, 0)), 0) FROM action_cache",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let mut groups: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut kept_keys: HashSet<EntryKey> = HashSet::new();
    let mut leased_candidates: Vec<(EntryKey, String)> = Vec::new();
    for r in &rows {
        groups.insert((r.cache_name.clone(), r.os.clone(), r.arch.clone(), raw_toolchain(&r.toolchain).to_owned()));
        let recent = recent_cutoff.is_some_and(|cut| r.last_used_at >= cut || r.created_at >= cut);
        if root_commits.contains(&r.commit_oid) || recent {
            kept_keys.insert(entry_key(r));
        } else if leased_trees.contains(&r.tree_id.to_hex()) {
            leased_candidates.push((entry_key(r), r.tree_id.to_hex()));
        }
    }

    // Keep the exact nearest warm ancestor `find_warm_cache` would resolve for every root commit
    // and every `(cache_name, os, arch, toolchain)` group present in `cache_entries`.
    let mut lookup = conn.prepare(&format!(
        "SELECT {ENTRY_COLUMNS} FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain IN (?5, ?6)
         ORDER BY created_at DESC, (toolchain = ?6) DESC LIMIT 1",
    ))?;
    for (cache_name, os, arch, raw_tc) in &groups {
        let ver_tc = format!("v{ORIGIN_VERSION}/{raw_tc}");
        for root in &root_commits {
            if let Some(rec) = Repo::find_ancestor(conn, root, 8192, |oid| {
                Ok(lookup
                    .query_row(params![oid, cache_name, os, arch, ver_tc, raw_tc], cache_entry_from_row)
                    .optional()?)
            })? {
                kept_keys.insert(entry_key(&rec));
            }
        }
    }

    let mut leased_only_trees = HashSet::new();
    for (k, tree_hex) in leased_candidates {
        if kept_keys.insert(k) {
            leased_only_trees.insert(tree_hex);
        }
    }

    let (mut kept_entries, mut kept_bytes) = (0usize, 0u64);
    let mut evicted = Vec::new();
    let mut remaining_tree_ids = HashSet::new();
    for r in rows {
        if kept_keys.contains(&entry_key(&r)) {
            kept_entries += 1;
            kept_bytes += r.bytes;
            remaining_tree_ids.insert(r.tree_id.to_hex());
        } else {
            evicted.push(r);
        }
    }

    Ok(DbReachPlan {
        active_lines,
        root_commits: root_commits.len(),
        active_storage_keys,
        kept_entries,
        kept_bytes,
        evicted,
        remaining_tree_ids,
        leased_only_trees,
        action_cache_entries: ac_count.max(0) as usize,
        action_cache_bytes: ac_bytes.max(0) as u64,
    })
}

fn validated_unpacked_root(repo: &Repo) -> Option<std::path::PathBuf> {
    let caches = repo.validated_caches_root()?;
    let root = caches.join("_unpacked");
    fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()).then_some(root)
}

fn probe_leased_unpacked_trees(repo: &Repo, dry_run: bool) -> Result<HashSet<String>> {
    let mut leased = HashSet::new();
    let Some(unpacked_root) = validated_unpacked_root(repo) else { return Ok(leased); };
    for e in fs::read_dir(&unpacked_root).into_iter().flatten().flatten() {
        let fname = e.file_name().to_string_lossy().into_owned();
        if !fname.starts_with(".tmp-")
            && e.file_type().is_ok_and(|ft| ft.is_dir())
            && probe_unpacked_lock_noncreating(repo, &fname, dry_run)?
        {
            leased.insert(fname);
        }
    }
    Ok(leased)
}

fn sweep_orphan_work_slots(
    repo: &Repo,
    active_storage_keys: &HashSet<String>,
    dry_run: bool,
    count_bytes: bool,
    in_use_skipped: &mut Vec<String>,
) -> Result<(usize, u64)> {
    let Some(caches) = repo.validated_caches_root() else { return Ok((0, 0)); };
    let slots_root = caches.join(layr_core::WORK_SLOTS_DIR);
    if !fs::symlink_metadata(&slots_root).is_ok_and(|m| m.is_dir()) {
        return Ok((0, 0));
    }
    let list_locks = |dir: &Path| {
        fs::read_dir(dir)
            .and_then(|rd| rd.map(|e| e.map(|e| e.path())).collect::<std::io::Result<BTreeSet<_>>>())
            .ok()
            .map(|paths| paths.into_iter().filter(|p| p.extension().is_some_and(|x| x == "lock")).collect::<BTreeSet<_>>())
    };
    let (mut removed, mut freed) = (0usize, 0u64);
    for store in fs::read_dir(&slots_root).into_iter().flatten().flatten() {
        let key = store.file_name().to_string_lossy().into_owned();
        if active_storage_keys.contains(&key) || !store.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Some(listed) = list_locks(&store.path()) else { continue };
        if dry_run {
            let busy = listed.iter().any(|p| {
                if !fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) { return true; }
                let mut opts = fs::OpenOptions::new();
                opts.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.custom_flags(libc::O_NOFOLLOW);
                }
                match layr_objects::fsutil::opt_io(opts.open(p)) {
                    Ok(Some(f)) => !f.metadata().is_ok_and(|m| m.is_file()) || f.try_lock_shared().is_err(),
                    Ok(None) => false,
                    Err(_) => true,
                }
            });
            if busy || list_locks(&store.path()).as_ref() != Some(&listed) {
                in_use_skipped.push(format!("{}/{key}", layr_core::WORK_SLOTS_DIR));
                continue;
            }
            if repo.list_lines_with_archived()?.iter().any(|l| l.storage_key() == key || l.name == key) {
                continue;
            }
            removed += 1;
            freed += dir_disk_usage(&store.path());
            continue;
        }
        let held: Option<Vec<_>> = listed
            .iter()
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
            })
            .collect();
        if held.is_none() || list_locks(&store.path()).as_ref() != Some(&listed) {
            in_use_skipped.push(format!("{}/{key}", layr_core::WORK_SLOTS_DIR));
            continue;
        }
        if repo.list_lines_with_archived()?.iter().any(|l| l.storage_key() == key || l.name == key) {
            continue;
        }
        let bytes = if count_bytes { dir_disk_usage(&store.path()) } else { 0 };
        // Release open `.lock` file handles on Windows before removing the directory so
        // `remove_dir_all` does not fail with `ERROR_SHARING_VIOLATION`.
        #[cfg(not(unix))]
        drop(held);
        if remove_path_any(&store.path()).is_ok() {
            removed += 1;
            freed += bytes;
        }
        #[cfg(unix)]
        drop(held);
    }
    Ok((removed, freed))
}

impl CacheManager {
    /// Prune `.work-slots/<storage_key>` directories belonging to closed/deleted lines.
    pub fn sweep_orphan_work_slots(repo: &Repo, dry_run: bool) -> Result<usize> {
        let active: HashSet<String> = repo
            .list_lines_with_archived()?
            .into_iter()
            .flat_map(|l| [l.storage_key().to_owned(), l.name])
            .collect();
        let mut skipped = Vec::new();
        Ok(sweep_orphan_work_slots(repo, &active, dry_run, false, &mut skipped)?.0)
    }

    /// Ownership and reachability-based cache GC.
    ///
    /// Keeps every cache reachable from any active line, `main`'s immediate parent commit (1-step
    /// rollback), active `_unpacked` leases, active work-slot locks, and entries within
    /// [`EVICT_PROTECT_RECENT_SECS`]. Sweeps only unreachable `cache_entries`, orphaned `_unpacked`
    /// directories, orphaned `<project>/caches/<line>` directories, and orphaned `.work-slots`.
    /// Active `action_cache` (`layr-cc`) entries are preserved and reported in the breakdown.
    pub fn gc_unreachable(repo: &Repo, dry_run: bool) -> Result<ReachableGcReport> {
        Self::gc_unreachable_with_grace(repo, dry_run, Duration::from_secs(EVICT_PROTECT_RECENT_SECS as u64))
    }

    pub fn gc_unreachable_with_grace(repo: &Repo, dry_run: bool, grace: Duration) -> Result<ReachableGcReport> {
        repo.db.ensure_schema_not_newer("cache GC")?;
        let leased_trees = probe_leased_unpacked_trees(repo, dry_run)?;
        let recent_cutoff = (!grace.is_zero())
            .then(|| now_unix().saturating_sub(grace.as_secs().min(i64::MAX as u64) as i64));

        let plan = if dry_run {
            repo.db.read(|conn| plan_reachable_entries(conn, &leased_trees, recent_cutoff))?
        } else {
            repo.db.write(|tx| {
                let plan = plan_reachable_entries(tx, &leased_trees, recent_cutoff)?;
                for c in &plan.evicted {
                    delete_cache_key_tx(tx, &c.commit_oid, &c.cache_name, &c.os, &c.arch, &c.toolchain)?;
                }
                Ok(plan)
            })?
        };

        let evicted_cache_entries = plan.evicted.len();
        let evicted_cache_bytes: u64 = plan.evicted.iter().map(|c| c.bytes).sum();
        let mut in_use_skipped: Vec<String> = Vec::new();
        for tree in &leased_trees {
            if !plan.remaining_tree_ids.contains(tree) { continue; }
            if plan.leased_only_trees.contains(tree) {
                in_use_skipped.push(format!("_unpacked/{tree}"));
            }
        }

        let (mut cleaned_unpacked_dirs, mut cleaned_unpacked_bytes) = (0usize, 0u64);
        if let Some(unpacked_root) = validated_unpacked_root(repo) {
            for e in fs::read_dir(&unpacked_root).into_iter().flatten().flatten() {
                let fname = e.file_name().to_string_lossy().into_owned();
                if fname.starts_with(".tmp-")
                    || plan.remaining_tree_ids.contains(&fname)
                    || !e.file_type().is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
                {
                    continue;
                }
                let bytes = dir_disk_usage(&e.path());
                if dry_run {
                    if leased_trees.contains(&fname) {
                        in_use_skipped.push(format!("_unpacked/{fname}"));
                    } else {
                        cleaned_unpacked_dirs += 1;
                        cleaned_unpacked_bytes += bytes;
                    }
                } else {
                    match remove_unpacked_if_unused(repo, &fname) {
                        Ok(true) => {
                            cleaned_unpacked_dirs += 1;
                            cleaned_unpacked_bytes += bytes;
                        }
                        Ok(false) => in_use_skipped.push(format!("_unpacked/{fname}")),
                        Err(_) => {}
                    }
                }
            }
        }

        let (mut removed_orphan_line_dirs, mut removed_orphan_line_bytes) = (0usize, 0u64);
        if let Some(canon_caches) = repo.validated_caches_root() {
            let referenced = repo.referenced_cache_scopes(dry_run)?;
            let now = SystemTime::now();
            for entry in fs::read_dir(&canon_caches).into_iter().flatten().flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if !meta.is_dir() { continue; }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == "_unpacked" || name.starts_with('.') || name.starts_with("run-") || referenced.contains(&name) {
                    continue;
                }
                if !grace.is_zero()
                    && !meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= grace)
                {
                    continue;
                }
                let Ok(canon_target) = fs::canonicalize(&path) else { continue };
                if canon_target.parent() != Some(canon_caches.as_path()) || layr_core::dir_contains_project_db(&canon_target) {
                    continue;
                }
                if dry_run {
                    removed_orphan_line_dirs += 1;
                    removed_orphan_line_bytes += dir_disk_usage(&canon_target);
                    continue;
                }
                // Serialize against concurrent `layr fork --attach` by acquiring the line's
                // workspace lock non-blockingly and re-checking DB reachability under that lock.
                let Ok(_line_lock) = repo.try_lock_line_workspace(&name) else {
                    in_use_skipped.push(format!("caches/{name}"));
                    continue;
                };
                if repo.get_line(&name)?.is_some() || repo.referenced_cache_scopes(false)?.contains(&name) {
                    continue;
                }
                let bytes = dir_disk_usage(&canon_target);
                if remove_path_any(&canon_target).is_ok() {
                    removed_orphan_line_dirs += 1;
                    removed_orphan_line_bytes += bytes;
                }
            }
        }

        let (removed_orphan_work_slots, removed_orphan_work_slot_bytes) =
            sweep_orphan_work_slots(repo, &plan.active_storage_keys, dry_run, true, &mut in_use_skipped)?;

        // Immediate disk bytes reclaimed right now (without double-counting `evicted_cache_bytes`,
        // which reports unreferenced pool bytes eligible for `layr sys gc`).
        let freed_bytes = cleaned_unpacked_bytes
            .saturating_add(removed_orphan_line_bytes)
            .saturating_add(removed_orphan_work_slot_bytes);

        Ok(ReachableGcReport {
            mode: "reachable".into(),
            dry_run,
            active_lines: plan.active_lines,
            root_commits: plan.root_commits,
            kept_cache_entries: plan.kept_entries,
            kept_cache_bytes: plan.kept_bytes,
            evicted_cache_entries,
            evicted_cache_bytes,
            cleaned_unpacked_dirs,
            cleaned_unpacked_bytes,
            removed_orphan_line_dirs,
            removed_orphan_line_bytes,
            removed_orphan_work_slots,
            removed_orphan_work_slot_bytes,
            action_cache_entries: plan.action_cache_entries,
            action_cache_bytes: plan.action_cache_bytes,
            freed_bytes,
            in_use_skipped,
        })
    }
}
