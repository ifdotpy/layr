//! First-class `Cache` store, `inherit-warm` ancestor lookup, native reflink
//! materialization with managed symlinks, and unified LRU eviction (ADR-0006).

use crate::adapters::{
    adapter_for_name, clamp_baseline_mtime, dir_disk_usage, CacheOriginMeta, NodeAdapter,
    RelocateContext, RelocateReport, SweepReport, CACHE_META_FILE,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, CacheDecl, Repo, RepoConfig};
use layr_objects::{
    decode_git_tree, git_hash, reflink_dir, EntryKind, GitObjKind, GitOid, ObjectId, ObjectPool,
    Tree, TreeEntry,
};
use rayon::prelude::*;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    let adapter = adapter_for_name(adapter_name);
    let origin = if load_origin {
        CacheOriginMeta::load(native_dir).ok().flatten()
    } else {
        None
    };
    let rctx = RelocateContext {
        old_root: origin
            .as_ref()
            .and_then(|o| o.origin_root.as_deref())
            .map(PathBuf::from),
        new_root: workspace_root.to_path_buf(),
        cache_dir: native_dir.to_path_buf(),
        cache_rel_path: cache_rel_path.to_string(),
        baseline_mtime: origin
            .as_ref()
            .map(|o| o.baseline_mtime)
            .unwrap_or(entry_baseline_mtime),
    };
    match adapter.relocate(&rctx) {
        Ok(rep) => {
            let eff_baseline = rep
                .baseline_mtime
                .unwrap_or_else(|| clamp_baseline_mtime(entry_baseline_mtime));
            if save_origin {
                let mut meta = if load_origin {
                    origin.unwrap_or_default()
                } else {
                    CacheOriginMeta::load(native_dir).ok().flatten().unwrap_or_default()
                };
                meta.origin_root = Some(workspace_root.to_string_lossy().to_string());
                meta.adapter = adapter_name.to_string();
                meta.baseline_mtime = eff_baseline;
                let _ = meta.save(native_dir);
            }
            Ok((rep, eff_baseline))
        }
        Err(err) => {
            let _ = remove_path_any(native_dir);
            let _ = fs::create_dir_all(native_dir);
            Err(err)
        }
    }
}

/// Prepared native host warm-cache mounts + FUSE baseline mtime state.
pub struct FuseWarmCaches {
    pub baseline_mtime: i64,
    pub bump_paths: Vec<String>,
    pub fail_closed: bool,
    pub managed_links: BTreeMap<String, String>,
    pub cache_dirs: Vec<(String, CacheDecl, PathBuf)>,
}

