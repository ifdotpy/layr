//! First-class `Cache` store, `inherit-warm` ancestor lookup, native reflink
//! materialization with managed symlinks, and unified LRU eviction (ADR-0006).

use crate::{
    action_cache::truncate_diagnostic,
    adapters::node::{InstallChecks, StagedInstall, installed, installed_at, installed_at_with, legacy_lockfile_sidecar},
    adapters::*,
    gc::unpacked_trees,
    inputs::{InputFloor, capture_obligations, lower_to, stamp_of},
};
use Admission::*;
use Component::{CurDir, Normal, ParentDir};
use DiffState::*;
use Evidence::Install;
use History::*;
use SetMtime::Updated;
use SkipReason::*;
use anyhow::{Context, Result, anyhow, bail};
use layr_core::{
    CacheDecl, LineRecord, ProjectDb, Repo, RepoConfig, WORK_SLOTS_DIR,
    db::{CACHE_FORMAT_TREE, WarmCacheAttach, default_cache_format},
    git::{LocalGitSubcmd, local_git_cmd},
    normalize_repo_path, now_unix,
};
#[cfg(not(unix))]
use layr_objects::fsutil;
use layr_objects::{
    GitHashAlgo, GitObjKind, GitOid, ObjectId, Tree, TreeEntry,
    cost::{Cost, inc},
    fsutil::{FileStatKey, LstatExt, advance_clock_marker, open_nofollow, set_link_mtime, set_mtime},
    git_hash_with,
    reflink::{make_tree_removable, reflink_file_exact, reflink_workspace},
    reflink_dir,
};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, Result as SqlResult, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    fs::{
        self, File, Metadata, TryLockError, canonicalize, create_dir_all, metadata, read_dir, read_link, read_to_string,
        remove_dir_all, remove_file, rename,
    },
    io::{self, Error as IoError, ErrorKind::*, Result as IoResult},
    iter::once,
    mem,
    path::{Component, Path, PathBuf},
    process, slice,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub use crate::adapters::{Evidence, PlatformKey, adapter_evidence, adapter_is_mtime_based, work_slot_eligible};
pub use layr_api::{SkipReason, SkippedSave};

fn validate_rel(root: &Path, rel: &str) -> Result<()> {
    Repo::validate_workspace_rel_path(root, rel)
}
fn load_origin(dir: &Path) -> Result<Option<CacheOriginMeta>> {
    CacheOriginMeta::load(dir)
}

pub(crate) const UNVERIFIED_TOOLCHAIN: &str = "unverified_toolchain: build system must validate live outputs";

/// The columns `cache_entry_from_row` reads, in order.
pub const ENTRY_COLUMNS: &str =
    "commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format";

pub fn cache_entry_from_row(r: &Row<'_>) -> SqlResult<CacheEntryRecord> {
    let tid_s: String = r.get(5)?;
    let tree_id = ObjectId::from_hex(&tid_s)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, e.into_boxed_dyn_error()))?;
    Ok(CacheEntryRecord {
        commit_oid: r.get(0)?,
        cache_name: r.get(1)?,
        os: r.get(2)?,
        arch: r.get(3)?,
        toolchain: r.get(4)?,
        format: r.get(10)?,
        tree_id,
        baseline_mtime: r.get(6)?,
        bytes: r.get::<_, i64>(7)?.max(0) as u64,
        created_at: r.get(8)?,
        last_used_at: r.get(9)?,
    })
}

pub(crate) fn query_cache_entries(
    conn: &Connection,
    sql_tail: &str,
    p: impl rusqlite::Params,
) -> SqlResult<Vec<CacheEntryRecord>> {
    conn.prepare(&format!("SELECT {ENTRY_COLUMNS} FROM cache_entries{sql_tail}"))?.query_map(p, cache_entry_from_row)?.collect()
}

pub(crate) fn action_cache_totals(conn: &Connection) -> SqlResult<(usize, u64)> {
    let (count, bytes): (i64, i64) =
        conn.query_row("SELECT COUNT(*), COALESCE(SUM(MAX(bytes, 0)), 0) FROM action_cache", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok((count.max(0) as usize, bytes.max(0) as u64))
}

pub(crate) fn delete_cache_key_tx(tx: &Transaction<'_>, c: &CacheEntryRecord, toolchain: &str) -> rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain=?5",
        params![c.commit_oid, c.cache_name, c.os, c.arch, toolchain],
    )
}

pub(crate) fn delete_cache_key_if_stale_tx(
    tx: &Transaction<'_>,
    c: &CacheEntryRecord,
    fresh_cutoff: Option<i64>,
) -> SqlResult<usize> {
    tx.execute(
        "DELETE FROM cache_entries
         WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain=?5
           AND tree_id=?6 AND created_at<=?7 AND last_used_at<=?8
           AND (?9 IS NULL OR (created_at<?9 AND last_used_at<?9))",
        params![
            c.commit_oid,
            c.cache_name,
            c.os,
            c.arch,
            c.toolchain,
            c.tree_id.to_hex(),
            c.created_at,
            c.last_used_at,
            fresh_cutoff
        ],
    )
}

pub(crate) fn validated_unpacked_root(repo: &Repo) -> Option<PathBuf> {
    repo.validated_caches_root().map(|c| c.join("_unpacked")).filter(|p| is_real_dir(p))
}

fn mk_relocate_ctx(
    dir: &Path,
    workspace_root: &Path,
    cache_rel_path: &str,
    old_root: Option<PathBuf>,
    baseline_mtime: i64,
    origin: Option<CacheOriginMeta>,
) -> RelocateContext {
    RelocateContext {
        old_root,
        new_root: workspace_root.to_path_buf(),
        cache_dir: dir.to_path_buf(),
        cache_rel_path: cache_rel_path.to_string(),
        baseline_mtime,
        origin,
    }
}

pub fn verify_unbumpable_dir(
    dir: &Path,
    workspace_root: &Path,
    cache_rel_path: &str,
    adapter_name: Option<&str>,
    baseline_mtime: i64,
    old_root: Option<&Path>,
    unbumpable: &[String],
    bumped_links: &[String],
) -> Result<Vec<String>> {
    if unbumpable.is_empty() && bumped_links.is_empty() {
        return Ok(vec![]);
    }
    let origin = if adapter_name.is_some() { None } else { load_origin(dir)? };
    let reject = |why: &str| {
        if unbumpable.is_empty() {
            Ok(vec![])
        } else {
            bail!(MtimeUnavailable(format!("cannot verify unbumpable input '{}' {why}", unbumpable[0])))
        }
    };
    let Some(name) = adapter_name.or_else(|| origin.as_ref().map(|m| m.adapter.as_str()).filter(|s| !s.is_empty())) else {
        return reject("without cache adapter metadata");
    };
    let key = name.to_ascii_lowercase();
    if registry::resolve_alias(&key).is_none() && !matches!(key.as_str(), "generic" | "custom" | "noop") {
        return reject(&format!("for unknown cache adapter '{name}'"));
    }
    registry::check_runtime_gate(name, "relocate", workspace_root, Some(Path::new(cache_rel_path)))?;
    let old =
        old_root.map(Path::to_path_buf).or_else(|| origin.as_ref().and_then(|o| o.origin_root.as_deref()).map(PathBuf::from));
    adapter_for_name(name).verify_unbumpable(
        &mk_relocate_ctx(dir, workspace_root, cache_rel_path, old, baseline_mtime, None),
        unbumpable,
        bumped_links,
    )
}

/// Relocate `dir`, whose record the caller read as `origin`, and record the new root. An input
/// older than the graph's oldest comparison point binds none of its outputs, so its obligation is
/// dropped; one of unknown time stays. Returns the report, the effective baseline, the old root and
/// the record now saved.
pub(crate) fn relocate_dir(
    dir: &Path,
    origin: Option<CacheOriginMeta>,
    workspace_root: &Path,
    cache_rel_path: &str,
    adapter_name: &str,
    entry_baseline_mtime: i64,
) -> Result<(RelocateReport, i64, Option<PathBuf>, CacheOriginMeta)> {
    if let Some(meta) = &origin {
        meta.check_path(Path::new(cache_rel_path))?;
    }
    let old_root = origin.as_ref().and_then(|o| o.origin_root.as_deref()).map(PathBuf::from);
    let rctx = mk_relocate_ctx(
        dir,
        workspace_root,
        cache_rel_path,
        old_root.clone(),
        origin.as_ref().map_or(entry_baseline_mtime, |o| o.baseline_mtime),
        origin.clone(),
    );
    registry::check_runtime_gate(adapter_name, "relocate", workspace_root, Some(Path::new(cache_rel_path)))?;
    let rep = adapter_for_name(adapter_name).relocate(&rctx)?;
    let eff_baseline = rep.baseline_mtime.unwrap_or_else(|| clamp_baseline_mtime(entry_baseline_mtime));
    let mut meta = origin.unwrap_or_default();
    (meta.origin_root, meta.adapter, meta.baseline_mtime) =
        (Some(workspace_root.to_string_lossy().to_string()), adapter_name.to_string(), eff_baseline);
    if let Some(owed) = &mut meta.obligations {
        owed.retain(|_, s| *s == (0, 0) || s.0 >= eff_baseline);
    }
    if let Err(err) = meta.save(dir) {
        let ro_noop = adapter_evidence(adapter_name) == Evidence::None
            && adapter_for_name(adapter_name).executable(adapter_name).is_none()
            && err.chain().any(|c| c.downcast_ref::<io::Error>().is_some_and(|io| io.kind() == PermissionDenied));
        if !ro_noop {
            return Err(err);
        }
    }
    Ok((rep, eff_baseline, old_root, meta))
}

/// `check_sources` writes the graph's mandatory source times from its effective baseline and obligations.
#[allow(clippy::too_many_arguments)]
pub(crate) fn relocate_and_verify(
    dir: &Path,
    origin: Option<CacheOriginMeta>,
    workspace_root: &Path,
    cache_rel_path: &str,
    adapter_name: &str,
    entry_baseline_mtime: i64,
    check_sources: impl FnOnce(i64, Option<&BTreeMap<String, Stamp>>) -> Result<(Vec<String>, Vec<String>)>,
) -> Result<(RelocateReport, i64)> {
    let (mut rep, eff, old_root, meta) =
        relocate_dir(dir, origin, workspace_root, cache_rel_path, adapter_name, entry_baseline_mtime)?;
    let (unbumpable, bumped_links) = check_sources(eff, meta.obligations.as_ref())?;
    if !unbumpable.is_empty() || !bumped_links.is_empty() {
        rep.warnings.extend(verify_unbumpable_dir(
            dir,
            workspace_root,
            cache_rel_path,
            Some(adapter_name),
            eff,
            old_root.as_deref(),
            &unbumpable,
            &bumped_links,
        )?);
    }
    Ok((rep, eff))
}

pub(crate) const MAX_WARNING_SUMMARY_BYTES: usize = 512;
const MAX_WARNING_SUMMARY_ITEMS: usize = 4;
const WARNING_SUFFIX_RESERVE_BYTES: usize = 32;

fn join_diagnostics(first: Option<String>, second: Option<String>) -> Option<String> {
    first.into_iter().chain(second).reduce(|a, b| format!("{a}; {b}"))
}

pub(crate) fn summarize_warnings(warnings: &[String]) -> Option<String> {
    if warnings.is_empty() {
        return None;
    }
    let joined = warnings.join("; ");
    if joined.len() <= MAX_WARNING_SUMMARY_BYTES {
        return Some(joined);
    }
    fn category(w: &str) -> &str {
        if w.contains("unbumpable input") || w.contains("retargeted link") {
            "unbumpable"
        } else if w.contains("corrupted") {
            "corrupted"
        } else {
            w.split(|c: char| c.is_whitespace() || c == ':').next().unwrap_or("")
        }
    }
    let (mut seen, mut picks) = (HashSet::new(), Vec::with_capacity(MAX_WARNING_SUMMARY_ITEMS));
    for (i, w) in warnings.iter().enumerate() {
        if seen.insert(category(w)) {
            picks.push(i);
            if picks.len() == MAX_WARNING_SUMMARY_ITEMS {
                break;
            }
        }
    }
    let rest: Vec<_> = (0..warnings.len()).filter(|i| !picks.contains(i)).take(MAX_WARNING_SUMMARY_ITEMS - picks.len()).collect();
    picks.extend(rest);
    let per_item = if warnings.len() > 1 {
        (MAX_WARNING_SUMMARY_BYTES - WARNING_SUFFIX_RESERVE_BYTES) / warnings.len().min(MAX_WARNING_SUMMARY_ITEMS)
    } else {
        MAX_WARNING_SUMMARY_BYTES
    };
    let mut out = String::new();
    for (shown, &idx) in picks.iter().enumerate() {
        let piece = truncate_diagnostic(&warnings[idx], per_item);
        let sep = if out.is_empty() { "" } else { "; " };
        let omitted = warnings.len() - shown;
        let suffix = format!(" (+{omitted} more)");
        if out.len() + sep.len() + piece.len() + suffix.len() <= MAX_WARNING_SUMMARY_BYTES {
            out.push_str(sep);
            out.push_str(&piece);
            continue;
        }
        if out.is_empty() {
            let rest = warnings.len() - 1;
            let tail = if rest == 0 { "...".into() } else { format!("... (+{rest} more)") };
            let avail = MAX_WARNING_SUMMARY_BYTES.saturating_sub(tail.len());
            out.push_str(&warnings[idx][..warnings[idx].floor_char_boundary(warnings[idx].len().min(avail))]);
            out.push_str(&tail);
        } else {
            out.push_str(&suffix);
        }
        return Some(out);
    }
    let omitted = warnings.len() - picks.len();
    if omitted > 0 {
        out.push_str(&format!(" (+{omitted} more)"));
    }
    Some(out)
}

/// Prepared native host warm-cache mounts + FUSE baseline mtime state.
#[derive(Default)]
pub struct FuseWarmCaches {
    pub baseline_mtime: i64,
    pub bump_paths: Vec<String>,
    pub managed_links: BTreeMap<String, String>,
    pub cache_dirs: Vec<(String, CacheDecl, PathBuf)>,
    /// Per-cache restore outcomes (same engine as native lines).
    pub reports: Vec<MaterializeReport>,
    batch: RestoreBatch,
    fork: bool,
    /// Live copies which can only be verified once the workspace is mounted.
    deferred_sources: BTreeMap<String, DeferredSource>,
}

struct DeferredSource {
    root: PathBuf,
    restore: bool,
    // Older mounts may still have the build directory behind a managed link.
    linked: Option<PathBuf>,
}

/// The order to restore `caches` in: by name, with installs last, each workspace root before the
/// packages below it (path depth, then name). A package's links resolve through its root's install.
pub fn restore_order(caches: BTreeMap<String, CacheDecl>) -> Vec<(String, CacheDecl)> {
    let mut caches: Vec<_> = caches.into_iter().collect();
    caches.sort_by_key(|(_, decl)| {
        (adapter_evidence(&decl.adapter) == Install).then(|| Path::new(&decl.path).components().count())
    });
    caches
}

/// Whether to restore `name` from the store. A fork restores only the caches named with
/// `--mount`; its live copies are kept or rejected regardless of the selection.
pub fn restore_selected(names: &[String], name: &str, fork: bool) -> bool {
    names.iter().any(|n| n == "all" || n == name) || (!fork && names.is_empty())
}

/// Prepare declared warm caches natively on host for a FUSE line or ephemeral FUSE run.
pub fn prepare_fuse_caches(
    repo: &Repo,
    owner_id: &str,
    mount_root: &Path,
    commit_oid: Option<&str>,
    initial_baseline: i64,
    names: &[String],
    source: Option<&LineRecord>,
) -> Result<FuseWarmCaches> {
    let mut out = FuseWarmCaches { baseline_mtime: initial_baseline, fork: source.is_some(), ..Default::default() };
    let Some(cid) = commit_oid else { return Ok(out) };
    if let Some(commit) = repo.get_commit(cid)? {
        out.baseline_mtime = commit.timestamp.min(now_unix().saturating_sub(3));
    }
    let rcfg = match source {
        Some(line) => repo.load_effective_config(Some(line.root()))?,
        None => repo.load_effective_config_at_commit(Some(cid))?,
    };
    for (cname, decl) in &restore_order(rcfg.caches) {
        let selected = restore_selected(names, cname, source.is_some());
        validate_rel(mount_root, &decl.path)?;
        let adapter = adapter_for_name(&decl.adapter);
        if selected && adapter.uses_mtime() {
            // The checkout selects the toolchain *after* mount. Bound lower mtimes by candidate
            // snapshots so an older hit need not copy up unchanged sources through FUSE.
            let oldest: Option<i64> = repo.db.read(|conn| {
                Ok(conn.query_row(
                    "SELECT MIN(baseline_mtime) FROM cache_entries WHERE cache_name IN (?1,?2) AND baseline_mtime > 0",
                    params![cname, decl.path],
                    |row| row.get(0),
                )?)
            })?;
            if let Some(ts) = oldest {
                out.baseline_mtime = out.baseline_mtime.min(clamp_baseline_mtime(ts) - 1);
            }
        }
        // A fork already carries physical directories in its filesystem snapshot.
        // Restore or validate these after mounting, when relative inputs are visible.
        if adapter.in_workspace() {
            let rel = &decl.path;
            if let Some(line) = source {
                let root = PathBuf::from(&line.path);
                validate_rel(&root, rel)?;
                let parent = cache_native_dir(&repo.project_dir, &line.name, cname, &decl.path);
                let linked = read_link(root.join(rel)).ok().filter(|p| p == &parent);
                if !selected && linked.is_none() && !is_real_dir(&root.join(rel)) {
                    continue;
                }
                out.deferred_sources.insert(cname.clone(), DeferredSource { root, restore: selected, linked });
            } else if !selected {
                continue;
            }
            out.cache_dirs.push((cname.clone(), decl.clone(), mount_root.join(rel)));
            continue;
        }
        let dir = validated_backing_dir(repo, owner_id, cname, &decl.path)?;
        let mut from = None;
        if let Some(line) = source {
            let parent = validated_backing_dir(repo, &line.name, cname, &decl.path)?;
            let src = line.root();
            if read_link(src.join(&decl.path)).ok().as_ref() == Some(&parent) && is_nonempty_real_dir(&parent)? {
                clone_parent_cache(repo, &parent, &dir, src, mount_root)?;
                from = Some(src);
            }
        }
        if !selected && from.is_none() {
            continue;
        }
        out.managed_links.insert(decl.path.clone(), dir.to_string_lossy().to_string());
        out.cache_dirs.push((cname.clone(), decl.clone(), dir.clone()));
        if adapter.needs_workspace() || adapter.uses_mtime() {
            create_dir_all(&dir)?;
            if let Some(src) = from {
                out.deferred_sources
                    .insert(cname.clone(), DeferredSource { root: src.to_owned(), restore: selected, linked: None });
            }
            continue;
        }
        let platform = PlatformKey::for_workspace(&decl.adapter, mount_root);
        let restore = selected.then_some(|batch: &mut RestoreBatch| {
            CacheManager::restore_into_workspace(
                repo,
                owner_id,
                mount_root,
                cname,
                decl,
                cid,
                &platform,
                direct_unpack_enabled(),
                false,
                &[],
                batch,
            )
        });
        let live = from.map(|src| (dir.as_path(), src));
        let Some(mut rep) =
            CacheManager::adopt_or_restore(repo, owner_id, cname, decl, live, mount_root, &mut out.batch, restore)?
        else {
            continue;
        };
        if let Some(eff) = rep.baseline_mtime {
            out.baseline_mtime = out.baseline_mtime.min(eff.saturating_sub(1));
        }
        out.batch.include(decl, &mut rep)?;
        out.reports.push(rep);
    }
    Ok(out)
}

impl FuseWarmCaches {
    pub fn finish_line(&mut self, repo: &Repo, line: &LineRecord) -> Result<()> {
        if self.fork {
            self.batch.workspace = Some(line.clone());
        }
        self.finish_mount(repo, &line.name, line.root(), line.layer_heads.get("main").map(String::as_str), None)
    }

    pub fn finish_mount(
        &mut self,
        repo: &Repo,
        owner: &str,
        root: &Path,
        head: Option<&str>,
        slots: Option<&mut WorkSlots>,
    ) -> Result<()> {
        // A fork carries its source line's timestamps. Only a fresh mount
        // guarantees the lower files all have the requested timestamp.
        self.batch.lower = (!self.fork).then_some(self.baseline_mtime);
        self.batch.dirty.append(&mut self.bump_paths);
        self.batch.head = head.map(str::to_owned);
        for (name, decl, dir) in &self.cache_dirs {
            let adapter = adapter_for_name(&decl.adapter);
            if !(adapter.needs_workspace() || adapter.in_workspace() || adapter.uses_mtime())
                || self.reports.iter().any(|r| r.cache_name == *name)
            {
                continue;
            }
            validate_rel(root, &decl.path)?;
            let live = self.deferred_sources.get(name);
            if let Some(src) = live
                && let Some(parent) = &src.linked
            {
                validate_cache_dir(repo, parent)?;
                if parent.is_dir() {
                    clone_parent_cache(repo, parent, dir, &src.root, root)?;
                }
            }
            // A mounted path cannot reflink from the host's unpacked store.
            let direct = adapter.in_workspace() || direct_unpack_enabled();
            let slot = slots.as_deref();
            let restore = head.filter(|_| live.is_none_or(|src| src.restore)).map(|cid| {
                move |batch: &mut RestoreBatch| {
                    CacheManager::restore_slot_or(repo, slot, owner, name, decl, cid, root, batch, |batch| {
                        CacheManager::restore_into_workspace(
                            repo,
                            owner,
                            root,
                            name,
                            decl,
                            cid,
                            &PlatformKey::for_workspace(&decl.adapter, root),
                            direct,
                            false,
                            &[],
                            batch,
                        )
                    })
                }
            });
            let live = live.map(|src| (dir.as_path(), src.root.as_path()));
            let Some(mut rep) = CacheManager::adopt_or_restore(repo, owner, name, decl, live, root, &mut self.batch, restore)?
            else {
                continue;
            };
            self.batch.include(decl, &mut rep)?;
            self.reports.push(rep);
        }
        if let Some(slots) = slots {
            slots.absorb(&self.batch);
        }
        self.batch.finish(root, &mut self.reports)
    }
}

