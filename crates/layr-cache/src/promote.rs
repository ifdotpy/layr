//! Line-local CoW reflink cache adoption on `layr fork` and promotion on `layr land`.

use crate::action_cache::truncate_diagnostic;
use crate::adapters::{
    adapter_for_name, clamp_baseline_mtime,
    node::{installed, InstallChecks},
    CacheOriginMeta, Evidence, PlatformKey, RelocateReport, Stamp, CACHE_META_FILE, ORIGIN_VERSION,
};
use crate::inputs::{capture_obligations, stamp_of};
use crate::store::{
    cache_native_dir, dir_times, graph_is_empty, install_managed_symlink, relocate_and_verify,
    remove_path_any, replace_dir, restore_order, summarize_warnings, tmp_sibling, validate_cache_dir,
    verify_donor_copy_mtimes, CacheManager, History, MaterializeReport, RestoreBatch, SkipReason,
    MAX_OBLIGATIONS, MAX_WARNING_SUMMARY_BYTES, UNVERIFIED_TOOLCHAIN,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, CacheDecl, LineRecord, Repo};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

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
    if let Ok(m) = fs::symlink_metadata(dir) && let Ok(t) = m.modified() { note(t); }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).with_context(|| format!("read {}", d.display()))? {
            let p = e?.path();
            if d == dir && p.file_name().is_some_and(|n| n == CACHE_META_FILE) { continue; }
            let meta = fs::symlink_metadata(&p)?;
            if let Ok(t) = meta.modified() { note(t); }
            if meta.is_dir() { stack.push(p); }
        }
    }
    Ok(newest)
}

