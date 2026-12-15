//! First-class `Cache` store, `inherit-warm` ancestor lookup, native reflink
//! materialization with managed symlinks, and unified LRU eviction (ADR-0006).

use crate::adapters::{
    adapter_for_name, clamp_baseline_mtime, dir_disk_usage, CacheOriginMeta,
    RelocateContext, RelocateReport, SweepReport, CACHE_META_FILE,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{db::WarmCacheAttach, now_unix, CacheDecl, LineRecord, Repo};
use layr_objects::{
    git_hash, reflink_dir, EntryKind, GitObjKind, GitOid, ObjectId,
    Tree, TreeEntry,
};
use rayon::prelude::*;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use crate::adapters::{adapter_is_mtime_based, PlatformKey};

const UNVERIFIED_TOOLCHAIN: &str = "unverified_toolchain: build system must validate live outputs";

fn cache_entry_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CacheEntryRecord> {
    let tid_s: String = r.get(5)?;
    let tree_id = ObjectId::from_hex(&tid_s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, e.into_boxed_dyn_error())
    })?;
    Ok(CacheEntryRecord {
        commit_oid: r.get(0)?,
        cache_name: r.get(1)?,
        os: r.get(2)?,
        arch: r.get(3)?,
        toolchain: r.get(4)?,
        tree_id,
        baseline_mtime: r.get(6)?,
        bytes: r.get::<_, i64>(7)?.max(0) as u64,
        created_at: r.get(8)?,
        last_used_at: r.get(9)?,
    })
}

/// Relocate a warm native cache directory into `workspace_root`, optionally reading/writing
/// `CacheOriginMeta` and cleaning `native_dir` to an empty directory on relocation error.
pub fn relocate_warm_native_dir(
    native_dir: &Path,
    workspace_root: &Path,
    cache_rel_path: &str,
    adapter_name: &str,
    entry_baseline_mtime: i64,
    load_origin: bool,
    save_origin: bool,
) -> Result<(RelocateReport, i64)> {
    let res = relocate_dir(
        native_dir,
        workspace_root,
        cache_rel_path,
        adapter_name,
        entry_baseline_mtime,
        load_origin,
        save_origin,
    );
    if res.is_err() {
        let _ = remove_path_any(native_dir);
        let _ = fs::create_dir_all(native_dir);
    }
    res
}

fn relocate_dir(
    dir: &Path,
    workspace_root: &Path,
    cache_rel_path: &str,
    adapter_name: &str,
    entry_baseline_mtime: i64,
    load_origin: bool,
    save_origin: bool,
) -> Result<(RelocateReport, i64)> {
    let origin = CacheOriginMeta::load(dir)?;
    if let Some(meta) = &origin { meta.check_path(Path::new(cache_rel_path))?; }
    let ctx_origin = origin.as_ref().filter(|_| load_origin);
    let rctx = RelocateContext {
        old_root: ctx_origin.and_then(|o| o.origin_root.as_deref()).map(PathBuf::from),
        new_root: workspace_root.to_path_buf(),
        cache_dir: dir.to_path_buf(),
        cache_rel_path: cache_rel_path.to_string(),
        baseline_mtime: ctx_origin.map_or(entry_baseline_mtime, |o| o.baseline_mtime),
    };
    crate::adapters::registry::check_runtime_gate(adapter_name, "relocate", workspace_root)?;
    let rep = adapter_for_name(adapter_name).relocate(&rctx)?;
    let eff_baseline = rep
        .baseline_mtime
        .unwrap_or_else(|| clamp_baseline_mtime(entry_baseline_mtime));
    if save_origin {
        let mut meta = origin.unwrap_or_default();
        meta.origin_root = Some(workspace_root.to_string_lossy().to_string());
        meta.adapter = adapter_name.to_string();
        meta.baseline_mtime = eff_baseline;
        meta.save(dir)?;
    }
    Ok((rep, eff_baseline))
}

/// Prepared native host warm-cache mounts + FUSE baseline mtime state.
pub struct FuseWarmCaches {
    pub baseline_mtime: i64,
    pub bump_paths: Vec<String>,
    pub fail_closed: bool,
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

/// Whether to restore `name` from the store. A fork restores only the caches named with
/// `--mount`; its live copies are kept or rejected regardless of the selection.
pub fn restore_selected(names: &[String], name: &str, fork: bool) -> bool {
    names.iter().any(|n| n == "all" || n == name) || (!fork && names.is_empty())
}

/// Prepare declared warm caches natively on host for a FUSE line or ephemeral FUSE run.
pub fn prepare_fuse_warm_caches(
    repo: &Repo,
    owner_id: &str,
    mount_root: &Path,
    commit_oid: Option<&str>,
    initial_baseline: i64,
) -> Result<FuseWarmCaches> {
    prepare_fuse_caches(repo, owner_id, mount_root, commit_oid, initial_baseline, &[], None)
}

pub fn prepare_fuse_caches(
    repo: &Repo, owner_id: &str, mount_root: &Path, commit_oid: Option<&str>,
    initial_baseline: i64, names: &[String], source: Option<&LineRecord>,
) -> Result<FuseWarmCaches> {
    let mut out = FuseWarmCaches {
        baseline_mtime: initial_baseline,
        bump_paths: Vec::new(),
        fail_closed: false,
        managed_links: BTreeMap::new(),
        cache_dirs: Vec::new(),
        reports: Vec::new(),
        batch: RestoreBatch::default(),
        fork: source.is_some(),
        deferred_sources: BTreeMap::new(),
    };
    let Some(cid) = commit_oid else { return Ok(out) };
    if let Some(commit) = repo.get_commit(cid)? {
        out.baseline_mtime = commit.timestamp.min(now_unix().saturating_sub(3));
    }
    let rcfg = match source {
        Some(line) => repo.load_effective_config(Some(Path::new(&line.path)))?,
        None => repo.load_effective_config_at_commit(Some(cid))?,
    };
    for (cname, decl) in &rcfg.caches {
        let selected = restore_selected(names, cname, source.is_some());
        Repo::validate_workspace_rel_path(mount_root, &decl.path)?;
        let adapter = adapter_for_name(&decl.adapter);
        if selected && adapter.uses_mtime() {
            // The checkout selects the toolchain *after* mount. Bound lower
            // mtimes by all candidate snapshots so an older hit need not read
            // or copy up every unchanged source through the mounted filesystem.
            let oldest: Option<i64> = repo.db.read(|conn| Ok(conn.query_row(
                "SELECT MIN(baseline_mtime) FROM cache_entries WHERE cache_name IN (?1,?2) AND baseline_mtime > 0",
                params![cname, decl.path], |row| row.get(0),
            )?))?;
            if let Some(ts) = oldest {
                out.baseline_mtime = out.baseline_mtime.min(clamp_baseline_mtime(ts) - 1);
            }
        }
        // A fork already carries physical directories in its filesystem snapshot.
        // Restore or validate these after mounting, when relative inputs are visible.
        if adapter.in_workspace() {
            let rel = decl.path.trim_end_matches('/');
            if let Some(line) = source {
                let root = PathBuf::from(&line.path);
                Repo::validate_workspace_rel_path(&root, rel)?;
                let parent = cache_native_dir(&repo.project_dir, &line.name, cname, &decl.path);
                let linked = fs::read_link(root.join(rel)).ok().filter(|p| p == &parent);
                if !selected && linked.is_none() && !root.join(rel).symlink_metadata().is_ok_and(|m| m.is_dir()) { continue; }
                out.deferred_sources.insert(cname.clone(), DeferredSource { root, restore: selected, linked });
            } else if !selected {
                continue;
            }
            out.cache_dirs.push((cname.clone(), decl.clone(), mount_root.join(rel)));
            continue;
        }
        let dir = cache_native_dir(&repo.project_dir, owner_id, cname, &decl.path);
        validate_cache_dir(repo, &dir)?;
        let mut from = None;
        if let Some(line) = source {
            let parent = cache_native_dir(&repo.project_dir, &line.name, cname, &decl.path);
            validate_cache_dir(repo, &parent)?;
            let src = Path::new(&line.path);
            if fs::read_link(src.join(&decl.path)).ok().as_ref() == Some(&parent)
                && parent.symlink_metadata().is_ok_and(|m| m.is_dir()) && fs::read_dir(&parent)?.next().is_some()
            {
                fs::create_dir_all(dir.parent().unwrap())?;
                layr_objects::reflink::reflink_workspace(&parent, &dir, &repo.project_dir.join("caches"), Some((src, mount_root)))?;
                from = Some(src);
            }
        }
        if !selected && from.is_none() { continue; }
        out.managed_links.insert(decl.path.clone(), dir.to_string_lossy().to_string());
        out.cache_dirs.push((cname.clone(), decl.clone(), dir.clone()));
        if adapter.needs_workspace() || adapter.uses_mtime() {
            fs::create_dir_all(&dir)?;
            if let Some(src) = from {
                out.deferred_sources.insert(cname.clone(), DeferredSource { root: src.to_owned(), restore: selected, linked: None });
            }
            continue;
        }
        let platform = PlatformKey::for_workspace(&decl.adapter, mount_root);
        let restore = selected.then_some(|batch: &mut RestoreBatch| CacheManager::restore_into_workspace(
            repo, owner_id, mount_root, cname, decl, cid, &platform, direct_unpack_enabled(), false, &[], batch,
        ));
        let live = from.map(|src| (dir.as_path(), src));
        let Some(rep) = CacheManager::adopt_or_restore(repo, owner_id, cname, decl, live, mount_root, &mut out.batch, restore)? else { continue };
        if let Some(eff) = rep.baseline_mtime {
            out.baseline_mtime = out.baseline_mtime.min(eff.saturating_sub(1));
        }
        out.batch.include(decl, &rep);
        out.reports.push(rep);
    }
    Ok(out)
}

impl FuseWarmCaches {
    pub fn finish_line(&mut self, repo: &Repo, line: &LineRecord) -> Result<()> {
        if self.fork { self.batch.workspace = Some(line.clone()); }
        self.finish_mount(repo, &line.name, Path::new(&line.path), line.layer_heads.get("main").map(String::as_str))
    }

    pub fn finish_mount(&mut self, repo: &Repo, owner: &str, root: &Path, head: Option<&str>) -> Result<()> {
        // A fork carries its source line's timestamps. Only a fresh mount
        // guarantees the lower files all have the requested timestamp.
        self.batch.lower = (!self.fork).then_some(self.baseline_mtime);
        self.batch.dirty.append(&mut self.bump_paths);
        self.batch.head = head.map(str::to_owned);
        for (name, decl, dir) in &self.cache_dirs {
            let adapter = adapter_for_name(&decl.adapter);
            if !(adapter.needs_workspace() || adapter.in_workspace() || adapter.uses_mtime()) || self.reports.iter().any(|r| r.cache_name == *name) {
                continue;
            }
            Repo::validate_workspace_rel_path(root, &decl.path)?;
            let live = self.deferred_sources.get(name);
            if let Some(src) = live && let Some(parent) = &src.linked {
                validate_cache_dir(repo, parent)?;
                if parent.is_dir() {
                    fs::create_dir_all(dir.parent().unwrap())?;
                    layr_objects::reflink::reflink_workspace(parent, dir, &repo.project_dir.join("caches"), Some((&src.root, root)))?;
                }
            }
            // A mounted path cannot reflink from the host's unpacked store.
            let direct = adapter.in_workspace() || direct_unpack_enabled();
            let restore = head.filter(|_| live.is_none_or(|src| src.restore)).map(|cid| move |batch: &mut RestoreBatch| {
                CacheManager::restore_into_workspace(repo, owner, root, name, decl, cid,
                    &PlatformKey::for_workspace(&decl.adapter, root), direct, false, &[], batch)
            });
            let live = live.map(|src| (dir.as_path(), src.root.as_path()));
            let Some(rep) = CacheManager::adopt_or_restore(repo, owner, name, decl, live, root, &mut self.batch, restore)? else { continue };
            self.batch.include(decl, &rep);
            self.reports.push(rep);
        }
        self.fail_closed = self.batch.mtime_failed;
        self.batch.finish(root);
        Ok(())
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
    pub tree_id: ObjectId,
    pub baseline_mtime: i64,
    pub bytes: u64,
    pub created_at: i64,
    pub last_used_at: i64,
}

impl CacheEntryRecord {
    pub fn warm_root(&self) -> WarmCacheAttach {
        WarmCacheAttach {
            cache_name: self.cache_name.clone(), os: self.os.clone(), arch: self.arch.clone(),
            toolchain: self.toolchain.clone(), tree_id: self.tree_id,
            baseline_mtime: self.baseline_mtime, bytes: self.bytes,
        }
    }
}

/// Result of materializing a declared cache into a `Line`.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
}

/// Result of running LRU eviction across `cache_entries` and `action_cache`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvictReport {
    pub evicted_cache_entries: usize,
    pub evicted_action_entries: usize,
    pub freed_bytes: u64,
    pub remaining_bytes: u64,
    pub cleaned_unpacked_dirs: usize,
    /// `_unpacked/<tree>` dirs kept because a restore holds their lock.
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
    pub retest_cache_count: usize,
    pub action_cache_bytes: u64,
    pub total_bytes: u64,
    pub unpacked_dir_count: usize,
    pub line_cache_dir_count: usize,
    pub entries: Vec<CacheEntryRecord>,
}

/// High-level manager for Layr v2 build caches (ADR-0006).
pub struct CacheManager;

fn validate_cache_dir(repo: &Repo, dir: &Path) -> Result<()> {
    let rel = dir.strip_prefix(&repo.project_dir)?;
    Repo::validate_workspace_rel_path(&repo.project_dir, &rel.to_string_lossy())?;
    if dir.symlink_metadata().is_ok_and(|m| !m.is_dir()) { bail!("unsafe cache dir {}", dir.display()); }
    Ok(())
}

impl MaterializeReport {
    fn empty(scope: &str, name: &str, native_dir: PathBuf, symlink_path: PathBuf) -> Self {
        Self {
            line_name: scope.to_owned(), cache_name: name.to_owned(), native_dir, symlink_path,
            warm_hit: false, exact_hit: false, inherited_from: None, cold_fallback: false,
            preserved: false, tree_id: None, baseline_mtime: None, relocate_report: None, diagnostic: None,
        }
    }
}