/// Row in `meta.sqlite` `cache_entries`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheEntryRecord {
    pub commit_oid: String,
    pub cache_name: String,
    pub os: String,
    pub arch: String,
    pub toolchain: String,
    #[serde(default = "default_cache_format")]
    pub format: String,
    pub tree_id: ObjectId,
    pub baseline_mtime: i64,
    pub bytes: u64,
    pub created_at: i64,
    pub last_used_at: i64,
}

impl CacheEntryRecord {
    pub fn warm_root(&self) -> WarmCacheAttach {
        WarmCacheAttach {
            cache_name: self.cache_name.clone(),
            os: self.os.clone(),
            arch: self.arch.clone(),
            toolchain: self.toolchain.clone(),
            format: self.format.clone(),
            tree_id: self.tree_id,
            baseline_mtime: self.baseline_mtime,
            bytes: self.bytes,
        }
    }
}

/// Result of materializing a declared cache into a `Line`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MaterializeReport {
    pub line_name: String,
    pub cache_name: String,
    pub native_dir: PathBuf,
    pub symlink_path: PathBuf,
    pub warm_hit: bool,
    pub exact_hit: bool,
    /// Commit OID from which the warm cache was inherited (equal to target commit on exact hit).
    pub inherited_from: Option<String>,
    /// True if a warm cache was found but could not be restored or relocated; the
    /// existing cache was left untouched.
    pub cold_fallback: bool,
    /// True on a miss or failed restore when an existing isolated cache (a physical
    /// directory at the workspace path or a non-empty native directory) was kept.
    #[serde(default)]
    pub preserved: bool,
    pub tree_id: Option<ObjectId>,
    pub baseline_mtime: Option<i64>,
    pub relocate_report: Option<RelocateReport>,
    pub diagnostic: Option<String>,
    /// Pending inputs of the restored outputs whose times this restore replayed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub replayed_obligations: usize,
    /// Evidence for the outputs before any command ran: what a save compares against.
    #[serde(skip)]
    pub origin: Option<CacheOriginMeta>,
    /// The platform the outputs were selected for.
    #[serde(skip)]
    pub platform: Option<PlatformKey>,
    /// The directory is on a read-only mount, so nothing was materialized or can be recorded.
    #[serde(skip)]
    pub read_only: bool,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Result of running LRU eviction across `cache_entries` and `action_cache`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvictReport {
    pub evicted_cache_entries: usize,
    pub evicted_action_entries: usize,
    pub freed_bytes: u64,
    pub remaining_bytes: u64,
    pub cleaned_unpacked_dirs: usize,
    /// `_unpacked/<tree>` dirs kept because a restore holds their lock or a row saved meanwhile uses them.
    #[serde(default)]
    pub in_use_skipped: Vec<String>,
}

/// Result of cleaning a line's local materialized cache directories.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CleanReport {
    pub removed_dirs: usize,
    pub removed_symlinks: usize,
    pub freed_bytes: u64,
}

/// Unified cache storage statistics for a project.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CacheStats {
    pub cache_entry_count: usize,
    pub cache_entry_bytes: u64,
    pub action_cache_count: usize,
    pub action_cache_bytes: u64,
    pub total_bytes: u64,
    pub unpacked_dir_count: usize,
    pub line_cache_dir_count: usize,
    pub entries: Vec<CacheEntryRecord>,
}

/// What a save gate decides: publish with optional `(v3_id, legacy_id)` install identity and
/// pending input obligations, or skip.
enum Admission {
    Publish(Option<(String, String)>, BTreeMap<String, Stamp>),
    Skip(SkippedSave),
}

/// The most pending inputs a published graph carries. A longer history skips the save; it is never cut.
pub(crate) const MAX_OBLIGATIONS: usize = 20_000;

fn graph_is_empty_with(dir: &Path, skip_dir: &dyn Fn(&Path) -> bool) -> Result<bool> {
    fn walk(dir: &Path, root: bool, skip_dir: &dyn Fn(&Path) -> bool) -> IoResult<bool> {
        for e in read_dir(dir)? {
            let e = e?;
            let ft = e.file_type()?;
            let empty = if ft.is_dir() {
                let p = e.path();
                skip_dir(&p) || walk(&p, false, skip_dir)?
            } else if ft.is_file() || ft.is_symlink() {
                root && e.file_name() == CACHE_META_FILE
            } else {
                true
            };
            if !empty {
                return Ok(false);
            }
        }
        Ok(true)
    }
    walk(dir, true, skip_dir).with_context(|| format!("read {}", dir.display()))
}

/// Cheap early-exit check: true when `dir` holds no ingestible file or symlink other than the root sidecar.
pub(crate) fn graph_is_empty(dir: &Path) -> Result<bool> {
    graph_is_empty_with(dir, &|_| false)
}

/// True when `dir` is a provably empty cache directory for `adapter` (no ingestible files or
/// symlinks other than the root sidecar and adapter-excluded directories such as Cargo `incremental/`).
/// Unreadable subtrees return `false` so admission can report a structured skip.
pub fn dir_is_empty(adapter: &str, dir: &Path) -> bool {
    let handler = adapter_for_name(adapter);
    dir.is_dir() && graph_is_empty_with(dir, &|p| handler.skip_dir(p)).unwrap_or(false)
}

/// True when `dir` is missing, or empty for an adapter other than a build graph. Saving an empty
/// graph is valid: it records when the build starts.
pub fn nothing_to_save(adapter: &str, dir: &Path) -> Result<bool> {
    Ok(!dir.try_exists()? || (adapter_evidence(adapter) != Evidence::History && dir_is_empty(adapter, dir)))
}

/// Exact oldest comparison time across outputs in `dir`: every file, symlink (own + target), and
/// `.ninja_log` entry, excluding the root sidecar and adapter-defined root sentinels (`skip`).
/// `Ok(None)` means the graph has no comparison outputs.
pub(crate) fn comparison_floor_stamp(dir: &Path, skip: &[&str]) -> Result<Option<Stamp>> {
    let mut floor = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in read_dir(&d).with_context(|| format!("read {}", d.display()))? {
            let path = e?.path();
            if d == dir
                && let Some(n) = path.file_name().and_then(|n| n.to_str())
                && (n == CACHE_META_FILE || skip.contains(&n))
            {
                continue;
            }
            let own = path.symlink_metadata()?;
            if own.is_dir() {
                stack.push(path);
                continue;
            }
            let is_link = own.is_symlink();
            let is_file = own.is_file();
            if let Ok(t) = own.modified() {
                lower_to(&mut floor, stamp_of(t));
            }
            if is_link && let Ok(t) = path.metadata().and_then(|m| m.modified()) {
                lower_to(&mut floor, stamp_of(t));
            }
            if path.file_name().is_some_and(|n| n == ".ninja_log") {
                if !is_file {
                    bail!("unsafe build metadata {}", path.display());
                }
                crate::adapters::ninja::bound_by_ninja_log(&path, &mut floor, false, false, &mut HashMap::new())?;
            }
        }
    }
    Ok(floor)
}

/// What a save did. A skip publishes nothing; a row the revision already has stays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Published(CacheEntryRecord),
    Skipped(SkippedSave),
}

/// The one save gate. For `Evidence::History`, computes obligations directly from the saved
/// outputs' comparison floor (`mtime >= floor`, `ctime >= max(floor, settled_at)`), plus any
/// tracked input modified/reverted during `layr run`.
impl CacheManager {
    #[allow(clippy::too_many_arguments)]
    fn admit(
        adapter: &str,
        name: &str,
        dir: &Path,
        root: Option<&Path>,
        rel: &Path,
        platform: &PlatformKey,
        origin: Option<&CacheOriginMeta>,
        history: History<'_>,
        head: &str,
        run_start: Option<Stamp>,
        checks: &mut InstallChecks,
    ) -> Result<Admission> {
        let evidence = adapter_evidence(adapter);
        let skip = |reason, detail: &str| {
            Ok(Skip(SkippedSave {
                cache_name: name.to_owned(),
                requested_commit: head.to_owned(),
                reason,
                origin_commit: origin.and_then(CacheOriginMeta::commit).map(str::to_owned),
                detail: Some(truncate_diagnostic(detail, 256)),
            }))
        };
        if evidence != Evidence::History {
            match graph_is_empty(dir) {
                Ok(true) => return skip(Unverified, "cache directory is empty"),
                Ok(false) => {}
                Err(e) => return skip(Unknown, &format!("cannot read cache directory '{}': {e:#}", rel.display())),
            }
            if evidence == Evidence::None {
                return Ok(Publish(None, BTreeMap::new()));
            }
            if let Some(o) = origin {
                if o.check_path(rel).is_err() {
                    return skip(Changed, "saved install path differs from current declaration");
                }
                if o.platform.as_ref().is_some_and(|saved| !platform.known() || saved.raw() != platform.raw()) {
                    return skip(Changed, "saved install platform differs from current toolchain");
                }
            }
            return match root
                .filter(|root| {
                    !rel.as_os_str().is_empty()
                        && canonicalize(root.join(rel)).is_ok_and(|at| canonicalize(dir).is_ok_and(|dir| dir == at))
                })
                .and_then(|root| installed(&adapter.to_ascii_lowercase(), root, rel, checks))
            {
                Some(identity) => Ok(Publish(Some(identity), BTreeMap::new())),
                None => skip(Unverified, "install metadata does not match workspace lockfile"),
            };
        }
        if !platform.known() {
            return skip(Changed, &format!("toolchain '{}' is unavailable", platform.toolchain));
        }
        if let Some(o) = origin
            && (o.platform.is_some() || o.graph_path.is_some() || !o.adapter.is_empty())
            && !o.selected_for(adapter, platform, rel)
        {
            return skip(Changed, "cache toolchain, adapter, or path changed after restore");
        }
        let floor = match adapter_for_name(adapter).input_floor(dir, root, rel.to_str().unwrap_or("")) {
            Ok(floor) => floor,
            Err(e) => {
                let mut why = format!("{e:#}");
                for prefix in [root, Some(dir)].into_iter().flatten() {
                    let s = prefix.display().to_string();
                    if !s.is_empty() {
                        why = why.replace(&format!("{s}/"), "").replace(&s, &rel.display().to_string());
                    }
                }
                return skip(Unknown, &format!("cannot read build metadata under '{}': {why}", rel.display()));
            }
        };
        let Some(floor) = floor else {
            // A restore that degraded to an empty graph (`obligations: None`) must not publish empty
            // outputs over a warm ancestor.
            if origin.is_some_and(|o| o.obligations.is_none()) {
                return skip(
                    Unknown,
                    &format!("cache '{}' is empty after a degraded restore without build history", rel.display()),
                );
            }
            return Ok(Publish(None, BTreeMap::new()));
        };
        let owed = if let Some(root) = root {
            // `Evidence::History` relies on `ctime`/`mtime` bounds to detect source edits since
            // outputs were built. On filesystems where read-then-write `MAP_SHARED` stores stay
            // invisible to `ctime` (e.g. Linux `tmpfs`), a build can look clean after a mapped
            // source edit, so fail closed and skip publishing.
            if !layr_objects::fsutil::dir_tracks_mapped_writes(root) {
                return skip(Unknown, "workspace filesystem does not advance ctime on mapped writes");
            }
            let Ok(listing) = history.listing(head) else {
                return skip(Unknown, "cannot read tracked inputs for HEAD commit");
            };
            let verify_blobs = matches!(history, Git(_));
            match capture_obligations(
                root,
                &listing,
                &floor,
                origin.and_then(|o| o.settled_at),
                run_start,
                verify_blobs,
                MAX_OBLIGATIONS,
            ) {
                Ok(owed) => owed,
                Err((reason, msg)) => return skip(reason, &msg),
            }
        } else if let Some((commit, prev)) = origin.and_then(CacheOriginMeta::origin)
            && commit == head
        {
            let mut owed = prev.clone();
            if owed.len() > MAX_OBLIGATIONS {
                owed.retain(|_, s| *s == (0, 0) || *s >= floor.min_output);
            }
            if owed.len() > MAX_OBLIGATIONS {
                return skip(PendingInputs, &format!("more than {MAX_OBLIGATIONS} pending inputs carried by cache"));
            }
            owed
        } else {
            return skip(Unknown, "missing workspace root and cache origin does not match HEAD");
        };
        Ok(Publish(None, owed))
    }
}

/// Whether `dir` takes new entries: `Ok(false)` on a read-only mount, which refuses them even in
/// a directory that already exists. The probe is a new file with a unique name, removed only
/// because this call created it. A missing directory and other failures are errors.
fn writable(dir: &Path) -> IoResult<bool> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let probe = dir.join(format!(".layr-write-probe.{}.{nanos}", process::id()));
    match File::options().write(true).create_new(true).open(&probe) {
        Ok(_) => remove_file(probe).map(|()| true),
        Err(e) if e.kind() == ReadOnlyFilesystem => Ok(false),
        Err(e) => Err(e),
    }
}

/// High-level manager for Layr v2 build caches (ADR-0006).
pub struct CacheManager;

pub(crate) fn validate_cache_dir(repo: &Repo, dir: &Path) -> Result<()> {
    let rel = dir.strip_prefix(&repo.project_dir)?;
    validate_rel(&repo.project_dir, &rel.to_string_lossy())?;
    if dir.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        bail!("unsafe cache dir {}", dir.display());
    }
    Ok(())
}

pub(crate) fn validated_backing_dir(repo: &Repo, scope: &str, name: &str, decl_path: &str) -> Result<PathBuf> {
    let dir = cache_native_dir(&repo.project_dir, scope, name, decl_path);
    validate_cache_dir(repo, &dir)?;
    Ok(dir)
}

fn clone_parent_cache(repo: &Repo, parent: &Path, dst: &Path, src_root: &Path, dst_root: &Path) -> Result<()> {
    create_dir_all(dst.parent().unwrap())?;
    reflink_workspace(parent, dst, &repo.project_dir.join("caches"), Some((src_root, dst_root)))
}

impl MaterializeReport {
    pub(crate) fn empty(scope: &str, name: &str, native_dir: PathBuf, symlink_path: PathBuf) -> Self {
        Self { line_name: scope.to_owned(), cache_name: name.to_owned(), native_dir, symlink_path, ..Self::default() }
    }
}

/// Preserve the declared basename for tools resolving paths through managed links.
pub fn cache_native_dir(project_dir: &Path, scope: &str, cache_name: &str, decl_path: &str) -> PathBuf {
    let t = cache_name.trim_matches('/');
    let safe_name = if t.is_empty() {
        "cache".into()
    } else if matches!(t, "." | "..") {
        format!("_{t}")
    } else {
        t.replace(['/', '\\'], "__")
    };
    let leaf = Path::new(decl_path).file_name().and_then(|s| s.to_str());
    let base = project_dir.join("caches").join(scope).join(&safe_name);
    match leaf {
        Some(l) if l != safe_name => base.join(l),
        _ => base,
    }
}

impl CacheManager {
    /// True when `target` is a real `layr-node-daemon` overlay mount directory — either
    /// `<mount_root>/pods/<pod_id>` (the daemon's runtime layout, e.g. `/mnt/layr-run/mounts/pods/<id>`)
    /// or `<pod_dir>/merged` with sibling `upper/` and `work/` directories.
    pub fn is_node_overlay_mount(target: &Path) -> bool {
        if !target.is_absolute() || !is_real_dir(target) {
            return false;
        }
        let is_pods_mount = target.parent().is_some_and(|p| p.file_name().is_some_and(|n| n == "pods"))
            && target.parent().and_then(Path::parent).is_some_and(|gp| gp.file_name().is_some_and(|n| n == "mounts"));
        let is_merged_dir = target.file_name().is_some_and(|n| n == "merged")
            && target.parent().is_some_and(|p| p.join("upper").is_dir() && p.join("work").is_dir());
        is_pods_mount || is_merged_dir
    }

    /// Resolve a declared cache dir safely, permitting only the managed symlink to `caches/<scope>/...`
    /// (or, for external Git workspaces, an active `layr-node-daemon` overlay mount `<pod_dir>/merged`).
    pub fn declared_dir(repo: &Repo, root: &Path, scope: Option<&str>, name: &str, decl: &CacheDecl) -> Result<PathBuf> {
        validate_rel(root, &decl.path)?;
        let dir = root.join(&decl.path);
        if !dir.is_symlink() {
            return Ok(dir);
        }
        let target = read_link(&dir)?;
        if let Some(scope) = scope {
            let backing = cache_native_dir(&repo.project_dir, scope, name, &decl.path);
            if target == backing {
                validate_cache_dir(repo, &backing)?;
                return Ok(backing);
            }
        } else if Self::is_node_overlay_mount(&target) {
            return Ok(target);
        }
        bail!("unsafe cache dir {}", dir.display())
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_declared(
        repo: &Repo,
        root: &Path,
        dir: &Path,
        in_line: bool,
        head: &str,
        name: &str,
        decl: &CacheDecl,
        platform: &PlatformKey,
        checks: &mut InstallChecks,
    ) -> Result<(Admission, Option<CacheOriginMeta>)> {
        let origin = if adapter_evidence(&decl.adapter) == Evidence::None { None } else { load_origin(dir)? };
        let history = if in_line { Layr(repo) } else { Git(root) };
        let adm = Self::admit(
            &decl.adapter,
            name,
            dir,
            Some(root),
            Path::new(&decl.path),
            platform,
            origin.as_ref(),
            history,
            head,
            None,
            checks,
        )?;
        Ok((adm, origin))
    }

    /// Check whether `dir` is eligible to publish as a clean, zero-obligation EROFS image.
    #[allow(clippy::too_many_arguments)]
    pub fn can_publish_clean_image(
        repo: &Repo,
        root: &Path,
        dir: &Path,
        in_line: bool,
        head: &str,
        name: &str,
        decl: &CacheDecl,
        platform: &PlatformKey,
        checks: &mut InstallChecks,
    ) -> Result<bool> {
        Ok(
            matches!(Self::admit_declared(repo, root, dir, in_line, head, name, decl, platform, checks)?.0, Publish(_, owed) if owed.is_empty()),
        )
    }

    /// Save the declared cache at `dir` (from `declared_dir`) under the shared snapshot barrier.
    /// `in_line` says `root` is a Layr line. `checks` holds the install record checks of this batch.
    #[allow(clippy::too_many_arguments)]
    pub fn save_declared(
        repo: &Repo,
        root: &Path,
        dir: &Path,
        in_line: bool,
        head: &str,
        name: &str,
        decl: &CacheDecl,
        platform: &PlatformKey,
        checks: &mut InstallChecks,
    ) -> Result<SaveOutcome> {
        let (adm, origin) = Self::admit_declared(repo, root, dir, in_line, head, name, decl, platform, checks)?;
        let (install_ids, owed) = match adm {
            Publish(identity, owed) => (identity, owed),
            Skip(skip) => return Ok(SaveOutcome::Skipped(skip)),
        };
        let _barrier = repo.pool.lock_gc_shared()?;
        let (entry, mut meta) = Self::ingest(
            repo,
            head,
            name,
            dir,
            &decl.adapter,
            platform,
            Some(root),
            Some(Path::new(&decl.path)),
            install_ids,
            owed,
        )?;
        if adapter_for_name(&decl.adapter).executable(&decl.adapter).is_some() {
            // Preserve the workspace's post-lowering marker across saves so unchanged lowered
            // sources are not misclassified as modified on subsequent saves.
            meta.settled_at = origin.as_ref().and_then(|o| o.settled_at);
            meta.save(dir)?;
        }
        Self::record_entry(repo, &entry)?;
        Ok(SaveOutcome::Published(entry))
    }

    /// Admit and ingest `src_dir` into the object pool without writing `cache_entries`; caller MUST
    /// hold `snapshot_barrier`. `checks` holds the install record checks of this save batch.
    #[allow(clippy::too_many_arguments)]
    pub fn stage_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
        explicit_origin_root: Option<&Path>,
        cache_rel_path: Option<&Path>,
        origin: Option<&CacheOriginMeta>,
        run_start: Option<Stamp>,
        checks: &mut InstallChecks,
    ) -> Result<SaveOutcome> {
        let rel = cache_rel_path.or_else(|| explicit_origin_root.and_then(|root| src_dir.strip_prefix(root).ok()));
        match Self::admit(
            adapter,
            cache_name,
            src_dir,
            explicit_origin_root,
            rel.unwrap_or(Path::new("")),
            platform,
            origin,
            Layr(repo),
            commit_oid,
            run_start,
            checks,
        )? {
            Publish(identity, owed) => Ok(SaveOutcome::Published(
                Self::ingest(
                    repo,
                    commit_oid,
                    cache_name,
                    src_dir,
                    adapter,
                    platform,
                    explicit_origin_root,
                    rel,
                    identity,
                    owed,
                )?
                .0,
            )),
            Skip(skip) => Ok(SaveOutcome::Skipped(skip)),
        }
    }