/// Prepare declared warm caches natively on host for a FUSE line or ephemeral FUSE run.
pub fn prepare_fuse_warm_caches(
    repo: &Repo,
    owner_id: &str,
    mount_root: &Path,
    commit_oid: Option<&str>,
    initial_baseline: i64,
) -> Result<FuseWarmCaches> {
    let mut baseline_mtime = initial_baseline;
    let mut bump_paths = Vec::new();
    let mut fail_closed = false;
    let mut managed_links = BTreeMap::new();
    let mut cache_dirs = Vec::new();

    if let Some(cid) = commit_oid {
        if let Ok(Some(commit)) = repo.get_commit(cid) {
            baseline_mtime = commit.timestamp.min(now_unix().saturating_sub(3));
            if let Ok(files) = repo.read_commit_files(&commit) {
                if let Some(rcfg) = files
                    .get("layr.toml")
                    .and_then(|f| std::str::from_utf8(&f.bytes).ok())
                    .and_then(|s| RepoConfig::parse(s).ok())
                {
                    for (cname, decl) in &rcfg.caches {
                        let native_dir = cache_native_dir(&repo.project_dir, owner_id, cname, &decl.path);
                        fs::create_dir_all(&native_dir)?;
                        let plat = PlatformKey::for_adapter(&decl.adapter);
                        if let Ok(Some(warm)) = CacheManager::find_warm_cache(repo, cid, cname, &plat) {
                            if let Ok(unpacked) = ensure_unpacked_tree(repo, &warm.tree_id) {
                                let _ = reflink_dir(&unpacked, &native_dir);
                                if let Ok((_rep, eff)) = relocate_warm_native_dir(
                                    &native_dir,
                                    mount_root,
                                    &decl.path,
                                    &decl.adapter,
                                    warm.baseline_mtime,
                                    true,
                                    false,
                                ) {
                                    baseline_mtime = eff.saturating_sub(1);
                                    if warm.commit_oid != cid && adapter_is_mtime_based(&decl.adapter) {
                                        match diff_commit_changed_paths(repo, &warm.commit_oid, cid) {
                                            Ok(Some((_unchanged, changed))) => bump_paths.extend(changed),
                                            _ => fail_closed = true,
                                        }
                                    }
                                }
                            }
                        }
                        managed_links.insert(decl.path.clone(), native_dir.to_string_lossy().to_string());
                        cache_dirs.push((cname.to_string(), decl.clone(), native_dir));
                    }
                }
            }
        }
    }
    if fail_closed {
        baseline_mtime = now_unix();
    }
    Ok(FuseWarmCaches {
        baseline_mtime,
        bump_paths,
        fail_closed,
        managed_links,
        cache_dirs,
    })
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
    /// True if a warm cache was found and unpacked, but relocation failed and Layr
    /// degraded cleanly to an empty cold directory.
    pub cold_fallback: bool,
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
        let baseline_mtime = compute_max_mtime(&real_src).unwrap_or_else(now_unix);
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
            let mut visited: HashSet<String> = HashSet::new();
            let mut queue: VecDeque<String> = VecDeque::new();
            queue.push_back(commit_oid.to_string());
            visited.insert(commit_oid.to_string());

            let mut cache_stmt = conn.prepare(
                "SELECT commit_oid, cache_name, os, arch, toolchain, tree_id,
                        baseline_mtime, bytes, created_at, last_used_at
                 FROM cache_entries
                 WHERE commit_oid = ?1 AND cache_name = ?2 AND os = ?3 AND arch = ?4 AND toolchain = ?5",
            )?;
            let mut parents_stmt =
                conn.prepare("SELECT parents_json FROM commits WHERE oid = ?1")?;

            let mut steps = 0usize;
            const MAX_ANCESTOR_WALK: usize = 8192;

            while let Some(oid) = queue.pop_front() {
                steps += 1;
                if steps > MAX_ANCESTOR_WALK {
                    break;
                }

                let mut rows = cache_stmt.query(params![
                    oid,
                    cache_name,
                    platform.os,
                    platform.arch,
                    platform.toolchain,
                ])?;
                if let Some(r) = rows.next()? {
                    return Ok(Some(cache_entry_from_row(r)?));
                }

                let mut prows = parents_stmt.query(params![oid])?;
                if let Some(pr) = prows.next()? {
                    let parents_s: String = pr.get(0)?;
                    if let Ok(parents) = serde_json::from_str::<Vec<String>>(&parents_s) {
                        for p in parents {
                            if visited.insert(p.clone()) {
                                queue.push_back(p);
                            }
                        }
                    }
                }
            }
            Ok(None)
        })?;

        if let Some(mut rec) = found {
            let now = now_unix();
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
    /// (falling back cleanly to a cold empty directory on error), and expose it inside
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
    /// straight into the line's native cache directory instead of creating an intermediate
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
        let line_root = PathBuf::from(&line.path);
        fs::create_dir_all(&line_root)?;
        Repo::validate_workspace_rel_path(&line_root, &cache_decl.path)?;

        let native_dir = cache_native_dir(&repo.project_dir, line_name, cache_name, &cache_decl.path);
        let symlink_path = line_root.join(&cache_decl.path);

        // Look up exact or ancestor warm cache (trying `cache_name`, then `cache_decl.path` if distinct)
        let mut warm = Self::find_warm_cache(repo, commit_oid, cache_name, platform)?;
        if warm.is_none() && cache_name != cache_decl.path {
            warm = Self::find_warm_cache(repo, commit_oid, &cache_decl.path, platform)?;
        }

        let mut warm_hit = false;
        let mut exact_hit = false;
        let mut inherited_from = None;
        let mut cold_fallback = false;
        let mut tree_id = None;
        let mut baseline_mtime = None;
        let mut relocate_report = None;
        let mut diagnostic = None;

        if let Some(entry) = warm {
            let existing_unpacked = repo
                .project_dir
                .join("caches")
                .join("_unpacked")
                .join(entry.tree_id.to_hex());
            if direct_unpack && !existing_unpacked.is_dir() {
                // Single-line CI fast path: unpack directly into `native_dir` (atomic rename
                // from a sibling staging directory) to avoid writing tens of GB twice on ext4.
                unpack_tree_directly(repo, &entry.tree_id, &native_dir)?;
            } else {
                // 1. Ensure hot unpacked copy `<project_dir>/caches/_unpacked/<tree_id>` exists
                let unpacked_dir = ensure_unpacked_tree(repo, &entry.tree_id)?;

                // 2. Reflink-clone hot unpacked copy into `<project_dir>/caches/<line_name>/<cache_name>`
                reflink_dir(&unpacked_dir, &native_dir).with_context(|| {
                    format!(
                        "reflink_dir {} -> {}",
                        unpacked_dir.display(),
                        native_dir.display()
                    )
                })?;
            }

            // 3. Run build-system relocation adapter on the native host directory
            match relocate_warm_native_dir(
                &native_dir,
                &line_root,
                &cache_decl.path,
                &cache_decl.adapter,
                entry.baseline_mtime,
                false,
                true,
            ) {
                Ok((rep, eff_baseline)) => {
                    warm_hit = true;
                    exact_hit = entry.commit_oid == commit_oid;
                    inherited_from = Some(entry.commit_oid.clone());
                    tree_id = Some(entry.tree_id);
                    baseline_mtime = Some(eff_baseline);
                    relocate_report = Some(rep);

                    // Soundness invariant for mtime-based build systems (Cargo, Ninja):
                    // unchanged files < eff_baseline; changed/dirty files > eff_baseline.
                    if adapter_is_mtime_based(&cache_decl.adapter) {
                        let _ = sync_workspace_source_mtimes(
                            repo,
                            &line_root,
                            &entry.commit_oid,
                            commit_oid,
                            eff_baseline,
                            &line.dirty_paths,
                        );
                    }
                }
                Err(err) => {
                    cold_fallback = true;
                    diagnostic = Some(format!(
                        "cache '{}' relocation failed ({}); degraded cleanly to cold empty directory",
                        cache_name, err
                    ));
                }
            }
        } else {
            // Cold cache: ensure empty native directory exists
            let _ = remove_path_any(&native_dir);
            fs::create_dir_all(&native_dir)?;
        }

        // 4. Expose `<project_dir>/caches/<line_name>/<cache_name>` inside the line via managed symlink
        install_managed_symlink(&native_dir, &symlink_path)?;

        Ok(MaterializeReport {
            line_name: line_name.to_string(),
            cache_name: cache_name.to_string(),
            native_dir,
            symlink_path,
            warm_hit,
            exact_hit,
            inherited_from,
            cold_fallback,
            tree_id,
            baseline_mtime,
            relocate_report,
            diagnostic,
        })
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
        let cfg = RepoConfig::load(Path::new(&line.path)).unwrap_or_default();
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

fn unpack_tree_directly(repo: &Repo, tree_id: &ObjectId, native_dir: &Path) -> Result<()> {
    let parent = native_dir
        .parent()
        .ok_or_else(|| anyhow!("native cache dir has no parent: {}", native_dir.display()))?;
    fs::create_dir_all(parent)?;
    let tmp_name = format!(
        ".tmp-direct-{}-{}-{}",
        tree_id.short(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let tmp_dir = parent.join(tmp_name);
    if let Err(err) = repo.pool.checkout_cache_tree(tree_id, &tmp_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).with_context(|| format!("direct checkout cache tree {tree_id}"));
    }
    if native_dir.symlink_metadata().is_ok() {
        let rm_res = if native_dir.is_dir() && !native_dir.symlink_metadata()?.file_type().is_symlink() {
            fs::remove_dir_all(native_dir)
        } else {
            fs::remove_file(native_dir)
        };
        if let Err(err) = rm_res {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(err).with_context(|| format!("remove existing {}", native_dir.display()));
        }
    }
    if let Err(err) = fs::rename(&tmp_dir, native_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).with_context(|| format!("publish direct cache dir {}", native_dir.display()));
    }
    Ok(())
}

pub fn ensure_unpacked_tree(repo: &Repo, tree_id: &ObjectId) -> Result<PathBuf> {
    let unpacked_root = repo.project_dir.join("caches").join("_unpacked");
    fs::create_dir_all(&unpacked_root)?;
    let final_dir = unpacked_root.join(tree_id.to_hex());
    if final_dir.is_dir() {
        return Ok(final_dir);
    }

    let tmp_name = format!(
        ".tmp-{}-{}-{}",
        tree_id.short(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let tmp_dir = unpacked_root.join(tmp_name);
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

fn compute_max_mtime(dir: &Path) -> Option<i64> {
    let mut max_ts: Option<i64> = None;
    fn walk(d: &Path, max_ts: &mut Option<i64>) {
        if let Ok(entries) = fs::read_dir(d) {
            for e in entries.flatten() {
                let p = e.path();
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if let Ok(modified) = meta.modified() {
                        if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                            let secs = dur.as_secs() as i64;
                            *max_ts = Some(max_ts.map_or(secs, |cur| cur.max(secs)));
                        }
                    }
                    if meta.is_dir() && !meta.file_type().is_symlink() {
                        walk(&p, max_ts);
                    }
                }
            }
        }
    }
    walk(dir, &mut max_ts);
    max_ts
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

fn install_managed_symlink(native_dir: &Path, symlink_path: &Path) -> Result<()> {
    if let Some(parent) = symlink_path.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_path_any(symlink_path)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(native_dir, symlink_path).with_context(|| {
            format!(
                "create managed cache symlink {} -> {}",
                symlink_path.display(),
                native_dir.display()
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        bail!("managed cache symlinks require Unix");
    }
    Ok(())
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

/// Partition `target_commit_oid`'s Git tree into files unchanged since `warm_commit_oid`
/// (`(rel_path, git_blob_oid)`) and files added/modified since `warm_commit_oid`.
///
/// Traverses Git tree objects ONLY (zero blob reads from the object pool).
/// Returns `Ok(None)` if either commit or its Git tree cannot be loaded (callers must fail closed).
pub fn diff_commit_changed_paths(
    repo: &Repo,
    warm_commit_oid: &str,
    target_commit_oid: &str,
) -> Result<Option<(Vec<(String, GitOid)>, Vec<String>)>> {
    let Some(warm_commit) = repo.get_commit(warm_commit_oid)? else {
        return Ok(None);
    };
    let Some(target_commit) = repo.get_commit(target_commit_oid)? else {
        return Ok(None);
    };
    let Ok(warm_tree) = GitOid::from_hex(&warm_commit.tree_id) else {
        return Ok(None);
    };
    let Ok(target_tree) = GitOid::from_hex(&target_commit.tree_id) else {
        return Ok(None);
    };

    fn collect_tree_oids(
        pool: &ObjectPool,
        tree_oid: &GitOid,
        prefix: &str,
        out: &mut HashMap<String, (u32, GitOid)>,
    ) -> Result<()> {
        let (kind, raw) = pool.get_git_object(tree_oid)?;
        if kind != GitObjKind::Tree {
            bail!("expected git tree at {tree_oid}");
        }
        for e in decode_git_tree(&raw)? {
            let path = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            if e.is_dir() {
                collect_tree_oids(pool, &e.oid, &path, out)?;
            } else if e.mode != 0o120000 {
                out.insert(path, (e.mode & 0o777, e.oid));
            }
        }
        Ok(())
    }

    let mut target_map = HashMap::new();
    if collect_tree_oids(&repo.pool, &target_tree, "", &mut target_map).is_err() {
        return Ok(None);
    }

    if warm_tree == target_tree {
        let unchanged = target_map
            .into_iter()
            .map(|(p, (_mode, oid))| (p, oid))
            .collect();
        return Ok(Some((unchanged, Vec::new())));
    }

    let mut warm_map = HashMap::new();
    if collect_tree_oids(&repo.pool, &warm_tree, "", &mut warm_map).is_err() {
        return Ok(None);
    }

    let mut unchanged = Vec::with_capacity(target_map.len());
    let mut changed = Vec::new();
    for (path, (mode, oid)) in target_map {
        match warm_map.get(&path) {
            Some(&(wmode, woid)) if wmode == mode && woid == oid => {
                unchanged.push((path, oid));
            }
            _ => {
                changed.push(path);
            }
        }
    }
    Ok(Some((unchanged, changed)))
}

/// Synchronize workspace source file `mtime`s with a warm cache's clamped `baseline_mtime`
/// so mtime-based build systems (Cargo, Ninja) are BOTH **100% sound** (never false-`Fresh`
/// on modified code) AND **warm** (unchanged crates/files stay `Fresh`):
///
/// - Every file unchanged between `warm_commit_oid` and `target_commit_oid` whose on-disk
///   bytes still match its committed Git blob OID is set to `baseline_mtime - 1` (`< baseline`).
/// - Every file changed/added between `warm_commit_oid` and `target_commit_oid`, or modified
///   on disk (even same-length uncommitted edits!), is set to `max(now, baseline_mtime + 2)`
///   (`> baseline`, strictly newer than every `invoked.timestamp` / `.ninja_log`).
/// - If commit trees cannot be read, fails closed by bumping all workspace files to
///   `changed_mtime` so a stale cache can never mask a broken build.
pub fn sync_workspace_source_mtimes(
    repo: &Repo,
    line_root: &Path,
    warm_commit_oid: &str,
    target_commit_oid: &str,
    effective_baseline: i64,
    dirty_paths: &[String],
) -> Result<SourceMtimeSyncReport> {
    if effective_baseline <= 0 || !line_root.is_dir() {
        return Ok(SourceMtimeSyncReport::default());
    }

    let unchanged_ts = UNIX_EPOCH + Duration::from_secs(effective_baseline.saturating_sub(1) as u64);
    let changed_secs = now_unix().max(effective_baseline.saturating_add(2));
    let changed_ts = UNIX_EPOCH + Duration::from_secs(changed_secs as u64);

    let dirty_set: HashSet<&str> = dirty_paths.iter().map(String::as_str).collect();

    let Some((unchanged, changed)) =
        diff_commit_changed_paths(repo, warm_commit_oid, target_commit_oid)?
    else {
        // Fail-closed: bump all regular files under `line_root` (skipping `.git` and symlinks)
        let bumped = bump_all_workspace_files(line_root, changed_ts);
        return Ok(SourceMtimeSyncReport {
            unchanged_clamped: 0,
            changed_bumped: bumped,
            fail_closed: true,
        });
    };

    let unchanged_clamped = AtomicUsize::new(0);
    let changed_bumped = AtomicUsize::new(0);

    // 1. Always bump files changed/added between warm_commit and target_commit
    changed.par_iter().for_each(|rel| {
        let p = line_root.join(rel);
        if set_regular_file_mtime(&p, changed_ts) {
            changed_bumped.fetch_add(1, Ordering::Relaxed);
        }
    });

    // 2. For files unchanged in Git between warm_commit and target_commit, verify on-disk bytes
    //    match the committed Git blob before clamping to `unchanged_ts`; any uncommitted edit
    //    on disk (even same byte length!) is bumped to `changed_ts` instead.
    unchanged.par_iter().for_each(|(rel, expected_oid)| {
        let p = line_root.join(rel);
        if dirty_set.contains(rel.as_str()) {
            if set_regular_file_mtime(&p, changed_ts) {
                changed_bumped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            return;
        };
        if !meta.file_type().is_file() {
            return;
        }
        let Ok(bytes) = fs::read(&p) else {
            return;
        };
        let actual_oid = git_hash(GitObjKind::Blob, &bytes);
        if actual_oid == *expected_oid {
            if set_regular_file_mtime(&p, unchanged_ts) {
                unchanged_clamped.fetch_add(1, Ordering::Relaxed);
            }
        } else if set_regular_file_mtime(&p, changed_ts) {
            changed_bumped.fetch_add(1, Ordering::Relaxed);
        }
    });

    // 3. Also ensure any explicitly listed dirty/untracked paths are strictly newer than baseline
    for rel in dirty_paths {
        let p = line_root.join(rel);
        if set_regular_file_mtime(&p, changed_ts) {
            changed_bumped.fetch_add(1, Ordering::Relaxed);
        }
    }

    Ok(SourceMtimeSyncReport {
        unchanged_clamped: unchanged_clamped.load(Ordering::Relaxed),
        changed_bumped: changed_bumped.load(Ordering::Relaxed),
        fail_closed: false,
    })
}

/// Synchronize workspace source file `mtime`s directly against a native Git checkout (without
/// importing Git objects into a Layr `Repo`). Preserves the exact same soundness invariant as
/// [`sync_workspace_source_mtimes`]:
/// - Files changed/added between `warm_commit_oid` and `head_commit_oid` or dirty on disk get
///   `mtime = max(now, effective_baseline + 2)` (`> baseline`).
/// - Files unchanged in Git whose on-disk bytes still match their committed Git blob SHA-1 get
///   `mtime = effective_baseline - 1` (`< baseline`).
/// - If `warm_commit_oid` is unavailable in the local Git history (e.g. shallow clone), fails
///   closed by bumping all regular workspace files to `changed_ts`.
pub fn sync_workspace_source_mtimes_from_git(
    workspace: &Path,
    warm_commit_oid: &str,
    head_commit_oid: &str,
    effective_baseline: i64,
) -> Result<SourceMtimeSyncReport> {
    if effective_baseline <= 0 || !workspace.is_dir() {
        return Ok(SourceMtimeSyncReport::default());
    }

    let unchanged_ts = UNIX_EPOCH + Duration::from_secs(effective_baseline.saturating_sub(1) as u64);
    let changed_secs = now_unix().max(effective_baseline.saturating_add(2));
    let changed_ts = UNIX_EPOCH + Duration::from_secs(changed_secs as u64);

    // 1. Read tracked HEAD blobs: `<mode> <type> <sha1>\t<path>\0`
    let ls_tree = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["ls-tree", "-r", "-z", head_commit_oid])
        .output();
    let Ok(ls_tree) = ls_tree else {
        let bumped = bump_all_workspace_files(workspace, changed_ts);
        return Ok(SourceMtimeSyncReport {
            unchanged_clamped: 0,
            changed_bumped: bumped,
            fail_closed: true,
        });
    };
    if !ls_tree.status.success() {
        let bumped = bump_all_workspace_files(workspace, changed_ts);
        return Ok(SourceMtimeSyncReport {
            unchanged_clamped: 0,
            changed_bumped: bumped,
            fail_closed: true,
        });
    }

    // 2. Diff `warm_commit_oid` -> `head_commit_oid` (fail closed if warm commit is missing).
    let mut changed_set: HashSet<String> = HashSet::new();
    if warm_commit_oid != head_commit_oid {
        let diff = std::process::Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args([
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                warm_commit_oid,
                head_commit_oid,
            ])
            .output();
        let Ok(diff) = diff else {
            let bumped = bump_all_workspace_files(workspace, changed_ts);
            return Ok(SourceMtimeSyncReport {
                unchanged_clamped: 0,
                changed_bumped: bumped,
                fail_closed: true,
            });
        };
        if !diff.status.success() {
            let bumped = bump_all_workspace_files(workspace, changed_ts);
            return Ok(SourceMtimeSyncReport {
                unchanged_clamped: 0,
                changed_bumped: bumped,
                fail_closed: true,
            });
        }
        for raw in diff.stdout.split(|&b| b == 0) {
            if !raw.is_empty() {
                if let Ok(rel) = std::str::from_utf8(raw) {
                    changed_set.insert(rel.to_string());
                }
            }
        }
    }

    // 3. Collect dirty/untracked paths on disk (`git status --porcelain -z`).
    if let Ok(st) = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["status", "--porcelain", "-z"])
        .output()
    {
        if st.status.success() {
            let mut entries = st.stdout.split(|&b| b == 0);
            while let Some(raw) = entries.next() {
                if raw.len() < 4 {
                    continue;
                }
                let status_xy = &raw[..2];
                if let Ok(path) = std::str::from_utf8(&raw[3..]) {
                    changed_set.insert(path.to_string());
                }
                if status_xy[0] == b'R' || status_xy[0] == b'C' {
                    let _ = entries.next();
                }
            }
        }
    }

    let mut unchanged: Vec<(String, GitOid)> = Vec::new();
    let mut changed: Vec<String> = Vec::new();
    for rec in ls_tree.stdout.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let Some(tab_pos) = rec.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let Ok(header) = std::str::from_utf8(&rec[..tab_pos]) else {
            continue;
        };
        let Ok(rel) = std::str::from_utf8(&rec[tab_pos + 1..]) else {
            continue;
        };
        let mut parts = header.split_whitespace();
        let (Some(mode), Some(kind), Some(oid_hex)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if kind != "blob" || mode == "120000" {
            continue;
        }
        if changed_set.contains(rel) {
            changed.push(rel.to_string());
        } else if let Ok(oid) = GitOid::from_hex(oid_hex) {
            unchanged.push((rel.to_string(), oid));
        } else {
            changed.push(rel.to_string());
        }
    }

    let unchanged_clamped = AtomicUsize::new(0);
    let changed_bumped = AtomicUsize::new(0);

    changed.par_iter().for_each(|rel| {
        let p = workspace.join(rel);
        if set_regular_file_mtime(&p, changed_ts) {
            changed_bumped.fetch_add(1, Ordering::Relaxed);
        }
    });

    unchanged.par_iter().for_each(|(rel, expected_oid)| {
        let p = workspace.join(rel);
        let Ok(meta) = fs::symlink_metadata(&p) else {
            return;
        };
        if !meta.file_type().is_file() {
            return;
        }
        let Ok(bytes) = fs::read(&p) else {
            return;
        };
        if git_hash(GitObjKind::Blob, &bytes) == *expected_oid {
            if set_regular_file_mtime(&p, unchanged_ts) {
                unchanged_clamped.fetch_add(1, Ordering::Relaxed);
            }
        } else if set_regular_file_mtime(&p, changed_ts) {
            changed_bumped.fetch_add(1, Ordering::Relaxed);
        }
    });

    for rel in &changed_set {
        let p = workspace.join(rel);
        if set_regular_file_mtime(&p, changed_ts) {
            changed_bumped.fetch_add(1, Ordering::Relaxed);
        }
    }

    Ok(SourceMtimeSyncReport {
        unchanged_clamped: unchanged_clamped.load(Ordering::Relaxed),
        changed_bumped: changed_bumped.load(Ordering::Relaxed),
        fail_closed: false,
    })
}

fn set_regular_file_mtime(path: &Path, target: SystemTime) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    if let Ok(cur) = meta.modified() {
        if cur == target {
            return true;
        }
    }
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
    let count = AtomicUsize::new(0);
    files.par_iter().for_each(|p| {
        if set_regular_file_mtime(p, target) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    count.load(Ordering::Relaxed)
}
