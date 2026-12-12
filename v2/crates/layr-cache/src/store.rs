//! First-class `Cache` store, `inherit-warm` ancestor lookup, native reflink
//! materialization with managed symlinks, and unified LRU eviction (ADR-0006).

use crate::adapters::{
    adapter_for_name, clamp_baseline_mtime, dir_disk_usage, CacheOriginMeta, NodeAdapter,
    RelocateContext, RelocateReport, SweepReport, CACHE_META_FILE,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, CacheDecl, LineRecord, Repo};
use layr_objects::{
    git_hash, reflink_dir, EntryKind, GitObjKind, GitOid, ObjectId,
    Tree, TreeEntry,
};
use rayon::prelude::*;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Platform + toolchain index key for cache entries (ADR-0006).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct PlatformKey {
    pub os: String,
    pub arch: String,
    pub toolchain: String,
}

impl PlatformKey {
    /// Construct a `PlatformKey` for the current host OS and architecture.
    ///
    /// When `toolchain` is a recognized adapter name (`"cargo"`, `"ninja"`, `"gn"`,
    /// `"npm"`, `"pnpm"`, `"yarn"`, `"node"`), probes the local toolchain version
    /// (`rustc --version`, `clang --version`, or `node --version`). Otherwise stores
    /// the supplied toolchain fingerprint verbatim.
    pub fn current(toolchain: impl Into<String>) -> Self {
        let raw = toolchain.into();
        let resolved = match raw.to_ascii_lowercase().as_str() {
            "cargo" | "rust" | "ninja" | "gn" | "npm" | "pnpm" | "yarn" | "node" => {
                Self::probe_toolchain(&raw)
            }
            _ => raw,
        };
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            toolchain: resolved,
        }
    }

    /// Construct a `PlatformKey` for a `layr.toml` cache adapter, probing the host toolchain.
    pub fn for_adapter(adapter: &str) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            toolchain: Self::probe_toolchain(adapter),
        }
    }

    /// Construct an explicit cross-platform key without probing the local host.
    pub fn exact(
        os: impl Into<String>,
        arch: impl Into<String>,
        toolchain: impl Into<String>,
    ) -> Self {
        Self { os: os.into(), arch: arch.into(), toolchain: toolchain.into() }
    }

    /// Probe the toolchain version string for an adapter (memoized per process).
    pub fn probe_toolchain(adapter: &str) -> String {
        let key = adapter.to_ascii_lowercase();
        static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
        let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = map.lock() {
            if let Some(v) = guard.get(&key) {
                return v.clone();
            }
        }
        let probed = match key.as_str() {
            "cargo" | "rust" => probe_version_cmd("rustc", &["--version"])
                .unwrap_or_else(|| "rustc-unknown".to_string()),
            "ninja" | "gn" => probe_version_cmd("clang", &["--version"])
                .or_else(|| probe_version_cmd("cc", &["--version"]))
                .unwrap_or_else(|| "clang-unknown".to_string()),
            "npm" | "pnpm" | "yarn" | "node" => probe_version_cmd("node", &["--version"])
                .unwrap_or_else(|| "node-unknown".to_string()),
            "none" | "" => "none".to_string(),
            other => other.to_string(),
        };
        if let Ok(mut guard) = map.lock() {
            guard.insert(key, probed.clone());
        }
        probed
    }
}

fn probe_version_cmd(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(first.to_string())
}