/// Preserve the declared basename for tools resolving paths through managed links.
pub fn cache_native_dir(
    project_dir: &Path,
    scope: &str,
    cache_name: &str,
    decl_path: &str,
) -> PathBuf {
    let safe_name = sanitize_cache_dir_name(cache_name);
    let leaf = Path::new(decl_path.trim_end_matches('/'))
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..");
    let base = project_dir.join("caches").join(scope).join(&safe_name);
    match leaf {
        Some(l) if l != safe_name => base.join(l),
        _ => base,
    }
}

impl CacheManager {
    /// Ingest `src_dir` as a content-addressed cache tree in `repo.pool` and record
    /// the entry in `meta.sqlite` `cache_entries` inside a short WAL transaction.
    pub fn save_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
    ) -> Result<CacheEntryRecord> {
        Self::save_cache_with_origin(repo, commit_oid, cache_name, src_dir, adapter, platform, None)
    }

    /// Ingest `src_dir` as a content-addressed cache tree with an optional explicit
    /// `origin_root` (used by in-place `layr cache save --workspace <dir>`).
    pub fn save_cache_with_origin(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
        explicit_origin_root: Option<&Path>,
    ) -> Result<CacheEntryRecord> {
        let barrier = Repo::snapshot_barrier(&repo.home)?;
        barrier.lock_shared()?;
        let rec = Self::stage_cache(repo, commit_oid, cache_name, src_dir, adapter, platform, explicit_origin_root)?;
        Self::record_entry(repo, &rec)?;
        Ok(rec)
    }

    /// Only a link to this declaration's own backing directory is managed.
    /// This also resolves links made by older graph adapters without moving
    /// the directory out from under a running build.
    pub fn declared_dir(repo: &Repo, root: &Path, scope: Option<&str>, name: &str, decl: &CacheDecl) -> Result<PathBuf> {
        Repo::validate_workspace_rel_path(root, &decl.path)?;
        let dir = root.join(decl.path.trim_end_matches('/'));
        if !dir.is_symlink() { return Ok(dir); }
        if let Some(scope) = scope {
            let backing = cache_native_dir(&repo.project_dir, scope, name, &decl.path);
            if fs::read_link(&dir)? == backing {
                validate_cache_dir(repo, &backing)?;
                return Ok(backing);
            }
        }
        bail!("unsafe cache dir {}", dir.display())
    }

    /// The live copy and its snapshot must carry exactly the same provenance.
    /// Imports from external workspaces keep their source untouched.
    pub fn save_declared(repo: &Repo, root: &Path, scope: Option<&str>, head: &str, name: &str,
                         decl: &CacheDecl, platform: &PlatformKey) -> Result<CacheEntryRecord> {
        let dir = Self::declared_dir(repo, root, scope, name, decl)?;
        let barrier = Repo::snapshot_barrier(&repo.home)?;
        barrier.lock_shared()?;
        let (entry, meta) = Self::ingest(repo, head, name, &dir, &decl.adapter, platform,
            Some(root), Some(Path::new(&decl.path)))?;
        if scope.is_some() && adapter_for_name(&decl.adapter).executable(&decl.adapter).is_some() {
            meta.save(&dir)?;
        }
        Self::record_entry(repo, &entry)?;
        Ok(entry)
    }

    /// Keep a snapshot barrier until the returned tree is published or pinned.
    pub fn stage_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        src_dir: &Path,
        adapter: &str,
        platform: &PlatformKey,
        explicit_origin_root: Option<&Path>,
    ) -> Result<CacheEntryRecord> {
        let rel = explicit_origin_root.and_then(|root| src_dir.strip_prefix(root).ok());
        Ok(Self::ingest(repo, commit_oid, cache_name, src_dir, adapter, platform, explicit_origin_root, rel)?.0)
    }

    fn ingest(repo: &Repo, commit_oid: &str, cache_name: &str, src_dir: &Path,
              adapter: &str, platform: &PlatformKey, explicit_origin_root: Option<&Path>, rel: Option<&Path>)
              -> Result<(CacheEntryRecord, CacheOriginMeta)> {
        let handler = adapter_for_name(adapter);
        if src_dir.is_symlink() { bail!("unsafe cache dir {}", src_dir.display()); }
        CacheOriginMeta::check_save(src_dir, rel, platform)?;
        let graph_path = if handler.in_workspace() {
            let root = explicit_origin_root.context("missing workspace for build graph")?;
            let path = rel.context("cache outside workspace")?;
            Repo::validate_workspace_rel_path(root, path.to_str().context("invalid cache path")?)?;
            Some(path.to_owned())
        } else {
            None
        };
        let real_src = fs::canonicalize(src_dir)
            .with_context(|| format!("cache source directory not found: {}", src_dir.display()))?;
        if !real_src.is_dir() {
            bail!("cache source path is not a directory: {}", src_dir.display());
        }

        let origin_root = match explicit_origin_root {
            Some(root) => {
                let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                Some(canon.to_string_lossy().to_string())
            }
            None => infer_origin_root(repo, src_dir, &real_src)?,
        };
        let mut meta = CacheOriginMeta {
            adapter: adapter.into(), platform: Some(platform.clone()),
            source_commit: handler.uses_mtime().then(|| commit_oid.to_owned()),
            graph_path,
            ..Default::default()
        };
        if let Some(root) = &origin_root {
            handler.capture_inputs(Path::new(root), &mut meta)?;
        }
        meta.origin_root = origin_root;

        // 1. Heavy disk/pool work happens completely outside any SQLite transaction!
        let (raw_tree_id, total_bytes, baseline) = repo
            .pool
            .ingest_cache(&real_src, CACHE_META_FILE, handler.in_workspace())
            .with_context(|| format!("ingest cache dir {}", real_src.display()))?;
        let baseline_mtime = baseline.unwrap_or_else(now_unix);
        meta.baseline_mtime = baseline_mtime;

        // Attach sidecar origin metadata inside the content-addressed root tree so `src_dir`
        // remains untouched on disk while `tree_id` carries origin info across machines/lines.
        let tree_id = attach_origin_meta_to_tree(repo, &raw_tree_id, &meta)?;

        let now = now_unix();
        Ok((CacheEntryRecord {
            commit_oid: commit_oid.to_string(),
            cache_name: cache_name.to_string(),
            os: platform.os.clone(),
            arch: platform.arch.clone(),
            toolchain: platform.toolchain.clone(),
            tree_id,
            baseline_mtime,
            bytes: total_bytes,
            created_at: now,
            last_used_at: now,
        }, meta))
    }

    pub fn record_entry(repo: &Repo, rec: &CacheEntryRecord) -> Result<()> {
        Self::record_entries(repo, std::slice::from_ref(rec))
    }

    pub fn record_entries(repo: &Repo, entries: &[CacheEntryRecord]) -> Result<()> {
        if entries.is_empty() { return Ok(()); }
        repo.db.write(|tx| {
            for rec in entries {
                rec.warm_root().record_tx(tx, &rec.commit_oid, rec.created_at, rec.last_used_at)?;
            }
            Ok(())
        })
    }

    /// Find a warm cache for `(commit_oid, cache_name, platform)`.
    ///
    /// Checks exact `commit_oid` first; if absent, walks commit ancestors via BFS
    /// (`inherit-warm`, ADR-0006) to locate the nearest warm ancestor. Updates `last_used_at`
    /// on hit.
    pub fn find_warm_cache(
        repo: &Repo,
        commit_oid: &str,
        cache_name: &str,
        platform: &PlatformKey,
    ) -> Result<Option<CacheEntryRecord>> {
        if !platform.known() { return Ok(None); }
        let found: Option<CacheEntryRecord> = repo.db.read(|conn| {
            // A cold cache name must not trigger thousands of parent lookups.
            let any: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM cache_entries WHERE cache_name=?1 AND os=?2 AND arch=?3 AND toolchain=?4)",
                params![cache_name, platform.os, platform.arch, platform.toolchain], |r| r.get(0),
            )?;
            if !any { return Ok(None); }
            let mut stmt = conn.prepare(
                "SELECT commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at
                 FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain=?5",
            )?;
            Repo::find_ancestor(conn, commit_oid, 8192, |oid| {
                Ok(stmt.query_row(params![oid, cache_name, platform.os, platform.arch, platform.toolchain],
                    cache_entry_from_row).optional()?)
            })
        })?;

        if let Some(mut rec) = found {
            let now = now_unix();
            if rec.last_used_at == now { return Ok(Some(rec)); }
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE cache_entries SET last_used_at = ?1
                     WHERE commit_oid = ?2 AND cache_name = ?3 AND os = ?4 AND arch = ?5 AND toolchain = ?6",
                    params![now, rec.commit_oid, rec.cache_name, rec.os, rec.arch, rec.toolchain],
                )?;
                Ok(())
            })?;
            rec.last_used_at = now;
            return Ok(Some(rec));
        }

        Ok(None)
    }

    /// Materialize a declared cache directly in the line or via a managed link,
    /// keeping any existing isolated cache on a miss or failed restore.
    pub fn materialize_into_line(
        repo: &Repo,
        line_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
    ) -> Result<MaterializeReport> {
        let line = repo.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let platform = PlatformKey::for_workspace(&cache_decl.adapter, Path::new(&line.path));
        let cache_name = resolve_cache_name(repo, line_name, cache_decl)?;
        Self::restore_line(repo, &line, &cache_name, cache_decl, commit_oid, &platform, direct_unpack_enabled())
    }

    /// Explicit variant of `materialize_into_line` accepting a specific `cache_name` and `PlatformKey`.
    pub fn materialize_into_line_with_platform(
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

    /// Explicit variant of `materialize_into_line_with_platform` with direct-unpack control.
    /// When `direct_unpack` is true and no `_unpacked/<tree_id>` copy already exists, unpacks
    /// straight into the line's staging directory instead of creating an intermediate
    /// `_unpacked/<tree_id>` copy and copying it again on filesystems without reflink support.
    pub fn materialize_into_line_with_options(
        repo: &Repo,
        line_name: &str,
        cache_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
        platform: &PlatformKey,
        direct_unpack: bool,
    ) -> Result<MaterializeReport> {
        let line = repo
            .get_line(line_name)?
            .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        Self::restore_line(repo, &line, cache_name, cache_decl, commit_oid, platform, direct_unpack)
    }

    pub fn restore_declared(repo: &Repo, line: &LineRecord, name: &str, decl: &CacheDecl) -> Result<MaterializeReport> {
        Self::restore_staged(repo, line, name, decl, &[])
    }

    /// The next check in the same gate can use the previous check's private generation.
    pub fn restore_staged(repo: &Repo, line: &LineRecord, name: &str, decl: &CacheDecl,
        staged: &[CacheEntryRecord]) -> Result<MaterializeReport> {
        let mut batch = RestoreBatch::for_workspace(line);
        let report = Self::restore_for_batch(repo, line, name, decl, staged, &mut batch)?;
        batch.include(decl, &report);
        batch.finish(Path::new(&line.path));
        Ok(report)
    }

    /// Validate changed inputs before publishing a graph. Clamp unchanged
    /// inputs only after every declaration has been considered.
    pub fn restore_for_batch(repo: &Repo, line: &LineRecord, name: &str, decl: &CacheDecl,
        staged: &[CacheEntryRecord], batch: &mut RestoreBatch) -> Result<MaterializeReport> {
        let head = line.layer_heads.get("main").ok_or_else(|| anyhow!("line '{}' has no main commit", line.name))?;
        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let platform = PlatformKey::for_workspace(&decl.adapter, root);
        Self::restore_into_workspace(repo, &line.name, root, name, decl, head, &platform, direct_unpack_enabled(), true, staged, batch)
    }

    /// Attach the live copy a fork made at `live.0` from the line at `live.1` if the adapter
    /// accepts it for `to`; otherwise run `restore`, if any. `None` when neither applies.
    pub fn adopt_or_restore(
        repo: &Repo, scope: &str, name: &str, decl: &CacheDecl, live: Option<(&Path, &Path)>, to: &Path,
        batch: &mut RestoreBatch, restore: Option<impl FnOnce(&mut RestoreBatch) -> Result<MaterializeReport>>,
    ) -> Result<Option<MaterializeReport>> {
        let mut note = None;
        if let Some((dir, from)) = live
            && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
            && fs::read_dir(dir)?.next().is_some()
        {
            let rep = Self::adopt_live(repo, scope, name, decl, dir, from, to, batch)?;
            if rep.preserved || restore.is_none() { return Ok(Some(rep)); }
            note = rep.diagnostic;
        }
        let Some(restore) = restore else { return Ok(None) };
        let mut rep = restore(batch)?;
        rep.diagnostic = note.into_iter().chain(rep.diagnostic).reduce(|a, b| format!("{a}; {b}"));
        Ok(Some(rep))
    }

    /// Compute a prefix-grouped slot key (`<scope_prefix>-<commit_hash>`) for an isolated per-line
    /// `run --work` build cache so saving a new commit's slot prunes obsolete commits for the same
    /// `(line_instance, cache_name, no_private)`.
    pub fn work_slot_key(commit_oid: &str, no_private: bool, cache_name: &str) -> (String, String) {
        let mut scope = blake3::Hasher::new();
        scope.update(if no_private { b"1\0" } else { b"0\0" });
        scope.update(cache_name.as_bytes());
        let pfx = scope.finalize().to_hex()[..16].to_string();
        let ch = blake3::hash(commit_oid.as_bytes()).to_hex()[..16].to_string();
        (pfx.clone(), format!("{pfx}-{ch}"))
    }

    /// Restore an isolated per-line `run --work` build cache slot into `ephemeral_line`'s managed
    /// backing directory (mounted as a symlink at `run_root/<decl.path>`), preserving full source
    /// line isolation and marking `prev_dirty ∪ current_dirty` fresh in `batch`.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_work_slot(
        repo: &Repo, src_storage_key: &str, slot_key: &str, ephemeral_line: &LineRecord, name: &str,
        decl: &CacheDecl, commit_oid: &str, run_root: &Path, batch: &mut RestoreBatch,
        accumulated_dirty: &mut std::collections::BTreeSet<String>,
    ) -> Result<Option<MaterializeReport>> {
        let handler = adapter_for_name(&decl.adapter);
        if handler.in_workspace() || !handler.uses_mtime() { return Ok(None); }
        Repo::validate_workspace_rel_path(run_root, &decl.path)?;
        let slots_root = repo.project_dir.join("caches").join(".work-slots").join(src_storage_key);
        let (slot_dir, lock_path) = (slots_root.join(slot_key), slots_root.join(format!("{slot_key}.lock")));
        if !lock_path.exists() { return Ok(None); }
        let lock = fs::OpenOptions::new().read(true).write(true).open(&lock_path)?;
        lock.lock_shared()?;
        if !fs::symlink_metadata(&slot_dir).is_ok_and(|m| m.is_dir()) { return Ok(None); }
        let Ok(meta_raw) = fs::read(slot_dir.join(".layr-work-slot.json")) else { return Ok(None); };
        let Ok(meta) = serde_json::from_slice::<WorkSlotMeta>(&meta_raw) else { return Ok(None); };
        let platform = PlatformKey::for_workspace(&decl.adapter, run_root);
        if meta.commit_oid != commit_oid || !platform.known() || meta.platform != platform { return Ok(None); }
        let backing = cache_native_dir(&repo.project_dir, &ephemeral_line.name, name, &decl.path);
        validate_cache_dir(repo, &backing)?;
        let tmp = tmp_sibling(&backing, "wslot")?;
        let res = (|| -> Result<MaterializeReport> {
            copy_slot_dir_contained(&slot_dir, &tmp, Some(".layr-work-slot.json"))?;
            let (reloc, eff) = relocate_dir(&tmp, run_root, &decl.path, &decl.adapter, meta.baseline_mtime, true, true)?;
            accumulated_dirty.extend(meta.dirty_paths.iter().cloned());
            batch.dirty.extend(meta.dirty_paths);
            batch.prepare(repo, run_root, commit_oid, commit_oid, eff)?;
            if backing.exists() { remove_path_any(&backing)?; }
            fs::rename(&tmp, &backing)?;
            let link = run_root.join(decl.path.trim_end_matches('/'));
            if let Some(p) = link.parent() { fs::create_dir_all(p)?; }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&backing, &link)?;
            let mut rep = MaterializeReport::empty(&ephemeral_line.name, name, backing, link);
            (rep.exact_hit, rep.warm_hit, rep.inherited_from, rep.baseline_mtime, rep.relocate_report) =
                (true, true, Some(commit_oid.to_string()), Some(eff), Some(reloc));
            Ok(rep)
        })();
        if res.is_err() { let _ = remove_path_any(&tmp); }
        Ok(res.ok())
    }

    /// Best-effort publish of a warmed ephemeral `run --work` build cache into its isolated per-line
    /// `.work-slots/<storage_key>/` slot under an exclusive non-blocking lock, pruning stale commit
    /// slots for the same `(line_instance, cache_name, no_private)`.
    #[allow(clippy::too_many_arguments)]
    pub fn save_work_slot(
        repo: &Repo, scope_prefix: &str, slot_key: &str, src_name: &str, src_storage_key: &str,
        commit_oid: &str, decl: &CacheDecl, run_cache: &Path, run_root: &Path,
        dirty_paths: &std::collections::BTreeSet<String>, exit_code: i32,
    ) -> Result<bool> {
        let handler = adapter_for_name(&decl.adapter);
        if handler.in_workspace() || !handler.uses_mtime()
            || (exit_code != 0 && !(exit_code > 0 && exit_code < 128 && handler.allows_partial_work_cache()))
        {
            return Ok(false);
        }
        let Some(cur_src) = repo.get_line(src_name)? else { return Ok(false); };
        if cur_src.storage_key() != src_storage_key || cur_src.layer_heads.get("main").map(String::as_str) != Some(commit_oid)
            || !fs::symlink_metadata(run_cache).is_ok_and(|m| m.is_dir()) || fs::read_dir(run_cache)?.next().is_none()
        {
            return Ok(false);
        }
        let platform = PlatformKey::for_workspace(&decl.adapter, run_root);
        if !platform.known() { return Ok(false); }
        CacheOriginMeta::check_save(run_cache, None, &platform)?;
        let slots_root = repo.project_dir.join("caches").join(".work-slots").join(src_storage_key);
        fs::create_dir_all(&slots_root)?;
        let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(slots_root.join(format!("{slot_key}.lock")))?;
        if lock.try_lock().is_err() { return Ok(false); }
        let slot_dir = slots_root.join(slot_key);
        let tmp = tmp_sibling(&slot_dir, "save")?;
        let res = (|| -> Result<()> {
            copy_slot_dir_contained(run_cache, &tmp, Some(".layr-work-slot.json"))?;
            let baseline_mtime = oldest_mtime(&tmp).unwrap_or_else(now_unix);
            let mut origin = CacheOriginMeta::load(&tmp)?.unwrap_or_default();
            origin.origin_root = Some(run_root.to_string_lossy().into_owned());
            origin.source_commit = Some(commit_oid.to_string());
            origin.platform = Some(platform.clone());
            origin.baseline_mtime = baseline_mtime;
            handler.capture_inputs(run_root, &mut origin)?;
            origin.save(&tmp)?;
            let slot_meta = WorkSlotMeta {
                commit_oid: commit_oid.to_string(), platform, dirty_paths: dirty_paths.iter().cloned().collect(), baseline_mtime,
            };
            fs::write(tmp.join(".layr-work-slot.json"), serde_json::to_vec(&slot_meta)?)?;
            let old = slot_dir.exists().then(|| tmp_sibling(&slot_dir, "old")).transpose()?;
            if let Some(ref old_dir) = old { fs::rename(&slot_dir, old_dir)?; }
            if let Err(e) = fs::rename(&tmp, &slot_dir) {
                if let Some(ref old_dir) = old { fs::rename(old_dir, &slot_dir)?; }
                return Err(e.into());
            }
            if let Some(old_dir) = old { let _ = remove_path_any(&old_dir); }
            let prefix_dash = format!("{scope_prefix}-");
            if let Ok(rd) = fs::read_dir(&slots_root) {
                for e in rd.flatten() {
                    let fname = e.file_name().to_string_lossy().into_owned();
                    let stem = fname.strip_suffix(".lock").unwrap_or(&fname);
                    if stem.starts_with(&prefix_dash) && stem != slot_key { let _ = remove_path_any(&e.path()); }
                }
            }
            Ok(())
        })();
        if res.is_err() { let _ = remove_path_any(&tmp); }
        res.map(|()| true)
    }

    /// Check a live copy at `dir` with the declared adapter as if it had been saved in `from`,
    /// relocating it in place for `to`. Its oldest output is the baseline, so a source edited
    /// after any output stays newer than every clamped output. A rejected copy is moved to
    /// a unique sibling outside the workspace and is never attached.
    fn adopt_live(
        repo: &Repo, scope: &str, name: &str, decl: &CacheDecl, dir: &Path, from: &Path, to: &Path, batch: &mut RestoreBatch,
    ) -> Result<MaterializeReport> {
        let handler = adapter_for_name(&decl.adapter);
        if handler.uses_mtime() { batch.read_workspace(repo)?; }
        let backing = cache_native_dir(&repo.project_dir, scope, name, &decl.path);
        validate_cache_dir(repo, &backing)?;
        let mut rep = MaterializeReport::empty(scope, name, dir.into(), to.join(decl.path.trim_end_matches('/')));
        let res = (|| {
            let mut meta = CacheOriginMeta::load(dir)?.unwrap_or_default();
            if let Some(saved) = &meta.platform {
                let current = PlatformKey::for_workspace(&decl.adapter, to);
                if !current.known() || saved != &current {
                    bail!("toolchain_changed: incompatible live build");
                }
            } else if handler.executable(&decl.adapter).is_some() {
                rep.diagnostic = Some(UNVERIFIED_TOOLCHAIN.into());
            }
            if handler.uses_mtime() {
                batch.prepare_live(repo, to, meta.source_commit.as_deref())
                    .context("mtime_unavailable: cannot verify changed inputs. Rebuild required")?;
            }
            meta.origin_root = Some(from.to_string_lossy().into_owned());
            meta.baseline_mtime = oldest_mtime(dir).unwrap_or_else(now_unix);
            handler.capture_inputs(from, &mut meta)?;
            meta.save(dir)?;
            relocate_dir(dir, to, &decl.path, &decl.adapter, meta.baseline_mtime, true, true)
                .map_err(|err| if err.is::<crate::adapters::FutureOutput>() {
                    err.context("mtime_unavailable: rebuild required")
                } else { err })
        })();
        match res {
            Ok((reloc, eff)) => {
                rep.preserved = true;
                rep.baseline_mtime = Some(eff);
                rep.relocate_report = Some(reloc);
            }
            Err(err) => {
                let kept = tmp_sibling(&backing, "rejected")?;
                if let Err(e) = fs::rename(dir, &kept) {
                    if e.kind() != std::io::ErrorKind::CrossesDevices { return Err(e.into()); }
                    layr_objects::reflink_dir_no_replace(dir, &kept)?;
                    remove_path_any(dir)?;
                }
                if !handler.in_workspace() { rep.native_dir = backing; }
                fs::create_dir_all(&rep.native_dir)?;
                rep.diagnostic = Some(format!("live copy unsafe to attach ({err:#}); kept at {}", kept.display()));
            }
        }
        Ok(rep)
    }

    fn restore_line(repo: &Repo, line: &LineRecord, cache_name: &str, cache_decl: &CacheDecl,
        commit_oid: &str, platform: &PlatformKey, direct_unpack: bool) -> Result<MaterializeReport> {
        let line_name = &line.name;
        let line_root = Path::new(&line.path);
        fs::create_dir_all(line_root)?;
        let mut batch = RestoreBatch::for_workspace(line);
        let rep = Self::restore_into_workspace(
            repo, line_name, line_root, cache_name, cache_decl, commit_oid, platform, direct_unpack, true, &[], &mut batch,
        )?;
        batch.include(cache_decl, &rep);
        batch.finish(line_root);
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
            Repo::validate_workspace_rel_path(workspace_root, &decl.path)?;
        }
        let path = workspace_root.join(decl.path.trim_end_matches('/'));
        let native_dir = if physical {
            let dir = Self::declared_dir(repo, workspace_root, Some(scope), cache_name, decl)?;
            if dir.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                bail!("unsafe cache dir {}", dir.display());
            }
            dir
        } else {
            let dir = cache_native_dir(&repo.project_dir, scope, cache_name, &decl.path);
            validate_cache_dir(repo, &dir)?;
            dir
        };
        let mut rep = MaterializeReport::empty(scope, cache_name, native_dir, path);
        if physical && rep.native_dir.is_dir() && fs::read_dir(&rep.native_dir)?.next().is_some()
            && CacheOriginMeta::load(&rep.native_dir)?.and_then(|m| m.platform).is_none()
        {
            rep.preserved = true;
            rep.diagnostic = Some(UNVERIFIED_TOOLCHAIN.into());
            return Ok(rep);
        }
        let mut warm = staged.iter().find(|r| platform.known() && r.commit_oid == commit_oid && r.cache_name == cache_name
            && r.os == platform.os && r.arch == platform.arch && r.toolchain == platform.toolchain).cloned();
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
            let check_sources = |baseline| {
                if uses_mtime
                    && let Err(err) = batch.prepare(repo, workspace_root, &entry.commit_oid, commit_oid, baseline)
                {
                    blocked = true;
                    return Err(err);
                }
                Ok(())
            };
            match stage_warm_entry(repo, &entry, &rep.native_dir, workspace_root, decl, direct_unpack, check_sources) {
                Ok((reloc, eff_baseline)) => {
                    rep.warm_hit = true;
                    rep.exact_hit = entry.commit_oid == commit_oid;
                    layr_objects::cost::inc(if rep.exact_hit {
                        layr_objects::cost::Cost::CacheHitExact
                    } else {
                        layr_objects::cost::Cost::CacheHitAncestor
                    });
                    rep.inherited_from = Some(entry.commit_oid);
                    rep.tree_id = Some(entry.tree_id);
                    rep.baseline_mtime = Some(eff_baseline);
                    if !reloc.warnings.is_empty() {
                        rep.diagnostic = Some(reloc.warnings.join("; "));
                    }
                    rep.relocate_report = Some(reloc);
                    if link {
                        install_managed_symlink(&rep.native_dir, &rep.symlink_path)?;
                    }
                    return Ok(rep);
                }
                Err(err) if blocked || err.is::<crate::adapters::FutureOutput>() => {
                    batch.mtime_failed = true;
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
            "SELECT EXISTS(SELECT 1 FROM cache_entries WHERE cache_name IN (?1, ?2)
             AND os=?3 AND arch=?4 AND toolchain<>?5)",
            params![cache_name, decl.path, platform.os, platform.arch, platform.toolchain], |r| r.get::<_, bool>(0),
        )?))? {
            rep.diagnostic = Some("toolchain_changed: no compatible entry".into());
        }
        // Any fallthrough past the warm-hit return above is a cache miss (empty,
        // incompatible toolchain, or failed relocation).
        layr_objects::cost::inc(layr_objects::cost::Cost::CacheMiss);

        // Never report an incompatible old build as usable on an explicit
        // warm. A newly forked line has already isolated rejected live copies.
        if link && rep.symlink_path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            // A physical directory can exist before the first managed link.
            // Report the files we actually kept so their timestamps participate.
            rep.native_dir.clone_from(&rep.symlink_path);
            rep.preserved = true;
        }
        if let Some(saved) = CacheOriginMeta::load(&rep.native_dir)?.and_then(|m| m.platform)
            && (!platform.known() || &saved != platform)
        {
            bail!("toolchain_changed: {} is unchanged. Start a clean build before warming it", rep.native_dir.display());
        }
        if rep.preserved { return Ok(rep); }
        rep.preserved = fs::read_dir(&rep.native_dir).is_ok_and(|mut d| d.next().is_some());
        if let Err(err) = fs::create_dir_all(&rep.native_dir) {
            if !physical || err.kind() != std::io::ErrorKind::ReadOnlyFilesystem {
                return Err(err.into());
            }
            // A read-only mount may be inspected without materializing outputs.
            rep.diagnostic = Some("read_only: cache path is not writable".into());
            return Ok(rep);
        }
        if link {
            install_managed_symlink(&rep.native_dir, &rep.symlink_path)?;
        }
        Ok(rep)
    }

    /// Run a cache adapter's `sweep()` against a line's materialized native cache directory.
    pub fn sweep_line_cache(
        repo: &Repo,
        line_name: &str,
        cache_name: &str,
        adapter: &str,
    ) -> Result<SweepReport> {
        Self::sweep_line_cache_path(repo, line_name, cache_name, cache_name, adapter)
    }

    /// Run a cache adapter's `sweep()` for a specific declared cache path.
    pub fn sweep_line_cache_path(
        repo: &Repo,
        line_name: &str,
        cache_name: &str,
        decl_path: &str,
        adapter: &str,
    ) -> Result<SweepReport> {
        let native_dir = cache_native_dir(&repo.project_dir, line_name, cache_name, decl_path);
        if !native_dir.is_dir() {
            return Ok(SweepReport::default());
        }
        let line_root = repo
            .get_line(line_name)?
            .map(|l| PathBuf::from(l.path))
            .filter(|p| p.is_dir())
            .ok_or_else(|| anyhow::anyhow!("line '{line_name}' workspace directory not found"))?;
        crate::adapters::registry::check_runtime_gate(adapter, "sweep", &line_root)?;
        adapter_for_name(adapter).sweep(&native_dir)
    }

    /// Enforce both `max_history_per_cache` (per `(cache_name, os, arch, toolchain)` group)
    /// and global `max_total_bytes` LRU budget across `cache_entries` and `action_cache`.
    /// Also removes orphaned `_unpacked/<tree_id>` directories.
    pub fn evict_lru(
        repo: &Repo,
        max_history_per_cache: usize,
        max_total_bytes: u64,
    ) -> Result<EvictReport> {
        #[derive(Clone)]
        struct CacheRow {
            commit_oid: String,
            cache_name: String,
            os: String,
            arch: String,
            toolchain: String,
            tree_id: String,
            bytes: u64,
            created_at: i64,
            last_used_at: i64,
        }

        #[derive(Clone)]
        struct ActionRow {
            key: String,
            bytes: u64,
            created_at: i64,
            last_used_at: i64,
        }

        enum EvictItem {
            Cache(CacheRow),
            Action(ActionRow),
        }

        impl EvictItem {
            fn last_used_at(&self) -> i64 {
                match self {
                    Self::Cache(r) => r.last_used_at,
                    Self::Action(r) => r.last_used_at,
                }
            }
            fn created_at(&self) -> i64 {
                match self {
                    Self::Cache(r) => r.created_at,
                    Self::Action(r) => r.created_at,
                }
            }
            fn bytes(&self) -> u64 {
                match self {
                    Self::Cache(r) => r.bytes,
                    Self::Action(r) => r.bytes,
                }
            }
        }

        let (cache_rows, action_rows): (Vec<CacheRow>, Vec<ActionRow>) = repo.db.read(|conn| {
            let mut c_out = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT commit_oid, cache_name, os, arch, toolchain, tree_id, bytes, created_at, last_used_at
                     FROM cache_entries",
                )?;
                let rows = stmt.query_map([], |r| {
                    let b: i64 = r.get(6)?;
                    Ok(CacheRow {
                        commit_oid: r.get(0)?,
                        cache_name: r.get(1)?,
                        os: r.get(2)?,
                        arch: r.get(3)?,
                        toolchain: r.get(4)?,
                        tree_id: r.get(5)?,
                        bytes: b.max(0) as u64,
                        created_at: r.get(7)?,
                        last_used_at: r.get(8)?,
                    })
                })?;
                for r in rows {
                    c_out.push(r?);
                }
            }
            let mut a_out = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT key, bytes, created_at, last_used_at FROM action_cache",
                )?;
                let rows = stmt.query_map([], |r| {
                    let b: i64 = r.get(1)?;
                    Ok(ActionRow {
                        key: r.get(0)?,
                        bytes: b.max(0) as u64,
                        created_at: r.get(2)?,
                        last_used_at: r.get(3)?,
                    })
                })?;
                for r in rows {
                    a_out.push(r?);
                }
            }
            Ok((c_out, a_out))
        })?;

        let mut evict_caches: Vec<CacheRow> = Vec::new();
        let mut evict_actions: Vec<ActionRow> = Vec::new();
        let mut surviving_caches: Vec<CacheRow> = Vec::new();

        // Phase 1: Enforce `max_history_per_cache` per (cache_name, os, arch, toolchain)
        let mut groups: BTreeMap<(String, String, String, String), Vec<CacheRow>> = BTreeMap::new();
        for row in cache_rows {
            groups
                .entry((
                    row.cache_name.clone(),
                    row.os.clone(),
                    row.arch.clone(),
                    row.toolchain.clone(),
                ))
                .or_default()
                .push(row);
        }

        for (_group, mut list) in groups {
            list.sort_by(|a, b| {
                b.last_used_at
                    .cmp(&a.last_used_at)
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| b.commit_oid.cmp(&a.commit_oid))
            });
            for (idx, row) in list.into_iter().enumerate() {
                if idx < max_history_per_cache {
                    surviving_caches.push(row);
                } else {
                    evict_caches.push(row);
                }
            }
        }

        // Phase 2: Enforce `max_total_bytes` across remaining cache_entries + action_cache (global LRU)
        let mut total_bytes: u64 = surviving_caches.iter().map(|r| r.bytes).sum::<u64>()
            + action_rows.iter().map(|r| r.bytes).sum::<u64>();

        let mut remaining_tree_ids: HashSet<String> = HashSet::new();

        if total_bytes > max_total_bytes {
            let mut pool_items: Vec<EvictItem> = Vec::with_capacity(surviving_caches.len() + action_rows.len());
            for c in surviving_caches {
                pool_items.push(EvictItem::Cache(c));
            }
            for a in action_rows {
                pool_items.push(EvictItem::Action(a));
            }
            // Oldest-used first
            pool_items.sort_by(|a, b| {
                a.last_used_at()
                    .cmp(&b.last_used_at())
                    .then_with(|| a.created_at().cmp(&b.created_at()))
                    .then_with(|| b.bytes().cmp(&a.bytes()))
            });

            for item in pool_items {
                if total_bytes > max_total_bytes {
                    total_bytes = total_bytes.saturating_sub(item.bytes());
                    match item {
                        EvictItem::Cache(c) => evict_caches.push(c),
                        EvictItem::Action(a) => evict_actions.push(a),
                    }
                } else if let EvictItem::Cache(c) = item {
                    remaining_tree_ids.insert(c.tree_id);
                }
            }
        } else {
            for c in &surviving_caches {
                remaining_tree_ids.insert(c.tree_id.clone());
            }
        }

        let freed_bytes: u64 = evict_caches.iter().map(|r| r.bytes).sum::<u64>()
            + evict_actions.iter().map(|r| r.bytes).sum::<u64>();
        let evicted_cache_entries = evict_caches.len();
        let evicted_action_entries = evict_actions.len();

        // Execute deletions in a single short WAL transaction
        if evicted_cache_entries > 0 || evicted_action_entries > 0 {
            repo.db.write(|tx| {
                for c in &evict_caches {
                    tx.execute(
                        "DELETE FROM cache_entries
                         WHERE commit_oid = ?1 AND cache_name = ?2 AND os = ?3 AND arch = ?4 AND toolchain = ?5",
                        params![c.commit_oid, c.cache_name, c.os, c.arch, c.toolchain],
                    )?;
                }
                for a in &evict_actions {
                    tx.execute("DELETE FROM action_cache WHERE key = ?1", params![a.key])?;
                }
                Ok(())
            })?;
        }

        // Remove orphaned `_unpacked/<tree_id>` directories no longer referenced by any cache_entries row
        let mut cleaned_unpacked_dirs = 0usize;
        let mut in_use_skipped = Vec::new();
        let unpacked_root = repo.project_dir.join("caches").join("_unpacked");
        if unpacked_root.is_dir() {
            if let Ok(entries) = fs::read_dir(&unpacked_root) {
                for e in entries.flatten() {
                    let fname = e.file_name().to_string_lossy().to_string();
                    if fname.starts_with(".tmp-") {
                        continue;
                    }
                    if !remaining_tree_ids.contains(&fname) && e.path().is_dir() {
                        match remove_unpacked_if_unused(repo, &fname) {
                            Ok(true) => cleaned_unpacked_dirs += 1,
                            Ok(false) => in_use_skipped.push(format!("_unpacked/{fname}")),
                            Err(_) => {}
                        }
                    }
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

        // Remove managed symlinks in the line workspace pointing into `line_caches_dir`
        if let Some(line) = repo.get_line(line_name)? {
            let line_root = PathBuf::from(&line.path);
            if line_root.is_dir() {
                unlink_managed_symlinks_in(&line_root, &line_caches_dir, 0, &mut report.removed_symlinks)?;
            }
        }

        if line_caches_dir.is_dir() {
            let (_, bytes) = dir_disk_usage(&line_caches_dir);
            fs::remove_dir_all(&line_caches_dir)
                .with_context(|| format!("remove {}", line_caches_dir.display()))?;
            report.removed_dirs += 1;
            report.freed_bytes += bytes;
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
        let mut report = CleanReport::default();
        let Some(canon_caches) = repo.validated_caches_root() else {
            return Ok(report);
        };

        let referenced = repo.referenced_cache_scopes()?;
        let now = SystemTime::now();

        let is_older_than_grace = |meta: &fs::Metadata| -> bool {
            if grace.is_zero() {
                return true;
            }
            match meta.modified().ok().and_then(|m| now.duration_since(m).ok()) {
                Some(age) => age >= grace,
                None => false,
            }
        };

        let Ok(entries) = fs::read_dir(&canon_caches) else {
            return Ok(report);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "_unpacked" || name.starts_with('.') {
                continue;
            }
            if referenced.contains(&name) {
                continue;
            }
            // `Repo::sweep_orphan_run_state` owns run state. It also checks the run lock and processes.
            if name.starts_with("run-") {
                continue;
            }
            if !is_older_than_grace(&meta) {
                continue;
            }
            let Ok(canon_target) = fs::canonicalize(&path) else {
                continue;
            };
            if canon_target.parent() != Some(canon_caches.as_path())
                || layr_core::dir_contains_project_db(&canon_target)
            {
                continue;
            }
            let (_, bytes) = dir_disk_usage(&canon_target);
            if fs::remove_dir_all(&canon_target).is_ok() {
                report.removed_dirs += 1;
                report.freed_bytes += bytes;
            }
        }
        Ok(report)
    }

    /// Collect unified project cache statistics across `cache_entries`, `action_cache`, and disk dirs.
    pub fn stats(repo: &Repo) -> Result<CacheStats> {
        Self::stats_at(&repo.project_dir, &repo.db)
    }

    /// Read-only cache statistics without opening `ObjectPool` (avoids creating pool directories).
    pub fn stats_at(project_dir: &Path, db: &layr_core::ProjectDb) -> Result<CacheStats> {
        db.read(|conn| Self::stats_with_conn(project_dir, conn))
    }

    /// Read-only cache statistics using an already-opened (possibly read-only probe) SQLite connection.
    pub fn stats_with_conn(project_dir: &Path, conn: &rusqlite::Connection) -> Result<CacheStats> {
        let mut st = CacheStats::default();
        {
            let mut stmt = conn.prepare(
                "SELECT commit_oid, cache_name, os, arch, toolchain, tree_id,
                        baseline_mtime, bytes, created_at, last_used_at
                 FROM cache_entries
                 ORDER BY last_used_at DESC, created_at DESC",
            )?;
            let rows = stmt.query_map([], cache_entry_from_row)?;
            for r in rows {
                let rec = r?;
                st.cache_entry_count += 1;
                st.cache_entry_bytes += rec.bytes;
                st.entries.push(rec);
            }
        }
        {
            let mut stmt = conn.prepare("SELECT key, bytes FROM action_cache")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for r in rows {
                let (key, bytes_i) = r?;
                let bytes = bytes_i.max(0) as u64;
                if key.starts_with("retest:") {
                    st.retest_cache_count += 1;
                } else {
                    st.action_cache_count += 1;
                }
                st.action_cache_bytes += bytes;
            }
        }
        st.total_bytes = st.cache_entry_bytes + st.action_cache_bytes;

        let caches_root = project_dir.join("caches");
        if caches_root.is_dir() {
            if let Ok(entries) = fs::read_dir(&caches_root) {
                for e in entries.flatten() {
                    if !e.path().is_dir() {
                        continue;
                    }
                    let name = e.file_name().to_string_lossy().to_string();
                    if name == "_unpacked" {
                        if let Ok(sub) = fs::read_dir(e.path()) {
                            st.unpacked_dir_count = sub
                                .flatten()
                                .filter(|x| {
                                    x.path().is_dir()
                                        && !x.file_name().to_string_lossy().starts_with(".tmp-")
                                })
                                .count();
                        }
                    } else if !name.starts_with('.') {
                        st.line_cache_dir_count += 1;
                    }
                }
            }
        }

        Ok(st)
    }
}

// =============================================================================
// Internal helpers
// =============================================================================

fn resolve_cache_name(repo: &Repo, line_name: &str, cache_decl: &CacheDecl) -> Result<String> {
    if let Some(line) = repo.get_line(line_name)? {
        let cfg = repo.load_effective_config(Some(Path::new(&line.path)))?;
        for (name, decl) in cfg.caches {
            if decl.path == cache_decl.path {
                return Ok(name);
            }
        }
    }
    Ok(cache_decl.path.clone())
}

fn sanitize_cache_dir_name(name: &str) -> String {
    let trimmed = name.trim_matches('/');
    if trimmed.is_empty() {
        return "cache".to_string();
    }
    if trimmed == "." || trimmed == ".." { return format!("_{trimmed}"); }
    trimmed.replace(['/', '\\'], "__")
}

fn direct_unpack_enabled() -> bool {
    std::env::var("LAYR_CACHE_DIRECT_UNPACK")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
}

/// Unique hidden sibling path of `dir` for staging or swapping (`.tmp-<tag>-<leaf>-<pid>-<ns>`).
#[derive(Serialize, Deserialize)]
struct WorkSlotMeta {
    commit_oid: String,
    platform: PlatformKey,
    dirty_paths: Vec<String>,
    baseline_mtime: i64,
}

/// Clone `src` into fresh `dst` via reflinks while refusing any symlink escaping `src`.
fn copy_slot_dir_contained(src: &Path, dst: &Path, skip_root_file: Option<&str>) -> Result<()> {
    fn walk(cur: &Path, dst: &Path, depth: usize, skip: Option<&str>) -> Result<()> {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(cur)? {
            let entry = entry?;
            let name = entry.file_name();
            if depth == 0 && skip.is_some_and(|s| name == s) { continue; }
            let sp = entry.path();
            let dp = dst.join(&name);
            let ft = entry.file_type()?;
            if ft.is_dir() {
                walk(&sp, &dp, depth + 1, None)?;
            } else if ft.is_file() {
                layr_objects::reflink_file(&sp, &dp)?;
            } else if ft.is_symlink() {
                let target = fs::read_link(&sp)?;
                // Forbid absolute or `..` symlink targets so chained symlinks can never escape the slot.
                if target.is_absolute() || target.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    bail!("unsafe symlink in cache slot: {}", sp.display());
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, &dp)?;
            }
        }
        Ok(())
    }
    if dst.symlink_metadata().is_ok() { bail!("destination already exists: {}", dst.display()); }
    walk(src, dst, 0, skip_root_file)
}

fn tmp_sibling(dir: &Path, tag: &str) -> Result<PathBuf> {
    let parent = dir
        .parent()
        .ok_or_else(|| anyhow!("cache dir has no parent: {}", dir.display()))?;
    fs::create_dir_all(parent)?;
    let leaf = dir.file_name().map(|s| s.to_string_lossy()).unwrap_or_default();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    Ok(parent.join(format!(".tmp-{tag}-{leaf}-{}-{nanos}", std::process::id())))
}

/// Unpack and relocate `entry` in a staging sibling of `native_dir`, then swap it in.
/// On any error the staging copy is removed and `native_dir` is left as it was.
/// Mark an entry as used when a restore starts, so eviction treats it as recent.
fn touch_entry(repo: &Repo, entry: &CacheEntryRecord) -> Result<()> {
    let now = now_unix();
    if entry.last_used_at >= now { return Ok(()); }
    repo.db.write(|tx| {
        tx.execute(
            "UPDATE cache_entries SET last_used_at = MAX(last_used_at, ?1)
             WHERE commit_oid = ?2 AND cache_name = ?3 AND os = ?4 AND arch = ?5 AND toolchain = ?6",
            params![now, entry.commit_oid, entry.cache_name, entry.os, entry.arch, entry.toolchain],
        )?;
        Ok(())
    })
}

fn stage_warm_entry(
    repo: &Repo,
    entry: &CacheEntryRecord,
    native_dir: &Path,
    workspace_root: &Path,
    decl: &CacheDecl,
    direct_unpack: bool,
    check_sources: impl FnOnce(i64) -> Result<()>,
) -> Result<(RelocateReport, i64)> {
    touch_entry(repo, entry)?;
    // Hold the tree for the whole copy so an eviction cannot remove it under us.
    let _lease = lock_unpacked_shared(repo, &entry.tree_id.to_hex())?;
    let staging = tmp_sibling(native_dir, "restore")?;
    let res = (|| {
        let unpacked = repo.project_dir.join("caches/_unpacked").join(entry.tree_id.to_hex());
        if direct_unpack && !unpacked.is_dir() {
            // Single-line CI fast path: avoid writing tens of GB twice on ext4.
            repo.pool
                .checkout_cache_tree(&entry.tree_id, &staging)
                .with_context(|| format!("direct checkout cache tree {}", entry.tree_id))?;
        } else {
            let unpacked = ensure_unpacked_tree(repo, &entry.tree_id)?;
            reflink_dir(&unpacked, &staging)
                .with_context(|| format!("reflink_dir {} -> {}", unpacked.display(), staging.display()))?;
        }
        let relocate = |dir: &Path| {
            let result = relocate_dir(dir, workspace_root, &decl.path, &decl.adapter, entry.baseline_mtime, true, true)?;
            check_sources(result.1)?;
            Ok(result)
        };
        if adapter_for_name(&decl.adapter).in_workspace() {
            // Some build systems validate paths relative to their installed location.
            replace_dir(&staging, native_dir, || relocate(native_dir))
        } else {
            let out = relocate(&staging)?;
            replace_dir(&staging, native_dir, || Ok(out))
        }
    })();
    if res.is_err() {
        let _ = remove_path_any(&staging);
    }
    res
}

/// Keep the old Git build until both relocation and source checks succeed.
/// Some adapters require the final checkout-relative path during validation.
pub fn install_git_cache(
    staged: &Path, root: &Path, path: &str, adapter: &str, baseline: i64, warm: &str, head: &str,
) -> Result<()> {
    let dst = root.join(path);
    replace_dir(staged, &dst, || {
        let (_, effective) = relocate_dir(&dst, root, path, adapter, baseline, true, true)?;
        if adapter_is_mtime_based(adapter) {
            sync_workspace_source_mtimes_from_git(root, warm, head, effective)?;
        }
        Ok(())
    })
}

/// Move `staged` to `dst`, replacing what is there; restores the old `dst` if the move fails.
fn replace_dir<T>(staged: &Path, dst: &Path, validate: impl FnOnce() -> Result<T>) -> Result<T> {
    let old = tmp_sibling(staged, "old")?;
    let had_old = match fs::rename(dst, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("move aside {}", dst.display())),
    };
    if let Err(err) = fs::rename(staged, dst) {
        if had_old {
            let _ = fs::rename(&old, dst);
        }
        return Err(err).with_context(|| format!("publish cache dir {}", dst.display()));
    }
    let result = validate();
    if result.is_err() {
        fs::rename(dst, staged)?;
        if had_old { fs::rename(&old, dst)?; }
    } else if had_old {
        let _ = remove_path_any(&old);
    }
    result
}