    /// Every save path publishes through here, after the one gate (`admit`), with the install
    /// identity it checked. Clean graphs (`owed.is_empty()`) publish under the unprefixed
    /// toolchain so 2.15.x peers share them directly; partial graphs carrying obligations publish
    /// under `v<ORIGIN_VERSION>/<toolchain>` so older peers never read them.
    #[allow(clippy::too_many_arguments)]
    fn ingest(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
        explicit_origin_root: Option<&Path>,
        rel: Option<&Path>,
        install_ids: Option<(String, String)>,
        owed: BTreeMap<String, Stamp>,
    ) -> Result<(CacheEntryRecord, CacheOriginMeta)> {
        let handler = adapter_for_name(adapter);
        if src_dir.is_symlink() {
            bail!("unsafe cache dir {}", src_dir.display());
        }
        let real_src =
            canonicalize(src_dir).with_context(|| format!("cache source directory not found: {}", src_dir.display()))?;
        if !real_src.is_dir() {
            bail!("cache source path is not a directory: {}", src_dir.display());
        }
        let origin_root = match explicit_origin_root {
            Some(root) => Some(canonicalize(root).unwrap_or_else(|_| root.to_path_buf()).to_string_lossy().to_string()),
            None => infer_origin_root(repo, src_dir, &real_src)?,
        };
        let effective_rel = rel.map(Path::to_path_buf).or_else(|| {
            origin_root.as_deref().and_then(|root| {
                let canon_root = canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
                real_src.strip_prefix(&canon_root).ok().map(Path::to_path_buf)
            })
        });
        if handler.in_workspace() {
            let root = explicit_origin_root.context("missing workspace for build graph")?;
            let path = effective_rel.as_deref().context("cache outside workspace")?;
            validate_rel(root, path.to_str().context("invalid cache path")?)?;
        }
        let evidence = handler.evidence() != Evidence::None;
        let row_toolchain = if handler.evidence() == Evidence::History && !owed.is_empty() {
            platform.versioned_toolchain()
        } else {
            platform.raw().toolchain
        };
        let (install_identity, lockfile_hash) = match install_ids {
            Some((v3_id, legacy_id)) => (Some(v3_id), Some(legacy_id)),
            None => (None, None),
        };
        let mut meta = CacheOriginMeta {
            source_commit: evidence.then(|| commit_oid.to_owned()),
            version: if evidence { ORIGIN_VERSION } else { 0 },
            obligations: evidence.then_some(owed),
            lockfile_hash,
            install_identity,
            origin_root,
            ..CacheOriginMeta::selected(adapter, Some(platform), effective_rel.as_deref().unwrap_or(Path::new("")))
        };
        let (raw_tree_id, total_bytes, baseline) = repo
            .pool
            .ingest_cache(&real_src, handler.in_workspace(), &|path, is_dir| {
                if is_dir {
                    handler.skip_dir(path)
                } else {
                    path.parent() == Some(real_src.as_path()) && path.file_name().is_some_and(|n| n == CACHE_META_FILE)
                }
            })
            .with_context(|| format!("ingest cache dir {}", real_src.display()))?;
        let baseline_mtime = baseline.unwrap_or_else(now_unix);
        meta.baseline_mtime = baseline_mtime;
        let tree_id = attach_origin_meta_to_tree(repo, &raw_tree_id, &meta)?;
        let now = now_unix();
        Ok((
            CacheEntryRecord {
                commit_oid: commit_oid.to_string(),
                cache_name: cache_name.to_string(),
                os: platform.os.clone(),
                arch: platform.arch.clone(),
                toolchain: row_toolchain,
                format: CACHE_FORMAT_TREE.to_string(),
                tree_id,
                baseline_mtime,
                bytes: total_bytes,
                created_at: now,
                last_used_at: now,
            },
            meta,
        ))
    }

    pub fn record_entry(repo: &Repo, rec: &CacheEntryRecord) -> Result<()> {
        Self::record_entries(repo, slice::from_ref(rec))
    }

    pub fn record_entries(repo: &Repo, entries: &[CacheEntryRecord]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        repo.db.write(|tx| {
            for rec in entries {
                let raw = raw_toolchain(&rec.toolchain);
                let sibling = if raw.len() == rec.toolchain.len() { format!("v{ORIGIN_VERSION}/{raw}") } else { raw.to_owned() };
                delete_cache_key_tx(tx, rec, &sibling)?;
                rec.warm_root().record_tx(tx, &rec.commit_oid, rec.created_at, rec.last_used_at)?;
            }
            Ok(())
        })
    }

    /// Fast existence check for any stored cache rows under `cache_name` or `decl_path`,
    /// avoiding toolchain version subprocess probes when no central caches exist yet.
    pub fn has_any_cache_rows(repo: &Repo, cache_name: &str, decl_path: &str) -> Result<bool> {
        repo.db.read(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM cache_entries WHERE cache_name IN (?1, ?2))",
                params![cache_name, decl_path],
                |r| r.get(0),
            )?)
        })
    }

    /// Return true if `cache_entries` has an exact entry for `commit_oid` (matching `cache_name` or `decl_path`).
    pub fn has_exact_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        decl_path: &str,
        platform: &PlatformKey,
    ) -> Result<bool> {
        if !platform.known() {
            return Ok(false);
        }
        let (raw_tc, ver_tc) = (platform.raw().toolchain, platform.versioned_toolchain());
        repo.db.read(|conn| Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cache_entries WHERE commit_oid=?1 AND cache_name IN (?2,?3) AND os=?4 AND arch=?5 AND toolchain IN (?6,?7))",
            params![commit_oid, cache_name, decl_path, platform.os, platform.arch, ver_tc, raw_tc], |r| r.get(0),
        )?))
    }

    /// Find a warm cache for `(commit_oid, cache_name, platform)`.
    ///
    /// Checks exact `commit_oid` first; if absent, walks commit ancestors via BFS
    /// (`inherit-warm`, ADR-0006) to locate the nearest warm ancestor. Matches both `v<N>/<tc>`
    /// (partial builds with obligations) and unprefixed `<tc>` (clean builds and 2.15.x rows).
    pub fn find_warm_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        platform: &PlatformKey,
    ) -> Result<Option<CacheEntryRecord>> {
        if !platform.known() {
            return Ok(None);
        }
        let raw_tc = platform.raw().toolchain;
        let found: Option<CacheEntryRecord> =
            repo.db.read(|conn| find_warm_ancestor_conn(conn, commit_oid, cache_name, &platform.os, &platform.arch, &raw_tc))?;

        if let Some(mut rec) = found {
            let now = now_unix();
            if rec.last_used_at != now {
                update_last_used(repo, &rec, now, false)?;
                rec.last_used_at = now;
            }
            return Ok(Some(rec));
        }

        Ok(None)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn materialize_into_line(
        repo: &Repo,
        line_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
    ) -> Result<MaterializeReport> {
        let line = repo.require_line(line_name)?;
        let platform = PlatformKey::for_workspace(&cache_decl.adapter, line.root());
        let cache_name = resolve_cache_name(repo, line_name, cache_decl)?;
        Self::restore_line(repo, &line, &cache_name, cache_decl, commit_oid, &platform, direct_unpack_enabled())
    }

    #[cfg(all(test, unix))]
    pub(crate) fn materialize_into_line_with_platform(
        repo: &Repo,
        line_name: &str,
        cache_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
        platform: &PlatformKey,
    ) -> Result<MaterializeReport> {
        Self::materialize_into_line_with_options(
            repo,
            line_name,
            cache_name,
            cache_decl,
            commit_oid,
            platform,
            direct_unpack_enabled(),
        )
    }

    #[cfg(all(test, unix))]
    pub(crate) fn materialize_into_line_with_options(
        repo: &Repo,
        line_name: &str,
        cache_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
        platform: &PlatformKey,
        direct_unpack: bool,
    ) -> Result<MaterializeReport> {
        let line = repo.require_line(line_name)?;
        Self::restore_line(repo, &line, cache_name, cache_decl, commit_oid, platform, direct_unpack)
    }

    /// Prepare an empty cold cache directory (and managed symlink when out-of-workspace) for a
    /// fresh checkout when the store has zero rows for a non-history adapter, avoiding a toolchain
    /// probe. Returns `Ok(false)` if either destination or native cache dir already exists so the
    /// caller falls through to normal preservation and toolchain checks.
    pub fn prepare_cold_managed_dir(repo: &Repo, scope: &str, root: &Path, name: &str, decl: &CacheDecl) -> Result<bool> {
        let physical = adapter_for_name(&decl.adapter).in_workspace();
        validate_rel(root, &decl.path)?;
        let work_path = root.join(&decl.path);
        let native_dir = if physical {
            Self::declared_dir(repo, root, Some(scope), name, decl)?
        } else {
            validated_backing_dir(repo, scope, name, &decl.path)?
        };
        if !matches!(work_path.symlink_metadata(), Err(e) if e.kind() == NotFound)
            || !matches!(native_dir.symlink_metadata(), Err(e) if e.kind() == NotFound)
        {
            return Ok(false);
        }
        create_dir_all(&native_dir)?;
        if !physical {
            install_managed_symlink(&native_dir, &work_path)?;
        }
        Ok(true)
    }

    pub fn restore_for_batch_with_platform(
        repo: &Repo,
        line: &LineRecord,
        name: &str,
        decl: &CacheDecl,
        platform: Option<&PlatformKey>,
        staged: &[CacheEntryRecord],
        batch: &mut RestoreBatch,
    ) -> Result<MaterializeReport> {
        let head = line.layer_heads.get("main").ok_or_else(|| anyhow!("line '{}' has no main commit", line.name))?;
        let root = line.root();
        create_dir_all(root)?;
        let owned;
        let platform = match platform {
            Some(p) => p,
            None => {
                owned = PlatformKey::for_workspace(&decl.adapter, root);
                &owned
            }
        };
        Self::restore_into_workspace(
            repo,
            &line.name,
            root,
            name,
            decl,
            head,
            platform,
            direct_unpack_enabled(),
            true,
            staged,
            batch,
        )
    }

    /// Attach the live copy a fork made at `live.0` from the line at `live.1` if the adapter
    /// accepts it for `to`; otherwise run `restore`, if any. `None` when neither applies.
    pub fn adopt_or_restore(
        repo: &Repo,
        scope: &str,
        name: &str,
        decl: &CacheDecl,
        live: Option<(&Path, &Path)>,
        to: &Path,
        batch: &mut RestoreBatch,
        restore: Option<impl FnOnce(&mut RestoreBatch) -> Result<MaterializeReport>>,
    ) -> Result<Option<MaterializeReport>> {
        let mut note = None;
        if let Some((dir, from)) = live
            && is_nonempty_real_dir(dir)?
        {
            let rep = Self::adopt_live(repo, scope, name, decl, dir, from, to, batch)?;
            if rep.preserved || restore.is_none() {
                return Ok(Some(rep));
            }
            note = rep.diagnostic;
        }
        let Some(restore) = restore else { return Ok(None) };
        let mut rep = restore(batch)?;
        rep.diagnostic = join_diagnostics(note, rep.diagnostic).map(|s| truncate_diagnostic(&s, MAX_WARNING_SUMMARY_BYTES));
        Ok(Some(rep))
    }

    /// Restore the `run --work` slot that `slots` holds for this input, else run `restore`. The
    /// diagnostic says why a slot that exists could not be used.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_slot_or(
        repo: &Repo,
        slots: Option<&WorkSlots>,
        owner: &str,
        name: &str,
        decl: &CacheDecl,
        commit_oid: &str,
        run_root: &Path,
        batch: &mut RestoreBatch,
        restore: impl FnOnce(&mut RestoreBatch) -> Result<MaterializeReport>,
    ) -> Result<MaterializeReport> {
        let slot = slots
            .map(|slots| Self::restore_work_slot(repo, slots, owner, name, decl, commit_oid, run_root, batch))
            .transpose()?;
        let failed = match slot {
            Some(Ok(Some(rep))) => return Ok(rep),
            Some(Err(diag)) => Some(diag),
            _ => None,
        };
        let mut rep = restore(batch)?;
        rep.diagnostic = join_diagnostics(failed, rep.diagnostic);
        Ok(rep)
    }

    /// Restore an isolated per-line `run --work` build cache slot into `owner`'s managed
    /// backing directory (linked at `run_root/<decl.path>`), preserving full source
    /// line isolation and marking the slot's accumulated dirty paths fresh in `batch`.
    #[allow(clippy::too_many_arguments)]
    fn restore_work_slot(
        repo: &Repo,
        slots: &WorkSlots,
        owner: &str,
        name: &str,
        decl: &CacheDecl,
        commit_oid: &str,
        run_root: &Path,
        batch: &mut RestoreBatch,
    ) -> Result<std::result::Result<Option<MaterializeReport>, String>> {
        if !work_slot_eligible(&decl.adapter) || !layr_objects::fsutil::dir_tracks_mapped_writes(run_root) {
            return Ok(Ok(None));
        }
        validate_rel(run_root, &decl.path)?;
        let (slot_dir, lock_path) = slots.slot(repo, name);
        let Ok(lock) = File::options().read(true).write(true).open(&lock_path) else { return Ok(Ok(None)) };
        lock.lock_shared()?;
        // GC removes a deleted line's slot with its lock file.
        if !same_file(&lock, &lock_path) || !is_real_dir(&slot_dir) {
            return Ok(Ok(None));
        }
        // The slot's record names the commit and identity its outputs were selected for, and its dirt.
        let platform = PlatformKey::for_workspace(&decl.adapter, run_root);
        let Some(meta) = load_origin(&slot_dir).ok().flatten() else { return Ok(Ok(None)) };
        if !meta.origin().is_some_and(|(commit, _)| {
            commit == commit_oid && platform.known() && meta.selected_for(&decl.adapter, &platform, Path::new(&decl.path))
        }) {
            return Ok(Ok(None));
        }
        let backing = validated_backing_dir(repo, owner, name, &decl.path)?;
        let tmp = tmp_sibling(&backing, "wslot")?;
        let res = (|| -> Result<MaterializeReport> {
            copy_slot_dir_contained(&slot_dir, &tmp, &[])?;
            let times = dir_times(&tmp)?;
            // The slot's dirt is among its obligations, of unknown time; the caller absorbs the batch's
            // fresh inputs into `slots`.
            let (reloc, eff) = relocate_and_verify(
                &tmp,
                Some(meta.clone()),
                run_root,
                &decl.path,
                &decl.adapter,
                meta.baseline_mtime,
                |eff, owed| batch.prepare(Layr(repo), run_root, Some(commit_oid), Some(eff), owed, None),
            )?;
            let newest = batch.settle_outputs(&tmp, times, run_root)?;
            let replayed = batch.restored_graph(eff, newest);
            remove_path_any(&backing)?;
            rename(&tmp, &backing)?;
            let link = run_root.join(&decl.path);
            // A FUSE mount already serves this managed link.
            if read_link(&link).ok().as_ref() != Some(&backing) {
                if let Some(p) = link.parent() {
                    create_dir_all(p)?;
                }
                create_symlink(&backing, &link)?;
            }
            Ok(MaterializeReport {
                exact_hit: true,
                warm_hit: true,
                inherited_from: Some(commit_oid.to_string()),
                baseline_mtime: Some(eff),
                relocate_report: Some(reloc),
                platform: Some(platform),
                replayed_obligations: replayed,
                ..MaterializeReport::empty(owner, name, backing, link)
            })
        })();
        match res {
            Ok(rep) => Ok(Ok(Some(rep))),
            Err(err) => {
                let _ = remove_path_any(&tmp);
                Ok(Err(truncate_diagnostic(&format!("work_slot_fallback: {err:#}"), MAX_WARNING_SUMMARY_BYTES)))
            }
        }
    }

    /// Best-effort publish of a warmed ephemeral `run --work` build cache into the line instance's
    /// slot, swapped under the slot's exclusive lock. Captures obligations directly from `run_cache`
    /// and `run_root`, merged with `slots.dirty`.
    #[allow(clippy::too_many_arguments)]
    pub fn save_work_slot(
        repo: &Repo,
        slots: &WorkSlots,
        commit_oid: &str,
        name: &str,
        decl: &CacheDecl,
        run_cache: &Path,
        run_root: &Path,
        exit_code: i32,
        origin: Option<&CacheOriginMeta>,
        modified_since: Option<Stamp>,
    ) -> Result<bool> {
        let handler = adapter_for_name(&decl.adapter);
        if !work_slot_eligible(&decl.adapter)
            || !layr_objects::fsutil::dir_tracks_mapped_writes(run_root)
            || (exit_code != 0 && !(exit_code > 0 && exit_code < 128 && handler.allows_partial_work_cache()))
        {
            return Ok(false);
        }
        if !is_real_dir(run_cache) {
            return Ok(false);
        }
        let Ok(Some(floor)) = handler.input_floor(run_cache, Some(run_root), &decl.path) else { return Ok(false) };
        let platform = PlatformKey::for_workspace(&decl.adapter, run_root);
        let rel = Path::new(&decl.path);
        if !platform.known() || origin.is_some_and(|o| !o.selected_for(&decl.adapter, &platform, rel)) {
            return Ok(false);
        }
        let (slot_dir, lock_path) = slots.slot(repo, name);
        create_dir_all(lock_path.parent().context("slot lock has no parent")?)?;
        let lock = open_lock_rw(&lock_path)?;
        if lock.try_lock().is_err() || !same_file(&lock, &lock_path) {
            return Ok(false);
        }
        let Ok(listing) = repo.committed_tree(commit_oid) else { return Ok(false) };
        let Ok(mut owed) = capture_obligations(
            run_root,
            &listing,
            &floor,
            origin.and_then(|o| o.settled_at),
            modified_since,
            false,
            MAX_OBLIGATIONS,
        ) else {
            return Ok(false);
        };
        for p in &slots.dirty {
            owed.insert(p.clone(), (0, 0));
        }
        if owed.len() > MAX_OBLIGATIONS {
            return Ok(false);
        }
        let tmp = tmp_sibling(&slot_dir, "save")?;
        let res = (|| -> Result<bool> {
            let baseline_mtime = copy_slot_dir_contained(run_cache, &tmp, &[CACHE_META_FILE])?.unwrap_or_else(now_unix);
            CacheOriginMeta {
                origin_root: Some(run_root.to_string_lossy().into_owned()),
                baseline_mtime,
                obligations: Some(owed),
                ..CacheOriginMeta::verified(commit_oid, &decl.adapter, &platform, rel)
            }
            .save(&tmp)?;
            // Only the line instance the input came from, still at the input's commit, owns the slot.
            let source = repo.get_line(&slots.line)?;
            if source.as_ref().is_none_or(|l| {
                l.storage_key() != slots.storage_key || l.layer_heads.get("main").map(String::as_str) != Some(commit_oid)
            }) {
                remove_path_any(&tmp)?;
                return Ok(false);
            }
            replace_dir(&tmp, &slot_dir, |_| Ok(true))
        })();
        if res.is_err() {
            let _ = remove_path_any(&tmp);
        }
        res
    }

    /// Check a live copy at `dir` with the declared adapter as if it had been saved in `from`,
    /// relocating it in place for `to`. Captures donor obligations directly from `from` against
    /// `dir`'s comparison floor so live forks work uniformly on every filesystem.
    fn adopt_live(
        repo: &Repo,
        scope: &str,
        name: &str,
        decl: &CacheDecl,
        dir: &Path,
        from: &Path,
        to: &Path,
        batch: &mut RestoreBatch,
    ) -> Result<MaterializeReport> {
        let handler = adapter_for_name(&decl.adapter);
        let uses_mtime = handler.uses_mtime();
        if uses_mtime {
            batch.read_workspace(repo)?;
        }
        let backing = validated_backing_dir(repo, scope, name, &decl.path)?;
        let mut rep = MaterializeReport::empty(scope, name, dir.into(), to.join(&decl.path));
        let res = (|| {
            let loaded = load_origin(dir)?;
            let unmarked = loaded.is_none();
            let mut meta = loaded.unwrap_or_default();
            if handler.evidence() == Install {
                let (alias, rel) = (decl.adapter.to_ascii_lowercase(), Path::new(&decl.path));
                // Check the donor's own directory: a copied managed tree already had workspace
                // symlinks rewritten from `from` to `to`.
                verify_live_install_origin(&mut meta, unmarked, rel, || {
                    installed_at(&alias, from, rel, &from.join(rel))
                        .context("unverified: the install does not match its lockfile")
                })?;
            }
            if let Some(saved) = &meta.platform {
                let current = PlatformKey::for_workspace(&decl.adapter, to);
                if !current.known() || saved.raw() != current.raw() {
                    bail!("toolchain_changed: incompatible live build");
                }
            } else if handler.executable(&decl.adapter).is_some() {
                rep.diagnostic = Some(UNVERIFIED_TOOLCHAIN.into());
            }
            let floor = if uses_mtime { handler.input_floor(dir, Some(from), &decl.path)? } else { None };
            if let Some(ref floor) = floor {
                let donor_commit = meta.commit().map(str::to_owned).or_else(|| batch.head.clone());
                let Some(commit) = donor_commit else {
                    bail!("unverified: donor build history is unknown");
                };
                let listing = Layr(repo).listing(&commit)?;
                let captured = capture_obligations(from, &listing, floor, meta.settled_at, None, false, MAX_OBLIGATIONS)
                    .map_err(obligation_err)?;
                meta.version = ORIGIN_VERSION;
                meta.source_commit.get_or_insert(commit);
                meta.obligations.get_or_insert_default().extend(captured);
            }
            meta.origin_root = Some(from.to_string_lossy().into_owned());
            meta.baseline_mtime = floor.as_ref().map(|f| f.min_output.0.min(clamp_baseline_mtime(0))).unwrap_or_else(now_unix);
            let (commit, baseline) = (meta.source_commit.clone(), meta.baseline_mtime);
            if uses_mtime {
                verify_donor_copy_mtimes(dir, &from.join(&decl.path))?;
            }
            let times = if uses_mtime { dir_times(dir)? } else { vec![] };
            let (reloc, eff) = relocate_and_verify(dir, Some(meta), to, &decl.path, &decl.adapter, baseline, |_, owed| {
                if !uses_mtime {
                    return Ok((vec![], vec![]));
                }
                batch
                    .prepare(Layr(repo), to, commit.as_deref(), None, owed, floor.as_ref())
                    .context("mtime_unavailable: cannot verify changed inputs. Rebuild required")
            })
            .map_err(|err| if err.is::<MtimeUnavailable>() { err.context("mtime_unavailable: rebuild required") } else { err })?;
            if uses_mtime {
                batch.settle_outputs(dir, times, to)?;
            }
            Ok((reloc, eff))
        })();
        match res {
            Ok((reloc, eff)) => {
                rep.preserved = true;
                rep.baseline_mtime = Some(eff);
                rep.relocate_report = Some(reloc);
            }
            Err(err) => {
                let kept = tmp_sibling(&backing, "rejected")?;
                if let Err(e) = rename(dir, &kept) {
                    if e.kind() != CrossesDevices {
                        return Err(e.into());
                    }
                    layr_objects::reflink_dir_no_replace(dir, &kept)?;
                    remove_path_any(dir)?;
                }
                if !handler.in_workspace() {
                    rep.native_dir = backing;
                }
                create_dir_all(&rep.native_dir)?;
                rep.diagnostic = Some(truncate_diagnostic(
                    &format!("live copy unsafe to attach ({err:#}); kept at {}", kept.display()),
                    MAX_WARNING_SUMMARY_BYTES,
                ));
            }
        }
        Ok(rep)
    }

    #[cfg(all(test, unix))]
    fn restore_line(
        repo: &Repo,
        line: &LineRecord,
        cache_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
        platform: &PlatformKey,
        direct_unpack: bool,
    ) -> Result<MaterializeReport> {
        let line_name = &line.name;
        let line_root = line.root();
        create_dir_all(line_root)?;
        let mut batch = RestoreBatch::for_workspace(line);
        let mut rep = Self::restore_into_workspace(
            repo,
            line_name,
            line_root,
            cache_name,
            cache_decl,
            commit_oid,
            platform,
            direct_unpack,
            true,
            &[],
            &mut batch,
        )?;
        batch.include(cache_decl, &mut rep)?;
        batch.finish(line_root, slice::from_mut(&mut rep))?;
        Ok(rep)
    }

    /// Shared restore engine for native lines, runs and FUSE mounts.
    ///
    /// Looks up the nearest warm entry (by `cache_name`, then by `decl.path`), stages and
    /// relocates it in a sibling directory, and only then swaps it into place. Tools
    /// resolving inputs relative to the build directory need a real workspace path.
    ///
    /// On a hit the existing cache (managed or physical) is replaced. On a miss or a failed
    /// restore nothing is deleted: a physical directory at the workspace path or a non-empty
    /// native directory is kept (`preserved`), and a symlink to another directory (for example
    /// a parent line's cache) is replaced by this scope's own directory.
    #[allow(clippy::too_many_arguments)]
    fn restore_into_workspace(
        repo: &Repo,
        scope: &str,
        workspace_root: &Path,
        cache_name: &str,
        decl: &CacheDecl,
        commit_oid: &str,
        platform: &PlatformKey,
        direct_unpack: bool,
        link: bool,
        staged: &[CacheEntryRecord],
        batch: &mut RestoreBatch,
    ) -> Result<MaterializeReport> {
        let physical = adapter_for_name(&decl.adapter).in_workspace();
        let link = link && !physical;
        if link || physical {
            validate_rel(workspace_root, &decl.path)?;
        }
        let path = workspace_root.join(&decl.path);
        let native_dir = if physical {
            let dir = Self::declared_dir(repo, workspace_root, Some(scope), cache_name, decl)?;
            if dir.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                bail!("unsafe cache dir {}", dir.display());
            }
            dir
        } else {
            validated_backing_dir(repo, scope, cache_name, &decl.path)?
        };
        let mut rep = MaterializeReport::empty(scope, cache_name, native_dir, path);
        rep.platform = Some(platform.clone());
        if physical
            && rep.native_dir.is_dir()
            && read_dir(&rep.native_dir)?.next().is_some()
            && load_origin(&rep.native_dir)?.and_then(|m| m.platform).is_none()
        {
            rep.preserved = true;
            rep.diagnostic = Some(UNVERIFIED_TOOLCHAIN.into());
            return Ok(rep);
        }
        let raw_tc = platform.raw().toolchain;
        let ver_tc = platform.versioned_toolchain();
        let mut warm = staged
            .iter()
            .find(|r| {
                platform.known()
                    && r.commit_oid == commit_oid
                    && r.cache_name == cache_name
                    && r.os == platform.os
                    && r.arch == platform.arch
                    && (r.toolchain == raw_tc || r.toolchain == ver_tc)
            })
            .cloned();
        if warm.is_none() {
            warm = Self::find_warm_cache(repo, commit_oid, cache_name, platform)?;
        }
        if warm.is_none() && cache_name != decl.path {
            warm = Self::find_warm_cache(repo, commit_oid, &decl.path, platform)?;
        }
        if let Some(entry) = warm {
            let uses_mtime = adapter_is_mtime_based(&decl.adapter);
            if uses_mtime { batch.read_workspace(repo)?; }
            let mut blocked = false;
            match stage_warm_entry(repo, &entry, &rep.native_dir, workspace_root, decl, direct_unpack, batch, |batch, dir, eff, owed| {
                if !uses_mtime { return Ok((vec![], vec![])); }
                let floor = (entry.commit_oid != commit_oid)
                    .then(|| adapter_for_name(&decl.adapter).input_floor(dir, Some(workspace_root), &decl.path).ok().flatten())
                    .flatten();
                batch
                    .prepare(Layr(repo), workspace_root, Some(&entry.commit_oid), Some(eff), owed, floor.as_ref())
                    .inspect_err(|_| blocked = true)
            }) {
                Ok((reloc, eff_baseline, newest)) => {
                    if uses_mtime { rep.replayed_obligations = batch.restored_graph(eff_baseline, newest); }
                    rep.warm_hit = true;
                    rep.exact_hit = entry.commit_oid == commit_oid;
                    rep.inherited_from = Some(entry.commit_oid);
                    rep.tree_id = Some(entry.tree_id);
                    rep.baseline_mtime = Some(eff_baseline);
                    rep.diagnostic = summarize_warnings(&reloc.warnings);
                    rep.relocate_report = Some(reloc);
                    if link {
                        install_managed_symlink(&rep.native_dir, &rep.symlink_path)?;
                    }
                    return Ok(rep);
                }
                Err(err) if blocked || err.is::<MtimeUnavailable>() => {
                    let reason = format!("mtime_unavailable: {err:#}. Rebuild required");
                    if batch.explicit { bail!("cache '{cache_name}': {reason}"); }
                    rep.cold_fallback = true;
                    rep.diagnostic = Some(reason);
                }
                Err(err) => {
                    rep.cold_fallback = true;
                    rep.diagnostic = Some(format!("relocation_failed: {err:#}; degraded cleanly"));
                }
            }
        } else if !platform.known() {
            rep.diagnostic = Some(format!("toolchain_unavailable: {}", decl.adapter));
        } else if repo.db.read(|conn| Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cache_entries WHERE cache_name IN (?1, ?2) AND os=?3 AND arch=?4 AND toolchain NOT IN (?5, ?6))",
            params![cache_name, decl.path, platform.os, platform.arch, raw_tc, ver_tc], |r| r.get::<_, bool>(0),
        )?))? {
            rep.diagnostic = Some("toolchain_changed: no compatible entry".into());
        }
        // Any fallthrough past the warm-hit return above is a cache miss (empty,
        // incompatible toolchain, or failed relocation).
        if link && is_real_dir(&rep.symlink_path) {
            // A physical directory can exist before the first managed link.
            // Report the files we actually kept so their timestamps participate.
            rep.native_dir.clone_from(&rep.symlink_path);
            rep.preserved = true;
        }
        let rel = Path::new(&decl.path);
        let saved_meta = load_origin(&rep.native_dir)?;
        let stale_managed = link
            && !rep.preserved
            && rep.native_dir.is_dir()
            && (saved_meta.as_ref().is_some_and(|m| m.check_path(rel).is_err())
                || (adapter_evidence(&decl.adapter) == Install
                    && read_link(&rep.symlink_path).ok().as_ref() != Some(&rep.native_dir)));
        if stale_managed {
            remove_path_any(&rep.native_dir)?;
        } else if let Some(saved) = saved_meta {
            saved.check_path(rel)?;
            if let Some(plat) = saved.platform
                && (!platform.known() || plat.raw() != platform.raw())
            {
                bail!("toolchain_changed: {} is unchanged. Start a clean build before warming it", rep.native_dir.display());
            }
        }
        if rep.preserved {
            return Ok(rep);
        }
        rep.preserved = rep.native_dir.is_dir() && !graph_is_empty(&rep.native_dir)?;
        rep.read_only = match create_dir_all(&rep.native_dir) {
            Ok(()) => physical && !writable(&rep.native_dir)?,
            Err(err) if physical && err.kind() == ReadOnlyFilesystem => true,
            Err(err) => return Err(err.into()),
        };
        if rep.read_only {
            // A read-only mount may be inspected without materializing outputs.
            rep.diagnostic = Some("read_only: cache path is not writable".into());
            return Ok(rep);
        }
        if link {
            install_managed_symlink(&rep.native_dir, &rep.symlink_path)?;
        }
        Ok(rep)
    }

    /// Enforce both `max_history_per_cache` (per `(cache_name, os, arch, toolchain)` group)
    /// and global `max_total_bytes` LRU budget across `cache_entries` and `action_cache`.
    /// Also removes orphaned `_unpacked/<tree_id>` directories. Victims are chosen and deleted in
    /// one write transaction, so a row a save or restore touched meanwhile is never deleted.
    pub fn evict_lru(repo: &Repo, max_history_per_cache: usize, max_total_bytes: u64) -> Result<EvictReport> {
        repo.db.ensure_schema_not_newer("cache eviction")?;
        let (evicted_cache_entries, evicted_action_entries, freed_bytes, total_bytes, remaining_tree_ids) =
            repo.db.write(|tx| {
                let rows = query_cache_entries(tx, "", [])?;
                // ((last used, created, bytes), cache row or action key), the pool of the byte budget.
                let mut pool: Vec<_> = tx
                    .prepare("SELECT key, bytes, created_at, last_used_at FROM action_cache")?
                    .query_map([], |r| {
                        Ok(((r.get(3)?, r.get(2)?, r.get::<_, i64>(1)?.max(0) as u64), Err(r.get::<_, String>(0)?)))
                    })?
                    .collect::<SqlResult<_>>()?;
                let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
                for r in rows {
                    groups
                        .entry((r.cache_name.clone(), r.os.clone(), r.arch.clone(), raw_toolchain(&r.toolchain).to_owned()))
                        .or_default()
                        .push(r);
                }
                let mut evict = vec![];
                for mut list in groups.into_values() {
                    list.sort_by(newest_first);
                    evict.extend(list.split_off(max_history_per_cache.min(list.len())));
                    pool.extend(list.into_iter().map(|c| ((c.last_used_at, c.created_at, c.bytes), Ok(c))));
                }
                let mut total: u64 = pool.iter().map(|(m, _)| m.2).sum();
                let mut freed: u64 = evict.iter().map(|c| c.bytes).sum();
                pool.sort_by(|(a, _), (b, _)| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| b.2.cmp(&a.2)));
                let (mut remaining, mut actions) = (HashSet::new(), 0);
                for ((_, _, bytes), item) in pool {
                    let over = total > max_total_bytes;
                    if over {
                        total -= bytes;
                        freed += bytes;
                    }
                    match (over, item) {
                        (false, Ok(c)) => {
                            remaining.insert(c.tree_id.to_hex());
                        }
                        (false, Err(_)) => {}
                        (true, Ok(c)) => evict.push(c),
                        (true, Err(key)) => {
                            tx.execute("DELETE FROM action_cache WHERE key = ?1", params![key])?;
                            actions += 1;
                        }
                    }
                }
                for c in &evict {
                    delete_cache_key_tx(tx, c, &c.toolchain)?;
                }
                Ok((evict.len(), actions, freed, total, remaining))
            })?;

        let (mut cleaned_unpacked_dirs, mut in_use_skipped) = (0, vec![]);
        for (fname, _) in unpacked_trees(repo) {
            if !remaining_tree_ids.contains(&fname) {
                match remove_unpacked_if_unused(repo, &fname) {
                    Ok(true) => cleaned_unpacked_dirs += 1,
                    Ok(false) => in_use_skipped.push(format!("_unpacked/{fname}")),
                    Err(_) => {}
                }
            }
        }

        Ok(EvictReport {
            evicted_cache_entries,
            evicted_action_entries,
            freed_bytes,
            remaining_bytes: total_bytes,
            cleaned_unpacked_dirs,
            in_use_skipped,
        })
    }

    /// Remove all materialized native caches for `line_name` and unlink any managed symlinks
    /// inside that line pointing into `<project_dir>/caches/<line_name>`.
    pub fn clean_line_caches(repo: &Repo, line_name: &str) -> Result<CleanReport> {
        let mut report = CleanReport::default();
        let line_caches_dir = repo.project_dir.join("caches").join(line_name);
        if let Some(line) = repo.get_line(line_name)?
            && line.root().is_dir()
        {
            unlink_managed_symlinks_in(line.root(), &line_caches_dir, 0, &mut report.removed_symlinks)?;
            repo.sync_line_cache_excludes(&line);
        }
        if line_caches_dir.is_dir() {
            report.freed_bytes += dir_disk_usage(&line_caches_dir);
            remove_path_any(&line_caches_dir).with_context(|| format!("remove {}", line_caches_dir.display()))?;
            report.removed_dirs += 1;
        }
        Ok(report)
    }

    /// Sweep orphaned materialized cache directories under `<project_dir>/caches/` that do not
    /// belong to any active line and are not referenced by any surviving line's symlinks (e.g.
    /// from lines closed before automatic cleanup or crashed `layr run` invocations).
    ///
    /// Strictly validates that `<project_dir>/caches` is a real non-symlink directory contained
    /// in `project_dir`, never deletes `_unpacked` staging directories without a lease, and
    /// respects `grace` based on directory modification time so concurrent `layr fork` or
    /// `layr run` operations are never disturbed.
    pub fn clean_orphaned_cache_dirs(repo: &Repo, grace: Duration) -> Result<CleanReport> {
        repo.db.ensure_schema_not_newer("the orphaned cache sweep")?;
        let mut skipped = vec![];
        let (removed_dirs, freed_bytes) = crate::gc::sweep_orphan_line_cache_dirs(repo, grace, false, &mut skipped)?;
        Ok(CleanReport { removed_dirs, removed_symlinks: 0, freed_bytes })
    }

    pub fn stats(repo: &Repo) -> Result<CacheStats> {
        Self::stats_at(&repo.project_dir, &repo.db)
    }
    pub fn stats_at(project_dir: &Path, db: &ProjectDb) -> Result<CacheStats> {
        db.read(|c| Self::stats_with_conn(project_dir, c))
    }

    pub fn stats_with_conn(project_dir: &Path, conn: &Connection) -> Result<CacheStats> {
        let entries = query_cache_entries(conn, " ORDER BY last_used_at DESC, created_at DESC", [])?;
        let cache_entry_count = entries.len();
        let cache_entry_bytes: u64 = entries.iter().map(|r| r.bytes).sum();
        let (action_cache_count, action_cache_bytes) = action_cache_totals(conn)?;
        let mut st = CacheStats {
            cache_entry_count,
            cache_entry_bytes,
            action_cache_count,
            action_cache_bytes,
            total_bytes: cache_entry_bytes + action_cache_bytes,
            entries,
            ..Default::default()
        };
        for e in read_dir(project_dir.join("caches")).into_iter().flatten().flatten() {
            if !e.path().is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if name == "_unpacked" {
                st.unpacked_dir_count = read_dir(e.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|x| x.path().is_dir() && !x.file_name().to_string_lossy().starts_with(".tmp-"))
                    .count();
            } else if !name.starts_with('.') {
                st.line_cache_dir_count += 1;
            }
        }
        Ok(st)
    }
}

