//! Line-local CoW reflink cache adoption on `layr fork` and promotion on `layr land`.

use crate::action_cache::truncate_diagnostic;
use crate::adapters::{
    CACHE_META_FILE, CacheOriginMeta, Evidence, ORIGIN_VERSION, PlatformKey, RelocateReport, Stamp, adapter_for_name,
    clamp_baseline_mtime,
    node::{InstallChecks, installed, installed_at},
};
use crate::inputs::{InputFloor, capture_obligations, stamp_of};
use crate::store::{
    CacheManager, History, MAX_OBLIGATIONS, MAX_WARNING_SUMMARY_BYTES, MaterializeReport, RestoreBatch, SkipReason,
    cache_native_dir, dir_times, graph_is_empty, install_managed_symlink, relocate_and_verify, relocate_dir, remove_path_any,
    replace_dir, restore_order, summarize_warnings, tmp_sibling, validate_cache_dir, verify_donor_copy_mtimes,
    verify_unbumpable_dir,
};
use anyhow::{Context, Result, anyhow, bail};
use layr_core::{CacheDecl, LineRecord, Repo, now_unix};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Outcome of promoting declared caches from a landed source line into the target line.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromoteReport {
    pub promoted: Vec<String>,
    pub skipped: BTreeMap<String, String>,
}

/// Newest modification timestamp (with nanosecond precision) across all files, symlinks, and
/// directories under `dir`, excluding the root `.layr-cache-meta.json` sidecar.
pub(crate) fn newest_cache_stamp(dir: &Path) -> Result<Option<Stamp>> {
    let mut newest: Option<Stamp> = None;
    let mut note = |t: std::time::SystemTime| {
        let s = stamp_of(t);
        newest = Some(newest.map_or(s, |cur| cur.max(s)));
    };
    if let Ok(m) = fs::symlink_metadata(dir)
        && let Ok(t) = m.modified()
    {
        note(t);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).with_context(|| format!("read {}", d.display()))? {
            let p = e?.path();
            if d == dir && p.file_name().is_some_and(|n| n == CACHE_META_FILE) {
                continue;
            }
            let meta = fs::symlink_metadata(&p)?;
            if let Ok(t) = meta.modified() {
                note(t);
            }
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(newest)
}

fn non_main_layers_match(a: &LineRecord, b: &LineRecord) -> bool {
    a.layer_heads
        .iter()
        .filter(|(k, _)| k.as_str() != layr_core::MAIN_LAYER)
        .eq(b.layer_heads.iter().filter(|(k, _)| k.as_str() != layr_core::MAIN_LAYER))
}

/// Whether `donor` is a materialized line with the same stacked layers as `dst`.
fn can_donate(repo: &Repo, donor: &LineRecord, dst: &LineRecord) -> bool {
    donor.mount_kind != "lazy" && Path::new(&donor.path).is_dir() && !repo.vfs_offline(donor) && non_main_layers_match(donor, dst)
}

/// Whether `dir` is a cache directory with build outputs. An unreadable one counts as empty.
fn has_graph(dir: &Path) -> bool {
    dir.is_dir() && !graph_is_empty(dir).unwrap_or(true)
}

fn recorded_commit(dir: &Path) -> Option<String> {
    CacheOriginMeta::load(dir).ok().flatten().and_then(|m| m.commit().map(str::to_owned))
}

/// Resolve a relative symlink inside `root` without leaving `root`. Walks every path component
/// in POSIX kernel order (without lexical `..` folding before symlink expansion) up to 32 symlink
/// expansions and rejects absolute links, parent escapes, cycles, and unreadable metadata.
fn verify_symlink_contained(root: &Path, rel_link: &Path) -> Result<()> {
    enum Step {
        Normal(std::ffi::OsString),
        Parent,
    }
    let mut pending: VecDeque<Step> = rel_link
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(Step::Normal(s.to_os_string())),
            _ => None,
        })
        .collect();
    let (mut resolved, mut hops) = (Vec::<std::ffi::OsString>::new(), 0usize);
    while let Some(step) = pending.pop_front() {
        match step {
            Step::Parent => {
                if resolved.pop().is_none() {
                    bail!("unsafe symlink escaping cache root: {}", rel_link.display());
                } else {
                    continue;
                }
            }
            Step::Normal(s) => resolved.push(s),
        }
        let cur_rel: PathBuf = resolved.iter().collect();
        let m = match fs::symlink_metadata(root.join(&cur_rel)) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("symlink_metadata {}", cur_rel.display())),
        };
        if !m.file_type().is_symlink() {
            continue;
        }
        hops += 1;
        if hops > 32 {
            bail!("unsafe cyclic symlink in cache: {}", rel_link.display());
        }
        let target = fs::read_link(root.join(&cur_rel)).with_context(|| format!("read_link {}", cur_rel.display()))?;
        if target.is_absolute() {
            bail!("unsafe absolute symlink in cache: {} -> {}", cur_rel.display(), target.display());
        }
        resolved.pop();
        let mut expanded = Vec::new();
        for comp in target.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => expanded.push(Step::Parent),
                Component::Normal(s) => expanded.push(Step::Normal(s.to_os_string())),
                Component::RootDir | Component::Prefix(_) => {
                    bail!("unsafe absolute symlink in cache: {} -> {}", cur_rel.display(), target.display())
                }
            }
        }
        for s in expanded.into_iter().rev() {
            pending.push_front(s);
        }
    }
    Ok(())
}