/// CoW-reflink `donor_dir` from `donor` into `dst`'s isolated cache location, run adapter
/// validation/relocation, and swap atomically. On any error, removes staging and leaves `dst`
/// untouched.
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
    let handler = adapter_for_name(&decl.adapter);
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
    if uses_mtime {
        batch.read_workspace(repo)?;
        if donor_head.is_none() { bail!("unverified: donor build history is unknown"); }
    }

    let staging = tmp_sibling(&dst_native, tag)?;
    struct TransferOut {
        reloc: RelocateReport,
        eff: i64,
        newest: Option<i64>,
        commit_ref: Option<String>,
        unverified_tc: bool,
    }
    let res = (|| -> Result<TransferOut> {
        layr_objects::reflink::reflink_dir_no_replace(donor_dir, &staging)
            .with_context(|| format!("reflink {} -> {}", donor_dir.display(), staging.display()))?;
        let loaded = CacheOriginMeta::load(&staging)?;
        let unmarked = loaded.is_none();
        let mut meta = loaded.unwrap_or_default();
        if handler.evidence() == Evidence::Install {
            let alias = decl.adapter.to_ascii_lowercase();
            if !unmarked && meta.install_identity.is_none() {
                if meta.lockfile_hash.is_none() { bail!("node_modules cache missing recorded lockfile hash"); }
                bail!("unverified: legacy install lacks manifest identity");
            }
            let (v3_id, legacy_id) = installed(&alias, donor_root, Path::new(&decl.path), &mut InstallChecks::default())
                .context("unverified: the install does not match its lockfile")?;
            if !unmarked && meta.install_identity.as_deref() != Some(v3_id.as_str()) {
                bail!("unverified: the install does not match its saved lockfile hash");
            }
            meta.version = ORIGIN_VERSION;
            meta.install_identity = Some(v3_id);
            meta.lockfile_hash = Some(legacy_id);
        }
        let mut unverified_tc = false;
        if let Some(saved) = &meta.platform {
            if !platform.known() || saved.raw() != platform.raw() {
                bail!("toolchain_changed: incompatible live build");
            }
        } else if handler.executable(&decl.adapter).is_some() {
            unverified_tc = true;
        }
        if uses_mtime {
            verify_donor_copy_mtimes(&staging, donor_dir)?;
            let floor = handler.input_floor(&staging, Some(donor_root), &decl.path)?;
            if let Some(ref floor) = floor {
                let commit = donor_head.as_deref().ok_or_else(|| anyhow!("unverified: donor build history is unknown"))?;
                let listing = History::Layr(repo).listing(commit)?;
                let mut captured = capture_obligations(
                    donor_root, &listing, floor, meta.settled_at, None, false, MAX_OBLIGATIONS,
                ).map_err(|r| match r {
                    SkipReason::PendingInputs => anyhow!("pending_inputs: donor has too many changed inputs"),
                    _ => anyhow!("unknown: cannot capture donor inputs"),
                })?;
                if let Ok(changes) = repo.workspace_changes_unlocked(donor) {
                    for f in changes.into_values().flatten() { captured.insert(f.path, (0, 0)); }
                }
                if captured.len() > MAX_OBLIGATIONS {
                    bail!("pending_inputs: donor has too many changed inputs");
                }
                meta.version = ORIGIN_VERSION;
                meta.source_commit = Some(commit.to_owned());
                meta.obligations = Some(captured);
                meta.baseline_mtime = floor.min_output.0.min(clamp_baseline_mtime(0));
            } else {
                meta.baseline_mtime = clamp_baseline_mtime(0);
                if let Some(ref commit) = donor_head {
                    meta.version = ORIGIN_VERSION;
                    meta.source_commit = Some(commit.clone());
                    meta.obligations = Some(BTreeMap::new());
                }
            }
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
        let relocate = |dir: &Path, batch: &mut RestoreBatch| -> Result<(RelocateReport, i64, Option<i64>)> {
            let times = if uses_mtime { dir_times(dir)? } else { Vec::new() };
            let (reloc, eff) = relocate_and_verify(
                dir, Some(meta), dst_root, &decl.path, &decl.adapter, baseline,
                |eff, owed| {
                    if !uses_mtime { return Ok((Vec::new(), Vec::new())); }
                    batch.prepare(History::Layr(repo), dst_root, commit_ref.as_deref(), Some(eff), owed)
                },
            )?;
            let newest = if uses_mtime { batch.settle_outputs(dir, times, dst_root)? } else { None };
            Ok((reloc, eff, newest))
        };
        let (reloc, eff, newest) = if physical {
            replace_dir(&staging, &dst_native, |_| relocate(&dst_native, batch))?
        } else {
            let out = relocate(&staging, batch)?;
            replace_dir(&staging, &dst_native, |_| Ok(out))?
        };
        Ok(TransferOut { reloc, eff, newest, commit_ref, unverified_tc })
    })();

    let TransferOut { reloc, eff, newest, commit_ref, unverified_tc } = match res {
        Ok(v) => v,
        Err(err) => {
            let _ = remove_path_any(&staging);
            return Err(err);
        }
    };

    if !physical { install_managed_symlink(&dst_native, &dst_link)?; }
    let replayed = if uses_mtime && let Some(ref c) = commit_ref {
        batch.restored_graph(c, eff, newest)
    } else {
        0
    };
    let mut rep = MaterializeReport::empty(&dst.name, cache_name, dst_native, dst_link);
    rep.warm_hit = true;
    rep.exact_hit = commit_ref.is_some() && commit_ref == dst_head;
    rep.inherited_from = commit_ref.or(donor_head);
    rep.baseline_mtime = Some(eff);
    rep.platform = Some(platform);
    rep.replayed_obligations = replayed;
    let warn = summarize_warnings(&reloc.warnings);
    rep.diagnostic = match (unverified_tc, warn) {
        (true, Some(w)) => Some(truncate_diagnostic(&format!("{UNVERIFIED_TOOLCHAIN}; {w}"), MAX_WARNING_SUMMARY_BYTES)),
        (true, None) => Some(UNVERIFIED_TOOLCHAIN.into()),
        (false, w) => w,
    };
    rep.relocate_report = Some(reloc);
    Ok(rep)
}

fn candidate_donor_lines(repo: &Repo, dst: &LineRecord, from_hint: Option<&str>, allow_ancestors: bool) -> Result<Vec<LineRecord>> {
    let Some(dst_head) = dst.layer_heads.get("main").map(String::as_str) else { return Ok(Vec::new()); };
    let mut seen = HashSet::from([dst.name.clone()]);
    let mut exact = Vec::new();
    let mut ancestors = Vec::new();
    let mut push = |line: LineRecord| -> Result<()> {
        if !seen.insert(line.name.clone()) || line.mount_kind == "lazy" || !Path::new(&line.path).is_dir() || repo.vfs_offline(&line) {
            return Ok(());
        }
        let Some(h) = line.layer_heads.get("main").map(String::as_str) else { return Ok(()); };
        if h == dst_head {
            exact.push(line);
        } else if allow_ancestors && repo.is_ancestor(h, dst_head).unwrap_or(false) {
            ancestors.push(line);
        }
        Ok(())
    };
    if let Some(raw) = from_hint {
        let name = raw.strip_prefix("refs/heads/").unwrap_or(raw);
        if let Some(l) = repo.get_line(name)? { push(l)?; }
    }
    if let Some(l) = repo.get_line(layr_core::MAIN_LAYER)? { push(l)?; }
    let mut others = repo.list_lines()?;
    others.sort_by(|a, b| a.name.cmp(&b.name));
    for l in others { push(l)?; }
    exact.extend(ancestors);
    Ok(exact)
}