// =============================================================================
// Internal helpers
// =============================================================================

#[cfg(all(test, unix))]
fn resolve_cache_name(repo: &Repo, line_name: &str, cache_decl: &CacheDecl) -> Result<String> {
    if let Some(line) = repo.get_line(line_name)? {
        let cfg = repo.load_effective_config(Some(line.root()))?;
        for (name, decl) in cfg.caches {
            if decl.path == cache_decl.path {
                return Ok(name);
            }
        }
    }
    Ok(cache_decl.path.clone())
}

fn direct_unpack_enabled() -> bool {
    env::var("LAYR_CACHE_DIRECT_UNPACK")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// A line's private `run --work` build slots, restored and saved alike by native and FUSE runs.
/// `dirty` paths stay newer than slot outputs: restored changes, old and current dirt, command mutations.
pub struct WorkSlots {
    pub line: String,
    pub storage_key: String,
    pub no_private: bool,
    pub dirty: BTreeSet<String>,
}

impl WorkSlots {
    /// One slot directory and one stable lock per `(line instance, cache name, no_private)`. The
    /// `v3-` prefix isolates new slots from 2.15.x pruners (which match `<hex>-*`) inside `.work-slots`.
    fn slot(&self, repo: &Repo, cache_name: &str) -> (PathBuf, PathBuf) {
        let scope = [if self.no_private { &b"1\0"[..] } else { b"0\0" }, cache_name.as_bytes()].concat();
        let key = format!("v{ORIGIN_VERSION}-{}", &blake3::hash(&scope).to_hex()[..16]);
        let root = repo.project_dir.join("caches").join(WORK_SLOTS_DIR).join(&self.storage_key);
        (root.join(&key), root.join(format!("{key}.lock")))
    }

    /// A command need not rebuild what a restore marked changed, e.g. the paths changed since an
    /// inherited graph's commit. Keep them fresh whenever this slot is restored.
    pub fn absorb(&mut self, batch: &RestoreBatch) {
        self.dirty.extend(batch.bumped.keys().cloned());
    }
}

/// Clone `src` into fresh `dst` via parallel reflinks while refusing any symlink escaping `src`,
/// leaving out the root files named in `skip`. Returns the oldest copied time in seconds.
fn copy_slot_dir_contained(src: &Path, dst: &Path, skip: &[&str]) -> Result<Option<i64>> {
    type Copies = (Vec<(PathBuf, PathBuf)>, Vec<(PathBuf, SystemTime)>);
    fn walk(cur: &Path, dst: &Path, skip: &[&str], copies: &mut Copies, oldest: &mut Option<i64>) -> Result<()> {
        create_dir_all(dst)?;
        for entry in read_dir(cur)? {
            let entry = entry?;
            let name = entry.file_name();
            if skip.iter().any(|s| name == *s) {
                continue;
            }
            let (sp, dp, meta) = (entry.path(), dst.join(&name), entry.metadata()?);
            if let Ok(t) = meta.modified()?.duration_since(UNIX_EPOCH) {
                let secs = t.as_secs() as i64;
                *oldest = Some(oldest.map_or(secs, |cur| cur.min(secs)));
            }
            if meta.is_dir() {
                walk(&sp, &dp, &[], copies, oldest)?;
                copies.1.push((dp, meta.modified()?));
            } else if meta.is_file() {
                copies.0.push((sp, dp));
            } else if meta.is_symlink() {
                let target = read_link(&sp)?;
                if target.is_absolute() || target.components().any(|c| matches!(c, ParentDir)) {
                    bail!("unsafe symlink in cache slot: {}", sp.display());
                }
                create_symlink(&target, &dp)?;
                set_link_mtime(&dp, meta.modified()?)?;
            }
        }
        Ok(())
    }
    if dst.lstat_exists() {
        bail!("destination already exists: {}", dst.display());
    }
    let (mut copies, mut oldest) = (Copies::default(), None);
    walk(src, dst, skip, &mut copies, &mut oldest)?;
    copies.0.par_iter().try_for_each(|(sp, dp)| reflink_file_exact(sp, dp))?;
    // Children first, after their contents exist.
    for (dir, time) in copies.1 {
        set_mtime(&File::open(&dir)?, time)?;
    }
    Ok(oldest)
}

/// Unique hidden sibling path of `dir` for staging or swapping (`.tmp-<tag>-<leaf>-<pid>-<ns>`).
pub(crate) fn tmp_sibling(dir: &Path, tag: &str) -> Result<PathBuf> {
    let parent = dir.parent().ok_or_else(|| anyhow!("cache dir has no parent: {}", dir.display()))?;
    create_dir_all(parent)?;
    let leaf = dir.file_name().map(|s| s.to_string_lossy()).unwrap_or_default();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    Ok(parent.join(format!(".tmp-{tag}-{leaf}-{}-{nanos}", process::id())))
}

fn update_last_used(repo: &Repo, e: &CacheEntryRecord, now: i64, monotonic: bool) -> Result<()> {
    let sql = if monotonic {
        "UPDATE cache_entries SET last_used_at = MAX(last_used_at, ?1)
         WHERE commit_oid = ?2 AND cache_name = ?3 AND os = ?4 AND arch = ?5 AND toolchain = ?6"
    } else {
        "UPDATE cache_entries SET last_used_at = ?1
         WHERE commit_oid = ?2 AND cache_name = ?3 AND os = ?4 AND arch = ?5 AND toolchain = ?6"
    };
    repo.db.write(|tx| {
        tx.execute(sql, params![now, e.commit_oid, e.cache_name, e.os, e.arch, e.toolchain])?;
        Ok(())
    })
}

/// Unpack and relocate `entry` in a staging sibling of `native_dir`, then swap it in.
/// On any error the staging copy is removed and `native_dir` is left as it was.
#[allow(clippy::too_many_arguments)]
fn stage_warm_entry(
    repo: &Repo,
    entry: &CacheEntryRecord,
    native_dir: &Path,
    workspace_root: &Path,
    decl: &CacheDecl,
    direct_unpack: bool,
    batch: &mut RestoreBatch,
    check_sources: impl FnOnce(&mut RestoreBatch, &Path, i64, Option<&BTreeMap<String, Stamp>>) -> Result<(Vec<String>, Vec<String>)>,
) -> Result<(RelocateReport, i64, Option<i64>)> {
    let now = now_unix();
    if now.saturating_sub(entry.last_used_at) >= 60 {
        update_last_used(repo, entry, now, true)?;
    }
    // Hold the tree for the whole copy so an eviction cannot remove it under us.
    let _lease = lock_unpacked_shared(repo, &entry.tree_id.to_hex())?;
    let staging = tmp_sibling(native_dir, "restore")?;
    let res = (|| {
        let unpacked = unpacked_root(repo).join(entry.tree_id.to_hex());
        if direct_unpack && !unpacked.is_dir() {
            // Single-line CI fast path: avoid writing tens of GB twice on ext4.
            repo.pool
                .checkout_cache_tree(&entry.tree_id, &staging)
                .with_context(|| format!("direct checkout cache tree {}", entry.tree_id))?;
        } else {
            let unpacked = ensure_unpacked_tree(repo, &entry.tree_id)?;
            reflink_dir(&unpacked, &staging, adapter_is_mtime_based(&decl.adapter))
                .with_context(|| format!("reflink_dir {} -> {}", unpacked.display(), staging.display()))?;
        }
        let origin = check_row(
            &staging,
            workspace_root,
            Layr(repo),
            &entry.commit_oid,
            &PlatformKey::exact(&entry.os, &entry.arch, &entry.toolchain),
            decl,
        )?;
        // Settle before the graph replaces the old one: an unreadable output fails the restore.
        let relocate = |dir: &Path| {
            // Only an mtime graph reads directory times; a 5,000-directory `node_modules` skips the walk.
            let mtime = adapter_is_mtime_based(&decl.adapter);
            let times = if mtime { dir_times(dir)? } else { vec![] };
            let (rep, eff) = relocate_and_verify(
                dir,
                origin,
                workspace_root,
                &decl.path,
                &decl.adapter,
                entry.baseline_mtime,
                |eff, owed| check_sources(batch, dir, eff, owed),
            )?;
            let newest = if mtime { batch.settle_outputs(dir, times, workspace_root)? } else { None };
            Ok((rep, eff, newest))
        };
        if adapter_for_name(&decl.adapter).in_workspace() {
            // Some build systems validate paths relative to their installed location.
            replace_dir(&staging, native_dir, |_| relocate(native_dir))
        } else {
            let out = relocate(&staging)?;
            replace_dir(&staging, native_dir, |_| Ok(out))
        }
    })();
    if res.is_err() {
        let _ = remove_path_any(&staging);
    }
    res
}

/// A staged tree must carry the evidence its row claims. A `v<N>/` row, a v<N> sidecar, or strict
/// mode (`LAYR_CACHE_LEGACY_ROWS=0`) requires full versioned origin evidence. Legacy 2.15.x rows
/// (`version == 0` under an unprefixed toolchain) are accepted when `legacy_rows_enabled()` is on,
/// with Node installs still verified against the workspace lockfile.
fn check_row(
    dir: &Path,
    workspace_root: &Path,
    history: History<'_>,
    commit: &str,
    platform: &PlatformKey,
    decl: &CacheDecl,
) -> Result<Option<CacheOriginMeta>> {
    let meta = load_origin(dir)?;
    let evidence = adapter_evidence(&decl.adapter);
    if evidence == Evidence::None {
        return Ok(meta);
    }
    let rel = Path::new(&decl.path);
    if let Some(meta) = &meta {
        meta.check_path(rel)?;
    }
    let upgrade_v223_node = evidence == Install
        && legacy_rows_enabled()
        && rel == Path::new("node_modules")
        && meta.as_ref().is_some_and(|m| m.version == ORIGIN_VERSION && m.graph_path.is_none());
    let strict = raw_toolchain(&platform.toolchain).len() != platform.toolchain.len()
        || !legacy_rows_enabled()
        || (meta.as_ref().is_some_and(|m| m.version == ORIGIN_VERSION) && !upgrade_v223_node);
    if strict {
        if !meta.as_ref().is_some_and(|m| {
            m.origin().is_some_and(|(c, _)| c == commit) && platform.known() && m.selected_for(&decl.adapter, platform, rel)
        }) {
            if evidence == Install
                && meta.as_ref().is_some_and(|m| {
                    m.version == ORIGIN_VERSION
                        && m.graph_path.is_none()
                        && m.origin().is_some_and(|(c, _)| c == commit)
                        && platform.known()
                        && m.platform.as_ref().map(PlatformKey::raw) == Some(platform.raw())
                        && adapter_for_name(&m.adapter).name() == adapter_for_name(&decl.adapter).name()
                })
            {
                bail!(
                    "row_mismatch: saved install tree for '{}' has no graph_path; remove stale cache entry from layr.toml or re-save",
                    decl.path
                );
            }
            bail!("row_mismatch: the saved tree is not the build its row names");
        }
    } else {
        if let Some(m) = &meta
            && m.version == ORIGIN_VERSION
            && (!m.origin().is_some_and(|(c, _)| c == commit)
                || !platform.known()
                || adapter_for_name(&m.adapter).name() != adapter_for_name(&decl.adapter).name())
        {
            bail!("row_mismatch: the saved tree is not the build its row names");
        }
        if let Some(saved) = meta.as_ref().and_then(|m| m.platform.as_ref())
            && (!platform.known() || saved.raw() != platform.raw())
        {
            bail!("row_mismatch: incompatible legacy cache platform");
        }
        if evidence == Install {
            let saved = meta.as_ref().and_then(|m| m.lockfile_hash.clone()).or_else(|| legacy_lockfile_sidecar(dir));
            let algo = GitOid::from_hex(commit).map(|o| o.algo()).unwrap_or(GitHashAlgo::Sha1);
            let StagedInstall { inputs: staged, self_verified } =
                installed_at_with(&decl.adapter.to_ascii_lowercase(), workspace_root, rel, dir, algo)
                    .context("row_mismatch: legacy install does not match workspace lockfile")?;
            if upgrade_v223_node {
                let m = meta.as_ref().unwrap();
                if !self_verified || m.lockfile_hash.as_deref() != Some(staged.v3_id.as_str()) {
                    bail!("row_mismatch: v2.23 install does not match current lockfile");
                }
            } else if saved.is_none() && !self_verified {
                bail!("row_mismatch: legacy install missing recorded lockfile hash");
            } else if let Some(saved) = saved.as_deref()
                && saved != staged.v3_id
            {
                bail!("row_mismatch: legacy install does not match saved lockfile hash");
            }
            // Verify every hashed ancestor input (lockfiles, shrinkwrap, or lockless manifests)
            // against the cached commit before upgrading staging to v3.
            let listing = history
                .listing(commit)
                .map_err(|_| anyhow!("row_mismatch: cannot verify legacy install inputs for commit {commit}"))?;
            for (mpath, ws_oid) in &staged.input_oids {
                if listing.get(mpath).copied() != ws_oid.map(|oid| (oid, false)) {
                    bail!("row_mismatch: legacy install input '{mpath}' changed since cached commit");
                }
            }
            let mut upgraded = meta.unwrap_or_else(|| CacheOriginMeta::selected(&decl.adapter, Some(platform), rel));
            upgraded.version = ORIGIN_VERSION;
            upgraded.source_commit = Some(commit.to_owned());
            upgraded.graph_path = Some(rel.to_owned());
            upgraded.install_identity = Some(staged.v3_id);
            upgraded.lockfile_hash = Some(staged.legacy_id);
            upgraded.save(dir)?;
            return Ok(Some(upgraded));
        }
    }
    Ok(meta)
}

/// Keep the old Git build until relocation, output settlement, and source checks succeed under the
/// workspace Git cache lock. Clean sources are lowered only after the replacement commits, so any
/// pre-commit failure restores the old graph with its inputs intact.
pub fn install_git_cache(
    staged: &Path,
    root: &Path,
    decl: &CacheDecl,
    platform: &PlatformKey,
    baseline: i64,
    warm: &str,
    head: &str,
) -> Result<Option<String>> {
    let path_norm = normalize_repo_path(decl.path.trim_end_matches('/'))?;
    if path_norm.is_empty() || path_norm == "." {
        bail!("invalid cache path '{}'", decl.path);
    }
    validate_rel(root, &path_norm)?;
    let norm_decl = CacheDecl { path: path_norm.clone(), ..decl.clone() };
    let adapter = norm_decl.adapter.as_str();
    let origin = check_row(staged, root, Git(root), warm, platform, &norm_decl)?;
    let dst = root.join(&path_norm);
    let _mtime_lock = (adapter_is_mtime_based(adapter) && root.is_dir()).then(|| lock_git_cache(root)).transpose()?;
    let committed = replace_dir(staged, &dst, |displaced| {
        let times = if _mtime_lock.is_some() { dir_times(&dst)? } else { vec![] };
        let (_, effective, old_root, meta) = relocate_dir(&dst, origin, root, &path_norm, adapter, baseline)?;
        if _mtime_lock.is_none() {
            return Ok(None);
        }
        let displaced = displaced.and_then(|p| p.strip_prefix(root).ok()).and_then(Path::to_str);
        let mut batch = plan_git_workspace_mtimes(
            root,
            &path_norm,
            displaced,
            warm,
            head,
            effective,
            meta.obligations.as_ref(),
            |unbumpable, bumped_links| {
                verify_unbumpable_dir(
                    &dst,
                    root,
                    &path_norm,
                    Some(adapter),
                    effective,
                    old_root.as_deref(),
                    unbumpable,
                    bumped_links,
                )
                .map(|_| ())
            },
        )?;
        batch.settle_outputs(&dst, times, root)?;
        meta.save(&dst)?;
        Ok(Some((batch, meta)))
    })?;
    if let Some((mut batch, mut meta)) = committed {
        if let Err(err) = batch.lower(root) {
            return Ok(Some(format!("cache installed, but source lowering failed: {err:#}")));
        }
        if let Some(settled) = advance_clock_marker(root) {
            meta.settled_at = Some(settled);
            let _ = meta.save(&dst);
        }
    }
    Ok(None)
}

/// Move `staged` to `dst`, replacing what is there; restores the old `dst` if the move fails.
/// Passes the displaced old directory's temporary path (when `dst` existed) to `validate`.
pub(crate) fn replace_dir<T>(staged: &Path, dst: &Path, validate: impl FnOnce(Option<&Path>) -> Result<T>) -> Result<T> {
    let old = tmp_sibling(staged, "old")?;
    let had_old = match rename(dst, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("move aside {}", dst.display())),
    };
    if let Err(err) = rename(staged, dst) {
        if had_old {
            let _ = rename(&old, dst);
        }
        return Err(err).with_context(|| format!("publish cache dir {}", dst.display()));
    }
    match validate(had_old.then_some(old.as_path())) {
        Ok(val) => {
            if had_old {
                let _ = remove_path_any(&old);
            }
            Ok(val)
        }
        Err(err) => {
            let mut rb = vec![];
            if let Err(e) = rename(dst, staged) {
                rb.push(format!("move failed dir back: {e}"));
            }
            if had_old && let Err(e) = rename(&old, dst) {
                rb.push(format!("restore previous dir from {}: {e}", old.display()));
            }
            Err(if rb.is_empty() { err } else { err.context(format!("rollback incomplete ({})", rb.join("; "))) })
        }
    }
}