pub fn adapter_is_mtime_based(adapter: &str) -> bool {
    matches!(
        adapter.to_ascii_lowercase().as_str(),
        "cargo" | "rust" | "ninja" | "gn"
    )
}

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
    let origin = CacheOriginMeta::load(dir).ok().flatten();
    let ctx_origin = origin.as_ref().filter(|_| load_origin);
    let rctx = RelocateContext {
        old_root: ctx_origin.and_then(|o| o.origin_root.as_deref()).map(PathBuf::from),
        new_root: workspace_root.to_path_buf(),
        cache_dir: dir.to_path_buf(),
        cache_rel_path: cache_rel_path.to_string(),
        baseline_mtime: ctx_origin.map_or(entry_baseline_mtime, |o| o.baseline_mtime),
    };
    let rep = adapter_for_name(adapter_name).relocate(&rctx)?;
    let eff_baseline = rep
        .baseline_mtime
        .unwrap_or_else(|| clamp_baseline_mtime(entry_baseline_mtime));
    if save_origin {
        let mut meta = origin.unwrap_or_default();
        meta.origin_root = Some(workspace_root.to_string_lossy().to_string());
        meta.adapter = adapter_name.to_string();
        meta.baseline_mtime = eff_baseline;
        let _ = meta.save(dir);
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
    /// Node caches copied from a fork source, checked once the mount shows the workspace:
    /// name, source root, and whether a rejected copy falls back to a restore.
    live_npm: Vec<(String, PathBuf, bool)>,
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
        live_npm: Vec::new(),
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
        // A Node cache needs the destination lockfile and packages to be visible.
        if adapter_for_name(&decl.adapter).name() == "npm" {
            fs::create_dir_all(&dir)?;
            out.live_npm.extend(from.map(|src| (cname.clone(), src.to_path_buf(), selected)));
            continue;
        }
        let platform = PlatformKey::for_adapter(&decl.adapter);
        let restore = selected.then_some(|| CacheManager::restore_into_workspace(
            repo, owner_id, mount_root, cname, decl, cid, &platform, direct_unpack_enabled(), false,
        ));
        let live = from.map(|src| (dir.as_path(), src));
        let Some(rep) = CacheManager::adopt_or_restore(repo, owner_id, cname, decl, live, mount_root, restore)? else { continue };
        if let (Some(from), Some(eff)) = (rep.inherited_from.as_deref(), rep.baseline_mtime) {
            out.baseline_mtime = eff.saturating_sub(1);
            if from != cid && adapter_is_mtime_based(&decl.adapter) {
                match repo.changed_paths_between(from, cid) {
                    Ok(Some(changed)) => out.bump_paths.extend(changed),
                    _ => out.fail_closed = true,
                }
            }
        }
        out.reports.push(rep);
    }
    if out.fail_closed {
        out.baseline_mtime = now_unix();
    }
    Ok(out)
}

impl FuseWarmCaches {
    pub fn finish_mount(&mut self, repo: &Repo, owner: &str, root: &Path, head: Option<&str>) -> Result<()> {
        for (name, decl, dir) in &self.cache_dirs {
            if adapter_for_name(&decl.adapter).name() != "npm" || self.reports.iter().any(|r| r.cache_name == *name) {
                continue;
            }
            let live = self.live_npm.iter().find(|(n, ..)| n == name);
            let restore = head.filter(|_| live.is_none_or(|(.., selected)| *selected)).map(|cid| move || {
                CacheManager::restore_into_workspace(repo, owner, root, name, decl, cid,
                    &PlatformKey::for_adapter(&decl.adapter), direct_unpack_enabled(), false)
            });
            let live = live.map(|(_, src, _)| (dir.as_path(), src.as_path()));
            self.reports.extend(CacheManager::adopt_or_restore(repo, owner, name, decl, live, root, restore)?);
        }
        if !self.fail_closed {
            let ts = std::time::UNIX_EPOCH + Duration::from_secs(now_unix().max(self.baseline_mtime + 3) as u64);
            for rel in &self.bump_paths {
                if Repo::validate_workspace_rel_path(root, rel).is_ok() { set_regular_file_mtime(&root.join(rel), ts); }
            }
        }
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

/// Compute the native directory for a cache declaration so its leaf directory name
/// matches the basename of `decl_path` (e.g. `.../caches/<scope>/<cname>/node_modules`).
/// Preserving the leaf name is critical for tools like Node.js CJS module resolution,
/// which resolves symlinks via `realpath()` and walks up looking for `node_modules/`.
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
        let real_src = fs::canonicalize(src_dir)
            .with_context(|| format!("cache source directory not found: {}", src_dir.display()))?;
        if !real_src.is_dir() {
            bail!("cache source path is not a directory: {}", src_dir.display());
        }

        // Determine origin root BEFORE ingesting (so Cargo/Node/Ninja adapters know where
        // the build originated without modifying `src_dir`).
        let origin_root = match explicit_origin_root {
            Some(root) => {
                let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                Some(canon.to_string_lossy().to_string())
            }
            None => infer_origin_root(repo, src_dir, &real_src)?,
        };
        let baseline_mtime = dir_mtime(&real_src, i64::max).unwrap_or_else(now_unix);
        let lockfile_hash = match adapter.to_ascii_lowercase().as_str() {
            "npm" | "pnpm" | "yarn" | "bun" | "node" => match origin_root.as_deref() {
                Some(root) => NodeAdapter::compute_lockfile_hash(Path::new(root))?,
                None => None,
            },
            _ => None,
        };

        // 1. Heavy disk/pool work happens completely outside any SQLite transaction!
        let (raw_tree_id, total_bytes) = repo
            .pool
            .ingest_dir_as_cache_tree(&real_src)
            .with_context(|| format!("ingest cache dir {}", real_src.display()))?;

        // Attach sidecar origin metadata inside the content-addressed root tree so `src_dir`
        // remains untouched on disk while `tree_id` carries origin info across machines/lines.
        let meta = CacheOriginMeta {
            origin_root,
            adapter: adapter.to_string(),
            baseline_mtime,
            lockfile_hash,
        };
        let tree_id = attach_origin_meta_to_tree(repo, &raw_tree_id, &meta)?;

        // 2. Short WAL metadata transaction (millisecond-transaction invariant).
        let now = now_unix();
        let rec = CacheEntryRecord {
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
        };

        Self::record_entry(repo, &rec)?;
        Ok(rec)
    }