/// A lock on `caches/_unpacked/<tree>`. A restore holds it shared while it reads the dir.
/// Eviction holds it exclusive while it removes the dir.
pub struct UnpackedLock(#[allow(dead_code)] fs::File);

/// Take the shared lock for a restore. Waits while an eviction removes the dir.
pub fn lock_unpacked_shared(repo: &Repo, tree_hex: &str) -> Result<UnpackedLock> {
    lock_unpacked(repo, tree_hex, false).map(|l| l.expect("a shared lock waits"))
}

/// Take the exclusive lock for an eviction without waiting. `None` means a restore uses the tree.
fn try_lock_unpacked_exclusive(repo: &Repo, tree_hex: &str) -> Result<Option<UnpackedLock>> {
    lock_unpacked(repo, tree_hex, true)
}

fn unpacked_lock_path(repo: &Repo, tree_hex: &str) -> PathBuf {
    repo.project_dir.join("caches/_unpacked").join(format!("{tree_hex}.lock"))
}

fn lock_unpacked(repo: &Repo, tree_hex: &str, exclusive: bool) -> Result<Option<UnpackedLock>> {
    let path = unpacked_lock_path(repo, tree_hex);
    fs::create_dir_all(path.parent().unwrap())?;
    loop {
        let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        if exclusive {
            match file.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(e)) => return Err(e).with_context(|| format!("lock {}", path.display())),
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

#[cfg(unix)]
fn same_file(file: &fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_: &fs::File, path: &Path) -> bool {
    path.is_file()
}

/// Remove `_unpacked/<tree>` unless a restore holds its lock. Returns false when in use.
fn remove_unpacked_if_unused(repo: &Repo, tree_hex: &str) -> Result<bool> {
    let dir = repo.project_dir.join("caches/_unpacked").join(tree_hex);
    if !dir.is_dir() {
        return Ok(true);
    }
    let Some(_lock) = try_lock_unpacked_exclusive(repo, tree_hex)? else { return Ok(false) };
    fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    let _ = fs::remove_file(unpacked_lock_path(repo, tree_hex));
    Ok(true)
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
    /// `_unpacked/<tree>` dirs kept because a restore uses them.
    pub in_use_skipped: Vec<String>,
    pub freed_bytes: u64,
}

impl CacheManager {
    /// Apply `[caches.<name>] history` and `limit_gb` to the entries of `saved.cache_name`
    /// after `saved` was stored. Never evicts `saved` or an entry used in the last
    /// [`EVICT_PROTECT_RECENT_SECS`]. Other cache names, the action cache and live line
    /// caches are not touched. Pool objects are freed later by `sys gc`.
    pub fn evict_after_save(repo: &Repo, saved: &CacheEntryRecord, history: Option<usize>, limit_gb: Option<u64>) -> Result<SaveEviction> {
        let mut out = SaveEviction::default();
        if history.is_none() && limit_gb.is_none() {
            return Ok(out);
        }
        let rows: Vec<CacheEntryRecord> = repo.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at
                 FROM cache_entries WHERE cache_name = ?1",
            )?;
            let rows = stmt.query_map(params![saved.cache_name], cache_entry_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let now = now_unix();
        let key = |r: &CacheEntryRecord| (r.commit_oid.clone(), r.os.clone(), r.arch.clone(), r.toolchain.clone());
        let protected = |r: &CacheEntryRecord| key(r) == key(saved) || r.last_used_at >= now - EVICT_PROTECT_RECENT_SECS;
        let mut evict: BTreeMap<(String, String, String, String), (&CacheEntryRecord, &'static str)> = BTreeMap::new();
        if let Some(keep) = history {
            let mut groups: BTreeMap<(String, String, String), Vec<&CacheEntryRecord>> = BTreeMap::new();
            for r in &rows {
                groups.entry((r.os.clone(), r.arch.clone(), r.toolchain.clone())).or_default().push(r);
            }
            for list in groups.values_mut() {
                list.sort_by(|a, b| b.last_used_at.cmp(&a.last_used_at)
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| b.commit_oid.cmp(&a.commit_oid)));
                for r in list.iter().skip(keep).filter(|r| !protected(r)) {
                    evict.insert(key(r), (r, "history"));
                }
            }
        }
        if let Some(gb) = limit_gb {
            let limit = gb.saturating_mul(1024 * 1024 * 1024);
            let mut left: Vec<&CacheEntryRecord> = rows.iter().filter(|r| !evict.contains_key(&key(r))).collect();
            let mut total: u64 = left.iter().map(|r| r.bytes).sum();
            left.sort_by(|a, b| a.last_used_at.cmp(&b.last_used_at).then_with(|| a.created_at.cmp(&b.created_at)));
            for r in left {
                if total <= limit { break; }
                if protected(r) { continue; }
                total -= r.bytes;
                evict.insert(key(r), (r, "limit_gb"));
            }
        }
        if evict.is_empty() {
            return Ok(out);
        }
        let trees: HashSet<String> = evict.values().map(|(r, _)| r.tree_id.to_hex()).collect();
        let still_used: HashSet<String> = repo.db.write(|tx| {
            for (r, _) in evict.values() {
                tx.execute(
                    "DELETE FROM cache_entries
                     WHERE commit_oid = ?1 AND cache_name = ?2 AND os = ?3 AND arch = ?4 AND toolchain = ?5",
                    params![r.commit_oid, r.cache_name, r.os, r.arch, r.toolchain],
                )?;
            }
            let mut used = HashSet::new();
            for t in &trees {
                let any: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM cache_entries WHERE tree_id = ?1)", params![t], |r| r.get(0))?;
                if any { used.insert(t.clone()); }
            }
            Ok(used)
        })?;
        for (r, reason) in evict.into_values() {
            out.freed_bytes += r.bytes;
            out.evicted.push(EvictedEntry {
                cache_name: r.cache_name.clone(), commit_oid: r.commit_oid.clone(), os: r.os.clone(),
                arch: r.arch.clone(), toolchain: r.toolchain.clone(), bytes: r.bytes, reason,
            });
        }
        let mut trees: Vec<_> = trees.difference(&still_used).cloned().collect();
        trees.sort();
        for t in trees {
            if !remove_unpacked_if_unused(repo, &t)? {
                out.in_use_skipped.push(format!("_unpacked/{t}"));
            }
        }
        Ok(out)
    }
}

pub fn ensure_unpacked_tree(repo: &Repo, tree_id: &ObjectId) -> Result<PathBuf> {
    let final_dir = repo.project_dir.join("caches/_unpacked").join(tree_id.to_hex());
    if final_dir.is_dir() {
        return Ok(final_dir);
    }
    let tmp_dir = tmp_sibling(&final_dir, "unpack")?;
    if let Err(err) = repo.pool.checkout_cache_tree(tree_id, &tmp_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).with_context(|| format!("checkout cache tree {tree_id}"));
    }

    match fs::rename(&tmp_dir, &final_dir) {
        Ok(()) => Ok(final_dir),
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            if final_dir.is_dir() {
                Ok(final_dir)
            } else {
                Err(err).with_context(|| {
                    format!("publish unpacked cache tree {}", final_dir.display())
                })
            }
        }
    }
}