/// A lock on `caches/_unpacked/<tree>`. A restore holds it shared while it reads the dir.
/// Eviction holds it exclusive while it removes the dir.
pub struct UnpackedLock(#[allow(dead_code)] File);

/// Take the shared lock for a restore. Waits while an eviction removes the dir.
pub fn lock_unpacked_shared(repo: &Repo, tree_hex: &str) -> Result<UnpackedLock> {
    lock_unpacked(repo, tree_hex, false).map(|l| l.expect("a shared lock waits"))
}

/// Non-creating probe of an existing `_unpacked/<tree>.lock` file. Never creates directories or
/// lock files. With `shared_only = true` (`--dry-run`), takes only a non-blocking shared lock so
/// concurrent builds/saves are never disrupted; with `shared_only = false`, tests exclusive lock
/// to detect active shared restore leases. Returns `true` when the lock is currently held.
pub(crate) fn probe_unpacked_lock_noncreating(repo: &Repo, tree_hex: &str, shared_only: bool) -> Result<bool> {
    let Some(unpacked_root) = validated_unpacked_root(repo) else {
        return Ok(false);
    };
    let file = match crate::cache_common::open_lock_file(&unpacked_root.join(format!("{tree_hex}.lock")), !shared_only) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(false),
        Err(e) if e.kind() == InvalidInput => return Ok(true),
        Err(e) => return Err(e.into()),
    };
    let locked = if shared_only { file.try_lock_shared() } else { file.try_lock() };
    Ok(matches!(locked, Err(TryLockError::WouldBlock)))
}

/// A directory itself, not a symlink to one.
pub(crate) fn is_real_dir(path: &Path) -> bool {
    path.is_plain_dir()
}

fn is_nonempty_real_dir(path: &Path) -> IoResult<bool> {
    Ok(is_real_dir(path) && read_dir(path)?.next().is_some())
}

pub(crate) fn obligation_err((r, msg): (SkipReason, String)) -> anyhow::Error {
    match r {
        PendingInputs => anyhow!("pending_inputs: {msg}"),
        _ => anyhow!("unknown: {msg}"),
    }
}

fn unpacked_root(repo: &Repo) -> PathBuf {
    repo.project_dir.join("caches/_unpacked")
}

fn tree_has_row(tx: &Transaction<'_>, tree_hex: &str) -> SqlResult<bool> {
    tx.query_row("SELECT EXISTS(SELECT 1 FROM cache_entries WHERE tree_id = ?1)", params![tree_hex], |r| r.get(0))
}

fn unpacked_lock_path(repo: &Repo, tree_hex: &str) -> PathBuf {
    unpacked_root(repo).join(format!("{tree_hex}.lock"))
}

pub(crate) fn open_lock_rw(path: &Path) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

fn lock_unpacked(repo: &Repo, tree_hex: &str, exclusive: bool) -> Result<Option<UnpackedLock>> {
    let path = unpacked_lock_path(repo, tree_hex);
    create_dir_all(path.parent().unwrap())?;
    loop {
        let file = open_lock_rw(&path)?;
        if exclusive {
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e).with_context(|| format!("lock {}", path.display())),
            }
        } else {
            file.lock_shared().with_context(|| format!("lock {}", path.display()))?;
        }
        // An eviction removes the lock file with the dir. A lock on a removed file protects nothing.
        if same_file(&file, &path) {
            return Ok(Some(UnpackedLock(file)));
        }
    }
}

fn same_file(file: &File, path: &Path) -> bool {
    let (Ok(a), Ok(b)) = (file.metadata(), metadata(path)) else { return false };
    let (ka, kb) = (FileStatKey::of(&a), FileStatKey::of(&b));
    (ka.dev != 0 || ka.ino != 0) && ka.dev == kb.dev && ka.ino == kb.ino
}

/// Remove `_unpacked/<tree>` unless a restore holds its lock or a row references the tree. Returns
/// false when in use. The reference check and the move aside run in one write transaction, which
/// excludes every publisher, so a row saved meanwhile keeps its directory.
pub(crate) fn remove_unpacked_if_unused(repo: &Repo, tree_hex: &str) -> Result<bool> {
    let Some(caches) = repo.validated_caches_root() else {
        return Ok(false);
    };
    let unpacked_root = caches.join("_unpacked");
    if !is_real_dir(&unpacked_root) {
        return Ok(true);
    }
    // Sweep any leftover `.tmp-evict-*` directories from prior failed removals.
    for e in read_dir(&unpacked_root).into_iter().flatten().flatten() {
        if e.file_name().to_str().is_some_and(|n| n.starts_with(".tmp-evict-")) && is_real_dir(&e.path()) {
            let _ = remove_path_any(&e.path());
        }
    }
    let dir = unpacked_root.join(tree_hex);
    if !is_real_dir(&dir) {
        return Ok(true);
    }
    let Some(lock) = lock_unpacked(repo, tree_hex, true)? else { return Ok(false) };
    let aside = tmp_sibling(&dir, "evict")?;
    let moved = repo.db.write(|tx| {
        let used = tree_has_row(tx, tree_hex)?;
        if !used {
            rename(&dir, &aside).with_context(|| format!("move aside {}", dir.display()))?;
        }
        Ok(!used)
    })?;
    if !moved {
        return Ok(false);
    }
    let _ = remove_file(unpacked_lock_path(repo, tree_hex));
    drop(lock);
    let _ = remove_path_any(&aside);
    Ok(true)
}

pub(crate) fn find_warm_ancestor_conn(
    conn: &Connection,
    commit_oid: &str,
    cache_name: &str,
    os: &str,
    arch: &str,
    raw_tc: &str,
) -> Result<Option<CacheEntryRecord>> {
    let ver_tc = format!("v{ORIGIN_VERSION}/{raw_tc}");
    let any: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM cache_entries WHERE cache_name=?1 AND os=?2 AND arch=?3 AND toolchain IN (?4, ?5))",
        params![cache_name, os, arch, ver_tc, raw_tc],
        |r| r.get(0),
    )?;
    if !any {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {ENTRY_COLUMNS} FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain IN (?5, ?6)
         ORDER BY created_at DESC, (toolchain = ?6) DESC LIMIT 1",
    ))?;
    Repo::find_ancestor(conn, commit_oid, 8192, |oid| {
        Ok(stmt.query_row(params![oid, cache_name, os, arch, ver_tc, raw_tc], cache_entry_from_row).optional()?)
    })
}

/// Do not evict an entry used this recently by `last_used_at`.
pub const EVICT_PROTECT_RECENT_SECS: i64 = 600;

/// One cache entry removed by eviction after a save.
#[derive(Clone, Debug, Serialize)]
pub struct EvictedEntry {
    pub cache_name: String,
    pub commit_oid: String,
    pub os: String,
    pub arch: String,
    pub toolchain: String,
    pub bytes: u64,
    /// `history` or `limit_gb`.
    pub reason: &'static str,
}

/// Result of [`CacheManager::evict_after_save`].
#[derive(Clone, Debug, Default, Serialize)]
pub struct SaveEviction {
    pub evicted: Vec<EvictedEntry>,
    /// `_unpacked/<tree>` dirs kept because a restore uses them or a row saved meanwhile does.
    pub in_use_skipped: Vec<String>,
    pub freed_bytes: u64,
}

impl CacheManager {
    /// Apply `[caches.<name>] history` and `limit_gb` to the entries of `saved.cache_name`
    /// after `saved` was stored. Never evicts `saved` or an entry used in the last
    /// [`EVICT_PROTECT_RECENT_SECS`]. Other cache names, the action cache and live line
    /// caches are not touched. Pool objects are freed later by `sys gc`.
    pub fn evict_after_save(
        repo: &Repo,
        saved: &CacheEntryRecord,
        history: Option<usize>,
        limit_gb: Option<u64>,
    ) -> Result<SaveEviction> {
        let mut out = SaveEviction::default();
        if history.is_none() && limit_gb.is_none() {
            return Ok(out);
        }
        let trees = repo.db.write(|tx| {
            let rows = query_cache_entries(tx, " WHERE cache_name = ?1", params![saved.cache_name])?;
            let now = now_unix();
            fn entry_key(r: &CacheEntryRecord) -> (&str, &str, &str, &str) {
                (&r.commit_oid, &r.os, &r.arch, &r.toolchain)
            }
            let protected =
                |r: &CacheEntryRecord| entry_key(r) == entry_key(saved) || r.last_used_at >= now - EVICT_PROTECT_RECENT_SECS;
            let mut evict: BTreeMap<_, (&CacheEntryRecord, &'static str)> = BTreeMap::new();
            if let Some(keep) = history {
                let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
                for r in &rows {
                    groups.entry((&r.os, &r.arch, raw_toolchain(&r.toolchain))).or_default().push(r);
                }
                for list in groups.values_mut() {
                    list.sort_by(|a, b| newest_first(a, b));
                    for r in list.iter().skip(keep).filter(|r| !protected(r)) {
                        evict.insert(entry_key(r), (r, "history"));
                    }
                }
            }
            if let Some(gb) = limit_gb {
                let limit = gb.saturating_mul(1024 * 1024 * 1024);
                let mut left: Vec<_> = rows.iter().filter(|r| !evict.contains_key(&entry_key(r))).collect();
                let mut total: u64 = left.iter().map(|r| r.bytes).sum();
                left.sort_by(|a, b| newest_first(b, a));
                for r in left.into_iter().filter(|r| !protected(r)) {
                    if total <= limit {
                        break;
                    }
                    total -= r.bytes;
                    evict.insert(entry_key(r), (r, "limit_gb"));
                }
            }
            let mut trees = BTreeSet::new();
            for (r, reason) in evict.into_values() {
                delete_cache_key_tx(tx, r, &r.toolchain)?;
                trees.insert(r.tree_id.to_hex());
                out.freed_bytes += r.bytes;
                out.evicted.push(EvictedEntry {
                    cache_name: r.cache_name.clone(),
                    commit_oid: r.commit_oid.clone(),
                    os: r.os.clone(),
                    arch: r.arch.clone(),
                    toolchain: r.toolchain.clone(),
                    bytes: r.bytes,
                    reason,
                });
            }
            let mut unused = vec![];
            for t in trees {
                if !tree_has_row(tx, &t)? {
                    unused.push(t);
                }
            }
            Ok(unused)
        })?;
        for t in trees {
            if !remove_unpacked_if_unused(repo, &t)? {
                out.in_use_skipped.push(format!("_unpacked/{t}"));
            }
        }
        Ok(out)
    }
}

/// Most recently used first; ties by creation, then commit.
fn newest_first(a: &CacheEntryRecord, b: &CacheEntryRecord) -> Ordering {
    b.last_used_at
        .cmp(&a.last_used_at)
        .then_with(|| b.created_at.cmp(&a.created_at))
        .then_with(|| b.commit_oid.cmp(&a.commit_oid))
}

pub fn ensure_unpacked_tree(repo: &Repo, tree_id: &ObjectId) -> Result<PathBuf> {
    let final_dir = unpacked_root(repo).join(tree_id.to_hex());
    if final_dir.is_dir() {
        return Ok(final_dir);
    }
    let tmp_dir = tmp_sibling(&final_dir, "unpack")?;
    if let Err(err) = repo.pool.checkout_cache_tree(tree_id, &tmp_dir) {
        let _ = remove_dir_all(&tmp_dir);
        return Err(err).with_context(|| format!("checkout cache tree {tree_id}"));
    }
    match rename(&tmp_dir, &final_dir) {
        Ok(()) => Ok(final_dir),
        Err(err) => {
            let _ = remove_dir_all(&tmp_dir);
            if final_dir.is_dir() {
                Ok(final_dir)
            } else {
                Err(err).with_context(|| format!("publish unpacked cache tree {}", final_dir.display()))
            }
        }
    }
}

fn attach_origin_meta_to_tree(repo: &Repo, raw_tree_id: &ObjectId, meta: &CacheOriginMeta) -> Result<ObjectId> {
    let raw = repo.pool.get_blob(raw_tree_id)?;
    let mut tree = Tree::decode(&raw)?;
    let meta_bytes = serde_json::to_vec_pretty(meta)?;
    let meta_oid = repo.pool.put_blob(&meta_bytes)?;
    tree.entries.insert(
        CACHE_META_FILE.to_string(),
        TreeEntry {
            name: CACHE_META_FILE.to_string(),
            mode: 0o644,
            size: meta_bytes.len() as u64,
            mtime: meta.baseline_mtime,
            object_id: Some(meta_oid),
            ..Default::default()
        },
    );
    let encoded = tree.encode()?;
    repo.pool.put_blob(&encoded)
}

fn infer_origin_root(repo: &Repo, src_dir: &Path, real_src: &Path) -> Result<Option<String>> {
    // 1. Prefer matching an active line path (works even when `src_dir` is `<line>/target` symlink)
    let abs_src = if src_dir.is_absolute() { src_dir.to_path_buf() } else { env::current_dir()?.join(src_dir) };
    if let Ok(lines) = repo.list_lines() {
        for line in lines {
            let lp = PathBuf::from(&line.path);
            let canon_lp = canonicalize(&lp).unwrap_or_else(|_| lp.clone());
            let line_cache_root = repo.project_dir.join("caches").join(&line.name);
            let canon_cache_root = canonicalize(&line_cache_root).unwrap_or(line_cache_root);
            if abs_src.starts_with(&lp) || abs_src.starts_with(&canon_lp) || real_src.starts_with(&canon_cache_root) {
                return Ok(Some(line.path));
            }
        }
    }
    // 2. Preserve existing sidecar metadata if present
    if let Ok(Some(existing)) = load_origin(real_src)
        && existing.origin_root.is_some()
    {
        return Ok(existing.origin_root);
    }
    // Never treat an unrecognized managed backing directory under `<project>/caches` as a workspace.
    let caches_root = repo.project_dir.join("caches");
    if real_src.starts_with(canonicalize(&caches_root).unwrap_or(caches_root)) {
        return Ok(None);
    }
    // 3. Fallback to parent directory of `src_dir`
    Ok(abs_src.parent().map(|p| p.to_string_lossy().to_string()))
}

/// Directory times under `dir`, children first, as the restore copied them from the tree.
pub(crate) fn dir_times(dir: &Path) -> IoResult<Vec<(PathBuf, SystemTime)>> {
    let mut out = vec![];
    for e in read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            out.extend(dir_times(&e.path())?);
            out.push((e.path(), e.metadata()?.modified()?));
        }
    }
    Ok(out)
}