    /// Upsert a cache entry metadata record into `meta.sqlite`.
    pub fn record_entry(repo: &Repo, rec: &CacheEntryRecord) -> Result<()> {
        repo.db.write(|tx| {
            tx.execute(
                "INSERT INTO cache_entries(
                    commit_oid, cache_name, os, arch, toolchain, tree_id,
                    baseline_mtime, bytes, created_at, last_used_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(commit_oid, cache_name, os, arch, toolchain) DO UPDATE SET
                    tree_id = excluded.tree_id,
                    baseline_mtime = excluded.baseline_mtime,
                    bytes = excluded.bytes,
                    last_used_at = excluded.last_used_at",
                params![
                    rec.commit_oid,
                    rec.cache_name,
                    rec.os,
                    rec.arch,
                    rec.toolchain,
                    rec.tree_id.to_hex(),
                    rec.baseline_mtime,
                    rec.bytes as i64,
                    rec.created_at,
                    rec.last_used_at,
                ],
            )?;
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

    /// Materialize a declared cache onto the native host filesystem at
    /// `<project_dir>/caches/<line_name>/<cache_name>`, run its relocation adapter
    /// (keeping any existing isolated cache on a miss or failed restore), and expose it inside
    /// the line at `<line_path>/<cache_decl.path>` via a managed symlink.
    pub fn materialize_into_line(
        repo: &Repo,
        line_name: &str,
        cache_decl: &CacheDecl,
        commit_oid: &str,
    ) -> Result<MaterializeReport> {
        let platform = PlatformKey::for_adapter(&cache_decl.adapter);
        let cache_name = resolve_cache_name(repo, line_name, cache_decl)?;
        Self::materialize_into_line_with_platform(
            repo,
            line_name,
            &cache_name,
            cache_decl,
            commit_oid,
            &platform,
        )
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
        let head = line.layer_heads.get("main").ok_or_else(|| anyhow!("line '{}' has no main commit", line.name))?;
        Self::restore_line(repo, line, name, decl, head, &PlatformKey::for_adapter(&decl.adapter), direct_unpack_enabled())
    }

    /// Attach the live copy a fork made at `live.0` from the line at `live.1` if the adapter
    /// accepts it for `to`; otherwise run `restore`, if any. `None` when neither applies.
    pub fn adopt_or_restore(
        repo: &Repo, scope: &str, name: &str, decl: &CacheDecl, live: Option<(&Path, &Path)>, to: &Path,
        restore: Option<impl FnOnce() -> Result<MaterializeReport>>,
    ) -> Result<Option<MaterializeReport>> {
        let mut note = None;
        if let Some((dir, from)) = live
            && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
            && fs::read_dir(dir)?.next().is_some()
        {
            let rep = Self::adopt_live(repo, scope, name, decl, dir, from, to)?;
            if rep.preserved || restore.is_none() { return Ok(Some(rep)); }
            note = rep.diagnostic;
        }
        let Some(restore) = restore else { return Ok(None) };
        let mut rep = restore()?;
        rep.diagnostic = note.into_iter().chain(rep.diagnostic).reduce(|a, b| format!("{a}; {b}"));
        Ok(Some(rep))
    }

    /// Check a live copy at `dir` with the declared adapter as if it had been saved in `from`,
    /// relocating it in place for `to`. Its oldest output is the baseline, so a source edited
    /// after any output stays newer than every clamped output. A rejected copy is moved to
    /// a unique sibling outside the workspace and is never attached.
    fn adopt_live(
        repo: &Repo, scope: &str, name: &str, decl: &CacheDecl, dir: &Path, from: &Path, to: &Path,
    ) -> Result<MaterializeReport> {
        let native = cache_native_dir(&repo.project_dir, scope, name, &decl.path);
        validate_cache_dir(repo, &native)?;
        let mut rep = MaterializeReport::empty(scope, name, native, to.join(&decl.path));
        let mut meta = CacheOriginMeta::load(dir).ok().flatten().unwrap_or_default();
        meta.origin_root = Some(from.to_string_lossy().into_owned());
        meta.baseline_mtime = dir_mtime(dir, i64::min).unwrap_or_else(now_unix);
        if meta.lockfile_hash.is_none() && adapter_for_name(&decl.adapter).name() == "npm" {
            meta.lockfile_hash = NodeAdapter::compute_lockfile_hash(from)?;
        }
        let res = meta.save(dir).and_then(|_| relocate_dir(dir, to, &decl.path, &decl.adapter, meta.baseline_mtime, true, true));
        match res {
            Ok((reloc, eff)) => {
                rep.preserved = true;
                rep.baseline_mtime = Some(eff);
                rep.relocate_report = Some(reloc);
            }
            Err(err) => {
                let kept = tmp_sibling(&rep.native_dir, "rejected")?;
                if let Err(e) = fs::rename(dir, &kept) {
                    if e.kind() != std::io::ErrorKind::CrossesDevices { return Err(e.into()); }
                    layr_objects::reflink_dir_no_replace(dir, &kept)?;
                    remove_path_any(dir)?;
                }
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
        let rep = Self::restore_into_workspace(
            repo, line_name, line_root, cache_name, cache_decl, commit_oid, platform, direct_unpack, true,
        )?;
        // Soundness invariant for mtime-based build systems (Cargo, Ninja):
        // unchanged files < eff_baseline; changed/dirty files > eff_baseline.
        if let (Some(from), Some(eff)) = (rep.inherited_from.as_deref(), rep.baseline_mtime)
            && adapter_is_mtime_based(&cache_decl.adapter)
        {
            sync_workspace_source_mtimes(repo, line_root, from, commit_oid, eff, &line.dirty_paths)?;
        }
        Ok(rep)
    }

    /// Shared restore engine for native lines, runs and FUSE mounts.
    ///
    /// Looks up the nearest warm entry (by `cache_name`, then by `decl.path`), stages and
    /// relocates it in a sibling directory, and only then swaps it into the isolated native
    /// directory `<project>/caches/<scope>/<cache_name>`. With `link`, the workspace path
    /// `<workspace_root>/<decl.path>` becomes a managed symlink to that directory.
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
    ) -> Result<MaterializeReport> {
        if link {
            Repo::validate_workspace_rel_path(workspace_root, &decl.path)?;
        }
        let native_dir = cache_native_dir(&repo.project_dir, scope, cache_name, &decl.path);
        validate_cache_dir(repo, &native_dir)?;
        let mut rep = MaterializeReport::empty(scope, cache_name, native_dir, workspace_root.join(&decl.path));
        let mut warm = Self::find_warm_cache(repo, commit_oid, cache_name, platform)?;
        if warm.is_none() && cache_name != decl.path {
            warm = Self::find_warm_cache(repo, commit_oid, &decl.path, platform)?;
        }
        if let Some(entry) = warm {
            match stage_warm_entry(repo, &entry, &rep.native_dir, workspace_root, decl, direct_unpack) {
                Ok((reloc, eff_baseline)) => {
                    rep.warm_hit = true;
                    rep.exact_hit = entry.commit_oid == commit_oid;
                    rep.inherited_from = Some(entry.commit_oid);
                    rep.tree_id = Some(entry.tree_id);
                    rep.baseline_mtime = Some(eff_baseline);
                    rep.relocate_report = Some(reloc);
                    if link {
                        install_managed_symlink(&rep.native_dir, &rep.symlink_path)?;
                    }
                    return Ok(rep);
                }
                Err(err) => {
                    rep.cold_fallback = true;
                    rep.diagnostic = Some(format!(
                        "cache '{cache_name}' restore failed ({err:#}); degraded cleanly"
                    ));
                }
            }
        }

        // Miss or failed restore: keep any isolated build that already exists.
        let physical = fs::symlink_metadata(&rep.symlink_path).is_ok_and(|m| m.is_dir());
        if link && physical {
            rep.preserved = true;
            return Ok(rep);
        }
        rep.preserved = fs::read_dir(&rep.native_dir).is_ok_and(|mut d| d.next().is_some());
        fs::create_dir_all(&rep.native_dir)?;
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
        let unpacked_root = repo.project_dir.join("caches").join("_unpacked");
        if unpacked_root.is_dir() {
            if let Ok(entries) = fs::read_dir(&unpacked_root) {
                for e in entries.flatten() {
                    let fname = e.file_name().to_string_lossy().to_string();
                    if fname.starts_with(".tmp-") {
                        continue;
                    }
                    if !remaining_tree_ids.contains(&fname)
                        && e.path().is_dir()
                        && fs::remove_dir_all(e.path()).is_ok()
                    {
                        cleaned_unpacked_dirs += 1;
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
        let runs_root = repo.project_dir.join("runs");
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
            if name.starts_with("run-") && runs_root.join(&name).exists() {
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
        let mut st = repo.db.read(|conn| {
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
            Ok(st)
        })?;

        let caches_root = repo.project_dir.join("caches");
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
fn stage_warm_entry(
    repo: &Repo,
    entry: &CacheEntryRecord,
    native_dir: &Path,
    workspace_root: &Path,
    decl: &CacheDecl,
    direct_unpack: bool,
) -> Result<(RelocateReport, i64)> {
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
        let out = relocate_dir(&staging, workspace_root, &decl.path, &decl.adapter, entry.baseline_mtime, true, true)?;
        replace_dir(&staging, native_dir)?;
        Ok(out)
    })();
    if res.is_err() {
        let _ = remove_path_any(&staging);
    }
    res
}

/// Move `staged` to `dst`, replacing what is there; restores the old `dst` if the move fails.
fn replace_dir(staged: &Path, dst: &Path) -> Result<()> {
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
    if had_old {
        let _ = remove_path_any(&old);
    }
    Ok(())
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

/// Newest (`i64::max`) or oldest (`i64::min`) mtime under `dir`, ignoring cache metadata.
fn dir_mtime(dir: &Path, pick: fn(i64, i64) -> i64) -> Option<i64> {
    fn walk(d: &Path, pick: fn(i64, i64) -> i64, acc: &mut Option<i64>) {
        let Ok(entries) = fs::read_dir(d) else { return };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if e.file_name() == CACHE_META_FILE { continue; }
            if let Some(secs) = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()) {
                let secs = secs.as_secs() as i64;
                *acc = Some(acc.map_or(secs, |cur| pick(cur, secs)));
            }
            if meta.is_dir() {
                walk(&e.path(), pick, acc);
            }
        }
    }
    let mut acc = None;
    walk(dir, pick, &mut acc);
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
            replace_dir(&staged, symlink_path)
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

type SourcePaths = (Vec<(String, GitOid)>, Vec<String>);

/// Partition regular files by Git tree identity, including mode changes, without reading blobs.
pub fn diff_commit_changed_paths(repo: &Repo, warm: &str, head: &str) -> Result<Option<SourcePaths>> {
    let Ok(files) = repo.committed_source_blobs(head) else { return Ok(None); };
    if warm == head { return Ok(Some((files, Vec::new()))); }
    let Ok(Some(diff)) = repo.changed_paths_between(warm, head) else { return Ok(None); };
    let changed: HashSet<_> = diff.into_iter().collect();
    let (unchanged, modified): (Vec<_>, Vec<_>) = files.into_iter().partition(|(p, _)| !changed.contains(p));
    Ok(Some((unchanged, modified.into_iter().map(|(p, _)| p).collect())))
}

pub fn sync_workspace_source_mtimes(
    repo: &Repo, root: &Path, warm: &str, head: &str, baseline: i64, dirty: &[String],
) -> Result<SourceMtimeSyncReport> {
    if baseline <= 0 || !root.is_dir() { return Ok(SourceMtimeSyncReport::default()); }
    Ok(apply_source_mtimes(root, baseline, diff_commit_changed_paths(repo, warm, head)?, dirty))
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
        let status = git(&["status", "--porcelain", "--no-renames", "-z"])?;
        for entry in std::str::from_utf8(&status).ok()?.split_terminator('\0') {
            changed.insert(entry.get(3..)?.to_owned());
        }
        let tree = git(&["ls-tree", "-r", "-z", head])?;
        let mut unchanged = Vec::new();
        for entry in std::str::from_utf8(&tree).ok()?.split_terminator('\0') {
            let (header, path) = entry.split_once('\t')?;
            let mut fields = header.split_whitespace();
            if fields.next()? == "120000" || fields.next()? != "blob" || changed.contains(path) { continue; }
            unchanged.push((path.to_owned(), GitOid::from_hex(fields.next()?).ok()?));
        }
        Some((unchanged, changed.into_iter().collect()))
    };
    Ok(apply_source_mtimes(root, baseline, paths(), &[]))
}

/// Only unchanged bytes may be older than the cached build. If history is unavailable,
/// bump every source so an old output cannot mask a broken build.
fn apply_source_mtimes(root: &Path, baseline: i64, paths: Option<SourcePaths>, dirty: &[String]) -> SourceMtimeSyncReport {
    let old = UNIX_EPOCH + Duration::from_secs((baseline - 1) as u64);
    let new = UNIX_EPOCH + Duration::from_secs(now_unix().max(baseline.saturating_add(2)) as u64);
    let Some((unchanged, changed)) = paths else {
        return SourceMtimeSyncReport { changed_bumped: bump_all_workspace_files(root, new), fail_closed: true, ..Default::default() };
    };
    let changed: HashSet<_> = changed.iter().chain(dirty).collect();
    let bumped = changed.par_iter().filter(|rel| {
        Repo::validate_workspace_rel_path(root, rel).is_ok() && set_regular_file_mtime(&root.join(rel), new)
    }).count();
    let (same, modified) = unchanged.par_iter().filter_map(|(rel, oid)| {
        if changed.contains(rel) || Repo::validate_workspace_rel_path(root, rel).is_err() { return None; }
        let path = root.join(rel);
        if !path.symlink_metadata().ok()?.is_file() { return None; }
        let clean = fs::read(&path).is_ok_and(|bytes| git_hash(GitObjKind::Blob, &bytes) == *oid);
        set_regular_file_mtime(&path, if clean { old } else { new }).then_some((usize::from(clean), usize::from(!clean)))
    }).reduce(|| (0, 0), |(a, b), (c, d)| (a + c, b + d));
    SourceMtimeSyncReport { unchanged_clamped: same, changed_bumped: bumped + modified, fail_closed: false }
}

fn set_regular_file_mtime(path: &Path, target: SystemTime) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    if meta.modified().is_ok_and(|cur| cur == target) { return true; }
    if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
        return f.set_modified(target).is_ok();
    }
    false
}

fn bump_all_workspace_files(dir: &Path, target: SystemTime) -> usize {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            } else if ft.is_dir() {
                walk(&p, out);
            } else if ft.is_file() {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, &mut files);
    files.par_iter().filter(|p| set_regular_file_mtime(p, target)).count()
}