pub(crate) fn verify_dir_symlinks_contained(root: &Path) -> Result<()> {
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let abs = if rel_dir.as_os_str().is_empty() { root.to_path_buf() } else { root.join(&rel_dir) };
        for entry in fs::read_dir(&abs).with_context(|| format!("read {}", abs.display()))? {
            let entry = entry?;
            let child_rel =
                if rel_dir.as_os_str().is_empty() { PathBuf::from(entry.file_name()) } else { rel_dir.join(entry.file_name()) };
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                verify_symlink_contained(root, &child_rel)?;
            } else if ft.is_dir() {
                stack.push(child_rel);
            }
        }
    }
    Ok(())
}

/// Check if `path` in `root` has both `mtime` and `ctime` strictly older than `bound`.
fn input_strictly_older_than(root: &Path, rel: &str, bound: Stamp) -> bool {
    let Ok(m) = fs::symlink_metadata(root.join(rel)) else { return false };
    let Ok(mt) = m.modified() else { return false };
    if stamp_of(mt) >= bound {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(ns) = u32::try_from(m.ctime_nsec()) else { return false };
        if ns >= 1_000_000_000 || m.ctime() <= 0 || (m.ctime(), ns) >= bound {
            return false;
        }
    }
    true
}

/// Verify whether a clean donor graph previously stamped at `old_commit` genuinely rebuilt every
/// changed/added path in `old_commit..donor_head` with zero deletions and zero pending obligations.
fn can_advance_source_commit(
    repo: &Repo,
    donor_root: &Path,
    old_commit: &str,
    donor_head: &str,
    floor: &InputFloor,
    settled_at: Option<Stamp>,
) -> Result<bool> {
    if old_commit == donor_head || !repo.is_ancestor(old_commit, donor_head)? {
        return Ok(false);
    }
    let Some(changed) = repo.changed_paths_between(old_commit, donor_head)? else {
        return Ok(false);
    };
    let (listing_new, listing_old) = (History::Layr(repo).listing(donor_head)?, History::Layr(repo).listing(old_commit)?);
    if !capture_obligations(donor_root, &listing_new, floor, settled_at, None, false, MAX_OBLIGATIONS).is_ok_and(|c| c.is_empty())
    {
        return Ok(false);
    }
    for p in &changed {
        if !listing_new.contains_key(p) {
            return Ok(false);
        }
        match floor.for_file(p) {
            Some(bound) if !input_strictly_older_than(donor_root, p, bound) => return Ok(false),
            None if !listing_old.contains_key(p) => return Ok(false),
            _ => {}
        }
    }
    Ok(true)
}