fn should_promote_cache(
    decl: &CacheDecl,
    src_dir: &Path,
    dst_root: &Path,
    dst_existing: Option<&Path>,
    landed_src_oid: &str,
    merged_oid: &str,
) -> Result<bool> {
    let Some(dst_dir) = dst_existing.filter(|d| d.is_dir() && !graph_is_empty(d).unwrap_or(true)) else {
        return Ok(true);
    };
    let handler = adapter_for_name(&decl.adapter);
    if handler.evidence() == Evidence::Install {
        let alias = decl.adapter.to_ascii_lowercase();
        if installed(&alias, dst_root, Path::new(&decl.path), &mut InstallChecks::default()).is_none() {
            return Ok(true);
        }
    }
    let linear = merged_oid == landed_src_oid;
    if linear && handler.evidence() == Evidence::History {
        let src_c = CacheOriginMeta::load(src_dir).ok().flatten().and_then(|m| m.commit().map(str::to_owned));
        let dst_c = CacheOriginMeta::load(dst_dir).ok().flatten().and_then(|m| m.commit().map(str::to_owned));
        if src_c.as_deref() == Some(landed_src_oid) && dst_c.as_deref() != Some(merged_oid) {
            return Ok(true);
        }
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
        let dst_head = dst.layer_heads.get("main").map(String::as_str);
        for donor in candidate_donor_lines(repo, dst, from_hint, allow_ancestors)? {
            let Ok(_donor_lock) = repo.try_lock_line_workspace(&donor.name) else { continue };
            let donor_root = Path::new(&donor.path);
            let Ok(donor_dir) = Self::declared_dir(repo, donor_root, Some(&donor.name), cache_name, decl) else { continue };
            if !donor_dir.is_dir() || graph_is_empty(&donor_dir).unwrap_or(true) { continue; }
            if require_exact_commit {
                let recorded = CacheOriginMeta::load(&donor_dir).ok().flatten().and_then(|m| m.commit().map(str::to_owned));
                if recorded.as_deref() != dst_head { continue; }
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
        if src_name == dst_name { return Ok(report); }
        let Some(dst_pre) = repo.get_line(dst_name)? else { return Ok(report); };
        if dst_pre.mount_kind != "native" || !Path::new(&dst_pre.path).is_dir() {
            return Ok(report);
        }
        let config = repo.load_effective_config(Some(Path::new(&dst_pre.path)))?;
        if config.caches.is_empty() { return Ok(report); }
        let mut names = [src_name, dst_name];
        names.sort_unstable();
        let _locks: Vec<_> = names.into_iter().map(|n| repo.lock_line_workspace(n)).collect::<Result<_>>()?;
        let (Some(src), Some(dst)) = (repo.get_line(src_name)?, repo.get_line(dst_name)?) else { return Ok(report); };
        let (src_root, dst_root) = (Path::new(&src.path), Path::new(&dst.path));
        if dst.mount_kind != "native" || src.mount_kind == "lazy" || !dst_root.is_dir() || !src_root.is_dir() || repo.vfs_offline(&src) {
            return Ok(report);
        }
        if dst.layer_heads.get("main").map(String::as_str) != Some(merged_oid)
            || src.layer_heads.get("main").map(String::as_str) != Some(landed_src_oid)
        {
            return Ok(report);
        }
        if !repo.workspace_changes_unlocked(&dst)?.is_empty() {
            return Ok(report);
        }
        let config = repo.load_effective_config(Some(dst_root))?;
        if config.caches.is_empty() { return Ok(report); }

        let mut batch = RestoreBatch::for_workspace(&dst);
        for (cname, decl) in restore_order(config.caches) {
            let dst_existing = Self::declared_dir(repo, dst_root, Some(&dst.name), &cname, &decl).ok();
            let preserve_dst = |batch: &mut RestoreBatch| match &dst_existing {
                Some(d) => batch.preserve(Some(&decl.adapter), d, None),
                None => batch.preserve(None, &dst_root.join(&decl.path), None),
            };
            let src_dir = match Self::declared_dir(repo, src_root, Some(&src.name), &cname, &decl) {
                Ok(d) if d.is_dir() && !graph_is_empty(&d).unwrap_or(true) => d,
                _ => { preserve_dst(&mut batch); continue; }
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
