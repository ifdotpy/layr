//! Single-pass streaming CI cache warm (`layr cache fetch-warm`), reusing local pool objects
//! and delegating batched BFS tree/file/chunk materialization to `layr_objects::materialize_cache_tree`.

use crate::protocol::block_on_net;
use crate::remote::RemoteTransport;
use crate::transfer::{ObjectBackend, fetch_raw_blob_frames, sync_concurrency};
use anyhow::{Context, Result, anyhow, bail};
use layr_cache::PlatformKey;
use layr_core::{GlobalConfig, Repo};
use layr_objects::{ObjectPool, materialize_cache_tree};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StreamWarmReport {
    pub warm_hit: bool,
    pub exact_hit: bool,
    pub cold_fallback: bool,
    pub inherited_from: Option<String>,
    pub cache_dir: PathBuf,
    pub blobs_fetched: usize,
    pub bytes_written: u64,
    pub fetch_and_unpack_ms: u64,
    pub relocate_ms: u64,
    pub total_ms: u64,
    pub transport: String,
    pub diagnostic: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn stream_fetch_and_warm_cache(
    home: &Path,
    project: &str,
    remote_url: &str,
    auth_token: Option<String>,
    workspace: &Path,
    cache_name: &str,
    cache_path: &str,
    adapter_name: &str,
    fallback_latest: bool,
) -> Result<StreamWarmReport> {
    let t_total = Instant::now();
    let workspace = fs::canonicalize(workspace).with_context(|| format!("canonicalize {}", workspace.display()))?;
    if cache_path.contains('\\') {
        bail!("invalid cache path '{cache_path}'");
    }
    Repo::validate_workspace_rel_path(&workspace, cache_path)?;
    let norm_path = layr_core::normalize_repo_path(cache_path.trim_end_matches('/'))?;
    if norm_path.is_empty() || norm_path == "." {
        bail!("invalid cache path '{cache_path}'");
    }
    let target_dir = workspace.join(&norm_path);
    let rev = layr_core::git::local_git_cmd(Some(&workspace), layr_core::git::LocalGitSubcmd::RevList)
        .args(["--max-count=512", "HEAD"])
        .output()?;
    if !rev.status.success() {
        bail!("git rev-list HEAD failed: {}", String::from_utf8_lossy(&rev.stderr).trim());
    }
    let ancestors: Vec<String> =
        String::from_utf8_lossy(&rev.stdout).lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    let head_oid = ancestors.first().cloned().ok_or_else(|| anyhow!("git rev-list HEAD returned no commits"))?;

    let cfg = GlobalConfig::load_or_init(home)?;
    let transport = RemoteTransport::parse(remote_url)?;
    transport.ensure_serves_project(remote_url, project)?;
    if transport.is_git() {
        bail!("git:// remotes do not store build caches");
    }
    let label = transport.label().to_string();
    let backend = ObjectBackend::connect(&transport, cfg.peer, auth_token)?;
    let miss_report = |t: Instant| StreamWarmReport {
        cache_dir: target_dir.clone(),
        transport: label.clone(),
        total_ms: t.elapsed().as_millis() as u64,
        ..Default::default()
    };
    let snap = match &backend {
        ObjectBackend::Peer(c) => c.get_project_meta_blocking(project, None, true)?,
        ObjectBackend::S3(s) => match s.get_project_meta(project)? {
            Some(s) => s,
            None => return Ok(miss_report(t_total)),
        },
    };
    let platform = PlatformKey::for_workspace(adapter_name, &workspace);
    if !platform.known() {
        bail!("toolchain_unavailable: cannot verify adapter '{adapter_name}'");
    }
    let ver_tc = platform.versioned_toolchain();
    let mut by_commit: HashMap<&str, &crate::protocol::CacheEntryRecord> = HashMap::new();
    for ce in &snap.cache_entries {
        if (ce.cache_name == cache_name || ce.cache_name == cache_path)
            && (ce.os == platform.os
                && ce.arch == platform.arch
                && (ce.toolchain == platform.toolchain || ce.toolchain == ver_tc))
            && by_commit.get(ce.commit_oid.as_str()).is_none_or(|p| {
                (p.created_at, p.toolchain == platform.toolchain) < (ce.created_at, ce.toolchain == platform.toolchain)
            })
        {
            by_commit.insert(ce.commit_oid.as_str(), ce);
        }
    }
    let Some(entry) = ancestors
        .iter()
        .find_map(|o| by_commit.get(o.as_str()).copied())
        .or_else(|| fallback_latest.then(|| by_commit.values().copied().max_by_key(|c| c.created_at)).flatten())
    else {
        return Ok(miss_report(t_total));
    };
    let (root_id, exact, inherited) = (entry.tree_id, entry.commit_oid == head_oid, Some(entry.commit_oid.clone()));
    let parent = target_dir.parent().ok_or_else(|| anyhow!("cache path has no parent"))?;
    fs::create_dir_all(parent)?;
    let tmp_dir = parent.join(format!(
        ".tmp-layr-stream-{}-{}-{}",
        root_id.short(),
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
    ));
    fs::create_dir_all(&tmp_dir)?;
    let local_pool = home.join("objects").is_dir().then(|| ObjectPool::open_readonly(home.join("objects")));

    let (conc, t_fetch, mut blobs_fetched) = (sync_concurrency(), Instant::now(), 0usize);
    let bytes_written = materialize_cache_tree(&root_id, &tmp_dir, |ids| {
        let (mut seen, mut out, mut miss) = (HashSet::with_capacity(ids.len()), HashMap::with_capacity(ids.len()), Vec::new());
        for &id in ids.iter().filter(|id| seen.insert(**id)) {
            if let Some(f) = local_pool.as_ref().and_then(|p| p.get_blob_raw_frame(&id).ok()) {
                out.insert(id, f);
            } else {
                miss.push(id);
            }
        }
        if !miss.is_empty() {
            let b = backend.clone();
            let got = block_on_net(async move { fetch_raw_blob_frames(&b, miss, conc).await })?;
            blobs_fetched += got.len();
            out.extend(got);
        }
        Ok(out)
    })
    .inspect_err(|_| {
        let _ = fs::remove_dir_all(&tmp_dir);
    })?;
    let fetch_and_unpack_ms = t_fetch.elapsed().as_millis() as u64;
    let t_reloc = Instant::now();
    let (warm_hit, exact_hit, cold_fallback, diagnostic) = match layr_cache::store::install_git_cache(
        &tmp_dir,
        &workspace,
        &layr_core::CacheDecl { path: norm_path, adapter: adapter_name.into(), history: None, limit_gb: None },
        &PlatformKey::exact(&entry.os, &entry.arch, &entry.toolchain),
        entry.baseline_mtime,
        &entry.commit_oid,
        &head_oid,
    ) {
        Ok(diag) => (true, exact, false, diag),
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            (false, false, true, Some(format!("cache restore failed: {err:#}")))
        }
    };
    Ok(StreamWarmReport {
        warm_hit,
        exact_hit,
        cold_fallback,
        inherited_from: inherited,
        cache_dir: target_dir,
        blobs_fetched,
        bytes_written,
        fetch_and_unpack_ms,
        relocate_ms: t_reloc.elapsed().as_millis() as u64,
        total_ms: t_total.elapsed().as_millis() as u64,
        transport: label,
        diagnostic,
    })
}