fn attach_origin_meta_to_tree(
    repo: &Repo,
    raw_tree_id: &ObjectId,
    meta: &CacheOriginMeta,
) -> Result<ObjectId> {
    let raw = repo.pool.get_blob(raw_tree_id)?;
    let mut tree = Tree::decode(&raw)?;
    let meta_bytes = serde_json::to_vec_pretty(meta)?;
    let meta_oid = repo.pool.put_blob(&meta_bytes)?;
    tree.entries.insert(
        CACHE_META_FILE.to_string(),
        TreeEntry {
            name: CACHE_META_FILE.to_string(),
            kind: EntryKind::File,
            mode: 0o644,
            size: meta_bytes.len() as u64,
            mtime: meta.baseline_mtime,
            git_oid: None,
            object_id: Some(meta_oid),
            symlink_target: None,
        },
    );
    let encoded = tree.encode()?;
    repo.pool.put_blob(&encoded)
}

fn infer_origin_root(repo: &Repo, src_dir: &Path, real_src: &Path) -> Result<Option<String>> {
    // 1. Prefer matching an active line path (works even when `src_dir` is `<line>/target` symlink)
    let abs_src = if src_dir.is_absolute() {
        src_dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(src_dir)
    };
    if let Ok(lines) = repo.list_lines() {
        for line in lines {
            let lp = PathBuf::from(&line.path);
            let canon_lp = fs::canonicalize(&lp).unwrap_or_else(|_| lp.clone());
            if abs_src.starts_with(&lp) || abs_src.starts_with(&canon_lp) {
                return Ok(Some(line.path));
            }
            // Also check if `real_src` is `<project_dir>/caches/<line_name>/...`
            let line_cache_root = repo.project_dir.join("caches").join(&line.name);
            let canon_cache_root =
                fs::canonicalize(&line_cache_root).unwrap_or(line_cache_root);
            if real_src.starts_with(&canon_cache_root) {
                return Ok(Some(line.path));
            }
        }
    }

    // 2. Preserve existing sidecar metadata if present
    if let Ok(Some(existing)) = CacheOriginMeta::load(real_src) {
        if existing.origin_root.is_some() {
            return Ok(existing.origin_root);
        }
    }

    // 3. Fallback to parent directory of `src_dir`
    Ok(abs_src.parent().map(|p| p.to_string_lossy().to_string()))
}