/// CoW-reflink `donor_dir` from `donor` into `dst`'s isolated cache location, run adapter
/// validation/relocation, and swap atomically. On any error, removes staging, leaves `dst` and
/// `batch` completely untouched, and restores any previous `dst_native`.
#[allow(clippy::too_many_arguments)]
fn transfer_live_cache(
    repo: &Repo,
    donor: &LineRecord,
    dst: &LineRecord,
    cache_name: &str,
    decl: &CacheDecl,
    donor_dir: &Path,
    tag: &str,
    batch: &mut RestoreBatch,
) -> Result<MaterializeReport> {
    if !non_main_layers_match(donor, dst) {
        bail!("layer_mismatch: donor and destination stacked layers differ");
    }
    let handler = adapter_for_name(&decl.adapter);
    if handler.is_build_active(donor_dir) {
        bail!("donor_busy: active external build holds cache lock");
    }
    let uses_mtime = handler.uses_mtime();
    let physical = handler.in_workspace();
    let donor_root = Path::new(&donor.path);
    let dst_root = Path::new(&dst.path);
    Repo::validate_workspace_rel_path(dst_root, &decl.path)?;
    let dst_link = dst_root.join(&decl.path);
    let dst_native = if physical {
        dst_link.clone()
    } else {
        let dir = cache_native_dir(&repo.project_dir, &dst.name, cache_name, &decl.path);
        validate_cache_dir(repo, &dir)?;
        dir
    };
    let platform = PlatformKey::for_workspace(&decl.adapter, dst_root);
    let donor_head = donor.layer_heads.get("main").cloned();
    let dst_head = dst.layer_heads.get("main").cloned();
    let mut trial = batch.clone();
    if uses_mtime {
        trial.read_workspace(repo)?;
        if donor_head.is_none() {
            bail!("unverified: donor build history is unknown");
        }
    }

    let staging = tmp_sibling(&dst_native, tag)?;
    struct TransferOut {
        reloc: RelocateReport,
        eff: i64,
        newest: Option<i64>,
        commit_ref: Option<String>,
    }
    let res = (|| -> Result<TransferOut> {
        layr_objects::reflink::reflink_dir_no_replace(donor_dir, &staging)
            .with_context(|| format!("reflink {} -> {}", donor_dir.display(), staging.display()))?;
        if handler.evidence() != Evidence::Install {
            verify_dir_symlinks_contained(&staging)?;
        }
        let loaded = CacheOriginMeta::load(&staging)?;
        let unmarked = loaded.is_none();
        let mut meta = loaded.unwrap_or_default();
        if !unmarked && !meta.adapter.is_empty() && adapter_for_name(&meta.adapter).name() != handler.name() {
            bail!("adapter_mismatch: donor cache adapter '{}' does not match '{}'", meta.adapter, decl.adapter);
        }
        if !unmarked && uses_mtime && (meta.version != ORIGIN_VERSION || meta.obligations.is_none()) {
            bail!("degraded: donor cache has unknown build history");
        }
        if handler.evidence() == Evidence::Install {
            let alias = decl.adapter.to_ascii_lowercase();
            if !unmarked && meta.install_identity.is_none() {
                if meta.lockfile_hash.is_none() {
                    bail!("node_modules cache missing recorded lockfile hash");
                }
                bail!("unverified: legacy install lacks manifest identity");
            }
            let staged_install = installed_at(&alias, donor_root, Path::new(&decl.path), &staging)
                .context("unverified: the cloned install does not match its lockfile")?;
            if !unmarked && meta.install_identity.as_deref() != Some(staged_install.inputs.v3_id.as_str()) {
                bail!("unverified: the install does not match its saved lockfile hash");
            }
            meta.version = ORIGIN_VERSION;
            meta.install_identity = Some(staged_install.inputs.v3_id);
            meta.lockfile_hash = Some(staged_install.inputs.legacy_id);
        }
        if let Some(saved) = &meta.platform {
            if !platform.known() || saved.raw() != platform.raw() {
                bail!("toolchain_changed: incompatible live build");
            }
        } else {
            let donor_plat = PlatformKey::for_workspace(&decl.adapter, donor_root);
            if !platform.known() || !donor_plat.known() || donor_plat.raw() != platform.raw() {
                bail!("toolchain_changed: donor workspace toolchain does not match destination");
            }
            meta.platform = Some(platform.raw());
        }
        if physical && meta.graph_path.is_none() {
            meta.graph_path = Some(PathBuf::from(&decl.path));
        }
        if uses_mtime {
            verify_donor_copy_mtimes(&staging, donor_dir)?;
            let Some(ref floor) = handler.input_floor(&staging, Some(donor_root), &decl.path)? else {
                bail!("empty_graph: donor cache has no comparison outputs");
            };
            let donor_dirty: Vec<String> =
                repo.workspace_changes_unlocked(donor)?.into_values().flatten().map(|f| f.path).collect();
            let head_str = donor_head.as_deref().ok_or_else(|| anyhow!("unverified: donor build history is unknown"))?;
            let prior_commit = meta.commit().map(str::to_owned);
            let prior_clean = meta.obligations.as_ref().is_some_and(BTreeMap::is_empty);
            let advanced = match prior_commit.as_deref() {
                Some(old) if old != head_str && prior_clean && donor_dirty.is_empty() => {
                    can_advance_source_commit(repo, donor_root, old, head_str, floor, meta.settled_at)?
                }
                _ => false,
            };
            if advanced {
                meta.version = ORIGIN_VERSION;
                meta.source_commit = Some(head_str.to_owned());
                meta.obligations = Some(BTreeMap::new());
                meta.settled_at = None;
            } else {
                let commit = prior_commit.unwrap_or_else(|| head_str.to_owned());
                let listing = History::Layr(repo).listing(&commit)?;
                let mut captured =
                    capture_obligations(donor_root, &listing, floor, meta.settled_at, None, false, MAX_OBLIGATIONS).map_err(
                        |r| match r {
                            SkipReason::PendingInputs => anyhow!("pending_inputs: donor has too many changed inputs"),
                            _ => anyhow!("unknown: cannot capture donor inputs"),
                        },
                    )?;
                for p in donor_dirty {
                    captured.insert(p, (0, 0));
                }
                meta.version = ORIGIN_VERSION;
                meta.source_commit.get_or_insert(commit);
                let owed = meta.obligations.get_or_insert_default();
                for (k, v) in captured {
                    owed.entry(k)
                        .and_modify(|cur| {
                            if *cur != (0, 0) && (v == (0, 0) || v > *cur) {
                                *cur = v;
                            }
                        })
                        .or_insert(v);
                }
                if owed.len() > MAX_OBLIGATIONS {
                    bail!("pending_inputs: donor has too many changed inputs");
                }
            }
            meta.baseline_mtime = floor.min_output.0.min(clamp_baseline_mtime(0));
        } else {
            meta.baseline_mtime = now_unix();
            if let Some(ref commit) = donor_head {
                meta.version = ORIGIN_VERSION;
                meta.source_commit = Some(commit.clone());
            }
        }
        meta.origin_root = Some(donor_root.to_string_lossy().into_owned());
        let commit_ref = meta.source_commit.clone().or_else(|| donor_head.clone());
        let baseline = meta.baseline_mtime;

        if physical {
            let (reloc, eff, newest) = replace_dir(&staging, &dst_native, |_| {
                let times = if uses_mtime { dir_times(&dst_native)? } else { Vec::new() };
                let (reloc, eff) =
                    relocate_and_verify(&dst_native, Some(meta), dst_root, &decl.path, &decl.adapter, baseline, |eff, owed| {
                        if !uses_mtime {
                            return Ok((Vec::new(), Vec::new()));
                        }
                        trial.prepare(History::Layr(repo), dst_root, commit_ref.as_deref(), Some(eff), owed)
                    })?;
                let newest = if uses_mtime { trial.settle_outputs(&dst_native, times, dst_root)? } else { None };
                Ok((reloc, eff, newest))
            })?;
            Ok(TransferOut { reloc, eff, newest, commit_ref })
        } else {
            // Relocate in staging BEFORE mutating `dst_native` or `dst_root` mtimes; then swap
            // `dst_native`, prepare mtimes, settle outputs, and install managed symlink under one
            // `replace_dir` rollback guard so any failure restores the previous `dst_native`.
            let times = if uses_mtime { dir_times(&staging)? } else { Vec::new() };
            let (mut reloc, eff, old_root, reloc_meta) =
                relocate_dir(&staging, Some(meta), dst_root, &decl.path, &decl.adapter, baseline)?;
            let newest = replace_dir(&staging, &dst_native, |_| {
                let newest = if uses_mtime {
                    let (unbumpable, bumped_links) = trial.prepare(
                        History::Layr(repo),
                        dst_root,
                        commit_ref.as_deref(),
                        Some(eff),
                        reloc_meta.obligations.as_ref(),
                    )?;
                    if !unbumpable.is_empty() || !bumped_links.is_empty() {
                        reloc.warnings.extend(verify_unbumpable_dir(
                            &dst_native,
                            dst_root,
                            &decl.path,
                            Some(&decl.adapter),
                            eff,
                            old_root.as_deref(),
                            &unbumpable,
                            &bumped_links,
                        )?);
                    }
                    let moved_times: Vec<_> = times
                        .into_iter()
                        .filter_map(|(p, t)| p.strip_prefix(&staging).ok().map(|rel| (dst_native.join(rel), t)))
                        .collect();
                    trial.settle_outputs(&dst_native, moved_times, dst_root)?
                } else {
                    None
                };
                install_managed_symlink(&dst_native, &dst_link)?;
                Ok(newest)
            })?;
            Ok(TransferOut { reloc, eff, newest, commit_ref })
        }
    })();

    let TransferOut { reloc, eff, newest, commit_ref } = match res {
        Ok(v) => v,
        Err(err) => {
            let _ = remove_path_any(&staging);
            return Err(err);
        }
    };

    let replayed = if uses_mtime && let Some(ref c) = commit_ref { trial.restored_graph(c, eff, newest) } else { 0 };
    *batch = trial;

    let mut rep = MaterializeReport::empty(&dst.name, cache_name, dst_native, dst_link);
    rep.warm_hit = true;
    rep.exact_hit = commit_ref.is_some() && commit_ref == dst_head;
    rep.inherited_from = commit_ref.or(donor_head);
    rep.baseline_mtime = Some(eff);
    rep.platform = Some(platform);
    rep.replayed_obligations = replayed;
    rep.diagnostic = summarize_warnings(&reloc.warnings).map(|s| truncate_diagnostic(&s, MAX_WARNING_SUMMARY_BYTES));
    rep.relocate_report = Some(reloc);
    Ok(rep)
}

