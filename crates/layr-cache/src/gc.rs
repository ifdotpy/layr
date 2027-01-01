//! Ownership and reachability-based build cache GC (no arbitrary size cap required).

use crate::adapters::{dir_disk_usage, raw_toolchain};
use crate::cache_common::open_lock_file;
use crate::store::{
<<<<<<< ours
    CacheEntryRecord, CacheManager, EVICT_PROTECT_RECENT_SECS, action_cache_totals, delete_cache_key_if_stale_tx,
    find_warm_ancestor, is_real_dir, probe_unpacked_lock_noncreating, query_cache_entries, remove_path_any,
    remove_unpacked_if_unused, validated_unpacked_root,
||||||| base
    CacheEntryRecord, CacheManager, ENTRY_COLUMNS, EVICT_PROTECT_RECENT_SECS, action_cache_totals, cache_entry_from_row,
    delete_cache_key_tx, is_real_dir, probe_unpacked_lock_noncreating, query_cache_entries, remove_path_any,
    remove_unpacked_if_unused,
=======
    CacheEntryRecord, CacheManager, EVICT_PROTECT_RECENT_SECS, action_cache_totals, delete_cache_key_tx, is_real_dir,
    probe_unpacked_lock_noncreating, query_cache_entries, remove_path_any, remove_unpacked_if_unused,
>>>>>>> theirs
};
use anyhow::Result;
use layr_core::{MAIN_LAYER, Repo, WORK_SLOTS_DIR, now_unix};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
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
    /// The counts the database alone can answer.
    report: ReachableGcReport,
    root_commits: BTreeSet<String>,
    active_storage_keys: HashSet<String>,
    evicted: Vec<CacheEntryRecord>,
    remaining_tree_ids: HashSet<String>,
}

fn collect_root_commits(conn: &rusqlite::Connection) -> Result<(usize, BTreeSet<String>, HashSet<String>)> {
    let (mut root_commits, mut rollback_heads, mut active_storage_keys, mut active_lines) =
        (BTreeSet::<String>::new(), BTreeSet::<String>::new(), HashSet::<String>::new(), 0);

    {
        let mut stmt = conn.prepare(
            // Archived lines keep their caches. json_extract keeps SQL types, so a missing or
            // mistyped column fails the row read and the whole GC (fail closed).
            "SELECT name, layer_heads_json, pending_from_heads_json, storage_id, 0 FROM lines
             UNION ALL SELECT name, json_extract(row_json, '$.layer_heads_json'),
                json_extract(row_json, '$.pending_from_heads_json'), json_extract(row_json, '$.storage_id'), 1
             FROM archived_lines",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        for row in rows {
            let (name, heads_json, pending_json, storage_id, archived): (String, String, Option<String>, Option<String>, bool) =
                row?;
            if !archived {
                active_lines += 1;
            }
            if let Some(sid) = storage_id {
                active_storage_keys.insert(sid);
            }
            active_storage_keys.insert(name.clone());
            for raw in [Some(heads_json), pending_json].into_iter().flatten() {
                let map: BTreeMap<String, String> = serde_json::from_str(&raw)?;
                if name == MAIN_LAYER
                    && let Some(h) = map.get(MAIN_LAYER)
                {
                    rollback_heads.insert(h.clone());
                }
                root_commits.extend(map.into_values());
            }
        }
    }

    if let Some(main_ref_oid) = conn
        .query_row("SELECT target_oid FROM refs WHERE layer = 'main' AND name = 'refs/heads/main'", [], |r| r.get::<_, String>(0))
        .optional()?
    {
        rollback_heads.insert(main_ref_oid.clone());
        root_commits.insert(main_ref_oid);
    }

    // Protect immediate parent commit(s) of `main` for 1-step rollback.
    for head in rollback_heads {
        if let Some(parents_json) =
            conn.query_row("SELECT parents_json FROM commits WHERE oid = ?1", [&head], |r| r.get::<_, String>(0)).optional()?
            && let Ok(parents) = serde_json::from_str::<Vec<String>>(&parents_json)
        {
            root_commits.extend(parents);
        }
    }
    Ok((active_lines, root_commits, active_storage_keys))
}