/// Newest output time under `dir`, rounded up to whole seconds. `Ok(None)` means no outputs.
/// A restore creates directories, so their times say nothing about the build. Each one gets
/// the time of the newest output: a directory can itself be a Ninja output. A link counts
/// with the time of its target, as build tools read it. An unreadable entry is an error:
/// its age is unknown, so the caller must not treat the graph as old.
fn settle_restored_outputs(dir: &Path) -> std::io::Result<Option<i64>> {
    let root = dir.canonicalize()?;
    let mut newest: Option<i64> = None;
    let mut dirs = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)? {
            let e = e?;
            if e.file_name() == CACHE_META_FILE { continue; }
            let path = e.path();
            let mut meta = path.symlink_metadata()?;
            if meta.is_dir() {
                dirs.push(path.clone());
                stack.push(path);
                continue;
            }
            if meta.is_symlink() {
                meta = match path.metadata() {
                    // The walk reaches a directory inside the cache on its own.
                    Ok(m) if m.is_dir() && path.canonicalize()?.starts_with(&root) => continue,
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
            }
            if let Ok(t) = meta.modified()?.duration_since(UNIX_EPOCH) {
                let secs = t.as_secs() as i64 + i64::from(t.subsec_nanos() > 0);
                newest = Some(newest.map_or(secs, |cur| cur.max(secs)));
            }
        }
    }
    if let Some(secs) = newest {
        let time = UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64);
        for d in dirs {
            fs::File::open(&d)?.set_modified(time)?;
        }
    }
    Ok(newest)
}