/// Newest output time under `dir`, directories included, rounded up to whole seconds, plus any
/// replayed obligation path whose timestamp equals an output's timestamp (same tick — ambiguous
/// ordering, so the caller upgrades it to `fresh`).
fn settle_restored_outputs(
    dir: &Path,
    times: Vec<(PathBuf, SystemTime)>,
    fresh: SystemTime,
    replayed: &BTreeMap<String, SystemTime>,
) -> IoResult<(Option<i64>, Vec<String>)> {
    for (d, time) in times {
        // Relocation removes the directories of units it invalidates.
        match File::open(&d) {
            Ok(dir) => set_mtime(&dir, time)?,
            Err(e) if e.kind() == NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let root = dir.canonicalize()?;
    let (mut hit_exact, mut hit_sec, mut newest) = (HashSet::new(), HashSet::new(), None::<i64>);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in read_dir(&d)? {
            let path = e?.path();
            // Only the root's sidecar is metadata; a nested file of that name is an output.
            if d == dir && path.file_name().is_some_and(|n| n == CACHE_META_FILE) {
                continue;
            }
            let lmeta = path.symlink_metadata()?;
            if lmeta.is_dir() {
                stack.push(path.clone());
            }
            let meta = if lmeta.is_symlink() {
                match path.metadata() {
                    // The walk reaches a directory inside the cache on its own.
                    Ok(m) if m.is_dir() && path.canonicalize()?.starts_with(&root) => continue,
                    Ok(m) => m,
                    Err(e) if e.kind() == NotFound => continue,
                    Err(e) => return Err(e),
                }
            } else {
                lmeta
            };
            let modified = meta.modified()?;
            if modified >= fresh {
                return Err(IoError::other(format!("cached output {} is not older than this machine's clock", path.display())));
            }
            if !replayed.is_empty() {
                hit_exact.insert(modified);
                if path.file_name().is_some_and(|n| n == ".ninja_log")
                    && let Ok(text) = read_to_string(&path)
                {
                    let v5 = text.lines().next() == Some("# ninja log v5");
                    for line in text.lines().skip(1) {
                        if let Some(Ok(raw)) = line.split('\t').nth(2).map(str::parse::<u64>)
                            && raw > 0
                        {
                            let secs_only = v5 && raw < 1_000_000_000_000;
                            let dur = if secs_only { Duration::from_secs(raw) } else { Duration::from_nanos(raw) };
                            if let Some(at) = UNIX_EPOCH.checked_add(dur) {
                                hit_exact.insert(at);
                                if secs_only {
                                    hit_sec.insert(raw);
                                }
                            }
                        }
                    }
                }
            }
            if let Ok(t) = modified.duration_since(UNIX_EPOCH) {
                let secs = t.as_secs() as i64 + i64::from(t.subsec_nanos() > 0);
                newest = Some(newest.map_or(secs, |cur| cur.max(secs)));
            }
        }
    }
    let ambiguous = replayed
        .iter()
        .filter(|(_, req)| {
            hit_exact.contains(req) || req.duration_since(UNIX_EPOCH).ok().is_some_and(|d| hit_sec.contains(&d.as_secs()))
        })
        .map(|(p, _)| p.clone())
        .collect();
    Ok((newest, ambiguous))
}

/// Verify that every regular file in a forked live mtime cache copy kept its donor's exact mtime.
/// Fails closed if the donor directory is missing/unreadable or any copied file's timestamp drifted.
pub(crate) fn verify_donor_copy_mtimes(copy_dir: &Path, donor_dir: &Path) -> Result<()> {
    let cc = copy_dir.canonicalize().with_context(|| format!("canonicalize live cache copy {}", copy_dir.display()))?;
    let dc = donor_dir.canonicalize().with_context(|| format!("donor cache {} unavailable", donor_dir.display()))?;
    if !dc.is_dir() {
        bail!("donor cache {} is not a directory", donor_dir.display());
    }
    if cc == dc {
        return Ok(());
    }
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in read_dir(cc.join(&rel))? {
            let e = e?;
            let child_rel = if rel.as_os_str().is_empty() { PathBuf::from(e.file_name()) } else { rel.join(e.file_name()) };
            if rel.as_os_str().is_empty() && e.file_name() == CACHE_META_FILE {
                continue;
            }
            let cm = e.path().symlink_metadata()?;
            if cm.is_dir() {
                stack.push(child_rel);
                continue;
            }
            if !cm.is_file() {
                continue;
            }
            let dm = dc
                .join(&child_rel)
                .symlink_metadata()
                .with_context(|| format!("donor missing copied file {}", child_rel.display()))?;
            if !dm.is_file() || cm.modified()? != dm.modified()? {
                bail!("mtime_unavailable: live copy timestamp of {} does not match donor", child_rel.display());
            }
        }
    }
    Ok(())
}

fn git_stdout(root: &Path, sub: LocalGitSubcmd, args: &[&str]) -> Option<String> {
    let out = local_git_cmd(Some(root), sub).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).ok()).flatten()
}

fn safe_git_rev(rev: &str) -> bool {
    !rev.is_empty() && !rev.starts_with('-') && !rev.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Files and links of `rev` in the native Git checkout at `root`.
fn git_tree(root: &Path, rev: &str) -> Option<Listing> {
    if !safe_git_rev(rev) {
        return None;
    }
    let tree = git_stdout(root, LocalGitSubcmd::LsTree, &["-r", "-z", "--end-of-options", rev])?;
    tree.split_terminator('\0')
        .filter_map(|row| {
            let (header, path) = row.split_once('\t')?;
            match header.split_whitespace().collect::<Vec<_>>()[..] {
                [mode, "blob", oid] => Some(GitOid::from_hex(oid).ok().map(|oid| (path.to_owned(), (oid, mode == "120000")))),
                _ => None,
            }
        })
        .collect()
}

fn remove_non_dir(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return fs::remove_dir(path);
        }
    }
    #[cfg(not(windows))]
    let _ = meta;
    fs::remove_file(path)
}

pub(crate) fn remove_path_any(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => match remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == PermissionDenied => {
                make_tree_removable(path);
                Ok(remove_dir_all(path)?)
            }
            Err(e) => Err(e.into()),
        },
        Ok(m) => Ok(remove_non_dir(path, &m)?),
        Err(e) if e.kind() == NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn create_symlink(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let probe =
            if target.is_absolute() { target.to_path_buf() } else { link.parent().unwrap_or(Path::new(".")).join(target) };
        if probe.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(io::Error::new(io::ErrorKind::Unsupported, "symlinks unsupported on this OS"))
    }
}