fn plan_reachable_entries(
    conn: &rusqlite::Connection,
    leased_trees: &HashSet<String>,
    recent_cutoff: Option<i64>,
) -> Result<DbReachPlan> {
    let (active_lines, root_commits, active_storage_keys) = collect_root_commits(conn)?;

    let rows = query_cache_entries(conn, "", [])?;
    let (ac_count, ac_bytes) = action_cache_totals(conn)?;

<<<<<<< ours
    let mut has_commit = conn.prepare("SELECT EXISTS(SELECT 1 FROM commits WHERE oid = ?1)")?;
    let (mut groups, mut kept_keys, mut leased_candidates) = (BTreeSet::new(), HashSet::new(), Vec::new());
||||||| base
    let mut groups: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut kept_keys: HashSet<EntryKey> = HashSet::new();
    let mut leased_candidates: Vec<(EntryKey, String)> = Vec::new();
=======
    let mut groups: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut kept_keys: HashSet<EntryKey> = HashSet::new();
    let mut leased_candidates: Vec<(EntryKey, String)> = vec![];
>>>>>>> theirs
    for r in &rows {
        let recent = recent_cutoff.is_some_and(|cut| r.last_used_at >= cut || r.created_at >= cut);
        // External `--workspace` caches (commits not in `commits`) are preserved by reachability GC.
        if root_commits.contains(&r.commit_oid)
            || recent
            || !has_commit.query_row([&r.commit_oid], |row| row.get::<_, bool>(0))?
        {
            kept_keys.insert(entry_key(r));
        } else {
            groups.insert((r.cache_name.clone(), r.os.clone(), r.arch.clone(), raw_toolchain(&r.toolchain).to_owned()));
            if leased_trees.contains(&r.tree_id.to_hex()) {
                leased_candidates.push((entry_key(r), r.tree_id.to_hex()));
            }
        }
    }

    // Keep the exact nearest warm ancestor `find_warm_cache` would resolve for every root commit
<<<<<<< ours
    // and every managed `(cache_name, os, arch, toolchain)` group candidate.
||||||| base
    // and every `(cache_name, os, arch, toolchain)` group present in `cache_entries`.
    let mut lookup = conn.prepare(&format!(
        "SELECT {ENTRY_COLUMNS} FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain IN (?5, ?6)
         ORDER BY created_at DESC, (toolchain = ?6) DESC LIMIT 1",
    ))?;
=======
    // and every `(cache_name, os, arch, toolchain)` group present in `cache_entries`.
>>>>>>> theirs
    for (cache_name, os, arch, raw_tc) in &groups {
        for root in &root_commits {
<<<<<<< ours
            if let Some(rec) = find_warm_ancestor(conn, root, cache_name, os, arch, raw_tc)? {
||||||| base
            if let Some(rec) = Repo::find_ancestor(conn, root, 8192, |oid| {
                Ok(lookup.query_row(params![oid, cache_name, os, arch, ver_tc, raw_tc], cache_entry_from_row).optional()?)
            })? {
=======
            if let Some(rec) = crate::store::find_warm_ancestor_conn(conn, root, cache_name, os, arch, raw_tc)? {
>>>>>>> theirs
                kept_keys.insert(entry_key(&rec));
            }
        }
    }

    // Trees that only a lease keeps.
    let leased_only: BTreeSet<_> =
        leased_candidates.into_iter().filter_map(|(key, tree)| kept_keys.insert(key).then_some(tree)).collect();

    let mut report = ReachableGcReport {
        active_lines,
        root_commits: root_commits.len(),
        action_cache_entries: ac_count,
        action_cache_bytes: ac_bytes,
        in_use_skipped: leased_only.iter().map(|tree| format!("_unpacked/{tree}")).collect(),
        ..Default::default()
    };
    let mut evicted = vec![];
    let mut remaining_tree_ids = HashSet::new();
    for r in rows {
        if kept_keys.contains(&entry_key(&r)) {
            report.kept_cache_entries += 1;
            report.kept_cache_bytes += r.bytes;
            remaining_tree_ids.insert(r.tree_id.to_hex());
        } else {
            report.evicted_cache_entries += 1;
            report.evicted_cache_bytes += r.bytes;
            evicted.push(r);
        }
    }
    Ok(DbReachPlan { report, root_commits, active_storage_keys, evicted, remaining_tree_ids })
}

/// Finished trees in `_unpacked`, as `(tree id, path)`. Symlinks and `.tmp-` staging are left out.
pub(crate) fn unpacked_trees(repo: &Repo) -> impl Iterator<Item = (String, PathBuf)> {
    validated_unpacked_root(repo)
        .and_then(|root| fs::read_dir(root).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(tree, _)| !tree.starts_with(".tmp-"))
}

fn sweep_orphan_work_slots(
    repo: &Repo,
    active_storage_keys: &HashSet<String>,
    dry_run: bool,
    count_bytes: bool,
    in_use_skipped: &mut Vec<String>,
) -> Result<(usize, u64)> {
    let Some(caches) = repo.validated_caches_root() else {
        return Ok((0, 0));
    };
    let slots_root = caches.join(WORK_SLOTS_DIR);
    if !is_real_dir(&slots_root) {
        return Ok((0, 0));
    }
    let list_locks = |dir: &Path| {
        fs::read_dir(dir)
            .and_then(|rd| rd.map(|e| e.map(|e| e.path())).collect::<std::io::Result<BTreeSet<_>>>())
            .ok()
            .map(|paths| paths.into_iter().filter(|p| p.extension().is_some_and(|x| x == "lock")).collect::<BTreeSet<_>>())
    };
    let (mut removed, mut freed) = (0, 0);
    for store in fs::read_dir(&slots_root).into_iter().flatten().flatten() {
        let key = store.file_name().to_string_lossy().into_owned();
        if active_storage_keys.contains(&key) || !store.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Some(listed) = list_locks(&store.path()) else { continue };
        let held: Option<Vec<fs::File>> = if dry_run {
            let free = |p: &PathBuf| open_lock_file(p, false).is_ok_and(|f| f.is_none_or(|f| f.try_lock_shared().is_ok()));
            listed.iter().all(free).then(Vec::new)
        } else {
            listed.iter().map(|p| open_lock_file(p, true).ok().flatten().filter(|f| f.try_lock().is_ok())).collect()
        };
        if held.is_none() || list_locks(&store.path()).as_ref() != Some(&listed) {
            in_use_skipped.push(format!("{WORK_SLOTS_DIR}/{key}"));
            continue;
        }
        if repo.list_lines_with_archived()?.iter().any(|l| l.storage_key() == key || l.name == key) {
            continue;
        }
        let bytes = if count_bytes { dir_disk_usage(&store.path()) } else { 0 };
        #[cfg(not(unix))]
        drop(held);
        if dry_run || remove_path_any(&store.path()).is_ok() {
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
        let active: HashSet<String> =
            repo.list_lines_with_archived()?.into_iter().flat_map(|l| [l.storage_key().to_owned(), l.name]).collect();
        let mut skipped = vec![];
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
        let mut leased_trees = HashSet::new();
        for (tree, _) in unpacked_trees(repo) {
            if probe_unpacked_lock_noncreating(repo, &tree, dry_run)? {
                leased_trees.insert(tree);
            }
        }
        let cutoff = || (!grace.is_zero()).then(|| now_unix().saturating_sub(grace.as_secs().min(i64::MAX as u64) as i64));
        // Walk ancestry outside any write transaction; take a brief write lock solely to
        // recheck roots/freshness and delete stale rows.
        let mut plan = repo.db.read(|conn| plan_reachable_entries(conn, &leased_trees, cutoff()))?;
        if !dry_run && !plan.evicted.is_empty() {
            let (kept_back, kept_back_bytes, remaining) = repo.db.write(|tx| {
                let (_, cur_roots, _) = collect_root_commits(tx)?;
                let (mut n, mut b) = (0, 0);
                let fresh_cutoff = cutoff();
                let stale_ok = cur_roots.is_subset(&plan.root_commits);
                for c in &plan.evicted {
                    if !stale_ok || delete_cache_key_if_stale_tx(tx, c, fresh_cutoff)? == 0 {
                        n += 1;
                        b += c.bytes;
                    }
                }
                let live: HashSet<String> = tx
                    .prepare("SELECT DISTINCT tree_id FROM cache_entries")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok((n, b, live))
            })?;
            plan.report.evicted_cache_entries -= kept_back;
            plan.report.evicted_cache_bytes -= kept_back_bytes;
            plan.report.kept_cache_entries += kept_back;
            plan.report.kept_cache_bytes += kept_back_bytes;
            plan.remaining_tree_ids = remaining;
        }

        let mut report = ReachableGcReport { mode: "reachable".into(), dry_run, ..plan.report };
        for (tree, path) in unpacked_trees(repo) {
            if plan.remaining_tree_ids.contains(&tree) {
                continue;
            }
            let bytes = dir_disk_usage(&path);
            match if dry_run { Ok(!leased_trees.contains(&tree)) } else { remove_unpacked_if_unused(repo, &tree) } {
                Ok(true) => {
                    report.cleaned_unpacked_dirs += 1;
                    report.cleaned_unpacked_bytes += bytes;
                }
                Ok(false) => report.in_use_skipped.push(format!("_unpacked/{tree}")),
                Err(_) => {}
            }
        }
        (report.removed_orphan_line_dirs, report.removed_orphan_line_bytes) =
            sweep_orphan_line_cache_dirs(repo, grace, dry_run, &mut report.in_use_skipped)?;
        (report.removed_orphan_work_slots, report.removed_orphan_work_slot_bytes) =
            sweep_orphan_work_slots(repo, &plan.active_storage_keys, dry_run, true, &mut report.in_use_skipped)?;
        // Immediate disk bytes reclaimed right now (without double-counting `evicted_cache_bytes`,
        // which reports unreferenced pool bytes eligible for `layr sys gc`).
        report.freed_bytes = report
            .cleaned_unpacked_bytes
            .saturating_add(report.removed_orphan_line_bytes)
            .saturating_add(report.removed_orphan_work_slot_bytes);
        Ok(report)
    }
}

pub(crate) fn sweep_orphan_line_cache_dirs(
    repo: &Repo,
    grace: Duration,
    dry_run: bool,
    in_use_skipped: &mut Vec<String>,
) -> Result<(usize, u64)> {
    let (mut removed_dirs, mut freed_bytes) = (0, 0);
    let Some(canon_caches) = repo.validated_caches_root() else {
        return Ok((0, 0));
    };
    let now = SystemTime::now();
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&canon_caches).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else { continue };
        if !meta.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "_unpacked" || name.starts_with('.') || name.starts_with("run-") {
            continue;
        }
        if !grace.is_zero() && !meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= grace) {
            continue;
        }
        candidates.push((name, path));
    }
    if candidates.is_empty() {
        return Ok((0, 0));
    }
    let referenced = repo.referenced_cache_scopes(dry_run)?;
    for (name, path) in candidates {
        if referenced.contains(&name) {
            continue;
        }
        let Ok(canon_target) = fs::canonicalize(&path) else { continue };
        if canon_target.parent() != Some(canon_caches.as_path()) || layr_core::dir_contains_project_db(&canon_target) {
            continue;
        }
        // Serialize against concurrent `layr fork` / `layr line new` using only the line lock file
        // (preserving canonical lock order `line lock -> archive-move.lock` without taking `snapshot_barrier`).
        let _line_lock = if dry_run {
            None
        } else {
            let Ok(lock) = repo.try_lock_line_file(&name) else {
                in_use_skipped.push(format!("caches/{name}"));
                continue;
            };
            if repo.get_line(&name)?.is_some() || repo.referenced_cache_scopes(false)?.contains(&name) {
                continue;
            }
            Some(lock)
        };
        let bytes = dir_disk_usage(&canon_target);
        if dry_run || remove_path_any(&canon_target).is_ok() {
            removed_dirs += 1;
            freed_bytes += bytes;
        }
    }
    Ok((removed_dirs, freed_bytes))
}