/// Oldest live output, ignoring cache metadata.
fn oldest_mtime(dir: &Path) -> Option<i64> {
    fn walk(d: &Path, acc: &mut Option<i64>) {
        let Ok(entries) = fs::read_dir(d) else { return };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if e.file_name() == CACHE_META_FILE { continue; }
            if let Some(secs) = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()) {
                let secs = secs.as_secs() as i64;
                *acc = Some(acc.map_or(secs, |cur| cur.min(secs)));
            }
            if meta.is_dir() {
                walk(&e.path(), acc);
            }
        }
    }
    let mut acc = None;
    walk(dir, &mut acc);
    acc
}

fn remove_path_any(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Rename a staged link over the old link atomically. Move a physical directory aside
/// only after staging succeeds, and restore it if publication fails.
fn install_managed_symlink(native_dir: &Path, symlink_path: &Path) -> Result<()> {
    if fs::read_link(symlink_path).ok().as_deref() == Some(native_dir) { return Ok(()); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, MetadataExt};
        let parent = symlink_path.parent().context("missing cache link parent")?;
        fs::create_dir_all(parent)?;
        match symlink(native_dir, symlink_path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        // An attached workspace may be on another filesystem. Rename only within one device.
        let local = parent.metadata()?.dev() != native_dir.metadata()?.dev();
        let staged = tmp_sibling(if local { symlink_path } else { native_dir }, "link")?;
        let directory = symlink_path.symlink_metadata()?.is_dir();
        symlink(native_dir, &staged)?;
        let result = if directory {
            replace_dir(&staged, symlink_path, || Ok(()))
        } else {
            fs::rename(&staged, symlink_path).map_err(Into::into)
        };
        if result.is_err() { let _ = fs::remove_file(staged); }
        result.with_context(|| format!("link {}", symlink_path.display()))
    }
    #[cfg(not(unix))]
    bail!("managed cache symlinks require Unix")
}

fn unlink_managed_symlinks_in(
    dir: &Path,
    line_caches_dir: &Path,
    depth: usize,
    removed: &mut usize,
) -> Result<()> {
    if depth > 4 {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                if target.starts_with(line_caches_dir) && fs::remove_file(&path).is_ok() {
                    *removed += 1;
                }
            }
        } else if meta.is_dir() {
            unlink_managed_symlinks_in(&path, line_caches_dir, depth + 1, removed)?;
        }
    }
    Ok(())
}

/// Result of synchronizing workspace source `mtime`s against a warm cache's baseline.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceMtimeSyncReport {
    pub unchanged_clamped: usize,
    pub changed_bumped: usize,
    pub fail_closed: bool,
}

type SourcePaths = (Vec<(String, GitOid)>, HashSet<String>);

/// All restored graphs share one source tree. An exact hit must never
/// backdate inputs that changed since another graph's ancestor.
#[derive(Default)]
pub struct RestoreBatch {
    head: Option<String>,
    /// An explicit warm must report a failed restore to the caller.
    pub explicit: bool,
    mtime_failed: bool,
    commits: HashSet<String>,
    changed: HashSet<String>,
    workspace: Option<LineRecord>,
    dirty: Vec<String>,
    clean: Option<Vec<(String, SystemTime)>>,
    baseline: Option<i64>,
    live_floor: Option<i64>,
    lower: Option<i64>,
    /// Paths that must stay newer than every output: dirty, edited, or changed for a live graph.
    fixed: HashSet<String>,
    /// Paths changed between each restored entry's commit and HEAD.
    diffs: BTreeMap<String, HashSet<String>>,
    /// `(entry commit, baseline, newest output second)` of each restored mtime-based cache.
    /// `None` when the cache has no outputs.
    restored: Vec<(String, i64, Option<i64>)>,
    /// Timestamps this batch gave to changed paths.
    bumped: BTreeMap<String, SystemTime>,
    /// Authoritative committed regular source paths keyed by `head`, populated lazily on symlink hits.
    tracked_sources: Option<(String, HashSet<String>)>,
}

impl RestoreBatch {
    pub fn for_workspace(line: &LineRecord) -> Self {
        Self { head: line.layer_heads.get("main").cloned(), workspace: Some(line.clone()), ..Default::default() }
    }

    /// Check a mutable checkout once, before the first live copy or saved
    /// graph is installed. A cache miss needs no source walk.
    fn read_workspace(&mut self, repo: &Repo) -> Result<()> {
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

    /// A rename can replace a source with an older file. Use the same
    /// freshness rule for a copied build and a restored snapshot.
    fn changed_inputs(&self, repo: &Repo, from: Option<&str>, to: Option<&str>) -> Result<HashSet<String>> {
        let mut paths: HashSet<_> = self.dirty.iter().cloned().collect();
        if let (Some(from), Some(to)) = (from, to)
            && from != to && !self.commits.contains(from)
        {
            paths.extend(repo.changed_paths_between(from, to)?.context("missing source history")?);
        }
        Ok(paths)
    }

    fn mark_changed(
        &mut self,
        repo: &Repo,
        root: &Path,
        head: Option<&str>,
        mut paths: HashSet<String>,
        time: SystemTime,
    ) -> Result<()> {
        paths.retain(|p| !self.changed.contains(p));
        let tracked = &mut self.tracked_sources;
        let (_, targets) = bump_changed(root, &paths, time, |rel| {
            let Some(h) = head else { return Ok(false); };
            if tracked.as_ref().is_none_or(|(cached_head, _)| cached_head != h) {
                let set = repo.committed_source_blobs(h)?.into_iter().map(|(p, _)| p).collect();
                *tracked = Some((h.to_owned(), set));
            }
            Ok(tracked.as_ref().is_some_and(|(_, set)| set.contains(rel)))
        })?;
        for p in paths.iter().chain(&targets) {
            self.bumped.insert(p.clone(), time);
        }
        self.fixed.extend(targets.iter().cloned());
        self.changed.extend(paths.into_iter().chain(targets));
        self.dirty.clear();
        Ok(())
    }

    fn prepare_live(&mut self, repo: &Repo, root: &Path, origin: Option<&str>) -> Result<()> {
        let head = self.head.clone();
        let paths = self.changed_inputs(repo, origin, head.as_deref())?;
        self.fixed.extend(paths.iter().cloned());
        self.mark_changed(repo, root, head.as_deref(), paths, SystemTime::now())
    }

    /// Keep the previous directory available for rollback until all mandatory
    /// timestamps for this graph have been applied. Never backdate a source here.
    fn prepare(&mut self, repo: &Repo, root: &Path, warm: &str, head: &str, baseline: i64) -> Result<()> {
        // Fresh FUSE lower files already predate the outputs. No source tree
        // walk, hashing, or copy-up is needed for unchanged paths.
        let scan = self.clean.is_none() && self.lower.is_none_or(|ts| ts >= baseline);
        if !scan && self.commits.contains(warm) {
            if !self.dirty.is_empty() {
                let extra: HashSet<String> = self.dirty.iter().cloned().collect();
                self.fixed.extend(extra.iter().cloned());
                self.mark_changed(repo, root, Some(head), extra, changed_mtime(baseline))?;
            }
            return Ok(());
        }
        let mut fixed: HashSet<String> = self.dirty.iter().cloned().collect();
        let diff = match self.diffs.get(warm) {
            Some(d) => d.clone(),
            None if warm == head => HashSet::new(),
            None => repo.changed_paths_between(warm, head)?.context("missing source history")?.into_iter().collect(),
        };
        self.diffs.insert(warm.to_owned(), diff.clone());
        // Classify every tracked file. A file changed for one cache can be unchanged for another.
        let clean = if scan { Some(classify_sources(root, &repo.committed_source_blobs(head)?, &mut fixed)) } else { None };
        self.fixed.extend(fixed.iter().cloned());
        self.mark_changed(repo, root, Some(head), fixed.into_iter().chain(diff).collect(), changed_mtime(baseline))?;
        if scan { self.clean = clean; }
        Ok(())
    }

    pub fn include(&mut self, decl: &CacheDecl, report: &MaterializeReport) {
        if report.preserved {
            self.preserve(decl, &report.native_dir, report.baseline_mtime);
        } else if let (Some(from), Some(ts)) = (&report.inherited_from, report.baseline_mtime)
            && adapter_is_mtime_based(&decl.adapter)
        {
            self.commits.insert(from.clone());
            self.baseline = Some(self.baseline.map_or(ts, |old| old.min(ts)));
            // The baseline can be the oldest output. A changed input must beat the newest one.
            // An unreadable graph counts as newer than every source, so it rebuilds.
            let newest = settle_restored_outputs(&report.native_dir).unwrap_or(Some(i64::MAX));
            self.restored.push((from.clone(), ts, newest));
        }
    }

    /// A live graph can be older than HEAD even when its sources are clean.
    /// Keep inputs that may already be newer than its oldest output fresh.
    pub fn preserve(&mut self, decl: &CacheDecl, dir: &Path, baseline: Option<i64>) {
        if adapter_is_mtime_based(&decl.adapter)
            && let Some(ts) = baseline.or_else(|| oldest_mtime(dir))
        {
            self.live_floor = Some(self.live_floor.map_or(ts, |old| old.min(ts)));
        }
    }

    /// Give each clean source the oldest time that is correct for every restored cache:
    /// older than the outputs of each cache whose commit has the same file, and newer
    /// than the outputs of each cache whose commit has a different file. When no time
    /// meets both, the file keeps its newer time and the affected caches rebuild.
    pub fn finish(&self, root: &Path) {
        let Some(clean) = &self.clean else { return };
        if self.restored.is_empty() { return; }
        let Ok(root_dir) = RootDir::open(root) else { return };
        clean.par_iter().for_each(|(rel, time)| {
            if self.fixed.contains(rel) { return; }
            let (mut lower, mut upper) = (None::<i64>, self.live_floor);
            for (commit, baseline, newest) in &self.restored {
                if self.diffs.get(commit).is_none_or(|d| d.contains(rel)) {
                    let Some(newest) = newest else { continue };
                    let newest = (*newest).max(*baseline);
                    lower = Some(lower.map_or(newest, |l| l.max(newest)));
                } else {
                    upper = Some(upper.map_or(*baseline, |u| u.min(*baseline)));
                }
            }
            let Some(target) = upper.map(|u| u.saturating_sub(1).max(1)) else { return };
            if lower.is_some_and(|l| l.saturating_add(2) > target) { return; }
            if self.live_floor.is_some_and(|ts| *time >= UNIX_EPOCH + Duration::from_secs(ts.max(0) as u64)) { return; }
            if Repo::validate_workspace_rel_path(root, rel).is_err() { return; }
            let expected = self.bumped.get(rel).copied().unwrap_or(*time);
            let _ = set_regular_file_mtime(&root_dir, Path::new(rel), UNIX_EPOCH + Duration::from_secs(target as u64), Some(expected));
        });
    }
}

/// Inspect a native Git checkout without importing its history into Layr.
pub fn sync_workspace_source_mtimes_from_git(
    root: &Path, warm: &str, head: &str, baseline: i64,
) -> Result<SourceMtimeSyncReport> {
    if baseline <= 0 || !root.is_dir() { return Ok(SourceMtimeSyncReport::default()); }
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").current_dir(root).args(args).output().ok()?;
        out.status.success().then_some(out.stdout)
    };
    let paths = || -> Option<SourcePaths> {
        let mut changed = HashSet::new();
        if warm != head {
            let diff = git(&["diff", "--name-only", "--no-renames", "-z", warm, head])?;
            changed.extend(std::str::from_utf8(&diff).ok()?.split_terminator('\0').map(str::to_owned));
        }
        // Untracked files are never backdated. In particular, the newly installed
        // cache itself can be an untracked directory or a managed symlink.
        let status = git(&["status", "--porcelain", "--no-renames", "--untracked-files=no", "-z"])?;
        for entry in std::str::from_utf8(&status).ok()?.split_terminator('\0') {
            changed.insert(entry.get(3..)?.to_owned());
        }
        let tree = git(&["ls-tree", "-r", "-z", head])?;
        let mut blobs = Vec::new();
        for entry in std::str::from_utf8(&tree).ok()?.split_terminator('\0') {
            let (header, path) = entry.split_once('\t')?;
            let mut fields = header.split_whitespace();
            if fields.next()? == "120000" || fields.next()? != "blob" { continue; }
            blobs.push((path.to_owned(), GitOid::from_hex(fields.next()?).ok()?));
        }
        Some((blobs, changed))
    };
    apply_source_mtimes(root, baseline, paths(), &[])
}