/// Rename a staged link over the old link atomically. Move a physical directory aside
/// only after staging succeeds, and restore it if publication fails.
pub(crate) fn install_managed_symlink(native_dir: &Path, symlink_path: &Path) -> Result<()> {
    if read_link(symlink_path).ok().as_deref() == Some(native_dir) {
        return Ok(());
    }
    let parent = symlink_path.parent().context("missing cache link parent")?;
    create_dir_all(parent)?;
    match create_symlink(native_dir, symlink_path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    // An attached workspace may be on another filesystem. Rename only within one device.
    #[cfg(unix)]
    let local = {
        use std::os::unix::fs::MetadataExt;
        parent.metadata()?.dev() != native_dir.metadata()?.dev()
    };
    #[cfg(not(unix))]
    let local = true;
    let staged = tmp_sibling(if local { symlink_path } else { native_dir }, "link")?;
    let directory = symlink_path.symlink_metadata()?.is_dir();
    create_symlink(native_dir, &staged)?;
    let result = if directory {
        replace_dir(&staged, symlink_path, |_| Ok(()))
    } else {
        rename(&staged, symlink_path).map_err(Into::into)
    };
    if result.is_err() {
        let _ = remove_file(&staged).or_else(|_| fs::remove_dir(&staged));
    }
    result.with_context(|| format!("link {}", symlink_path.display()))
}

fn unlink_managed_symlinks_in(dir: &Path, line_caches_dir: &Path, depth: usize, removed: &mut usize) -> Result<()> {
    if depth > 4 {
        return Ok(());
    }
    for entry in read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else { continue };
        if meta.is_symlink() {
            if Repo::is_symlink_into_dir(&path, line_caches_dir) {
                match remove_non_dir(&path, &meta) {
                    Ok(()) => *removed += 1,
                    Err(e) if e.kind() == NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        } else if meta.is_dir() {
            unlink_managed_symlinks_in(&path, line_caches_dir, depth + 1, removed)?;
        }
    }
    Ok(())
}

/// The files and links of a revision: path → (blob, whether it is a link).
pub type Listing = BTreeMap<String, (GitOid, bool)>;

/// Where a batch reads revisions: Layr history, or the native Git checkout it restores into.
#[derive(Clone, Copy)]
pub(crate) enum History<'a> {
    Layr(&'a Repo),
    Git(&'a Path),
}

impl History<'_> {
    pub(crate) fn listing(self, commit: &str) -> Result<Listing> {
        match self {
            Self::Layr(repo) => repo.committed_tree(commit),
            Self::Git(root) => git_tree(root, commit).ok_or_else(|| anyhow!(no_history())),
        }
    }

    fn diff(self, from: &str, to: &str) -> Result<HashSet<String>> {
        if from == to {
            return Ok(HashSet::new());
        }
        let paths = match self {
            Self::Layr(repo) => repo.changed_paths_between(from, to)?,
            Self::Git(root) => {
                if !safe_git_rev(from) || !safe_git_rev(to) {
                    None
                } else {
                    git_stdout(
                        root,
                        LocalGitSubcmd::Diff,
                        &["--name-only", "--no-renames", "-z", "--end-of-options", from, to, "--"],
                    )
                    .map(|d| d.split_terminator('\0').map(str::to_owned).collect())
                }
            }
        };
        Ok(paths.ok_or_else(|| anyhow!(no_history()))?.into_iter().collect())
    }
}

fn no_history() -> MtimeUnavailable {
    MtimeUnavailable("cannot verify changed inputs: source history unavailable".into())
}

fn unix_time(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

#[derive(Clone)]
struct RestoredGraph {
    baseline: i64,
    newest: Option<i64>,
    owed: HashSet<String>,
    bump_diff: Option<HashSet<String>>,
    raw_diff: Option<HashSet<String>>,
    bump_mem_dirs: BTreeSet<String>,
    raw_mem_dirs: BTreeSet<String>,
}

#[derive(Clone, Copy)]
enum DiffState {
    Bump,
    Neutral,
    Unchanged,
}

/// The one clock plan of a restore. All restored graphs share one source tree, so each input gets
/// one time that is right for every graph:
/// * L: an input that differs from a graph's commit, is dirty, or carries an obligation of unknown
///   time gets the batch's fresh time: after every restored output, never in the future;
/// * P: an input a graph carries an obligation for gets at least that time, which is already a
///   source time, and goes back to exactly it when nothing needs it newer;
/// * U: any other clean input goes just below the outputs of every graph with the same file.
///
/// Mandatory times (L, P) are written and read back while the graph can still roll back; optional
/// lowering (P, U) runs in `finish`, which then records each graph's evidence once.
#[derive(Clone, Default)]
pub struct RestoreBatch {
    head: Option<String>,
    /// An explicit warm must report a failed restore to the caller.
    pub explicit: bool,
    workspace: Option<LineRecord>,
    fresh: Option<SystemTime>,
    /// Inputs whose entries may differ from HEAD: fresh, with every directory above them.
    dirty: Vec<String>,
    /// Untracked names: the directories above them get the fresh time; they keep their own.
    untracked: Vec<String>,
    listings: BTreeMap<String, Listing>,
    /// Paths changed between each restored graph's commit and HEAD.
    diffs: BTreeMap<String, HashSet<String>>,
    /// Clean committed files, their mtime, and optional `FileStatKey` pin (in Git mode), from the one scan of the checkout.
    clean: Option<Vec<CleanFile>>,
    /// Clean committed subdirectories (sorted ascending so `.rev()` is deepest-first) and their mtimes.
    clean_dirs: Option<Vec<(String, SystemTime)>>,
    /// The time of every file of a freshly mounted lower layer.
    lower: Option<i64>,
    live_floor: Option<i64>,
    /// L inputs and the time each was given (`None`: none could be).
    bumped: BTreeMap<String, Option<SystemTime>>,
    /// Directories bumped to `fresh` in `prepare` or `settle_outputs`.
    bumped_dirs: BTreeMap<String, SystemTime>,
    /// L inputs that are never lowered: dirty, edited, link targets, and changed for a live graph.
    fixed: HashSet<String>,
    /// Directories that are never lowered: dirty, uncertain, untracked, or ambiguous ancestors.
    fixed_dirs: HashSet<String>,
    /// P of each input.
    replay: BTreeMap<String, SystemTime>,
    /// Latest replayed obligation timestamp propagated to each ancestor directory.
    dir_replay: BTreeMap<String, SystemTime>,
    restored: Vec<RestoredGraph>,
    last_graph: Option<(HashSet<String>, HashSet<String>, HashSet<String>, BTreeSet<String>, BTreeSet<String>)>,
    unbumpable: HashSet<String>,
    /// Changed links whose in-workspace target got the fresh time (Cargo still checks dep-info).
    bumped_links: HashSet<String>,
    /// Evidence `finish` installs in each restored or cold graph.
    stamps: Vec<(PathBuf, CacheOriginMeta)>,
    /// `(before_key, after_key, mode)` for clean files whose mtime `lower()` changed on a pinned fd.
    pub lowered_stats: HashMap<String, (FileStatKey, FileStatKey, u32)>,
}

impl RestoreBatch {
    pub fn for_workspace(line: &LineRecord) -> Self {
        Self { head: line.layer_heads.get("main").cloned(), workspace: Some(line.clone()), ..Default::default() }
    }

    /// Check a mutable checkout once, before the first live copy or saved
    /// graph is installed. A cache miss needs no source walk.
    pub(crate) fn read_workspace(&mut self, repo: &Repo) -> Result<()> {
        if let Some(line) = &self.workspace {
            let changes = repo.workspace_changes_unlocked(line)?;
            self.dirty.extend(changes.into_values().flatten().map(|f| f.path));
            self.workspace = None;
        }
        Ok(())
    }

    pub fn for_snapshot(line: &LineRecord) -> Self {
        Self { head: line.layer_heads.get("main").cloned(), dirty: line.dirty_paths.clone(), ..Default::default() }
    }

    /// The L time of this batch, read once from the clock.
    fn fresh(&mut self) -> SystemTime {
        *self.fresh.get_or_insert_with(SystemTime::now)
    }

    fn load(&mut self, history: History, commit: &str) -> Result<()> {
        if !self.listings.contains_key(commit) {
            self.listings.insert(commit.to_owned(), history.listing(commit)?);
        }
        Ok(())
    }

    /// Write the mandatory times for one graph of `warm` (`None`: a live copy of unknown origin)
    /// in the checkout at `root`. `eff` is the graph's oldest comparison point (`None`: a live copy,
    /// whose checkout is not scanned); `owed` its obligations. Returns the links its adapter must
    /// check: those that could not be given a time, and those that changed or whose target did.
    pub(crate) fn prepare(
        &mut self,
        history: History,
        root: &Path,
        warm: Option<&str>,
        eff: Option<i64>,
        owed: Option<&BTreeMap<String, Stamp>>,
        floor: Option<&InputFloor>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let fresh = self.fresh();
        let head = self.head.clone();
        let (warm, head) = (warm.or(head.as_deref()), head.as_deref());
        let raw_diff = match (warm, head) {
            (Some(w), _) if self.diffs.contains_key(w) => self.diffs[w].clone(),
            (Some(w), Some(h)) => history.diff(w, h)?,
            _ => HashSet::new(),
        };
        if let Some(w) = warm {
            self.diffs.insert(w.to_owned(), raw_diff.clone());
        }
        let owed_paths: HashSet<_> = owed.into_iter().flatten().map(|(p, _)| p.clone()).collect();
        let scoped_floor = floor.filter(|f| f.global.is_none());
        let live_verified = eff.is_none() && floor.is_some();
        if (!raw_diff.is_empty() && scoped_floor.is_some()) || (live_verified && !self.dirty.is_empty()) {
            for commit in warm.iter().chain(&head) {
                self.load(history, commit)?;
            }
        }
        let diff = match scoped_floor {
            Some(f) => {
                let (old_l, new_l) = (warm.and_then(|w| self.listings.get(w)), head.and_then(|h| self.listings.get(h)));
                raw_diff
                    .iter()
                    .filter(|p| {
                        f.for_file(p).is_some()
                            || old_l.and_then(|l| l.get(p.as_str())).is_some_and(|e| e.1)
                            || new_l.and_then(|l| l.get(p.as_str())).is_some_and(|e| e.1)
                    })
                    .cloned()
                    .collect()
            }
            None => raw_diff.clone(),
        };
        // A live fork (`eff == None`) with `floor` verified committed regular files in `warm`'s
        // listing via `capture_obligations`: only those positively verified paths avoid bumping to
        // `fresh`, while uncommitted additions, symlinks, and owed paths remain `uncertain`.
        let mut uncertain = HashSet::new();
        let warm_listing = warm.and_then(|w| self.listings.get(w));
        for p in &self.dirty {
            if live_verified && warm_listing.and_then(|l| l.get(p)).is_some_and(|&(_, is_link)| !is_link) {
                if !owed_paths.contains(p) {
                    self.fixed.insert(p.clone());
                }
            } else {
                uncertain.insert(p.clone());
            }
        }
        let mut owed_times = vec![];
        for (p, &stamp) in owed.into_iter().flatten() {
            if stamp == (0, 0) {
                uncertain.insert(p.clone());
                continue;
            }
            let Some(time) = stamp_to_system_time(stamp) else {
                bail!("invalid obligation timestamp for '{p}'");
            };
            if time > fresh {
                uncertain.insert(p.clone());
            } else if !diff.contains(p) {
                owed_times.push((p, time));
            }
        }
        if let Some(head) = head
            && self.clean.is_none()
            && eff.is_some_and(|eff| self.lower.is_none_or(|ts| ts >= eff))
        {
            self.load(history, head)?;
            let (clean, clean_dirs) = classify_sources(root, &self.listings[head], matches!(history, Git(_)), &mut uncertain);
            self.clean = Some(clean);
            self.clean_dirs = Some(clean_dirs);
        }
        let root_dir = RootDir::open(root)?;
        // P: record every obligation regardless of restore order, and raise to it when not already
        // at `fresh`; `finish` lowers back to `max(P, L_bound)`. A link or missing input becomes uncertain.
        let mut replayed = vec![];
        for (p, time) in owed_times {
            if uncertain.contains(p) {
                continue;
            }
            let timed = match self.bumped.get(p) {
                Some(prev) => prev.is_some(),
                None => match set_regular_file_mtime(&root_dir, Path::new(p), time, None, None) {
                    Ok(set) => matches!(set, Updated(_)),
                    Err(e) if e.kind() == InvalidInput => false,
                    Err(e) => return Err(e).with_context(|| format!("cannot replay the time of '{p}'")),
                },
            };
            if timed {
                raise_time(&mut self.replay, p, time);
                replayed.push(p.as_str());
            } else {
                uncertain.insert(p.clone());
            }
        }
        // Each directory above a replayed input gets the latest P below it, never one of another subtree.
        let mut dir_max = BTreeMap::new();
        for p in replayed {
            for d in ancestors(p) {
                raise_time(&mut dir_max, d, self.replay[p]);
            }
        }
        for (d, &t) in &dir_max {
            raise_time(&mut self.dir_replay, d, t);
        }
        bump_dirs(&root_dir, dir_max)?;
        // L, with every input fixed so far: each graph's adapter checks the links among them.
        let mut relevant: HashSet<_> = uncertain.iter().chain(&diff).chain(self.bumped.keys()).cloned().collect();
        let need_listings = !relevant.is_empty() || !raw_diff.is_empty();
        let (warm, head) = (warm.filter(|_| need_listings), head.filter(|_| need_listings));
        for commit in warm.iter().chain(&head) {
            self.load(history, commit)?;
        }
        let (old, new) = (warm.map(|w| &self.listings[w]), head.map(|h| &self.listings[h]));
        let mem_dirs = old.zip(new).map(|(old, new)| membership_dirs(old, new, &diff)).unwrap_or_default();
        let raw_mem_dirs = if diff.len() == raw_diff.len() {
            mem_dirs.clone()
        } else {
            old.zip(new).map(|(old, new)| membership_dirs(old, new, &raw_diff)).unwrap_or_default()
        };
        self.last_graph = Some((owed_paths, diff, raw_diff, mem_dirs.clone(), raw_mem_dirs));
        let is_source = |rel: &str| new.and_then(|l| l.get(rel)).is_some_and(|e| !e.1);
        // An uncertain path may be a directory whose entries changed: it and every directory above it.
        let fixed_d: BTreeSet<_> = uncertain
            .iter()
            .flat_map(|p| once(p.as_str()).chain(ancestors(p)))
            .chain(self.untracked.iter().flat_map(|p| ancestors(p)))
            .map(str::to_owned)
            .collect();
        let bump_d: BTreeSet<_> = mem_dirs.into_iter().chain(fixed_d.iter().cloned()).collect();
        let (targets, unbumpable, links) = bump_changed(&root_dir, root, &relevant, bump_d.iter().cloned(), fresh, is_source)?;
        for p in relevant.iter().chain(&targets) {
            self.bumped.insert(p.clone(), (!unbumpable.contains(p)).then_some(fresh));
        }
        for d in bump_d {
            self.bumped_dirs.insert(d, fresh);
        }
        self.fixed.extend(uncertain.into_iter().chain(targets));
        self.fixed_dirs.extend(fixed_d);
        self.unbumpable.extend(unbumpable);
        self.bumped_links.extend(links);
        let (mut unbump, mut links): (Vec<String>, Vec<String>) = (vec![], vec![]);
        for p in relevant.drain() {
            if self.unbumpable.contains(&p) {
                unbump.push(p);
            } else if self.bumped_links.contains(&p) || old.and_then(|l| l.get(&p)).is_some_and(|e| e.1) {
                links.push(p);
            }
        }
        unbump.sort();
        links.sort();
        Ok((unbump, links))
    }

    /// A restored mtime graph: its baseline and newest output second (`None`: no outputs).
    /// Returns how many pending inputs it carries, all replayed.
    pub(crate) fn restored_graph(&mut self, baseline: i64, newest: Option<i64>) -> usize {
        let (owed, bump_diff, raw_diff, bump_mem_dirs, raw_mem_dirs) = self.last_graph.take().map_or_else(
            || (HashSet::new(), None, None, BTreeSet::new(), BTreeSet::new()),
            |(o, bd, rd, bm, rm)| (o, Some(bd), Some(rd), bm, rm),
        );
        let replayed = owed.len();
        self.restored.push(RestoredGraph { baseline, newest, owed, bump_diff, raw_diff, bump_mem_dirs, raw_mem_dirs });
        replayed
    }

    /// Record the evidence for a restored, attached, cold or kept cache: the restored tree's or live
    /// copy's own evidence, checked against its row, or for a cold start the identity selected now.
    /// A degraded restore has unknown history. `finish` installs it next to the outputs once every
    /// source time is final, and gives the same record to the report. A kept directory that this
    /// batch did not relocate keeps its record.
    pub fn include(&mut self, decl: &CacheDecl, report: &mut MaterializeReport) -> Result<()> {
        let evidence = adapter_evidence(&decl.adapter);
        if report.warm_hit
            && self.workspace.is_none()
            && let Some(parent) = Path::new(decl.path.trim_matches('/')).parent().and_then(Path::to_str).filter(|p| !p.is_empty())
            && !self.bumped_dirs.contains_key(parent)
            && let Some(clean_dirs) = &mut self.clean_dirs
            && let Some(entry) = clean_dirs.iter_mut().find(|(d, _)| d == parent)
            && let Some(dir_path) = report.symlink_path.parent()
            && let Ok(mt) = dir_path.symlink_metadata().and_then(|m| m.modified())
        {
            entry.1 = mt;
        }
        if report.preserved {
            self.preserve(Some(&decl.adapter), &report.native_dir, report.baseline_mtime);
        }
        if (report.preserved && (report.relocate_report.is_none() || evidence != Evidence::History))
            || (evidence == Install && report.warm_hit)
        {
            // An install only names its revision in a skip: it publishes by its manager's record.
            report.origin = load_origin(&report.native_dir)?;
            return Ok(());
        }
        // A read-only mount materializes nothing, so it has no graph to record.
        let Some(head) = self.head.clone().filter(|_| evidence == Evidence::History && !report.read_only) else { return Ok(()) };
        let selected = || CacheOriginMeta::selected(&decl.adapter, report.platform.as_ref(), Path::new(&decl.path));
        let meta = if report.warm_hit || report.preserved {
            load_origin(&report.native_dir)?.unwrap_or_default()
        } else if report.cold_fallback {
            selected()
        } else {
            CacheOriginMeta {
                version: ORIGIN_VERSION,
                obligations: Some(BTreeMap::new()),
                source_commit: Some(head),
                ..selected()
            }
        };
        self.stamps.push((report.native_dir.clone(), meta));
        Ok(())
    }

    /// Restore directory times, verify all outputs are strictly older than `fresh`, and upgrade any
    /// replayed obligation whose timestamp equaled an output's timestamp to `fresh`.
    pub(crate) fn settle_outputs(&mut self, dir: &Path, times: Vec<(PathBuf, SystemTime)>, root: &Path) -> Result<Option<i64>> {
        let fresh = self.fresh();
        let (newest, ambiguous) = settle_restored_outputs(dir, times, fresh, &self.replay)?;
        if !ambiguous.is_empty() {
            let root_dir = RootDir::open(root)?;
            let mut dirs = BTreeMap::new();
            for p in &ambiguous {
                self.replay.remove(p);
                self.fixed.insert(p.clone());
                let bumped = matches!(
                    set_regular_file_mtime(&root_dir, Path::new(p), fresh, None, None)
                        .with_context(|| format!("cannot bump ambiguous input '{p}'"))?,
                    Updated(_)
                );
                self.bumped.insert(p.clone(), bumped.then_some(fresh));
                for d in ancestors(p) {
                    dirs.insert(d.to_owned(), fresh);
                }
            }
            for d in dirs.keys() {
                self.bumped_dirs.insert(d.clone(), fresh);
                self.fixed_dirs.insert(d.clone());
            }
            bump_dirs(&root_dir, dirs)?;
        }
        Ok(newest)
    }

    /// A live graph can be older than HEAD even when its sources are clean.
    /// Keep inputs that may already be newer than its oldest comparison time fresh. Only a
    /// genuinely absent directory or one whose declared and sidecar identities are positively
    /// non-mtime is exempt; unknown, conflicting, pending-obligation, or unreadable siblings
    /// suppress lowering conservatively. Never trust sidecar `baseline_mtime` as a lower bound.
    pub fn preserve(&mut self, adapter: Option<&str>, dir: &Path, baseline: Option<i64>) {
        match metadata(dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return,
            Err(e) if e.kind() == NotFound => return,
            Err(_) => {
                self.live_floor = Some(0);
                return;
            }
        }
        let (exempt, has_pending) = match load_origin(dir) {
            Ok(meta) => {
                let exempt = match (adapter, &meta) {
                    (Some(a), None) => adapter_known_non_mtime(a),
                    (Some(a), Some(m)) => adapter_known_non_mtime(a) && adapter_known_non_mtime(&m.adapter),
                    (None, Some(m)) => adapter_known_non_mtime(&m.adapter),
                    (None, None) => false,
                };
                let has_pending = meta.as_ref().is_some_and(|m| m.obligations.as_ref().is_none_or(|o| !o.is_empty()));
                (exempt, has_pending)
            }
            Err(_) => (false, true),
        };
        if exempt {
            return;
        }
        if has_pending {
            self.live_floor = Some(0);
            return;
        }
        let ts = match baseline.filter(|&t| t > 0) {
            Some(ts) => ts,
            None => match adapter.map_or_else(
                || comparison_floor_stamp(dir, &[]).map(|o| o.map(|s| s.0)),
                |a| adapter_for_name(a).input_floor(dir, None, "").map(|o| o.map(|f| f.min_output.0)),
            ) {
                Ok(None) => return,
                Ok(Some(s)) => s.min(clamp_baseline_mtime(0)),
                Err(_) => 0,
            },
        };
        self.live_floor = Some(self.live_floor.map_or(ts, |old| old.min(ts)));
    }

    /// Lower what may be lowered, then install each graph's identity record (stamped with the
    /// post-lowering filesystem clock reading) and attach it to `reports`.
    pub fn finish(&mut self, root: &Path, reports: &mut [MaterializeReport]) -> Result<()> {
        self.lower(root)?;
        let settled = advance_clock_marker(root);
        for (dir, mut meta) in mem::take(&mut self.stamps) {
            if meta.version == ORIGIN_VERSION && settled.is_some() {
                meta.settled_at = settled;
            }
            meta.save(&dir)?;
            for report in reports.iter_mut().filter(|r| r.native_dir == dir) {
                report.origin = Some(meta.clone());
            }
        }
        Ok(())
    }

    fn lower_target(
        &self,
        path: &str,
        p_time: Option<SystemTime>,
        classify: impl Fn(&RestoredGraph) -> DiffState,
    ) -> Option<SystemTime> {
        let (mut floor, mut upper) = (None::<i64>, self.live_floor);
        for g in &self.restored {
            match classify(g) {
                Bump => {
                    let Some(newest) = g.newest else { continue };
                    floor = floor.max(Some(newest.max(g.baseline)));
                }
                Neutral => {}
                Unchanged => {
                    if !g.owed.contains(path) {
                        upper = Some(upper.map_or(g.baseline, |u| u.min(g.baseline)));
                    }
                }
            }
        }
        if let Some(p_time) = p_time {
            let min_l = floor.map(|l| unix_time(l.saturating_add(2)));
            Some(min_l.map_or(p_time, |l| p_time.max(l)))
        } else {
            let secs =
                upper.map(|u| u.saturating_sub(1)).filter(|&t| t >= 1 && floor.is_none_or(|l| l.saturating_add(2) <= t))?;
            Some(unix_time(secs))
        }
    }

    /// Optional lowering. An input with an obligation goes back to exactly its latest one; any other
    /// clean input to the oldest time that is correct for every restored graph: older than the
    /// outputs of each graph whose commit has the same file, and newer than the outputs of each
    /// graph whose commit has another. When no time meets both, or a live graph may need the input
    /// newer, it keeps its time.
    fn lower(&mut self, root: &Path) -> Result<()> {
        if self.restored.is_empty() {
            return Ok(());
        }
        let Ok(root_dir) = RootDir::open(root) else { return Ok(()) };
        let live = |time: SystemTime| self.live_floor.is_some_and(|ts| time >= unix_time(ts));
        let sparse: Vec<CleanFile>;
        let candidates: &[CleanFile] = match &self.clean {
            Some(clean) => clean,
            None => {
                let mut seen = BTreeMap::new();
                for (rel, t) in &self.bumped {
                    if let Some(t) = t {
                        seen.insert(rel.as_str(), *t);
                    }
                }
                for (rel, &t) in &self.replay {
                    seen.entry(rel.as_str())
                        .or_insert_with(|| root.join(rel).symlink_metadata().and_then(|m| m.modified()).unwrap_or(t));
                }
                sparse = seen.into_iter().map(|(r, t)| (r.to_owned(), t, None)).collect();
                &sparse
            }
        };
        let lowered_rec = Mutex::new(vec![]);
        candidates.par_iter().filter(|(rel, _, _)| !self.fixed.contains(rel)).try_for_each(
            |(rel, orig_time, pin)| -> Result<()> {
                let p_time = self.replay.get(rel).copied();
                let Some(target) = self.lower_target(rel, p_time, |g| {
                    if g.bump_diff.as_ref().is_none_or(|d| d.contains(rel)) {
                        Bump
                    } else if g.raw_diff.as_ref().is_some_and(|d| d.contains(rel)) {
                        Neutral
                    } else {
                        Unchanged
                    }
                }) else {
                    return Ok(());
                };
                let expected =
                    self.bumped.get(rel).copied().flatten().unwrap_or_else(|| p_time.map_or(*orig_time, |p| (*orig_time).max(p)));
                let pre_time = if self.clean.is_none() && self.bumped.contains_key(rel) {
                    self.lower.map_or(*orig_time, unix_time)
                } else {
                    *orig_time
                };
                if live(pre_time) || target >= expected || validate_rel(root, rel).is_err() {
                    return Ok(());
                }
                if let Updated(Some(pair)) =
                    set_regular_file_mtime(&root_dir, Path::new(rel), target, Some(expected), pin.as_ref())
                        .with_context(|| format!("cannot keep the time of '{rel}'"))?
                {
                    lowered_rec.lock().unwrap().push((rel.clone(), pair));
                }
                Ok(())
            },
        )?;
        self.lowered_stats.extend(lowered_rec.into_inner().unwrap());
        // Lower clean tracked subdirectories deepest-first (never workspace root `""`, so APFS
        // directory birth times used by `Repo::directory_id` remain intact).
        if let Some(clean_dirs) = &self.clean_dirs {
            for (dir, orig_time) in clean_dirs.iter().rev() {
                if dir.is_empty() || self.fixed_dirs.contains(dir) || live(*orig_time) {
                    continue;
                }
                let p_time = self.dir_replay.get(dir).copied();
                let Some(target) = self.lower_target(dir, p_time, |g| {
                    if g.bump_mem_dirs.contains(dir) {
                        Bump
                    } else if g.raw_mem_dirs.contains(dir) {
                        Neutral
                    } else {
                        Unchanged
                    }
                }) else {
                    continue;
                };
                let expected = self.bumped_dirs.get(dir).copied().or(p_time).map_or(*orig_time, |t| (*orig_time).max(t));
                if target >= expected || validate_rel(root, dir).is_err() {
                    continue;
                }
                set_dir_mtime(&root_dir, Path::new(dir), target, expected)
                    .with_context(|| format!("cannot keep the time of directory '{dir}'"))?;
            }
        }
        Ok(())
    }
}

fn lock_git_cache(root: &Path) -> Result<File> {
    let git_path = git_stdout(root, LocalGitSubcmd::RevParse, &["--git-path", "layr-git-caches.lock"])
        .ok_or_else(|| anyhow!(no_history()))?;
    let lock_path = root.join(git_path.trim());
    let lock = open_lock_rw(&lock_path)?;
    lock.lock().with_context(|| format!("lock {}", lock_path.display()))?;
    Ok(lock)
}

/// Discover sibling caches in a Git checkout statelessly from `layr.toml` and untracked
/// directories carrying `.layr-cache-meta.json` (recursing boundedly until a sidecar is found).
/// Returns `(siblings, unreadable)` where `unreadable` is true if any untracked subtree could not
/// be inspected or exceeded the scan depth (caller fails closed and suppresses lowering).
fn discover_git_siblings(
    root: &Path,
    cache_norm: &str,
    displaced: Option<&str>,
) -> Result<(BTreeMap<String, Option<String>>, bool)> {
    const MAX_DEPTH: usize = 6;
    fn scan(
        root: &Path,
        rel: &str,
        depth: usize,
        cache_norm: &str,
        displaced: Option<&str>,
        siblings: &mut BTreeMap<String, Option<String>>,
        unreadable: &mut bool,
    ) {
        if rel == cache_norm || displaced.is_some_and(|d| d == rel) {
            return;
        }
        let abs = root.join(rel);
        match abs.join(CACHE_META_FILE).symlink_metadata() {
            Ok(m) if m.is_file() => {
                siblings.entry(rel.to_owned()).or_insert(None);
                return;
            }
            Err(e) if e.kind() == NotFound => {}
            _ => {
                *unreadable = true;
                return;
            }
        }
        let Ok(rd) = read_dir(&abs) else {
            *unreadable = true;
            return;
        };
        for sub in rd {
            let Ok(sub) = sub else {
                *unreadable = true;
                continue;
            };
            let Ok(ft) = sub.file_type() else {
                *unreadable = true;
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let Some(name) = sub.file_name().to_str().map(str::to_owned) else {
                *unreadable = true;
                continue;
            };
            if name == ".git" {
                continue;
            }
            if depth >= MAX_DEPTH {
                *unreadable = true;
                continue;
            }
            scan(root, &format!("{rel}/{name}"), depth + 1, cache_norm, displaced, siblings, unreadable);
        }
    }
    let mut siblings: BTreeMap<String, Option<String>> = BTreeMap::new();
    let cfg = RepoConfig::load(root)?;
    for decl in cfg.caches.into_values() {
        if decl.path.contains('\\') {
            bail!("invalid cache path '{}'", decl.path);
        }
        validate_rel(root, &decl.path)?;
        let p = normalize_repo_path(decl.path.trim_end_matches('/'))?;
        if p.is_empty() || p == "." {
            bail!("invalid cache path '{}'", decl.path);
        }
        siblings.insert(p, Some(decl.adapter));
    }
    let displaced = displaced.map(|d| d.trim_end_matches('/'));
    let mut unreadable = false;
    match git_stdout(root, LocalGitSubcmd::LsFiles, &["--others", "--directory", "-z"]) {
        None => unreadable = true,
        Some(text) => {
            let sidecar_suffix = format!("/{CACHE_META_FILE}");
            for entry in text.split_terminator('\0') {
                if let Some(dir) = entry.strip_suffix('/') {
                    let Ok(norm) = normalize_repo_path(dir) else {
                        unreadable = true;
                        continue;
                    };
                    scan(root, &norm, 1, cache_norm, displaced, &mut siblings, &mut unreadable);
                } else if let Some(parent) = entry.strip_suffix(&sidecar_suffix) {
                    // Partly tracked directories emit individual untracked files, including sidecars.
                    let Ok(norm) = normalize_repo_path(parent) else {
                        unreadable = true;
                        continue;
                    };
                    if norm != cache_norm && displaced.is_none_or(|d| d != norm) {
                        match root.join(entry).symlink_metadata() {
                            Ok(m) if m.is_file() => {
                                siblings.entry(norm).or_insert(None);
                            }
                            Err(e) if e.kind() == NotFound => {}
                            _ => {
                                unreadable = true;
                            }
                        }
                    }
                }
            }
        }
    }
    siblings.remove(cache_norm);
    if let Some(d) = displaced {
        siblings.remove(d);
    }
    Ok((siblings, unreadable))
}

#[allow(clippy::too_many_arguments)]
fn plan_git_workspace_mtimes(
    root: &Path,
    cache: &str,
    displaced: Option<&str>,
    warm: &str,
    head: &str,
    baseline: i64,
    owed: Option<&BTreeMap<String, Stamp>>,
    verify: impl FnOnce(&[String], &[String]) -> Result<()>,
) -> Result<RestoreBatch> {
    let git = |sub, args: &[&str]| git_stdout(root, sub, args).ok_or_else(|| anyhow!(no_history()));
    let cache_norm = normalize_repo_path(cache.trim_end_matches('/'))?;
    let (siblings, unreadable) = discover_git_siblings(root, &cache_norm, displaced)?;
    let status = git(LocalGitSubcmd::Status, &["--porcelain", "--no-renames", "--untracked-files=no", "-z"])?;
    let dirty = status
        .split_terminator('\0')
        .map(|e| e.get(3..).map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(|| anyhow!(no_history()))?;
    let excludes: Vec<_> = [Some(cache_norm.as_str()), displaced.map(|d| d.trim_end_matches('/'))]
        .into_iter()
        .flatten()
        .chain(siblings.keys().map(String::as_str))
        .map(|p| format!(":(exclude,literal){p}"))
        .collect();
    let args: Vec<_> =
        ["--others", "--exclude-standard", "-z", "--"].into_iter().chain(excludes.iter().map(String::as_str)).collect();
    let untracked = git(LocalGitSubcmd::LsFiles, &args)?.split_terminator('\0').map(str::to_owned).collect();
    let mut batch = RestoreBatch { head: Some(head.to_owned()), dirty, untracked, ..Default::default() };
    if unreadable {
        batch.live_floor = Some(0);
    }
    for (sib, cfg_adapter) in &siblings {
        let sib_path = root.join(sib);
        if validate_rel(root, sib).is_err() || sib_path.is_symlink() {
            batch.live_floor = Some(0);
        } else {
            batch.preserve(cfg_adapter.as_deref(), &sib_path, None);
        }
    }
    let (unbumpable, links) = batch.prepare(Git(root), root, Some(warm), Some(baseline), owed, None)?;
    if !unbumpable.is_empty() || !links.is_empty() {
        verify(&unbumpable, &links)?;
    }
    if let Some((_, _, rd, _, rm)) = &batch.last_graph {
        batch.fixed.extend(rd.iter().cloned());
        batch.fixed_dirs.extend(rm.iter().cloned());
    }
    batch.restored_graph(baseline, None);
    Ok(batch)
}

/// Plan the native Git checkout at `root` for one graph of `warm`, without importing its history
/// into Layr. Sibling caches (from `layr.toml` and untracked sidecars) bound lowering so no source
/// goes back below a sibling's outputs.
#[allow(clippy::too_many_arguments)]
pub fn sync_workspace_source_mtimes_from_git(
    root: &Path,
    cache: &str,
    displaced: Option<&str>,
    warm: &str,
    head: &str,
    baseline: i64,
    owed: Option<&BTreeMap<String, Stamp>>,
    verify: impl FnOnce(&[String], &[String]) -> Result<()>,
) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let _lock = lock_git_cache(root)?;
    let mut batch = plan_git_workspace_mtimes(root, cache, displaced, warm, head, baseline, owed, verify)?;
    batch.lower(root)
}

/// Record `time` for `path` unless it already has a later one.
fn raise_time(times: &mut BTreeMap<String, SystemTime>, path: &str, time: SystemTime) {
    times.entry(path.to_owned()).and_modify(|at| *at = (*at).max(time)).or_insert(time);
}

fn ancestors(rel: &str) -> impl Iterator<Item = &str> {
    layr_objects::fsutil::path_ancestors(rel).chain(std::iter::once("").filter(|_| !rel.is_empty()))
}

/// The directories whose entries changed between `old` and `new` for the changed `paths`: the
/// parent of each path added, removed or retyped, and above it each directory added or removed.
/// A path whose content alone changed leaves its directory as it was.
fn membership_dirs(old: &Listing, new: &Listing, paths: &HashSet<String>) -> BTreeSet<String> {
    let has_dir = |l: &Listing, d: &str| {
        l.range(format!("{d}/")..).next().is_some_and(|(k, _)| k.strip_prefix(d).is_some_and(|r| r.starts_with('/')))
    };
    let mut dirs = BTreeSet::new();
    for p in paths {
        if old.get(p).zip(new.get(p)).is_some_and(|(a, b)| a.1 == b.1) {
            continue;
        }
        for d in ancestors(p) {
            if !dirs.insert(d.to_owned()) || d.is_empty() || (has_dir(old, d) && has_dir(new, d)) {
                break;
            }
        }
    }
    dirs
}

type CleanFile = (String, SystemTime, Option<FileStatKey>);

/// Stat committed entries not already marked changed/dirty. In mutable Git checkouts
/// (`verify_blobs`), verify both regular-file content (pinning `FileStatKey` to defeat TOCTOU
/// replacements before lowering) and tracked symlink targets against `oid` so `--assume-unchanged`
/// edits or retargeted symlinks never lower stale inputs.
fn classify_sources(
    root: &Path,
    listing: &Listing,
    verify_blobs: bool,
    changed: &mut HashSet<String>,
) -> (Vec<CleanFile>, Vec<(String, SystemTime)>) {
    // `None`: changed or unreadable. `Some(None)`: a link, which has no time to lower.
    let check = |rel: &str, oid: GitOid, is_link: bool| -> Option<Option<CleanFile>> {
        if !verify_blobs && is_link {
            return Some(None);
        }
        let path = root.join(rel);
        inc(Cost::FilesStat);
        validate_rel(root, rel).ok()?;
        let meta = path.symlink_metadata().ok()?;
        if is_link {
            return (meta.is_symlink() && !crate::inputs::differs_from_head(&path, oid, true)).then_some(None);
        }
        if !meta.is_file() {
            return None;
        }
        if !verify_blobs {
            return Some(Some((rel.to_owned(), meta.modified().ok()?, None)));
        }
        // Pin stat key from the same O_NOFOLLOW fd whose bytes match `oid` to close TOCTOU.
        let mut f = open_nofollow(&path, false, false).ok()?;
        let before = f.metadata().ok().filter(Metadata::is_file)?;
        let mut bytes = vec![];
        io::Read::read_to_end(&mut f, &mut bytes).ok()?;
        if git_hash_with(oid.algo(), GitObjKind::Blob, &bytes) != oid {
            return None;
        }
        let after = f.metadata().ok()?;
        let pin = FileStatKey::of(&after);
        if pin != FileStatKey::of(&before) {
            return None;
        }
        Some(Some((rel.to_owned(), after.modified().ok()?, Some(pin))))
    };
    let entries: Vec<_> = listing.iter().filter(|(rel, _)| !changed.contains(*rel)).collect();
    let results: Vec<_> = entries.par_iter().map(|&(rel, &(oid, is_link))| (rel, check(rel, oid, is_link))).collect();
    let mut clean = vec![];
    for (rel, res) in results {
        match res {
            Some(item) => clean.extend(item),
            None => {
                changed.insert(rel.clone());
            }
        }
    }
    let dirs: BTreeSet<_> = listing.keys().flat_map(|rel| ancestors(rel)).filter(|d| !d.is_empty()).collect();
    let clean_dirs = dirs
        .into_iter()
        .filter_map(|d| {
            validate_rel(root, d).ok()?;
            let meta = root.join(d).symlink_metadata().ok().filter(Metadata::is_dir)?;
            Some((d.to_owned(), meta.modified().ok()?))
        })
        .collect();
    (clean, clean_dirs)
}

/// Resolve a direct relative symlink `rel` strictly inside `root` without following chained
/// symlinks or non-canonical `dir/..` hops (which a later cache restore could redirect).
/// Returns `Ok(None)` for external, dangling, directory, chained, or `dir/..` links.
fn resolve_in_workspace_target(root: &RootDir, rel: &str) -> Result<Option<String>> {
    let raw = match read_link_nofollow(root, Path::new(rel)) {
        Ok(t) => t,
        Err(e) if matches!(e.kind(), NotFound | InvalidInput) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let b = raw.as_os_str().as_encoded_bytes();
    if b.is_empty()
        || b.ends_with(b"/")
        || b.ends_with(b"/.")
        || b == b"."
        || (cfg!(windows) && (b.ends_with(b"\\") || b.ends_with(b"\\.")))
    {
        return Ok(None);
    }
    let mut parts: Vec<_> = Path::new(rel)
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter_map(|c| match c {
            Normal(s) => s.to_str().map(str::to_owned),
            _ => None,
        })
        .collect();
    let mut descended = false;
    for c in raw.components() {
        match c {
            CurDir => {}
            ParentDir if !descended => {
                if parts.pop().is_none() {
                    return Ok(None);
                }
            }
            ParentDir | Component::RootDir | Component::Prefix(_) => return Ok(None),
            Normal(s) => {
                let Some(s) = s.to_str() else { return Ok(None) };
                descended = true;
                parts.push(s.to_owned());
            }
        }
    }
    if parts.is_empty() || parts.iter().any(|p| p == ".git") {
        return Ok(None);
    }
    let next = parts.join("/");
    match open_regular_nofollow(root, Path::new(&next)) {
        Ok(OpenRegular::File(f)) => Ok(f.metadata()?.is_file().then_some(next)),
        Ok(OpenRegular::Symlink | OpenRegular::Skipped) => Ok(None),
        Err(e) if e.kind() == InvalidInput => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Give `time` to every changed regular input older than it, to every tracked in-workspace target
/// of a changed link, and to every existing directory of `dirs`, reading each write back.
/// Returns the targets, the links that could not be given a time (external, dangling, directory,
/// cyclic, untracked, or behind a linked parent), and the links whose target got it.
fn bump_changed(
    root_dir: &RootDir,
    root: &Path,
    changed: &HashSet<String>,
    dirs: impl Iterator<Item = String>,
    time: SystemTime,
    is_source: impl Fn(&str) -> bool,
) -> Result<(Vec<String>, HashSet<String>, HashSet<String>)> {
    let links = Mutex::new(vec![]);
    let unbumpable = Mutex::new(HashSet::new());
    // The root's own entries changed: only `dirs` gives it a time.
    changed.par_iter().filter(|rel| !rel.is_empty()).try_for_each(|rel| -> Result<()> {
        if normalize_repo_path(rel)? != *rel {
            bail!("non-canonical workspace path '{rel}'");
        }
        if Repo::ensure_no_symlink_ancestors(root, rel).is_err() {
            unbumpable.lock().unwrap().insert(rel.clone());
            return Ok(());
        }
        match set_regular_file_mtime(root_dir, Path::new(rel), time, None, None) {
            Ok(Updated(_) | SetMtime::Skipped) => Ok(()),
            Ok(SetMtime::Symlink) => {
                links.lock().unwrap().push(rel.as_str());
                Ok(())
            }
            Err(e) if e.kind() == InvalidInput => {
                unbumpable.lock().unwrap().insert(rel.clone());
                Ok(())
            }
            Err(e) => Err(e).with_context(|| format!("cannot mark changed input '{rel}' newer than cached outputs")),
        }
    })?;
    bump_dirs(root_dir, dirs.map(|d| (d, time)).collect())?;
    let (mut targets, mut bumped_links) = (vec![], HashSet::new());
    let mut unbumpable = unbumpable.into_inner().unwrap();
    for rel in links.into_inner().unwrap() {
        let target = resolve_in_workspace_target(root_dir, rel)?.filter(|t| is_source(t) && validate_rel(root, t).is_ok());
        let res = target.as_ref().map(|t| set_regular_file_mtime(root_dir, Path::new(t), time, None, None));
        match (target, res) {
            (Some(t), Some(Ok(Updated(_)))) => {
                bumped_links.insert(rel.to_owned());
                targets.push(t);
            }
            (Some(t), Some(Err(e))) if e.kind() != InvalidInput => {
                return Err(e).with_context(|| format!("cannot mark '{t}' newer than cached outputs"));
            }
            _ => {
                unbumpable.insert(rel.to_owned());
            }
        }
    }
    Ok((targets, unbumpable, bumped_links))
}

fn open_dir_nofollow(root_dir: &RootDir, rel: &Path) -> IoResult<Option<(File, Metadata)>> {
    let file = match open_regular_nofollow(root_dir, rel) {
        Ok(OpenRegular::File(f)) => f,
        Ok(OpenRegular::Skipped | OpenRegular::Symlink) => return Ok(None),
        Err(e) if e.kind() == InvalidInput => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    Ok(meta.is_dir().then_some((file, meta)))
}

/// A changed entry changes the directory that lists it, and tools that watch a directory compare
/// its time (Ninja directory inputs, Cargo `rerun-if-changed=<dir>`). Each existing directory of
/// `dirs` gets its time once, never an older one.
fn bump_dirs(root_dir: &RootDir, dirs: BTreeMap<String, SystemTime>) -> Result<()> {
    dirs.into_par_iter().try_for_each(|(d, time)| {
        let (dir, meta) = if d.is_empty() {
            let f = root_dir.file()?;
            let m = f.metadata()?;
            (f, m)
        } else {
            let Some(found) = open_dir_nofollow(root_dir, Path::new(&d))? else { return Ok(()) };
            found
        };
        if meta.modified()? < time {
            dir.set_modified(time)?;
        }
        if dir.metadata()?.modified()? < time {
            bail!("cannot mark directory '{d}' newer than cached outputs");
        }
        Ok(())
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SetMtime {
    Updated(Option<(FileStatKey, FileStatKey, u32)>),
    Skipped,
    Symlink,
}

enum OpenRegular {
    File(File),
    Skipped,
    Symlink,
}

/// Pinned workspace root descriptor (`O_NOFOLLOW`) reused across all files in a batch so replacing
/// the workspace root cannot redirect timestamp updates outside the workspace.
#[cfg(unix)]
use std::{
    ffi::{CString, OsString},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::PermissionsExt,
        },
    },
};
#[cfg(unix)]
struct RootDir(OwnedFd);

#[cfg(unix)]
impl RootDir {
    fn open(root: &Path) -> IoResult<Self> {
        let root_c =
            CString::new(root.as_os_str().as_bytes()).map_err(|_| IoError::new(InvalidInput, "root path contains NUL byte"))?;
        // SAFETY: `root_c` is NUL-terminated; returned descriptor is immediately wrapped in `OwnedFd`.
        let fd = unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(IoError::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn file(&self) -> IoResult<File> {
        Ok(self.0.try_clone()?.into())
    }

    fn dir_fd(&self, sub: Option<&OwnedFd>) -> RawFd {
        sub.map_or(self.0.as_raw_fd(), AsRawFd::as_raw_fd)
    }
}

/// Walk all parent directories of `rel` under `root` via `openat(..., O_DIRECTORY | O_NOFOLLOW)`,
/// returning `(parent_dir_fd_or_none_for_root, leaf_component)` or `None` if an ancestor is missing.
#[cfg(unix)]
fn open_parent_dir(root: &RootDir, rel: &Path) -> IoResult<Option<(Option<OwnedFd>, CString)>> {
    let inv = |msg: &str| IoError::new(InvalidInput, msg);
    let mut parts = vec![];
    for c in rel.components() {
        match c {
            Normal(s) if s == ".git" => return Err(inv("path enters .git")),
            Normal(s) => parts.push(CString::new(s.as_bytes()).map_err(|_| inv("path contains NUL byte"))?),
            CurDir => {}
            _ => return Err(inv("invalid workspace relative path")),
        }
    }
    let Some(leaf) = parts.pop() else { return Ok(None) };
    let mut owned_dir = None;
    for parent in parts {
        let dir_fd = root.dir_fd(owned_dir.as_ref());
        // SAFETY: `dir_fd` is a valid directory fd and `parent` is a NUL-terminated single component.
        let fd = unsafe {
            libc::openat(dir_fd, parent.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        };
        if fd < 0 {
            let err = IoError::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(inv("ancestor component is a symbolic link")),
                Some(libc::ENOTDIR) => {
                    let mut st = mem::MaybeUninit::<libc::stat>::uninit();
                    // SAFETY: `dir_fd` is valid, `parent` is NUL-terminated, `st` is writable.
                    let is_link = unsafe {
                        libc::fstatat(dir_fd, parent.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) == 0
                            && (st.assume_init().st_mode & libc::S_IFMT) == libc::S_IFLNK
                    };
                    if is_link { Err(inv("ancestor component is a symbolic link")) } else { Ok(None) }
                }
                _ => Err(err),
            };
        }
        owned_dir = Some(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    Ok(Some((owned_dir, leaf)))
}

#[cfg(unix)]
fn read_link_nofollow(root: &RootDir, rel: &Path) -> IoResult<PathBuf> {
    let Some((owned_dir, leaf)) = open_parent_dir(root, rel)? else { return Err(NotFound.into()) };
    let dir_fd = root.dir_fd(owned_dir.as_ref());
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `dir_fd` is a valid directory fd, `leaf` is NUL-terminated, `buf` is writable.
        let n = unsafe { libc::readlinkat(dir_fd, leaf.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(IoError::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(PathBuf::from(OsString::from_vec(buf)));
        }
        buf.resize(buf.len().saturating_mul(2), 0);
    }
}

/// Pin `rel` under `root` via step-by-step `openat(..., O_NOFOLLOW)` so swapping an ancestor or
/// leaf component cannot escape the workspace or race with the expected-mtime check.
#[cfg(unix)]
fn open_regular_nofollow(root: &RootDir, rel: &Path) -> IoResult<OpenRegular> {
    let Some((owned_dir, leaf)) = open_parent_dir(root, rel)? else { return Ok(OpenRegular::Skipped) };
    let dir_fd = root.dir_fd(owned_dir.as_ref());
    // `O_NONBLOCK` prevents blocking if a FIFO sits at the leaf before `fstat` rejects it.
    // SAFETY: `dir_fd` is a valid directory fd and `leaf` is NUL-terminated.
    let fd =
        unsafe { libc::openat(dir_fd, leaf.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        let err = IoError::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ELOOP) => Ok(OpenRegular::Symlink),
            Some(libc::ENOENT | libc::ENOTDIR) => Ok(OpenRegular::Skipped),
            _ => Err(err),
        };
    }
    // SAFETY: `fd` is a newly opened descriptor owned exclusively by this `File`.
    Ok(OpenRegular::File(unsafe { File::from_raw_fd(fd) }))
}

#[cfg(not(unix))]
struct RootDir(PathBuf);

#[cfg(not(unix))]
impl RootDir {
    fn open(root: &Path) -> IoResult<Self> {
        let _ = open_nofollow(root, false, true)?;
        Ok(Self(root.to_path_buf()))
    }

    fn file(&self) -> IoResult<File> {
        fsutil::open_nofollow_for_mtime(&self.0, true)
    }

    fn walk_path(&self, rel: &Path) -> IoResult<Option<PathBuf>> {
        let inv = |msg: &str| IoError::new(InvalidInput, msg);
        let mut cur = self.0.clone();
        let mut it = rel.components().peekable();
        while let Some(c) = it.next() {
            let s = match c {
                Component::Normal(s) if s == ".git" => return Err(inv("path enters .git")),
                Component::Normal(s) => s,
                Component::CurDir => continue,
                _ => return Err(inv("invalid workspace relative path")),
            };
            cur.push(s);
            if it.peek().is_some() {
                match fsutil::lstat_opt(&cur)? {
                    None => return Ok(None),
                    Some(m) if m.file_type().is_symlink() => return Err(inv("ancestor component is a symbolic link")),
                    Some(m) if !m.is_dir() => return Ok(None),
                    Some(_) => {}
                }
            }
        }
        Ok((cur != self.0).then_some(cur))
    }
}

#[cfg(not(unix))]
fn read_link_nofollow(root: &RootDir, rel: &Path) -> IoResult<PathBuf> {
    let Some(path) = root.walk_path(rel)? else { return Err(NotFound.into()) };
    read_link(path)
}

#[cfg(not(unix))]
fn open_regular_nofollow(root: &RootDir, rel: &Path) -> IoResult<OpenRegular> {
    let Some(path) = root.walk_path(rel)? else { return Ok(OpenRegular::Skipped) };
    let Some(meta) = fsutil::lstat_opt(&path)? else { return Ok(OpenRegular::Skipped) };
    if meta.file_type().is_symlink() {
        return Ok(OpenRegular::Symlink);
    }
    match fsutil::open_nofollow_for_mtime(&path, meta.is_dir()) {
        Ok(f) => Ok(OpenRegular::File(f)),
        Err(e) if e.kind() == InvalidInput => Ok(OpenRegular::Symlink),
        Err(e) if e.kind() == NotFound => Ok(OpenRegular::Skipped),
        Err(e) => Err(e),
    }
}

fn try_lower_mtime(file: &File, current: SystemTime, target: SystemTime, expected: SystemTime) -> IoResult<Option<Metadata>> {
    if current != expected || target >= expected || file.set_modified(target).is_err() {
        return Ok(None);
    }
    let after = file.metadata()?;
    if after.modified()? == target {
        return Ok(Some(after));
    }
    file.set_modified(expected)?;
    if file.metadata()?.modified()? != expected {
        return Err(IoError::other("filesystem did not keep the modification time it had"));
    }
    Ok(None)
}

/// Update a regular file's mtime without following symlinks. Without `expected`, raise it to at
/// least `target` and read it back (mandatory). With it, only lower it from exactly that time
/// (optional): a time the filesystem does not keep exactly goes back to `expected`, and an error
/// means it could not. On Unix, descriptor-relative traversal (`openat(..., O_NOFOLLOW)`, `fstat`,
/// and `futimens` via `File::set_modified`) pins the target inode so ancestor/leaf symlink swaps
/// cannot escape the workspace and read-only (`0444`) files work. Callers (`bump_changed`) resolve
/// symlinks explicitly.
fn set_regular_file_mtime(
    root: &RootDir,
    rel: &Path,
    target: SystemTime,
    expected: Option<SystemTime>,
    pin: Option<&FileStatKey>,
) -> IoResult<SetMtime> {
    let file = match open_regular_nofollow(root, rel)? {
        OpenRegular::File(f) => f,
        OpenRegular::Skipped => return Ok(SetMtime::Skipped),
        OpenRegular::Symlink => return Ok(SetMtime::Symlink),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || pin.is_some_and(|p| FileStatKey::of(&meta) != *p) {
        return Ok(SetMtime::Skipped);
    }
    let current = meta.modified()?;
    let Some(expected) = expected else {
        if current >= target {
            return Ok(Updated(None));
        }
        file.set_modified(target)?;
        if file.metadata()?.modified()? < target {
            return Err(IoError::other("filesystem did not retain the required modification time"));
        }
        return Ok(Updated(None));
    };
    let Some(after) = try_lower_mtime(&file, current, target, expected)? else {
        return Ok(SetMtime::Skipped);
    };
    #[cfg(unix)]
    let mode = PermissionsExt::mode(&after.permissions()) & 0o777;
    #[cfg(not(unix))]
    let mode = 0o644;
    Ok(Updated(Some((FileStatKey::of(&meta), FileStatKey::of(&after), mode))))
}

/// Optionally lower a clean subdirectory's mtime without following symlinks when it still holds
/// `expected`. Restores `expected` if the filesystem does not keep `target` exactly.
fn set_dir_mtime(root: &RootDir, rel: &Path, target: SystemTime, expected: SystemTime) -> IoResult<()> {
    if let Some((dir, meta)) = open_dir_nofollow(root, rel)? {
        try_lower_mtime(&dir, meta.modified()?, target, expected)?;
    }
    Ok(())
}

pub(crate) fn verify_live_install_origin(
    meta: &mut CacheOriginMeta,
    unmarked: bool,
    rel: &Path,
    compute: impl FnOnce() -> Result<StagedInstall>,
) -> Result<()> {
    if !unmarked {
        meta.check_path(rel)?;
        if meta.install_identity.is_none() {
            if meta.lockfile_hash.is_none() {
                bail!("node_modules cache missing recorded lockfile hash");
            }
            bail!("unverified: legacy install lacks v3 install identity");
        }
    }
    let StagedInstall { inputs, self_verified } = compute()?;
    let matched = (meta.graph_path.as_deref() == Some(rel) && meta.install_identity.as_deref() == Some(inputs.v3_id.as_str()))
        || (self_verified
            && rel == Path::new("node_modules")
            && meta.graph_path.is_none()
            && meta.lockfile_hash.as_deref() == Some(inputs.v3_id.as_str()));
    if !unmarked && !matched {
        bail!("unverified: the install does not match its saved lockfile hash");
    }
    meta.version = ORIGIN_VERSION;
    meta.graph_path = Some(rel.to_owned());
    meta.install_identity = Some(inputs.v3_id);
    meta.lockfile_hash = Some(inputs.legacy_id);
    Ok(())
}

#[cfg(all(test, unix))]
impl CacheManager {
    /// Stage `src_dir` through the save gate and record the entry it publishes. `origin` is the
    /// caller's evidence for its outputs.
    pub(crate) fn save_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
        origin: Option<&CacheOriginMeta>,
    ) -> Result<SaveOutcome> {
        let _barrier = repo.pool.lock_gc_shared()?;
        let out = Self::stage_cache(
            repo,
            commit_oid,
            cache_name,
            src_dir,
            adapter,
            platform,
            None,
            None,
            origin,
            None,
            &mut InstallChecks::default(),
        )?;
        if let SaveOutcome::Published(rec) = &out {
            Self::record_entry(repo, rec)?;
        }
        Ok(out)
    }

    /// Save `src_dir` as a clean build of `commit_oid`, past the gate.
    #[cfg(test)]
    pub(crate) fn save_seed(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
    ) -> Result<CacheEntryRecord> {
        let install_ids = if adapter_evidence(adapter) == Install {
            let real = canonicalize(src_dir)?;
            let rel = infer_origin_root(repo, src_dir, &real)?
                .and_then(|root| Some(real.strip_prefix(canonicalize(root).ok()?).ok()?.to_owned()))
                .filter(|rel| !rel.as_os_str().is_empty())
                .context("cannot save node cache without a workspace-relative path")?;
            let root = real.ancestors().nth(rel.components().count()).context("workspace root")?;
            let id = crate::adapters::node::install_identity(&adapter.to_ascii_lowercase(), root, Some(&rel))?;
            Some((id.clone(), id))
        } else {
            None
        };
        let _barrier = repo.pool.lock_gc_shared()?;
        let (rec, _) =
            Self::ingest(repo, commit_oid, cache_name, src_dir, adapter, platform, None, None, install_ids, BTreeMap::new())?;
        Self::record_entry(repo, &rec)?;
        Ok(rec)
    }
}

#[cfg(all(test, unix))]
#[path = "store_tests.rs"]
mod symlink_mtime_tests;