/// BFS commit distances from `start` over `commits.parents_json` (distance 0 = `start`),
/// stopping as soon as every OID in `targets` has been reached.
fn ancestor_distances(repo: &Repo, start: &str, targets: &HashSet<&str>, limit: usize) -> Result<HashMap<String, usize>> {
    repo.db.read(|conn| {
        let mut parents = conn.prepare_cached("SELECT parents_json FROM commits WHERE oid = ?1")?;
        let mut dists = HashMap::new();
        let mut remaining = targets.len();
        let mut queue = VecDeque::from([(start.to_owned(), 0usize)]);
        while let Some((oid, d)) = queue.pop_front() {
            if dists.len() >= limit || dists.contains_key(&oid) {
                continue;
            }
            let hit = targets.contains(oid.as_str());
            dists.insert(oid.clone(), d);
            if hit {
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
            if let Some(raw) = parents.query_row([&oid], |r| r.get::<_, String>(0)).optional()?
                && let Ok(ps) = serde_json::from_str::<Vec<String>>(&raw)
            {
                for p in ps {
                    queue.push_back((p, d + 1));
                }
            }
        }
        Ok(dists)
    })
}

fn candidate_donor_lines(
    repo: &Repo,
    dst: &LineRecord,
    from_hint: Option<&str>,
    cache_name: &str,
    decl: &CacheDecl,
    allow_ancestors: bool,
) -> Result<Vec<(String, usize)>> {
    let Some(dst_head) = dst.layer_heads.get("main").map(String::as_str) else {
        return Ok(Vec::new());
    };
    let hint_name = from_hint.map(|r| r.strip_prefix("refs/heads/").unwrap_or(r));
    // Filter to lines that actually have a non-empty cache directory before walking commit ancestry.
    let eligible: Vec<(String, String)> = repo
        .list_lines()?
        .into_iter()
        .filter_map(|line| {
            if line.name == dst.name || !can_donate(repo, &line, dst) {
                return None;
            }
            let h = line.layer_heads.get("main")?.clone();
            if !allow_ancestors && h != dst_head {
                return None;
            }
            let dir = CacheManager::declared_dir(repo, Path::new(&line.path), Some(&line.name), cache_name, decl).ok()?;
            has_graph(&dir).then_some((line.name, h))
        })
        .collect();
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    let need_ancestors: HashSet<&str> = eligible.iter().map(|(_, h)| h.as_str()).filter(|&h| h != dst_head).collect();
    let dists = if allow_ancestors && !need_ancestors.is_empty() {
        ancestor_distances(repo, dst_head, &need_ancestors, 8192)?
    } else {
        HashMap::from([(dst_head.to_owned(), 0usize)])
    };
    let mut ranked: Vec<(usize, u8, String)> = eligible
        .into_iter()
        .filter_map(|(name, h)| {
            let dist = if h == dst_head { 0 } else { *dists.get(&h)? };
            let tier = if hint_name == Some(name.as_str()) {
                0u8
            } else if name == layr_core::MAIN_LAYER {
                1u8
            } else {
                2u8
            };
            Some((dist, tier, name))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    Ok(ranked.into_iter().map(|(d, _, n)| (n, d)).collect())
}

fn should_promote_cache(
    decl: &CacheDecl,
    src_dir: &Path,
    dst_root: &Path,
    dst_existing: Option<&Path>,
    landed_src_oid: &str,
    merged_oid: &str,
) -> Result<bool> {
    let Some(dst_dir) = dst_existing.filter(|d| has_graph(d)) else { return Ok(true) };
    let handler = adapter_for_name(&decl.adapter);
    if handler.evidence() == Evidence::Install {
        let alias = decl.adapter.to_ascii_lowercase();
        if installed(&alias, dst_root, Path::new(&decl.path), &mut InstallChecks::default()).is_none() {
            return Ok(true);
        }
    }
    let linear = merged_oid == landed_src_oid;
    if linear
        && handler.evidence() == Evidence::History
        && recorded_commit(src_dir).as_deref() == Some(landed_src_oid)
        && recorded_commit(dst_dir).as_deref() != Some(merged_oid)
    {
        return Ok(true);
    }
    Ok(newest_cache_stamp(src_dir)? > newest_cache_stamp(dst_dir)?)
}

impl CacheManager {
    /// Adopt a declared cache for a freshly created line via CoW reflink from a live donor line
    /// (without requiring any central `cache_entries` / `_unpacked/` entry). Returns `Ok(None)`
    /// if no safe eligible donor exists so the caller can fall back to the central store or cold.
    #[allow(clippy::too_many_arguments)]
    pub fn adopt_from_donor_lines(
        repo: &Repo,
        dst: &LineRecord,
        from_hint: Option<&str>,
        cache_name: &str,
        decl: &CacheDecl,
        allow_ancestors: bool,
        require_exact_commit: bool,
        batch: &mut RestoreBatch,
    ) -> Result<Option<MaterializeReport>> {
        let Some(dst_head) = dst.layer_heads.get("main").map(String::as_str) else {
            return Ok(None);
        };
        for (donor_name, _) in candidate_donor_lines(repo, dst, from_hint, cache_name, decl, allow_ancestors)? {
            let Ok(_donor_lock) = repo.try_lock_line_workspace(&donor_name) else { continue };
            // Re-read donor under its workspace lock and skip lines with pending workspace ops.
            let Ok(Some(donor)) = repo.get_line(&donor_name) else { continue };
            if !can_donate(repo, &donor, dst) || repo.has_pending_workspace_op(&donor.name).unwrap_or(true) {
                continue;
            }
            let Some(h) = donor.layer_heads.get("main").map(String::as_str) else { continue };
            if h != dst_head && (!allow_ancestors || !repo.is_ancestor(h, dst_head).unwrap_or(false)) {
                continue;
            }
            let donor_root = Path::new(&donor.path);
            let Ok(donor_dir) = Self::declared_dir(repo, donor_root, Some(&donor.name), cache_name, decl) else { continue };
            if !has_graph(&donor_dir) {
                continue;
            }
            if require_exact_commit && recorded_commit(&donor_dir).as_deref() != Some(dst_head) {
                continue;
            }
            if let Ok(rep) = transfer_live_cache(repo, &donor, dst, cache_name, decl, &donor_dir, "donor", batch) {
                return Ok(Some(rep));
            }
        }
        Ok(None)
    }

    /// Safely promote eligible declared caches from `src_name` to `dst_name` via CoW reflink and
    /// adapter relocation after a clean `layr land`. Fails closed per cache without corrupting
    /// `dst_name`'s existing caches or failing the land.
    pub fn promote_landed_caches(
        repo: &Repo,
        src_name: &str,
        dst_name: &str,
        landed_src_oid: &str,
        merged_oid: &str,
    ) -> Result<PromoteReport> {
        let mut report = PromoteReport::default();
        if src_name == dst_name {
            return Ok(report);
        }
        let Some(dst_pre) = repo.get_line(dst_name)? else {
            return Ok(report);
        };
        if dst_pre.mount_kind != "native" || !Path::new(&dst_pre.path).is_dir() {
            return Ok(report);
        }
        let config = repo.load_effective_config(Some(Path::new(&dst_pre.path)))?;
        if config.caches.is_empty() {
            return Ok(report);
        }
        let mut names = [src_name, dst_name];
        names.sort_unstable();
        let _locks: Vec<_> = names.into_iter().map(|n| repo.lock_line_workspace(n)).collect::<Result<_>>()?;
        let (Some(src), Some(dst)) = (repo.get_line(src_name)?, repo.get_line(dst_name)?) else {
            return Ok(report);
        };
        let (src_root, dst_root) = (Path::new(&src.path), Path::new(&dst.path));
        if dst.mount_kind != "native"
            || src.mount_kind == "lazy"
            || !dst_root.is_dir()
            || !src_root.is_dir()
            || repo.vfs_offline(&src)
        {
            return Ok(report);
        }
        if repo.has_pending_workspace_op(&src.name)?
            || repo.has_pending_workspace_op(&dst.name)?
            || !non_main_layers_match(&src, &dst)
        {
            return Ok(report);
        }
        if dst.layer_heads.get("main").map(String::as_str) != Some(merged_oid)
            || src.layer_heads.get("main").map(String::as_str) != Some(landed_src_oid)
        {
            return Ok(report);
        }
        let config = repo.load_effective_config(Some(dst_root))?;
        if config.caches.is_empty() {
            return Ok(report);
        }
        let src_cache = |cname: &str, decl: &CacheDecl| {
            Self::declared_dir(repo, src_root, Some(&src.name), cname, decl).ok().filter(|d| has_graph(d))
        };
        if !config.caches.iter().any(|(cname, decl)| src_cache(cname, decl).is_some()) {
            return Ok(report);
        }
        if !repo.workspace_changes_unlocked(&dst)?.is_empty() {
            return Ok(report);
        }

        let mut batch = RestoreBatch::for_workspace(&dst);
        for (cname, decl) in restore_order(config.caches) {
            let dst_existing = Self::declared_dir(repo, dst_root, Some(&dst.name), &cname, &decl).ok();
            let preserve_dst = |batch: &mut RestoreBatch| match &dst_existing {
                Some(d) => batch.preserve(Some(&decl.adapter), d, None),
                None => batch.preserve(None, &dst_root.join(&decl.path), None),
            };
            let Some(src_dir) = src_cache(&cname, &decl) else {
                preserve_dst(&mut batch);
                continue;
            };
            if !should_promote_cache(&decl, &src_dir, dst_root, dst_existing.as_deref(), landed_src_oid, merged_oid)? {
                preserve_dst(&mut batch);
                report.skipped.insert(cname, "target cache is already up to date".into());
                continue;
            }
            match transfer_live_cache(repo, &src, &dst, &cname, &decl, &src_dir, "promote", &mut batch) {
                Ok(mut rep) => {
                    batch.include(&decl, &mut rep)?;
                    report.promoted.push(cname);
                }
                Err(err) => {
                    preserve_dst(&mut batch);
                    report.skipped.insert(cname, truncate_diagnostic(&format!("{err:#}"), MAX_WARNING_SUMMARY_BYTES));
                }
            }
        }
        if !report.promoted.is_empty() {
            batch.finish(dst_root, &mut [])?;
            repo.mark_line_cache_owner(&dst);
            repo.sync_line_cache_excludes(&dst);
        }
        Ok(report)
    }
}