/// Only unchanged bytes may be older than the cached build. If history is unavailable,
/// bump every source so an old output cannot mask a broken build.
fn apply_source_mtimes(root: &Path, baseline: i64, paths: Option<SourcePaths>, dirty: &[String]) -> Result<SourceMtimeSyncReport> {
    let new = changed_mtime(baseline);
    let Some((blobs, mut changed)) = paths else {
        return Ok(SourceMtimeSyncReport { changed_bumped: bump_all_workspace_files(root, new), fail_closed: true, ..Default::default() });
    };
    changed.extend(dirty.iter().cloned());
    let clean = classify_sources(root, &blobs, &mut changed);
    let mut tracked: Option<HashSet<&str>> = None;
    let (changed_bumped, targets) = bump_changed(root, &changed, new, |rel| {
        Ok(tracked
            .get_or_insert_with(|| blobs.iter().map(|(p, _)| p.as_str()).collect())
            .contains(rel))
    })?;
    changed.extend(targets);
    let unchanged_clamped = clamp_clean(root, &clean, &changed, baseline, None);
    Ok(SourceMtimeSyncReport { unchanged_clamped, changed_bumped, fail_closed: false })
}

fn classify_sources(root: &Path, files: &[(String, GitOid)], changed: &mut HashSet<String>) -> Vec<(String, SystemTime)> {
    let (clean, modified): (Vec<_>, Vec<_>) = files.par_iter()
        .filter(|(rel, _)| !changed.contains(rel))
        .partition_map(|(rel, oid)| {
            let path = root.join(rel);
            if Repo::validate_workspace_rel_path(root, rel).is_ok()
                && let Ok(meta) = path.symlink_metadata()
                && meta.is_file()
                && let Ok(time) = meta.modified()
                && fs::read(&path).is_ok_and(|bytes| git_hash(GitObjKind::Blob, &bytes) == *oid)
            {
                rayon::iter::Either::Left((rel.clone(), time))
            } else {
                rayon::iter::Either::Right(rel.clone())
            }
        });
    changed.extend(modified);
    clean
}

/// Resolve a direct relative symlink `rel` to its lexical workspace-relative target without
/// following chained symlinks or non-canonical `dir/..` hops (which a later cache restore could
/// redirect). Rejects absolute, escaping, non-UTF-8, or unreadable links.
fn link_source(root: &RootDir, rel: &str) -> Result<String> {
    use std::path::Component;
    let raw = read_link_nofollow(root, Path::new(rel))
        .with_context(|| format!("cannot read input link '{rel}'"))?;
    let raw_bytes = raw.as_os_str().as_encoded_bytes();
    if raw_bytes.ends_with(b"/")
        || raw_bytes.ends_with(b"/.")
        || raw_bytes == b"."
        || (cfg!(windows) && (raw_bytes.ends_with(b"\\") || raw_bytes.ends_with(b"\\.")))
    {
        bail!("input link '{rel}' targets a directory path");
    }
    let mut parts: Vec<&std::ffi::OsStr> = Path::new(rel)
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let mut descended = false;
    for c in raw.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if !descended => {
                if parts.pop().is_none() {
                    bail!("input link '{rel}' leaves the workspace");
                }
            }
            Component::ParentDir => {
                bail!("input link '{rel}' uses a non-canonical '..' segment after a directory");
            }
            Component::Normal(s) => {
                descended = true;
                parts.push(s);
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("input link '{rel}' leaves the workspace");
            }
        }
    }
    if parts.is_empty() {
        bail!("input link '{rel}' resolves to the workspace root");
    }
    let mut rel_target = String::new();
    for (i, part) in parts.iter().enumerate() {
        let s = part
            .to_str()
            .with_context(|| format!("input link '{rel}' resolves to a non-UTF-8 path"))?;
        if i > 0 { rel_target.push('/'); }
        #[cfg(windows)]
        rel_target.push_str(&s.replace('\\', "/"));
        #[cfg(not(windows))]
        rel_target.push_str(s);
    }
    Ok(rel_target)
}

/// A build stats what a link resolves to. Validate every changed link first (failing closed on
/// external, dangling, multi-hop, directory, symlinked-ancestor, or untracked targets without
/// mutating any file mtime), then bump all changed regular inputs and resolved tracked targets.
fn bump_changed(
    root: &Path,
    changed: &HashSet<String>,
    time: SystemTime,
    mut is_source: impl FnMut(&str) -> Result<bool>,
) -> Result<(usize, Vec<String>)> {
    let root_dir = RootDir::open(root)?;
    let links = std::sync::Mutex::new(Vec::new());
    let regulars = std::sync::Mutex::new(Vec::new());
    // Read-only classification pass: detect all symlinks before mutating any mtime.
    changed.par_iter().try_for_each(|rel| -> Result<()> {
        Repo::validate_workspace_rel_path(root, rel)?;
        match probe_path_nofollow(&root_dir, Path::new(rel))
            .with_context(|| format!("cannot inspect changed input '{rel}'"))?
        {
            PathKind::Symlink => links.lock().unwrap().push(rel.as_str()),
            PathKind::Regular => regulars.lock().unwrap().push(rel.as_str()),
            PathKind::Other => {}
        }
        Ok(())
    })?;

    let links = links.into_inner().unwrap();
    let mut targets = Vec::new();
    if !links.is_empty() {
        let mut seen = HashSet::new();
        for rel in links {
            let target = link_source(&root_dir, rel)?;
            if !is_source(&target)? {
                bail!("cannot mark '{rel}' newer: it links to '{target}', which is not a tracked source file");
            }
            Repo::validate_workspace_rel_path(root, &target)?;
            if !seen.insert(target.clone()) { continue; }
            match probe_path_nofollow(&root_dir, Path::new(&target))
                .with_context(|| format!("cannot inspect '{target}' (via '{rel}')"))?
            {
                PathKind::Regular => targets.push(target),
                PathKind::Symlink => bail!("cannot mark '{rel}' newer: target '{target}' is a symbolic link"),
                PathKind::Other => bail!("cannot mark '{rel}' newer: target '{target}' is not a regular file"),
            }
        }
    }

    let regulars = regulars.into_inner().unwrap();
    let mut bumped: usize = regulars.par_iter().map(|rel| {
        match set_regular_file_mtime(&root_dir, Path::new(rel), time, None)
            .with_context(|| format!("cannot mark changed input '{rel}' newer than cached outputs"))?
        {
            SetMtime::Updated => Ok(1),
            SetMtime::Skipped => Ok(0),
            SetMtime::Symlink => bail!("cannot mark changed input '{rel}': input became a symbolic link"),
        }
    }).sum::<Result<usize>>()?;

    for target in &targets {
        match set_regular_file_mtime(&root_dir, Path::new(target), time, None)
            .with_context(|| format!("cannot mark '{target}' newer than cached outputs"))?
        {
            SetMtime::Updated => {
                if !changed.contains(target) { bumped += 1; }
            }
            SetMtime::Skipped => bail!("cannot mark '{target}' newer: target is not a regular file"),
            SetMtime::Symlink => bail!("cannot mark '{target}' newer: target became a symbolic link"),
        }
    }
    Ok((bumped, targets))
}

fn clamp_clean(root: &Path, clean: &[(String, SystemTime)], changed: &HashSet<String>, baseline: i64, live_floor: Option<i64>) -> usize {
    let Ok(root_dir) = RootDir::open(root) else { return 0 };
    let oldest = live_floor.map_or(baseline, |ts| baseline.min(ts)).max(1);
    let old = UNIX_EPOCH + Duration::from_secs((oldest - 1) as u64);
    // Failing to lower a clean timestamp can only cause extra work. Never
    // lower inputs edited since verification or still needed by a live graph.
    clean.par_iter().filter(|(rel, time)| {
        !changed.contains(rel)
            && live_floor.is_none_or(|ts| *time < UNIX_EPOCH + Duration::from_secs(ts.max(0) as u64))
            && Repo::validate_workspace_rel_path(root, rel).is_ok()
            && matches!(set_regular_file_mtime(&root_dir, Path::new(rel), old, Some(*time)), Ok(SetMtime::Updated))
    }).count()
}

// Saved outputs have second resolution. A source edited during the same
// second must still compare strictly newer than the restored output.
fn changed_mtime(baseline: i64) -> SystemTime {
    SystemTime::now().max(UNIX_EPOCH + Duration::from_secs(baseline.saturating_add(2).max(0) as u64))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetMtime {
    Updated,
    Skipped,
    Symlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathKind {
    Regular,
    Symlink,
    Other,
}

/// Pinned workspace root descriptor (`O_NOFOLLOW`) reused across all files in a batch so replacing
/// the workspace root cannot redirect timestamp updates outside the workspace.
#[cfg(unix)]
struct RootDir(std::os::fd::OwnedFd);

#[cfg(unix)]
impl RootDir {
    fn open(root: &Path) -> std::io::Result<Self> {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let root_c = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "root path contains NUL byte"))?;
        // SAFETY: `root_c` is NUL-terminated; returned descriptor is immediately wrapped in `OwnedFd`.
        let fd = unsafe {
            libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }))
    }
}

#[cfg(not(unix))]
struct RootDir(PathBuf);

#[cfg(not(unix))]
impl RootDir {
    fn open(root: &Path) -> std::io::Result<Self> {
        Ok(Self(root.to_path_buf()))
    }
}

#[cfg(unix)]
enum OpenRegular {
    File(fs::File),
    Skipped,
    Symlink,
}

/// Walk all parent directories of `rel` under `root` via `openat(..., O_DIRECTORY | O_NOFOLLOW)`,
/// returning `(parent_dir_fd_or_none_for_root, leaf_component)` or `None` if an ancestor is missing.
#[cfg(unix)]
fn open_parent_dir(root: &RootDir, rel: &Path) -> std::io::Result<Option<(Option<std::os::fd::OwnedFd>, std::ffi::CString)>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => {
                if s == ".git" {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path enters .git"));
                }
                parts.push(
                    CString::new(s.as_bytes())
                        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL byte"))?,
                );
            }
            Component::CurDir => {}
            _ => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid workspace relative path")),
        }
    }
    let Some(leaf) = parts.pop() else {
        return Ok(None);
    };
    let mut owned_dir: Option<OwnedFd> = None;

    for parent in parts {
        let dir_fd = owned_dir.as_ref().map_or(root.0.as_raw_fd(), AsRawFd::as_raw_fd);
        // SAFETY: `dir_fd` is a valid directory fd and `parent` is a NUL-terminated single component.
        let fd = unsafe {
            libc::openat(
                dir_fd,
                parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ENOTDIR) => {
                    // POSIX permits `ENOTDIR` or `ELOOP` for `O_DIRECTORY | O_NOFOLLOW` on a symlink.
                    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
                    // SAFETY: `dir_fd` is valid, `parent` is NUL-terminated, `st` is writable.
                    let is_link = unsafe {
                        libc::fstatat(dir_fd, parent.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) == 0
                            && (st.assume_init().st_mode & libc::S_IFMT) == libc::S_IFLNK
                    };
                    if is_link {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "ancestor component is a symbolic link",
                        ))
                    } else {
                        Ok(None)
                    }
                }
                Some(libc::ELOOP) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "ancestor component is a symbolic link",
                )),
                _ => Err(err),
            };
        }
        owned_dir = Some(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    Ok(Some((owned_dir, leaf)))
}

#[cfg(unix)]
fn read_link_nofollow(root: &RootDir, rel: &Path) -> std::io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStringExt;
    let Some((owned_dir, leaf)) = open_parent_dir(root, rel)? else {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    };
    let dir_fd = owned_dir.as_ref().map_or(root.0.as_raw_fd(), AsRawFd::as_raw_fd);
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `dir_fd` is a valid directory fd, `leaf` is NUL-terminated, `buf` is writable.
        let n = unsafe { libc::readlinkat(dir_fd, leaf.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(PathBuf::from(std::ffi::OsString::from_vec(buf)));
        }
        buf.resize(buf.len().saturating_mul(2), 0);
    }
}

#[cfg(not(unix))]
fn read_link_nofollow(root: &RootDir, rel: &Path) -> std::io::Result<PathBuf> {
    fs::read_link(root.0.join(rel))
}

/// Pin `rel` under `root` via step-by-step `openat(..., O_NOFOLLOW)` so swapping an ancestor or
/// leaf component cannot escape the workspace or race with the expected-mtime check.
#[cfg(unix)]
fn open_regular_nofollow(root: &RootDir, rel: &Path) -> std::io::Result<OpenRegular> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let Some((owned_dir, leaf)) = open_parent_dir(root, rel)? else {
        return Ok(OpenRegular::Skipped);
    };
    let dir_fd = owned_dir.as_ref().map_or(root.0.as_raw_fd(), AsRawFd::as_raw_fd);
    // `O_NONBLOCK` prevents blocking if a FIFO sits at the leaf before `fstat` rejects it.
    // SAFETY: `dir_fd` is a valid directory fd and `leaf` is a NUL-terminated single component.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ELOOP) => Ok(OpenRegular::Symlink),
            Some(libc::ENOENT | libc::ENOTDIR) => Ok(OpenRegular::Skipped),
            _ => Err(err),
        };
    }
    // SAFETY: `fd` is a newly opened descriptor owned exclusively by this `File`.
    Ok(OpenRegular::File(unsafe { fs::File::from_raw_fd(fd) }))
}

#[cfg(unix)]
fn probe_path_nofollow(root: &RootDir, rel: &Path) -> std::io::Result<PathKind> {
    match open_regular_nofollow(root, rel)? {
        OpenRegular::Symlink => Ok(PathKind::Symlink),
        OpenRegular::Skipped => Ok(PathKind::Other),
        OpenRegular::File(f) => Ok(if f.metadata()?.is_file() { PathKind::Regular } else { PathKind::Other }),
    }
}

#[cfg(not(unix))]
fn probe_path_nofollow(root: &RootDir, rel: &Path) -> std::io::Result<PathKind> {
    match root.0.join(rel).symlink_metadata() {
        Ok(m) if m.is_symlink() => Ok(PathKind::Symlink),
        Ok(m) if m.is_file() => Ok(PathKind::Regular),
        Ok(_) => Ok(PathKind::Other),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(PathKind::Other),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn set_fd_mtime(file: &fs::File, target: SystemTime) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let d = target.duration_since(UNIX_EPOCH).map_err(std::io::Error::other)?;
    let tv_sec: libc::time_t = d.as_secs().try_into().map_err(std::io::Error::other)?;
    let times = [
        libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        libc::timespec { tv_sec, tv_nsec: d.subsec_nanos() as libc::c_long },
    ];
    // SAFETY: `file` is an open descriptor and `times` points to two initialized `timespec` values.
    if unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Update a regular file's mtime without following symlinks.
/// On Unix, descriptor-relative traversal (`openat(..., O_NOFOLLOW)` + `fstat` + `futimens`)
/// pins the target inode so ancestor/leaf symlink swaps cannot escape the workspace and
/// read-only (`0444`) files work. Callers (`bump_changed`) resolve symlinks explicitly.
#[cfg(unix)]
fn set_regular_file_mtime(root: &RootDir, rel: &Path, target: SystemTime, expected: Option<SystemTime>) -> std::io::Result<SetMtime> {
    let file = match open_regular_nofollow(root, rel)? {
        OpenRegular::File(f) => f,
        OpenRegular::Skipped => return Ok(SetMtime::Skipped),
        OpenRegular::Symlink => return Ok(SetMtime::Symlink),
    };
    let meta = file.metadata()?;
    if !meta.is_file() { return Ok(SetMtime::Skipped); }
    let current = meta.modified()?;
    if expected.is_some_and(|time| current != time) { return Ok(SetMtime::Skipped); }
    if current == target { return Ok(SetMtime::Updated); }
    set_fd_mtime(&file, target)?;
    if expected.is_none() && file.metadata()?.modified()? < target {
        return Err(std::io::Error::other("filesystem did not retain the required modification time"));
    }
    Ok(SetMtime::Updated)
}

#[cfg(not(unix))]
fn set_regular_file_mtime(root: &RootDir, rel: &Path, target: SystemTime, expected: Option<SystemTime>) -> std::io::Result<SetMtime> {
    let path = root.0.join(rel);
    let meta = match path.symlink_metadata() {
        Ok(m) if m.is_symlink() => return Ok(SetMtime::Symlink),
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(SetMtime::Skipped),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(SetMtime::Skipped),
        Err(e) => return Err(e),
    };
    let current = meta.modified()?;
    if expected.is_some_and(|time| current != time) { return Ok(SetMtime::Skipped); }
    if current == target { return Ok(SetMtime::Updated); }
    fs::OpenOptions::new().write(true).open(&path)?.set_modified(target)?;
    if expected.is_none() && path.symlink_metadata()?.modified()? < target {
        return Err(std::io::Error::other("filesystem did not retain the required modification time"));
    }
    Ok(SetMtime::Updated)
}

fn bump_all_workspace_files(dir: &Path, target: SystemTime) -> usize {
    let Ok(root_dir) = RootDir::open(dir) else { return 0 };
    fn walk(root: &Path, sub: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(root.join(sub)) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let rel = if sub.as_os_str().is_empty() { PathBuf::from(&name) } else { sub.join(&name) };
            if ft.is_symlink() {
                continue;
            } else if ft.is_dir() {
                walk(root, &rel, out);
            } else if ft.is_file() {
                out.push(rel);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, Path::new(""), &mut files);
    files.par_iter().filter(|rel| matches!(set_regular_file_mtime(&root_dir, rel, target, None), Ok(SetMtime::Updated))).count()
}

#[cfg(test)]
mod symlink_mtime_tests {
    use super::*;

    fn tmp_ws(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr-mtime-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn tracked(root: &Path, rel: &str, bytes: &[u8]) -> (String, GitOid) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() { fs::create_dir_all(parent).unwrap(); }
        fs::write(&p, bytes).unwrap();
        (rel.to_owned(), git_hash(GitObjKind::Blob, bytes))
    }

    fn set_mtime(root: &Path, rel: &str, t: SystemTime) {
        let rd = RootDir::open(root).unwrap();
        set_regular_file_mtime(&rd, Path::new(rel), t, None).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn changed_link_bumps_tracked_target_and_never_backdates_it() {
        let root = tmp_ws("link-bump");
        let a = tracked(&root, "runtime/ui/attar-host/native-sink.js", b"export const x = 1;\n");
        let b = tracked(&root, "src/lib.rs", b"pub fn ok() {}\n");
        let link = root.join("ports/etcher/port/ui/attar-host/native-sink.js");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../../../../../runtime/ui/attar-host/native-sink.js", &link).unwrap();

        let baseline = layr_core::now_unix() - 60;
        let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
        set_mtime(&root, &a.0, old);
        set_mtime(&root, &b.0, old);
        let link_lstat_before = link.symlink_metadata().unwrap().modified().unwrap();

        let mut changed = HashSet::new();
        changed.insert("ports/etcher/port/ui/attar-host/native-sink.js".to_owned());
        let rep = apply_source_mtimes(&root, baseline, Some((vec![a.clone(), b.clone()], changed)), &[]).unwrap();
        assert!(!rep.fail_closed);
        assert_eq!(rep.changed_bumped, 1);
        assert_eq!(rep.unchanged_clamped, 1);
        assert!(root.join(&a.0).metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64));
        assert_eq!(root.join(&b.0).metadata().unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs((baseline - 1) as u64));
        assert_eq!(link.symlink_metadata().unwrap().modified().unwrap(), link_lstat_before);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_changed_link_fails_closed() {
        let root = tmp_ws("dangling");
        let link = root.join("dangling.js");
        std::os::unix::fs::symlink("missing/target.js", &link).unwrap();
        let baseline = layr_core::now_unix() - 60;
        let mut changed = HashSet::new();
        changed.insert("dangling.js".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((Vec::new(), changed)), &[]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn external_directory_output_and_loop_links_fail_closed() {
        let root = tmp_ws("fail-closed");
        let outside = tmp_ws("outside");
        let ext_file = outside.join("secret.txt");
        fs::write(&ext_file, b"ext").unwrap();
        let baseline = layr_core::now_unix() - 60;
        let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
        set_mtime(&outside, "secret.txt", old);

        // 1. External target
        std::os::unix::fs::symlink(&ext_file, root.join("ext_link")).unwrap();
        let mut c1 = HashSet::new();
        c1.insert("ext_link".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((Vec::new(), c1)), &[]).is_err());
        assert_eq!(ext_file.metadata().unwrap().modified().unwrap(), old);

        // 2. Directory target (even if the directory path itself appears in `changed`)
        fs::create_dir_all(root.join("dir_target")).unwrap();
        std::os::unix::fs::symlink("dir_target", root.join("dir_link")).unwrap();
        let mut c2 = HashSet::new();
        c2.insert("dir_link".to_owned());
        c2.insert("dir_target".to_owned());
        let tracked_dir = ("dir_target".to_owned(), git_hash(GitObjKind::Blob, b"former-file"));
        assert!(apply_source_mtimes(&root, baseline, Some((vec![tracked_dir], c2)), &[]).is_err());

        // 3. Untracked output file target (never modified, even when also listed in `changed`)
        fs::create_dir_all(root.join("out")).unwrap();
        let out_file = root.join("out/result");
        fs::write(&out_file, b"cached").unwrap();
        set_mtime(&root, "out/result", old);
        std::os::unix::fs::symlink("out/result", root.join("out_link")).unwrap();
        let mut c3 = HashSet::new();
        c3.insert("out_link".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((Vec::new(), c3.clone())), &[]).is_err());
        assert_eq!(out_file.metadata().unwrap().modified().unwrap(), old);
        c3.insert("out/result".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((Vec::new(), c3)), &[]).is_err());
        assert_eq!(out_file.metadata().unwrap().modified().unwrap(), old);

        // 4. Symlink loop
        std::os::unix::fs::symlink("loop_b", root.join("loop_a")).unwrap();
        std::os::unix::fs::symlink("loop_a", root.join("loop_b")).unwrap();
        let mut c4 = HashSet::new();
        c4.insert("loop_a".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((Vec::new(), c4)), &[]).is_err());

        // 5. Ancestor symlink rejected by descriptor-relative traversal
        std::os::unix::fs::symlink(&outside, root.join("anc_link")).unwrap();
        let rd = RootDir::open(&root).unwrap();
        assert!(set_regular_file_mtime(&rd, Path::new("anc_link/secret.txt"), SystemTime::now(), None).is_err());
        assert_eq!(ext_file.metadata().unwrap().modified().unwrap(), old);

        // 6. Chained symlink traversing an intermediate symlink (e.g. inside a replaceable cache dir)
        let real_src = tracked(&root, "src.rs", b"pub fn a() {}\n");
        set_mtime(&root, &real_src.0, old);
        fs::create_dir_all(root.join("out/b")).unwrap();
        std::os::unix::fs::symlink("../../src.rs", root.join("out/b/redirect")).unwrap();
        std::os::unix::fs::symlink("out/b/redirect", root.join("chain_link")).unwrap();
        let mut c6 = HashSet::new();
        c6.insert("chain_link".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((vec![real_src.clone()], c6)), &[]).is_err());
        assert_eq!(root.join(&real_src.0).metadata().unwrap().modified().unwrap(), old);

        // 7. Non-canonical `dir/..` hop through a directory that a cache restore could replace with a symlink
        std::os::unix::fs::symlink("out/b/../../src.rs", root.join("dotdot_link")).unwrap();
        let mut c7 = HashSet::new();
        c7.insert("dotdot_link".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((vec![real_src.clone()], c7)), &[]).is_err());
        assert_eq!(root.join(&real_src.0).metadata().unwrap().modified().unwrap(), old);

        // 8. Directory-requiring suffixes (`src.rs/` and `src.rs/.`) fail with ENOTDIR at runtime
        std::os::unix::fs::symlink("src.rs/", root.join("slash_link")).unwrap();
        let mut c8 = HashSet::new();
        c8.insert("slash_link".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((vec![real_src.clone()], c8)), &[]).is_err());
        assert_eq!(root.join(&real_src.0).metadata().unwrap().modified().unwrap(), old);

        std::os::unix::fs::symlink("src.rs/.", root.join("slash_dot_link")).unwrap();
        let mut c9 = HashSet::new();
        c9.insert("slash_dot_link".to_owned());
        assert!(apply_source_mtimes(&root, baseline, Some((vec![real_src.clone()], c9)), &[]).is_err());
        assert_eq!(root.join(&real_src.0).metadata().unwrap().modified().unwrap(), old);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn unix_literal_backslash_target_is_not_normalized_to_slash() {
        let root = tmp_ws("backslash");
        let literal = tracked(&root, r"a\b", b"literal\n");
        let nested = tracked(&root, "a/b", b"nested\n");
        std::os::unix::fs::symlink(r"a\b", root.join("link")).unwrap();

        let baseline = layr_core::now_unix() - 60;
        let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
        set_mtime(&root, &literal.0, old);
        set_mtime(&root, &nested.0, old);

        let mut changed = HashSet::new();
        changed.insert("link".to_owned());
        let rep = apply_source_mtimes(&root, baseline, Some((vec![literal.clone(), nested.clone()], changed)), &[]).unwrap();
        assert_eq!(rep.changed_bumped, 1);
        assert_eq!(rep.unchanged_clamped, 1);
        // `a\b` must be bumped, while `a/b` stays clamped old.
        assert!(root.join(&literal.0).metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64));
        assert_eq!(root.join(&nested.0).metadata().unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs((baseline - 1) as u64));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fallback_walk_bumps_non_utf8_filenames() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let root = tmp_ws("non-utf8");
        let name = OsStr::from_bytes(b"bad-\xff-name.rs");
        let path = root.join(name);
        fs::write(&path, b"fn x() {}\n").unwrap();
        let baseline = layr_core::now_unix() - 60;
        let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
        let rd = RootDir::open(&root).unwrap();
        set_regular_file_mtime(&rd, Path::new(name), old, None).unwrap();

        let rep = apply_source_mtimes(&root, baseline, None, &[]).unwrap();
        assert!(rep.fail_closed);
        assert_eq!(rep.changed_bumped, 1);
        assert!(path.metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn read_only_inputs_take_timestamps() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp_ws("readonly");
        let clean = tracked(&root, "clean.rs", b"pub const C: u8 = 1;\n");
        let dirty = tracked(&root, "dirty.rs", b"pub const D: u8 = 2;\n");
        let clean_path = root.join(&clean.0);
        let dirty_path = root.join(&dirty.0);
        let baseline = layr_core::now_unix() - 60;
        let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
        set_mtime(&root, &clean.0, old);
        set_mtime(&root, &dirty.0, old);
        fs::set_permissions(&clean_path, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&dirty_path, fs::Permissions::from_mode(0o444)).unwrap();

        let mut changed = HashSet::new();
        changed.insert(dirty.0.clone());
        let rep = apply_source_mtimes(&root, baseline, Some((vec![clean.clone(), dirty.clone()], changed)), &[]).unwrap();
        assert_eq!(rep.changed_bumped, 1);
        assert_eq!(rep.unchanged_clamped, 1);
        assert!(dirty_path.metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64));
        assert_eq!(clean_path.metadata().unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs((baseline - 1) as u64));

        let _ = fs::set_permissions(&clean_path, fs::Permissions::from_mode(0o644));
        let _ = fs::set_permissions(&dirty_path, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_dir_all(&root);
    }
}
