//! Unified `Remote` transport and symmetric policy sync (`peer://`, `layr://`, `s3://`, `git://`)
//! (ADR-0008).
//!
//! Every remote uses the exact same `sync_push` / `sync_pull` surface while honoring local
//! machine-relative policies (`priority`, `caches = Auto | OnDemand | Never`, `layers`).
//! `git://` remotes strictly admit `Layer("main")` ONLY and refuse/filter private layers.

use crate::protocol::{
    BATCH_KIND_BLOB, BATCH_KIND_GIT, BatchFrame, MetaFetch, PeerClient, ProjectMetaSnapshot, ProjectPushRequest,
    apply_project_meta_checked, apply_project_meta_opts, block_on_net, build_http_client, read_project_meta_snapshot,
    validate_raw_blob_frame,
};
use crate::s3_sigv4::SigV4S3Client;
use crate::util::run_blocking;
use anyhow::{Context, Result, anyhow, bail};
use layr_cache::PlatformKey;
use layr_core::{
    CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, Repo, SyncMode,
    git::{GitPushOutcome, PushMode, git_push_public_outcome, push_tracked},
};
use layr_objects::{
    ChunkManifest, DecodedBlobFrame, EntryKind, GitObjKind, GitOid, LayerKey, ObjectId, ObjectPool, Tree,
    decode_and_verify_blob_frame, decode_git_tree,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Number of concurrent object transfers during `sync_push` / `sync_pull` (`LAYR_SYNC_CONCURRENCY`, default 24).
fn sync_concurrency() -> usize {
    std::env::var("LAYR_SYNC_CONCURRENCY").ok().and_then(|s| s.parse::<usize>().ok()).map(|n| n.clamp(1, 128)).unwrap_or(24)
}

const HAS_OBJECTS_BATCH_SIZE: usize = 4096;
const BATCH_PUT_MAX_ITEMS: usize = 256;
const BATCH_PUT_MAX_BYTES: usize = 32 * 1024 * 1024;
const BATCH_PUT_SINGLE_ITEM_LIMIT: usize = 16 * 1024 * 1024;

/// Concurrency for pipelined LBP1 `batch-get` / `batch-put` RPCs.
fn batch_sync_concurrency(concurrency: usize) -> usize {
    (concurrency / 4).clamp(4, 16)
}

/// Parsed transport for any Layr `Remote` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteTransport {
    /// Direct LAN/WAN Layr Peer (`peer://host:port` or `http://host:port`).
    Peer { base_url: String },
    /// Hosted `layr-cloud` using the exact same Layr v2 HTTP protocol (`layr://host[:port]`).
    LayrCloud { base_url: String },
    /// Zero-knowledge S3 / Garage / MinIO / local S3-mirror (`s3://bucket[/prefix]`, `s3+file:///dir`).
    S3 { bucket: String, prefix: String, endpoint: Option<String>, local_dir: Option<PathBuf> },
    /// Canonical Git remote (`git://`, `ssh://`, `git@`, `https://github.com/...`, `*.git`, local bare path).
    /// Strictly admits `Layer("main")` ONLY and `caches = Never`.
    Git { url: String },
}

/// `rest` as an HTTP base URL; `scheme` applies when `rest` names none itself.
fn http_base_url(rest: &str, scheme: &str) -> String {
    let clean = rest.trim_end_matches('/');
    if clean.starts_with("http://") || clean.starts_with("https://") { clean.to_string() } else { format!("{scheme}://{clean}") }
}

/// HTTP base URL behind `peer://<rest>`.
pub(crate) fn peer_base_url(rest: &str) -> String {
    http_base_url(rest, "http")
}

/// HTTP base URL behind `layr://<rest>`: HTTPS except on this machine.
pub(crate) fn cloud_base_url(rest: &str) -> String {
    http_base_url(rest, if rest.starts_with("127.0.0.1") || rest.starts_with("localhost") { "http" } else { "https" })
}

impl RemoteTransport {
    pub fn parse(raw_url: &str) -> Result<Self> {
        let url = raw_url.trim();
        if url.is_empty() {
            bail!("remote URL must not be empty");
        }
        if let Some(rest) = url.strip_prefix("peer://") {
            return Ok(Self::Peer { base_url: peer_base_url(rest) });
        }
        if let Some(rest) = url.strip_prefix("layr+http://") {
            return Ok(Self::LayrCloud { base_url: format!("http://{}", rest.trim_end_matches('/')) });
        }
        if let Some(rest) = url.strip_prefix("layr://") {
            return Ok(Self::LayrCloud { base_url: cloud_base_url(rest) });
        }
        if let Some(rest) = url.strip_prefix("s3+file://") {
            let p = PathBuf::from(rest);
            let bucket = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "local".to_string());
            return Ok(Self::S3 { bucket, prefix: String::new(), endpoint: None, local_dir: Some(p) });
        }
        if let Some(rest) = url.strip_prefix("s3://") {
            let (path_part, query_part) = rest.split_once('?').map_or((rest, None), |(p, q)| (p, Some(q)));
            let trimmed = path_part.trim_start_matches('/').trim_end_matches('/');
            let (bucket, prefix) = trimmed
                .split_once('/')
                .map_or_else(|| (trimmed.to_string(), String::new()), |(b, p)| (b.to_string(), p.trim_matches('/').to_string()));
            if bucket.is_empty() {
                bail!("invalid s3:// URL '{url}': missing bucket name");
            }
            let mut endpoint = std::env::var("LAYR_S3_ENDPOINT").ok().filter(|s| !s.is_empty());
            let mut local_dir = std::env::var("LAYR_S3_LOCAL_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
            for (k, v) in
                query_part.into_iter().flat_map(|q| q.split('&')).filter_map(|p| p.split_once('=')).filter(|(_, v)| !v.is_empty())
            {
                if k == "endpoint" {
                    endpoint = Some(v.to_string());
                } else if k == "local_dir" {
                    local_dir = Some(PathBuf::from(v));
                }
            }
            return Ok(Self::S3 { bucket, prefix, endpoint, local_dir });
        }
        if url.starts_with("http://") || url.starts_with("https://") {
            return Ok(if layr_core::git_remotes::is_git_http_url(url) {
                Self::Git { url: url.to_string() }
            } else {
                Self::Peer { base_url: url.trim_end_matches('/').to_string() }
            });
        }
        if let Some(rest) = url.strip_prefix("git://")
            && (rest.is_empty() || rest.starts_with(['/', ':']))
        {
            if rest.starts_with('/') {
                bail!(
                    "invalid git:// URL '{url}': git:// is the Git TCP protocol (git://host/path); for a local Git path use '{rest}' (or `--full file://{rest}` / `--from-git {rest}`)"
                );
            }
            bail!("invalid git:// URL '{url}': missing host (expected git://host/path)");
        }
        if layr_core::git_remotes::is_git_remote_url(url) || Path::new(url).exists() {
            return Ok(Self::Git { url: url.to_string() });
        }
        bail!("unrecognized remote URL scheme: '{url}'");
    }

    pub fn is_git(&self) -> bool {
        matches!(self, Self::Git { .. })
    }

    /// URL and project of a project-scoped gateway URL: Layr Cloud answers each project at
    /// `<origin>[/<prefix>]/p/<project>` (`/v2/p/<project>`). `Ok(None)` for an unscoped peer.
    /// Fails closed on a scoped URL that the gateway could read as another route: a bad or
    /// path-changing escape, a missing project, extra segments, a query or a fragment.
    fn cloud_scope(&self) -> Result<Option<(reqwest::Url, String)>> {
        let (Self::Peer { base_url } | Self::LayrCloud { base_url }) = self else { return Ok(None) };
        let url = reqwest::Url::parse(base_url).with_context(|| format!("invalid remote URL '{base_url}'"))?;
        let mut segs = url
            .path_segments()
            .into_iter()
            .flatten()
            .map(|seg| {
                let bad = || anyhow!("remote URL '{base_url}' has a bad or path-changing escape in '{seg}'");
                let mut parts = seg.split('%');
                let mut out = parts.next().unwrap_or_default().as_bytes().to_vec();
                for part in parts {
                    let hex = part.get(..2).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit())).ok_or_else(bad)?;
                    out.extend([u8::from_str_radix(hex, 16)?].iter().chain(&part.as_bytes()[2..]));
                }
                String::from_utf8(out).ok().filter(|d| !d.contains(['/', '\0'])).ok_or_else(bad)
            })
            .collect::<Result<Vec<_>>>()?;
        while segs.last().is_some_and(String::is_empty) {
            segs.pop();
        }
        let Some(at) = segs.iter().position(|seg| seg == "p") else { return Ok(None) };
        match &segs[at + 1..] {
            [project] if !project.is_empty() && url.query().is_none() && url.fragment().is_none() => {
                Ok(Some((url, project.clone())))
            }
            _ => {
                bail!("remote URL '{base_url}' is a Layr Cloud route but not <origin>/v2/p/<project> without a query or fragment")
            }
        }
    }

    /// Refuse a project-scoped remote URL (`.../v2/p/<project>`) that serves another project.
    /// Without this check every request goes to `/v2/projects/<local>/...` under the other
    /// project's gateway, which answers `404 unknown v2 endpoint`.
    pub fn ensure_serves_project(&self, remote_name: &str, project: &str) -> Result<()> {
        let Some((mut url, scoped)) = self.cloud_scope()?.filter(|(_, scoped)| scoped != project) else { return Ok(()) };
        let shown = url.to_string();
        if let Ok(mut segs) = url.path_segments_mut() {
            segs.pop_if_empty().pop().push(project);
        }
        bail!(
            "remote '{remote_name}' ({shown}) serves Layr Cloud project '{scoped}', but this project is '{project}'; add a project remote for it: `layr trust remote add --local {remote_name} {url}`"
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Git { .. } => "git",
            Self::LayrCloud { .. } => "layr",
            Self::Peer { .. } => "peer",
            Self::S3 { .. } => "s3",
        }
    }
}

/// Summary returned by `sync_push` / `sync_pull`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub remote: String,
    pub transport: String,
    pub transferred_blobs: usize,
    pub transferred_git: usize,
    pub skipped_existing_objects: usize,
    pub synced_commits: usize,
    pub synced_refs: usize,
    pub synced_caches: usize,
    pub filtered_layers: Vec<String>,
    /// Git-backed upper layers (`visibility = "git"`, ADR-0009) synced with their dedicated remotes.
    #[serde(default)]
    pub synced_git_layers: Vec<String>,
    /// Git-backed upper layers skipped gracefully due to missing credentials / access denial.
    #[serde(default)]
    pub skipped_unauthorized_layers: Vec<(String, String)>,
    /// Ref -> installed OID pairs confirmed on the remote during push (e.g. `refs/heads/main`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pushed_ref_oids: BTreeMap<String, String>,
}

impl SyncReport {
    fn new(remote: &str, transport: &str) -> Self {
        Self { remote: remote.to_string(), transport: transport.to_string(), ..Default::default() }
    }
}

/// Result of syncing `visibility = "git"` stacked access layers with their dedicated Git remotes (ADR-0009).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GitLayerSyncReport {
    pub synced: Vec<(String, String)>,
    pub skipped_unauthorized: Vec<(String, String)>,
    pub skipped_empty: Vec<String>,
}

// =============================================================================
// Zero-Knowledge S3 Adapter (Local mirror / HTTP S3 endpoint / AWS CLI)
// =============================================================================

/// Adapter for `s3://bucket/prefix` (local filesystem mirror, HTTP Garage/MinIO, native SigV4 S3, or AWS CLI fallback).
/// Stores raw content-addressed frames (`objects/blobs/<xx>/<id>`, `objects/git/<xx>/<oid>`)
/// and per-project metadata (`projects/<project>/meta.json`) without ever needing decryption keys.
#[derive(Clone, Debug)]
pub struct S3Store {
    pub bucket: String,
    pub prefix: String,
    pub endpoint: Option<String>,
    pub local_dir: Option<PathBuf>,
    pub auth_token: Option<String>,
    sigv4: Option<SigV4S3Client>,
    http_client: reqwest::Client,
}

impl S3Store {
    pub fn from_transport(transport: &RemoteTransport, auth_token: Option<String>) -> Result<Self> {
        let RemoteTransport::S3 { bucket, prefix, endpoint, local_dir } = transport.clone() else {
            bail!("expected S3 transport")
        };
        // Use native pure-Rust SigV4 HTTP/2 client for real AWS S3 (and SigV4-authenticated
        // custom endpoints without bearer auth), eliminating per-object `aws` CLI forks.
        let sigv4 = if local_dir.is_none() && (endpoint.is_none() || auth_token.is_none()) {
            SigV4S3Client::try_from_env(&bucket, endpoint.as_deref())
        } else {
            None
        };
        Ok(Self { bucket, prefix, endpoint, local_dir, auth_token, sigv4, http_client: build_http_client()? })
    }

    fn key(&self, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        if self.prefix.is_empty() { rel.to_string() } else { format!("{}/{}", self.prefix.trim_matches('/'), rel) }
    }

    fn local_path(&self, rel: &str) -> Option<PathBuf> {
        let dir = self.local_dir.as_ref()?;
        let base = if dir.file_name().map(|n| n.to_string_lossy() == self.bucket).unwrap_or(false) {
            dir.clone()
        } else {
            dir.join(&self.bucket)
        };
        Some(base.join(self.key(rel)))
    }

    fn http_url(&self, rel: &str) -> Option<String> {
        let ep = self.endpoint.as_ref()?;
        Some(format!("{}/{}/{}", ep.trim_end_matches('/'), self.bucket, self.key(rel)))
    }

    fn s3_uri(&self, rel: &str) -> String {
        format!("s3://{}/{}", self.bucket, self.key(rel))
    }

    fn http_req(&self, method: reqwest::Method, rel: &str) -> Option<(String, reqwest::RequestBuilder)> {
        if self.endpoint.is_none() || (self.auth_token.is_none() && self.sigv4.is_some()) {
            return None;
        }
        let url = self.http_url(rel)?;
        let mut req = self.http_client.request(method, &url);
        if let Some(ref t) = self.auth_token {
            req = req.bearer_auth(t);
        }
        Some((url, req))
    }

    pub async fn has_key_async(&self, rel: &str) -> Result<bool> {
        if let Some(p) = self.local_path(rel) {
            return Ok(p.is_file());
        }
        if let Some((_url, req)) = self.http_req(reqwest::Method::HEAD, rel) {
            return Ok(req.send().await?.status().is_success());
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.head_object(&self.key(rel)).await;
        }
        let (bucket, key) = (self.bucket.clone(), self.key(rel));
        run_blocking("aws s3api head-object", move || {
            Ok(run_aws(&["s3api", "head-object", "--bucket", &bucket, "--key", &key], &[])?.status.success())
        })
        .await
    }

    pub async fn get_bytes_async(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        if let Some(p) = self.local_path(rel) {
            return Ok(p.is_file().then(|| fs::read(&p)).transpose()?);
        }
        if let Some((url, req)) = self.http_req(reqwest::Method::GET, rel) {
            let resp = req.send().await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !resp.status().is_success() {
                bail!("S3 GET {url} failed ({})", resp.status());
            }
            return Ok(Some(resp.bytes().await?.to_vec()));
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.get_object(&self.key(rel)).await;
        }
        let uri = self.s3_uri(rel);
        run_blocking("aws s3 cp (get)", move || {
            with_aws_tmp_file(|tmp| {
                let out = run_aws(&["s3", "cp", "--only-show-errors"], &[uri.as_ref(), tmp.as_ref()])?;
                Ok(if out.status.success() { Some(fs::read(tmp)?) } else { None })
            })
        })
        .await
    }

    pub async fn put_bytes_async(&self, rel: &str, bytes: Vec<u8>) -> Result<()> {
        if let Some(p) = self.local_path(rel) {
            return layr_objects::fsutil::write_file_atomic(&p, &bytes, "s3", None, false);
        }
        if let Some((url, req)) = self.http_req(reqwest::Method::PUT, rel) {
            let resp = req.header("content-type", "application/octet-stream").body(bytes).send().await?;
            if !resp.status().is_success() {
                bail!("S3 PUT {url} failed ({})", resp.status());
            }
            return Ok(());
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.put_object(&self.key(rel), bytes).await;
        }
        let uri = self.s3_uri(rel);
        run_blocking("aws s3 cp (put)", move || {
            with_aws_tmp_file(|tmp| {
                fs::write(tmp, &bytes)?;
                let out = run_aws(&["s3", "cp", "--only-show-errors"], &[tmp.as_ref(), uri.as_ref()])?;
                if !out.status.success() {
                    bail!("aws s3 cp failed: {}", String::from_utf8_lossy(&out.stderr).trim());
                }
                Ok(())
            })
        })
        .await
    }

    pub fn get_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        let (s, r) = (self.clone(), rel.to_string());
        block_on_net(async move { s.get_bytes_async(&r).await })
    }
    pub fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()> {
        let (s, r, b) = (self.clone(), rel.to_string(), bytes.to_vec());
        block_on_net(async move { s.put_bytes_async(&r, b).await })
    }
    pub async fn get_blob_async(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get_bytes_async(&WireObject::from(*id).s3_key()).await
    }

    pub fn get_project_meta(&self, project: &str) -> Result<Option<ProjectMetaSnapshot>> {
        self.get_bytes(&format!("projects/{project}/meta.json"))?
            .map(|b| serde_json::from_slice(&b).map_err(Into::into))
            .transpose()
    }

    pub fn put_project_meta(&self, project: &str, snap: &ProjectMetaSnapshot) -> Result<()> {
        self.put_bytes(&format!("projects/{project}/meta.json"), &serde_json::to_vec_pretty(snap)?)
    }
}

/// Run the `aws` CLI, the fallback when no credentials resolve for native SigV4 requests.
fn run_aws(args: &[&str], paths: &[&OsStr]) -> Result<std::process::Output> {
    Command::new("aws").args(args).args(paths).output().with_context(|| format!("invoke aws {}", args[..2].join(" ")))
}

/// Call `f` with the path of a temporary file for `aws s3 cp`, and remove the file afterwards.
fn with_aws_tmp_file<T>(f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let tmp = std::env::temp_dir().join(format!("layr2-s3-{}-{}", std::process::id(), rand::random::<u32>()));
    let result = f(&tmp);
    let _ = fs::remove_file(&tmp);
    result
}

/// Take credentials from the global remote of the same name, only when it has the same URL.
fn inherit_credentials(policy: &mut RemotePolicyConfig, global: Option<&RemotePolicyConfig>) {
    let Some(global) = global.filter(|g| g.url.trim_end_matches('/') == policy.url.trim_end_matches('/')) else { return };
    if policy.auth_token.is_none() {
        policy.auth_token = global.auth_token.clone();
    }
    if policy.peer_id.is_none() {
        policy.peer_id = global.peer_id.clone();
    }
}

pub fn effective_remotes(repo: &Repo) -> (GlobalConfig, BTreeMap<String, RemotePolicyConfig>) {
    let cfg = GlobalConfig::load_or_init(&repo.home).unwrap_or_else(|_| repo.global_cfg.clone());
    let mut merged = cfg.remotes.clone();
    // Only trust local `<project_dir>/layr.toml` (never committed `main/layr.toml`) for remote
    // URLs/sync policies, and inherit global credentials ONLY when the URL matches.
    if let Ok(local_cfg) = repo.load_project_local_config() {
        for (name, mut p) in local_cfg.remotes {
            inherit_credentials(&mut p, cfg.remotes.get(&name));
            merged.insert(name, p);
        }
    }
    (cfg, merged)
}

pub fn resolve_remote_policy(repo: &Repo, remote_name: &str) -> Result<(GlobalConfig, RemotePolicyConfig)> {
    let (cfg, merged) = effective_remotes(repo);
    if let Some(p) = merged.get(remote_name) {
        return Ok((cfg, p.clone()));
    }
    if let Some(p) = repo.global_cfg.remotes.get(remote_name) {
        return Ok((repo.global_cfg.clone(), p.clone()));
    }
    if remote_name.contains("://") || layr_core::git_remotes::is_git_remote_url(remote_name) {
        bail!(
            "remote URL is not configured in layr.toml or ~/.layr/config.toml (add it first with `layr trust remote add --local <name> <url>`)"
        );
    }
    bail!("remote '{remote_name}' is not configured in layr.toml or ~/.layr/config.toml");
}

fn is_empty_git_remote_ref_error(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    lower.contains("couldn't find remote ref") || lower.contains("could not find remote ref")
}

pub fn sync_push_git_layers(repo: &Repo, explicit_layers: Option<&[String]>, branch: &str) -> Result<GitLayerSyncReport> {
    sync_push_git_layers_with_expect(repo, explicit_layers, branch, None)
}

pub fn sync_push_git_layers_with_expect(
    repo: &Repo,
    explicit_layers: Option<&[String]>,
    branch: &str,
    expected_old_oid: Option<&str>,
) -> Result<GitLayerSyncReport> {
    let expected_git_oid = match expected_old_oid {
        Some(raw) => {
            if explicit_layers.is_none_or(|ls| ls.len() != 1) {
                bail!("--expect with direct git-layer push requires exactly one --layer");
            }
            Some(GitOid::from_hex(raw.trim()).with_context(|| format!("invalid --expect OID '{raw}'"))?)
        }
        None => None,
    };
    let git_layers = repo.sync_declared_layers_from_config(None)?;
    let mut report = GitLayerSyncReport::default();
    let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    for layer in git_layers {
        if explicit_layers.is_some_and(|ls| !ls.contains(&layer.name)) {
            continue;
        }
        let Some(ref remote_url) = layer.remote_url else {
            continue;
        };
        let has_local_ref = repo.get_ref(&layer.name, &format!("refs/layers/{}/heads/{short_branch}", layer.name))?.is_some()
            || repo.get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name))?.is_some();
        if !has_local_ref {
            if expected_git_oid.is_some() {
                bail!("cannot satisfy --expect for git layer '{}': no local commits", layer.name);
            }
            report.skipped_empty.push(layer.name);
            continue;
        }
        let oid = repo.push_layer_to_git_remote_with_lease(&layer.name, remote_url, short_branch, expected_git_oid.as_ref())?;
        report.synced.push((layer.name, oid.to_hex()));
    }
    Ok(report)
}

/// Pull all (or selected) `visibility = "git"` stacked access layers from their dedicated Git
/// remotes (ADR-0009), update `line_name`'s `layer_heads`, and materialize authorized layers into
/// the unified working tree.
///
/// When `graceful_partial == true`, any layer whose remote refuses access (401/403/permission
/// denied/repo not found) is cleanly skipped and reported in `skipped_unauthorized` without
/// failing the sync.
pub fn sync_pull_git_layers(
    repo: &Repo,
    line_name: &str,
    explicit_layers: Option<&[String]>,
    branch: &str,
    graceful_partial: bool,
) -> Result<GitLayerSyncReport> {
    let line_path_buf = (line_name == layr_core::MAIN_LAYER)
        .then(|| repo.get_line(line_name))
        .transpose()?
        .flatten()
        .map(|l| PathBuf::from(&l.path));
    let git_layers = repo.sync_declared_layers_with_remote_trust(line_path_buf.as_deref(), graceful_partial)?;
    let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let mut report = GitLayerSyncReport::default();

    for layer in git_layers {
        if explicit_layers.is_some_and(|ls| !ls.contains(&layer.name)) {
            continue;
        }
        let Some(ref remote_url) = layer.remote_url else {
            continue;
        };
        match repo.fetch_layer_from_git_remote(&layer.name, remote_url, short_branch) {
            Ok(tip) => report.synced.push((layer.name, tip.to_hex())),
            Err(e) => {
                let msg = e.to_string();
                if is_empty_git_remote_ref_error(&msg) {
                    report.skipped_empty.push(layer.name);
                } else if graceful_partial {
                    report.skipped_unauthorized.push((layer.name, msg));
                } else {
                    return Err(e);
                }
            }
        }
    }

    if !report.synced.is_empty() {
        let _ws_lock = repo.lock_line_workspace(line_name)?;
        repo.repair_pending_workspace_unlocked(line_name)?;
        if let Some(mut line) = repo.get_line(line_name)? {
            let old_heads = line.layer_heads.clone();
            let mut applied: Vec<(String, String)> = Vec::new();
            for (lname, oid) in &report.synced {
                let can_ff = match line.layer_heads.get(lname).map(String::as_str) {
                    None => true,
                    Some(cur) if cur == oid => false,
                    Some(cur) => repo.is_ancestor(cur, oid)?,
                };
                if can_ff {
                    line.layer_heads.insert(lname.clone(), oid.clone());
                    applied.push((lname.clone(), oid.clone()));
                }
            }
            if !applied.is_empty() {
                if line.mount_kind != "lazy" {
                    repo.check_tree_transition_safe(&line, &old_heads, &line.layer_heads)?;
                }
                let updated_heads_map = repo.db.write(|tx| {
                    let cur_json: String = tx.query_row(
                        "SELECT layer_heads_json FROM lines WHERE name = ?1",
                        rusqlite::params![line.name],
                        |r| r.get(0),
                    )?;
                    let mut cur: BTreeMap<String, String> = serde_json::from_str(&cur_json).unwrap_or_default();
                    for (lname, oid) in &applied { cur.insert(lname.clone(), oid.clone()); }
                    tx.execute(
                        "UPDATE lines SET layer_heads_json = ?1, pending_from_heads_json = COALESCE(pending_from_heads_json, ?2), write_activity_gen = write_activity_gen + 1 WHERE name = ?3",
                        rusqlite::params![serde_json::to_string(&cur)?, cur_json, line.name],
                    )?;
                    Ok(cur)
                })?;
                line.layer_heads = updated_heads_map;
                if line.mount_kind != "lazy" {
                    repo.sync_line_workspace_from_trees(&line, &old_heads)?;
                }
                repo.clear_workspace_sync_pending(&line.name, &line.layer_heads)?;
            }
        }
    }

    Ok(report)
}

fn effective_include_caches(transport: &RemoteTransport, policy: &RemotePolicyConfig, override_opt: Option<bool>) -> bool {
    !transport.is_git() && override_opt.unwrap_or(policy.caches == CacheSyncPolicy::Auto)
}

/// Push local commits, refs, objects, and (per policy) warm caches to a configured remote.
pub fn sync_push(repo: &Repo, remote_name: &str, include_caches_override: Option<bool>) -> Result<SyncReport> {
    sync_push_layers(repo, remote_name, None, include_caches_override)
}

/// Push tags. A non-Git remote gets `main`, without the refs of `held_lines`.
pub fn sync_push_tags(repo: &Repo, remote_name: &str, held_lines: &BTreeSet<String>) -> Result<SyncReport> {
    let (_cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    if let RemoteTransport::Git { ref url } = RemoteTransport::parse(&policy.url)? {
        let (mut pushed_refs, mut transferred_git) = (0usize, 0usize);
        for r in repo
            .list_refs(Some(layr_core::MAIN_LAYER), None)?
            .into_iter()
            .filter(|r| r.name.starts_with("refs/tags/") && layr_core::git::validate_strict_git_ref_name(&r.name).is_ok())
        {
            if let GitPushOutcome::Updated { pushed_objects, .. } =
                git_push_public_outcome(&repo.pool, url, &GitOid::from_hex(&r.target_oid)?, &r.name)?
            {
                transferred_git += pushed_objects;
            }
            pushed_refs += 1;
        }
        return Ok(SyncReport { transferred_git, synced_refs: pushed_refs, ..SyncReport::new(remote_name, "git") });
    }
    sync_push_with_options(repo, remote_name, Some(&[layr_core::MAIN_LAYER.to_string()]), Some(false), None, None, held_lines)
}

pub fn sync_push_layers(
    repo: &Repo,
    remote_name: &str,
    explicit_layers: Option<&[String]>,
    include_caches_override: Option<bool>,
) -> Result<SyncReport> {
    sync_push_with_expect(repo, remote_name, explicit_layers, include_caches_override, None)
}

pub fn sync_push_with_expect(
    repo: &Repo,
    remote_name: &str,
    explicit_layers: Option<&[String]>,
    include_caches_override: Option<bool>,
    expected_target_oid: Option<&str>,
) -> Result<SyncReport> {
    sync_push_with_options(
        repo,
        remote_name,
        explicit_layers,
        include_caches_override,
        expected_target_oid,
        None,
        &BTreeSet::new(),
    )
}

/// Drop `refs/heads/<line>` of each line in `held_lines` from a push snapshot. A line whose
/// native Git `HEAD` drifted from its Layr head has no single published state; holding its
/// ref back leaves the remote's copy unchanged instead of publishing either side.
fn hold_line_refs(snapshot: &mut ProjectMetaSnapshot, held_lines: &BTreeSet<String>) {
    snapshot.refs.retain(|r| {
        r.layer != layr_core::MAIN_LAYER || r.name.strip_prefix("refs/heads/").is_none_or(|l| !held_lines.contains(l))
    });
}

/// Metadata that a push sends: the allowed layers, without held line refs and unreachable private commits.
fn read_push_snapshot(
    repo: &Repo,
    allowed_layers: &BTreeSet<String>,
    include_caches: bool,
    held_lines: &BTreeSet<String>,
) -> Result<ProjectMetaSnapshot> {
    let mut snapshot = read_project_meta_snapshot(repo, Some(allowed_layers), include_caches)?;
    hold_line_refs(&mut snapshot, held_lines);
    crate::protocol::prune_unreachable_encrypted_commits(&mut snapshot);
    Ok(snapshot)
}

/// [`sync_push`] with every option. For `peer://`, `layr://` and `s3://` remotes the refs of
/// `held_lines` are not sent (see [`hold_line_refs`]); `main` must never be held.
pub fn sync_push_with_options(
    repo: &Repo,
    remote_name: &str,
    explicit_layers: Option<&[String]>,
    include_caches_override: Option<bool>,
    expected_target_oid: Option<&str>,
    keep_cache_entries: Option<usize>,
    held_lines: &BTreeSet<String>,
) -> Result<SyncReport> {
    if held_lines.contains(layr_core::MAIN_LAYER) {
        bail!("line 'main' cannot be held back from a push");
    }
    let (cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;
    transport.ensure_serves_project(remote_name, &repo.project)?;
    let include_caches = effective_include_caches(&transport, &policy, include_caches_override);
    let expected_resolved = match expected_target_oid {
        Some(exp) => Some(if let Ok(oid) = GitOid::from_hex(exp) {
            oid.to_hex()
        } else {
            repo.resolve_single_rev(None, layr_core::MAIN_LAYER, exp)?
                .ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))?
        }),
        None => None,
    };

    match &transport {
        RemoteTransport::Git { url } => {
            if let Some(req_layers) = explicit_layers {
                for l in req_layers {
                    if l != layr_core::MAIN_LAYER {
                        bail!(
                            "zero-leak violation: git remote '{remote_name}' strictly admits Layer(\"main\") only (refused layer '{l}')"
                        );
                    }
                }
            }
            let mut filtered: BTreeSet<String> =
                policy.layers.iter().filter(|l| l.as_str() != layr_core::MAIN_LAYER).cloned().collect();
            for l in repo.list_layers()? {
                if l.name != layr_core::MAIN_LAYER || l.visibility.is_encrypted() {
                    filtered.insert(l.name);
                }
            }
            let expected_git_oid = expected_resolved.as_deref().map(GitOid::from_hex).transpose()?;
            let (mut pushed_ref_oids, mut synced_commits, mut transferred_git) = (BTreeMap::new(), 0usize, 0usize);
            for r in repo.list_refs(Some(layr_core::MAIN_LAYER), None)? {
                if (r.name != "refs/heads/main" && !r.name.starts_with("refs/tags/"))
                    || layr_core::git::validate_strict_git_ref_name(&r.name).is_err()
                {
                    continue;
                }
                let oid = GitOid::from_hex(&r.target_oid)?;
                if r.name == "refs/heads/main" {
                    let outcome = repo.sync_git_branch(remote_name, "main", |lock| {
                        let mode = PushMode::FastForward(expected_git_oid.as_ref());
                        Ok((oid, push_tracked(&repo.pool, url, &oid, &r.name, mode, lock)?))
                    })?;
                    if let GitPushOutcome::Updated { pushed_commits, pushed_objects } = outcome {
                        synced_commits = pushed_commits;
                        transferred_git += pushed_objects;
                    }
                } else if let GitPushOutcome::Updated { pushed_objects, .. } =
                    git_push_public_outcome(&repo.pool, url, &oid, &r.name)?
                {
                    transferred_git += pushed_objects;
                }
                pushed_ref_oids.insert(r.name, oid.to_hex());
            }
            if expected_git_oid.is_some() && !pushed_ref_oids.contains_key("refs/heads/main") {
                bail!("cannot push with --expect: local ref 'refs/heads/main' not found");
            }
            Ok(SyncReport {
                transferred_git,
                synced_commits,
                synced_refs: pushed_ref_oids.len(),
                filtered_layers: filtered.into_iter().collect(),
                pushed_ref_oids,
                ..SyncReport::new(remote_name, "git")
            })
        }
        RemoteTransport::Peer { .. } | RemoteTransport::LayrCloud { .. } | RemoteTransport::S3 { .. } => {
            let allowed_layers = compute_allowed_layers(&policy, explicit_layers);
            let mut snapshot = read_push_snapshot(repo, &allowed_layers, include_caches, held_lines)?;
            let pushed_ref_oids = main_head_ref(&snapshot).map(|r| (r.name.clone(), r.target_oid.clone())).into_iter().collect();
            let (objects, synced_commits, synced_refs, synced_caches) = match &transport {
                RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                    let client =
                        Arc::new(PeerClient::new(base_url.clone(), cfg.peer)?.with_bearer_token(policy.auth_token.clone()));
                    if let Some(ref exp) = expected_resolved {
                        let hc = client.clone();
                        if !block_on_net(async move { hc.health().await })?.push_expect_cas {
                            bail!(
                                "push --expect requires atomic compare-and-swap, which remote '{remote_name}' does not advertise (upgrade remote to Layr >= 2.7.0)"
                            );
                        }
                        let remote_meta =
                            client.get_project_meta_blocking(&repo.project, Some(&[layr_core::MAIN_LAYER.to_string()]), false)?;
                        check_expected_main_ref(remote_name, exp, &remote_meta)?;
                    }
                    if snapshot.layers.iter().any(|l| l.visibility.is_encrypted()) {
                        let existing = client.get_project_meta_opt_blocking(&repo.project, false)?;
                        prepare_push_snapshot(repo, remote_name, existing.as_ref(), &mut snapshot)?;
                    }
                    let (blobs, git_oids) = collect_push_objects(repo, &snapshot, include_caches)?;
                    let objects = block_on_net(push_objects_peer(repo.pool.clone(), client.clone(), blobs, git_oids))?;
                    let mut push_req = snapshot_to_push_req(snapshot);
                    push_req.expected_main_oid = expected_resolved.clone();
                    let push_resp = client.push_project_meta_blocking(&repo.project, &push_req)?;
                    if !push_resp.refused_refs.is_empty() {
                        bail!(
                            "peer '{remote_name}' refused {}; pull, rebase the line, then push again",
                            push_resp.refused_refs.join("; ")
                        );
                    }
                    (objects, push_resp.accepted_commits, push_resp.accepted_refs, push_resp.accepted_caches)
                }
                RemoteTransport::S3 { .. } => {
                    if expected_resolved.is_some() {
                        bail!(
                            "push --expect requires atomic compare-and-swap, which S3 transport ('{remote_name}') does not support"
                        );
                    }
                    let s3 = Arc::new(S3Store::from_transport(&transport, policy.auth_token.clone())?);
                    let preflight_meta = s3.get_project_meta(&repo.project)?;
                    prepare_push_snapshot(repo, remote_name, preflight_meta.as_ref(), &mut snapshot)?;
                    let (blobs, git_oids) = collect_push_objects(repo, &snapshot, include_caches)?;
                    let objects = block_on_net(push_objects_s3(repo.pool.clone(), s3.clone(), blobs, git_oids))?;
                    let existing_meta = s3.get_project_meta(&repo.project)?;
                    prepare_push_snapshot(repo, remote_name, existing_meta.as_ref(), &mut snapshot)?;
                    let mut merged = match existing_meta {
                        Some(existing) => merge_meta_snapshots(existing, &snapshot),
                        None => snapshot.clone(),
                    };
                    if let Some(max_keep) = keep_cache_entries.filter(|&k| k > 0) {
                        prune_meta_snapshot_caches_with_pool(&mut merged, max_keep, Some(&repo.pool));
                    }
                    s3.put_project_meta(&repo.project, &merged)?;
                    (objects, snapshot.commits.len(), snapshot.refs.len(), snapshot.cache_entries.len())
                }
                RemoteTransport::Git { .. } => unreachable!(),
            };
            Ok(SyncReport {
                transferred_blobs: objects.blobs,
                transferred_git: objects.git,
                skipped_existing_objects: objects.skipped,
                synced_commits,
                synced_refs,
                synced_caches,
                filtered_layers: filtered_local_layers(repo, &allowed_layers)?,
                pushed_ref_oids,
                ..SyncReport::new(remote_name, transport.label())
            })
        }
    }
}

/// Digest of what [`sync_push`] would send to a `peer://` or `layr://` remote now: the remote
/// URL, the layer filter, the cache setting and the metadata snapshot. Equal digests mean
/// that a push would send the same request again.
pub fn push_snapshot_digest(repo: &Repo, remote_name: &str, held_lines: &BTreeSet<String>) -> Result<String> {
    let (_cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;
    if !matches!(transport, RemoteTransport::Peer { .. } | RemoteTransport::LayrCloud { .. }) {
        bail!("push digest is only defined for peer:// and layr:// remotes");
    }
    transport.ensure_serves_project(remote_name, &repo.project)?;
    let include_caches = effective_include_caches(&transport, &policy, None);
    let allowed_layers = compute_allowed_layers(&policy, None);
    let snapshot = read_push_snapshot(repo, &allowed_layers, include_caches, held_lines)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(policy.url.as_bytes());
    hasher.update(&[0, u8::from(include_caches)]);
    for layer in &allowed_layers {
        hasher.update(layer.as_bytes());
        hasher.update(&[0]);
    }
    hasher.update(&serde_json::to_vec(&snapshot)?);
    Ok(hasher.finalize().to_hex().to_string())
}

/// An object on the wire. A blob carries whether it belongs to a private layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WireObject {
    Blob(ObjectId, bool),
    Git(GitOid),
}

impl From<ObjectId> for WireObject {
    fn from(id: ObjectId) -> Self {
        Self::Blob(id, false)
    }
}
impl From<(ObjectId, bool)> for WireObject {
    fn from((id, private): (ObjectId, bool)) -> Self {
        Self::Blob(id, private)
    }
}
impl From<GitOid> for WireObject {
    fn from(oid: GitOid) -> Self {
        Self::Git(oid)
    }
}

/// An id that names a [`WireObject`].
pub(crate) trait WireId: Copy + Into<WireObject> + Send + Sync + 'static {
    fn wire(self) -> WireObject {
        self.into()
    }
}
impl<T: Copy + Into<WireObject> + Send + Sync + 'static> WireId for T {}

impl WireObject {
    pub(crate) fn is_blob(self) -> bool {
        matches!(self, Self::Blob(..))
    }

    /// The object that a peer names by batch `kind` and hex id; `None` for a malformed name.
    pub(crate) fn parse(kind: u8, hex: &str) -> Option<Self> {
        match kind {
            BATCH_KIND_BLOB => ObjectId::from_hex(hex).ok().map(Self::from),
            BATCH_KIND_GIT => GitOid::from_hex(hex).ok().map(Self::from),
            _ => None,
        }
    }

    /// The object as [`Self::parse`] returns it: a peer does not say whether a blob is private.
    fn unmarked(self) -> Self {
        match self {
            Self::Blob(id, _) => id.into(),
            git => git,
        }
    }

    pub(crate) fn split(objects: impl IntoIterator<Item = Self>) -> (Vec<ObjectId>, Vec<GitOid>) {
        let (mut blobs, mut git) = (Vec::new(), Vec::new());
        for obj in objects {
            match obj {
                Self::Blob(id, _) => blobs.push(id),
                Self::Git(oid) => git.push(oid),
            }
        }
        (blobs, git)
    }

    pub(crate) fn hex(self) -> String {
        match self {
            Self::Blob(id, _) => id.to_hex(),
            Self::Git(oid) => oid.to_hex(),
        }
    }

    fn s3_key(self) -> String {
        match self {
            Self::Blob(id, _) => format!("objects/blobs/{}/{}", id.bucket(), id.to_hex()),
            Self::Git(oid) => format!("objects/git/{}/{}", oid.bucket(), oid.to_hex()),
        }
    }

    /// Raw frame from the local pool, or `None` when the pool does not hold the object.
    fn load(self, pool: &ObjectPool) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Blob(id, _) => pool.has_blob(&id).then(|| pool.get_blob_raw_frame(&id)).transpose(),
            Self::Git(oid) => pool.has_git(&oid).then(|| pool.get_git_raw(&oid)).transpose(),
        }
    }

    /// Cheap header check of a received frame. Storing it verifies the content hash.
    pub(crate) fn check_frame(self, frame: &[u8]) -> Result<()> {
        if self.is_blob() { validate_raw_blob_frame(frame) } else { Ok(()) }
    }

    pub(crate) fn store(self, pool: &ObjectPool, frame: &[u8]) -> Result<()> {
        self.check_frame(frame)?;
        match self {
            Self::Blob(id, private) => pool.put_blob_raw_frame(&id, frame, private),
            Self::Git(oid) => pool.put_git_raw(&oid, frame),
        }
    }
}

/// Object counts of one push or pull.
#[derive(Clone, Copy, Debug, Default)]
struct TransferCount {
    blobs: usize,
    git: usize,
    skipped: usize,
}

impl TransferCount {
    fn new(transferred: &[WireObject], skipped: usize) -> Self {
        let blobs = transferred.iter().filter(|obj| obj.is_blob()).count();
        Self { blobs, git: transferred.len() - blobs, skipped }
    }
}

/// Upload the objects that the S3 remote does not hold yet.
async fn push_objects_s3(
    pool: ObjectPool,
    store: Arc<S3Store>,
    blobs: BTreeMap<ObjectId, bool>,
    git: BTreeSet<GitOid>,
) -> Result<TransferCount> {
    let objects = blobs.into_iter().map(WireId::wire).chain(git.into_iter().map(WireId::wire)).collect();
    let results = fetch_items_concurrent(objects, sync_concurrency(), move |obj: WireObject| {
        let (s, p) = (store.clone(), pool.clone());
        async move {
            let key = obj.s3_key();
            if s.has_key_async(&key).await? {
                return Ok(Some((obj, false)));
            }
            let Some(frame) = obj.load(&p)? else { return Ok(None) };
            s.put_bytes_async(&key, frame).await?;
            Ok(Some((obj, true)))
        }
    })
    .await?;
    let uploaded: Vec<WireObject> = results.iter().filter(|(_, uploaded)| *uploaded).map(|(obj, _)| *obj).collect();
    Ok(TransferCount::new(&uploaded, results.len() - uploaded.len()))
}

/// Ask the peer which objects it lacks. Returns those, blobs first, and the number it already holds.
/// Ids that were not offered or that repeat are ignored, so a peer cannot request other local objects
/// or the same upload twice.
async fn missing_on_peer(
    client: &PeerClient,
    blobs: &BTreeMap<ObjectId, bool>,
    git: &BTreeSet<GitOid>,
) -> Result<(Vec<WireObject>, usize)> {
    fn window<T>(ids: &[T], start: usize) -> &[T] {
        &ids[start.min(ids.len())..(start + HAS_OBJECTS_BATCH_SIZE).min(ids.len())]
    }
    let (blob_ids, git_ids): (Vec<ObjectId>, Vec<GitOid>) = (blobs.keys().copied().collect(), git.iter().copied().collect());
    let (mut missing_blobs, mut missing_git, mut held) = (BTreeMap::<ObjectId, bool>::new(), BTreeSet::<GitOid>::new(), 0usize);
    for start in (0..blob_ids.len().max(git_ids.len())).step_by(HAS_OBJECTS_BATCH_SIZE) {
        let has = client.has_objects(window(&blob_ids, start), window(&git_ids, start)).await?;
        held += has.have_blobs.len() + has.have_git.len();
        for hex in &has.missing_blobs {
            missing_blobs.extend(blobs.get_key_value(&ObjectId::from_hex(hex)?));
        }
        for hex in &has.missing_git {
            missing_git.extend(git.get(&GitOid::from_hex(hex)?));
        }
    }
    Ok((missing_blobs.into_iter().map(WireId::wire).chain(missing_git.into_iter().map(WireId::wire)).collect(), held))
}

/// The objects of one `batch-put` request and their frames.
type PutBatch = (Vec<WireObject>, Vec<BatchFrame>);

/// Load `objects` into `batch-put` requests within the item and byte limits. The second list has the
/// objects too large for a batch. Objects missing from the local pool are dropped.
async fn load_put_batches(pool: ObjectPool, objects: Vec<WireObject>) -> Result<(Vec<PutBatch>, Vec<WireObject>)> {
    run_blocking("load_put_batches", move || {
        // An oversized frame is freed on its worker thread; only the object is kept.
        let loaded: Vec<(WireObject, Option<Vec<u8>>)> = objects
            .into_par_iter()
            .filter_map(|obj| {
                obj.load(&pool).map(|f| f.map(|f| (obj, (f.len() <= BATCH_PUT_SINGLE_ITEM_LIMIT).then_some(f)))).transpose()
            })
            .collect::<Result<_>>()?;
        let (mut batches, mut batch, mut batch_bytes, mut oversized) = (Vec::new(), PutBatch::default(), 0usize, Vec::new());
        for (obj, frame) in loaded {
            let Some(frame) = frame else {
                oversized.push(obj);
                continue;
            };
            let (kind, hex) = (if obj.is_blob() { BATCH_KIND_BLOB } else { BATCH_KIND_GIT }, obj.hex());
            let size = 6 + hex.len() + frame.len();
            if !batch.0.is_empty() && (batch.0.len() >= BATCH_PUT_MAX_ITEMS || batch_bytes + size > BATCH_PUT_MAX_BYTES) {
                batches.push(std::mem::take(&mut batch));
                batch_bytes = 0;
            }
            batch_bytes += size;
            batch.0.push(obj);
            batch.1.push((kind, hex, frame));
        }
        if !batch.0.is_empty() {
            batches.push(batch);
        }
        Ok((batches, oversized))
    })
    .await
}

/// Result of uploading one chunk with `batch-put`. `singles` still need an individual PUT.
/// `batch_supported` is `None` when the chunk had nothing to send in a batch.
struct ChunkPush {
    batch_supported: Option<bool>,
    pushed: Vec<WireObject>,
    singles: Vec<WireObject>,
}

async fn push_chunk(client: Arc<PeerClient>, pool: ObjectPool, chunk: Vec<WireObject>) -> Result<ChunkPush> {
    let (batches, singles) = load_put_batches(pool, chunk).await?;
    let mut out = ChunkPush { batch_supported: None, pushed: Vec::new(), singles };
    for (objects, frames) in batches {
        let supported = out.batch_supported != Some(false) && client.batch_put(&frames).await?;
        out.batch_supported = Some(supported);
        if supported {
            out.pushed.extend(objects);
        } else {
            out.singles.extend(objects);
        }
    }
    Ok(out)
}

/// Upload the objects that the peer lacks: pipelined LBP1 batches, and individual PUTs for private or
/// oversized blobs and for peers without `batch-put`.
async fn push_objects_peer(
    pool: ObjectPool,
    client: Arc<PeerClient>,
    blobs: BTreeMap<ObjectId, bool>,
    git: BTreeSet<GitOid>,
) -> Result<TransferCount> {
    let concurrency = sync_concurrency();
    let (missing, held) = missing_on_peer(&client, &blobs, &git).await?;
    let (mut singles, batchable): (Vec<WireObject>, Vec<WireObject>) =
        missing.into_iter().partition(|obj| matches!(obj, WireObject::Blob(_, true)));
    let mut pushed = Vec::new();
    if batchable.len() < 4 {
        singles.extend(batchable);
    } else {
        let mut chunks = batchable.chunks(BATCH_PUT_MAX_ITEMS).map(<[WireObject]>::to_vec).collect::<Vec<_>>().into_iter();
        // The first chunk that sends a batch shows whether the peer has `batch-put`.
        let (mut done, mut supported) = (Vec::new(), None);
        while supported.is_none()
            && let Some(chunk) = chunks.next()
        {
            let push = push_chunk(client.clone(), pool.clone(), chunk).await?;
            supported = push.batch_supported;
            done.push(push);
        }
        if supported == Some(true) {
            let (c, p) = (client.clone(), pool.clone());
            done.extend(
                run_concurrent(chunks.collect(), batch_sync_concurrency(concurrency), move |chunk| {
                    push_chunk(c.clone(), p.clone(), chunk)
                })
                .await?,
            );
        } else {
            singles.extend(chunks.flatten());
        }
        for chunk in done {
            pushed.extend(chunk.pushed);
            singles.extend(chunk.singles);
        }
    }
    pushed.extend(
        fetch_items_concurrent(singles, concurrency, move |obj| {
            let (c, p) = (client.clone(), pool.clone());
            async move {
                let Some(frame) = obj.load(&p)? else { return Ok(None) };
                match obj {
                    WireObject::Blob(id, private) => c.put_blob(&id, &frame, private).await?,
                    WireObject::Git(oid) => c.put_git(&oid, &frame).await?,
                }
                Ok(Some(obj))
            }
        })
        .await?,
    );
    Ok(TransferCount::new(&pushed, held))
}

/// Pull commits, refs, objects, and (per policy) warm caches from a configured remote.
///
/// Honors `policy.layers` and `policy.caches`:
/// - `Auto`: pulls cache metadata AND eagerly downloads cache tree objects.
/// - `OnDemand`: pulls cache metadata (so `ReadThroughCascade` can fetch on demand) without
///   eagerly downloading cache blobs unless `include_caches_override == Some(true)`.
/// - `Never`: skips caches completely (always enforced for `git://`).
fn sync_pull_unconditional(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
    fetch_only: bool,
) -> Result<SyncReport> {
    match sync_pull_inner(repo, remote_name, include_caches_override, None, fetch_only)? {
        PullOutcome::Pulled { report, .. } => Ok(*report),
        PullOutcome::NotModified => bail!("remote '{remote_name}' answered 304 to an unconditional request"),
    }
}

pub fn sync_pull(repo: &Repo, remote_name: &str, include_caches_override: Option<bool>) -> Result<SyncReport> {
    sync_pull_unconditional(repo, remote_name, include_caches_override, false)
}

/// Fetch objects, commits, and remote tracking refs without advancing local `refs/heads/*`.
pub fn sync_fetch(repo: &Repo, remote_name: &str, include_caches_override: Option<bool>) -> Result<SyncReport> {
    sync_pull_unconditional(repo, remote_name, include_caches_override, true)
}

/// Result of [`sync_pull_if_changed`].
#[derive(Debug)]
pub enum PullOutcome {
    /// The peer's metadata still has the ETag that was sent. Nothing was applied.
    NotModified,
    /// The metadata was pulled and applied. `etag` is set when the peer sends one.
    Pulled { report: Box<SyncReport>, etag: Option<String> },
}

/// [`sync_pull`] that sends `etag` to a `peer://` or `layr://` remote.
pub fn sync_pull_if_changed(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
    etag: Option<&str>,
) -> Result<PullOutcome> {
    sync_pull_inner(repo, remote_name, include_caches_override, etag, false)
}

fn sync_pull_inner(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
    etag: Option<&str>,
    fetch_only: bool,
) -> Result<PullOutcome> {
    let (cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;
    transport.ensure_serves_project(remote_name, &repo.project)?;
    let fetch_cache_meta = !transport.is_git() && include_caches_override.unwrap_or(policy.caches != CacheSyncPolicy::Never);
    let eager_cache_blobs = effective_include_caches(&transport, &policy, include_caches_override);
    match &transport {
        RemoteTransport::Git { url } => {
            let (_tip, transferred_git, synced_commits) = if fetch_only {
                repo.fetch_only_from_git_remote_stats(remote_name, url, "main")?
            } else {
                repo.fetch_from_git_remote_stats(Some(remote_name), url, "main")?
            };
            let filtered = policy.layers.iter().filter(|l| l.as_str() != "main").cloned().collect();
            let report = SyncReport {
                transferred_git,
                synced_commits,
                synced_refs: 1,
                filtered_layers: filtered,
                ..SyncReport::new(remote_name, "git")
            };
            Ok(PullOutcome::Pulled { report: Box::new(report), etag: None })
        }
        RemoteTransport::Peer { .. } | RemoteTransport::LayrCloud { .. } | RemoteTransport::S3 { .. } => {
            let allowed_layers = compute_allowed_layers(&policy, None);
            let layers_vec: Vec<String> = allowed_layers.iter().cloned().collect();
            let backend = ObjectBackend::connect(&transport, cfg.peer, policy.auth_token.clone())?;
            let (snap, etag) =
                match backend.get_meta_if_changed(&repo.project, remote_name, Some(&layers_vec), fetch_cache_meta, etag)? {
                    MetaFetch::NotModified => return Ok(PullOutcome::NotModified),
                    MetaFetch::Changed { snapshot, etag } => (snapshot, etag),
                };
            let report = apply_pulled_snapshot(
                repo,
                remote_name,
                transport.label(),
                &snap,
                &allowed_layers,
                fetch_cache_meta,
                eager_cache_blobs,
                fetch_only,
                backend,
            )?;
            Ok(PullOutcome::Pulled { report: Box::new(report), etag })
        }
    }
}

/// Summary returned by [`lazy_clone_project`] (zero-blob metadata-only clone).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LazyCloneReport {
    pub project: String,
    pub remote: String,
    pub transport: String,
    pub commits_synced: usize,
    pub refs_synced: usize,
    pub layers_synced: usize,
    pub caches_indexed: usize,
    pub blobs_downloaded: usize,
    pub main_oid: Option<String>,
}

/// Zero-blob lazy clone (`layr2 clone --lazy <url|remote> <project>`):
/// Fetches ONLY project metadata (`meta.sqlite`: commits, refs, wrapped layer keys, cache index)
/// with **0 object blobs downloaded**. Files, chunks, and warm caches stream transparently on
/// first access via [`crate::ReadThroughCascade`] attached to `ObjectPool`.
pub fn lazy_clone_project(
    home: impl AsRef<Path>,
    project: &str,
    remote_name: &str,
    remote_url_opt: Option<&str>,
    priority: u32,
) -> Result<LazyCloneReport> {
    let home = home.as_ref();
    let clone_guard = layr_core::CloneProjectGuard::reserve(home, project)?;
    let cfg = GlobalConfig::load_or_init(home)?;
    let policy = if let Some(url) = remote_url_opt {
        let mut p = RemotePolicyConfig {
            url: url.to_string(),
            priority,
            caches: CacheSyncPolicy::OnDemand,
            layers: vec!["*".to_string()],
            peer_id: None,
            auth_token: None,
            sync: SyncMode::Manual,
        };
        inherit_credentials(&mut p, cfg.remotes.get(remote_name));
        p
    } else {
        cfg.remotes.get(remote_name).cloned().ok_or_else(|| anyhow!("remote '{remote_name}' not configured"))?
    };
    let transport = RemoteTransport::parse(&policy.url)?;
    transport.ensure_serves_project(remote_name, project)?;
    if matches!(transport, RemoteTransport::Git { .. }) {
        bail!("--lazy zero-blob clone requires a peer://, layr://, or s3:// remote (git:// transfers packs)");
    }
    let allowed_layers = compute_allowed_layers(&policy, None);
    let backend = ObjectBackend::connect(&transport, cfg.peer.clone(), policy.auth_token.clone())?;
    let snap = match backend.get_meta_if_changed(project, remote_name, None, true, None)? {
        MetaFetch::Changed { snapshot, .. } => *snapshot,
        MetaFetch::NotModified => unreachable!(),
    };
    let transport_label = transport.label().to_string();
    let repo = Repo::init_reserved(home, project, &clone_guard)?;
    if remote_url_opt.is_some() {
        let mut rcfg = repo.load_project_local_config()?;
        rcfg.remotes.insert(remote_name.to_string(), policy.clone());
        repo.save_repo_config(&rcfg)?;
    }

    let filtered = filter_snapshot_by_layers(&snap, &allowed_layers, true);
    let full_req = snapshot_to_push_req(filtered);
    let applied = apply_project_meta_opts(&repo, &full_req, None, &format!("clone from {remote_name}"), true, true)
        .map_err(|e| anyhow!("apply metadata during lazy clone: {}", e.message))?;

    // Point `main` line heads at the fetched remote refs WITHOUT downloading or materializing blobs!
    let main_oid = repo.get_ref("main", "refs/heads/main")?.map(|r| r.target_oid);
    let mut layer_heads = std::collections::BTreeMap::new();
    if let Some(ref oid) = main_oid {
        layer_heads.insert("main".to_string(), oid.clone());
    }
    let unlocked = repo.layer_keys().unwrap_or_default();
    for layer in repo.list_layers().unwrap_or_default() {
        if layer.name == "main" || (layer.visibility.is_encrypted() && !unlocked.contains_key(&layer.name)) {
            continue;
        }
        if let Ok(Some(r)) = repo.get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name)) {
            layer_heads.insert(layer.name, r.target_oid);
        }
    }
    repo.db.write(|tx| {
        tx.execute(
            "UPDATE lines SET layer_heads_json = ?1, mount_kind = 'lazy' WHERE name = 'main'",
            rusqlite::params![serde_json::to_string(&layer_heads)?],
        )?;
        Ok(())
    })?;
    clone_guard.commit();

    Ok(LazyCloneReport {
        project: project.to_string(),
        remote: remote_name.to_string(),
        transport: transport_label,
        commits_synced: applied.accepted_commits,
        refs_synced: applied.accepted_refs,
        layers_synced: applied.accepted_layers,
        caches_indexed: applied.accepted_caches,
        blobs_downloaded: 0,
        main_oid,
    })
}

// =============================================================================
// Object Closure Collection & Pull Helpers
// =============================================================================

fn snapshot_to_push_req(snap: ProjectMetaSnapshot) -> ProjectPushRequest {
    ProjectPushRequest {
        layers: snap.layers,
        refs: snap.refs,
        commits: snap.commits,
        cache_entries: snap.cache_entries,
        action_cache: snap.action_cache,
        changes: snap.changes,
        attachments: snap.attachments,
        expected_main_oid: None,
    }
}

fn main_head_ref(snap: &ProjectMetaSnapshot) -> Option<&layr_core::RefRecord> {
    snap.refs.iter().find(|r| r.layer == "main" && r.name == "refs/heads/main")
}

fn check_expected_main_ref(remote_name: &str, expected: &str, remote_meta: &ProjectMetaSnapshot) -> Result<()> {
    let remote_main = main_head_ref(remote_meta).map(|r| r.target_oid.as_str());
    if remote_main != Some(expected) {
        bail!(
            "push lease mismatch on '{remote_name}' refs/heads/main: expected {expected}, actual {}; remote untouched",
            remote_main.unwrap_or("<missing>")
        );
    }
    Ok(())
}

fn filtered_local_layers(repo: &Repo, allowed_layers: &BTreeSet<String>) -> Result<Vec<String>> {
    let allow_all = allowed_layers.contains("*");
    Ok(repo
        .list_layers()?
        .into_iter()
        .filter(|l| !allowed_layers.contains(&l.name) && !(allow_all && l.visibility != layr_core::LayerVisibility::Git))
        .map(|l| l.name)
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn apply_pulled_snapshot(
    repo: &Repo,
    remote_name: &str,
    transport_label: &str,
    snap: &ProjectMetaSnapshot,
    allowed_layers: &BTreeSet<String>,
    fetch_cache_meta: bool,
    eager_cache_blobs: bool,
    fetch_only: bool,
    backend: ObjectBackend,
) -> Result<SyncReport> {
    let mut filtered_snap = filter_snapshot_by_layers(snap, allowed_layers, fetch_cache_meta);
    if fetch_only {
        filtered_snap.refs.retain(|r| !r.name.starts_with("refs/remotes/"));
        for r in &mut filtered_snap.refs {
            if r.layer == layr_core::MAIN_LAYER
                && let Some(b) = r.name.strip_prefix("refs/heads/")
            {
                r.name = format!("refs/remotes/{remote_name}/{b}");
            } else if let Some(rest) = r.name.strip_prefix(&format!("refs/layers/{}/heads/", r.layer)) {
                r.name = format!("refs/layers/{}/remotes/{remote_name}/{rest}", r.layer);
            }
        }
    }
    let layer_only = ProjectPushRequest { layers: filtered_snap.layers.clone(), ..Default::default() };
    apply_project_meta_checked(repo, &layer_only, None, &format!("pull from {remote_name}"))
        .map_err(|e| anyhow!("apply layers on {transport_label} pull: {}", e.message))?;

    let gc_barrier = repo.pool.lock_gc_shared()?;
    let objects = pull_missing_objects_parallel(repo, &filtered_snap, eager_cache_blobs, backend)?;

    let applied = apply_project_meta_opts(
        repo,
        &snapshot_to_push_req(filtered_snap),
        None,
        &format!("pull from {remote_name}"),
        false,
        false,
    )
    .map_err(|e| anyhow!("apply metadata on {transport_label} pull: {}", e.message))?;
    drop(gc_barrier);

    Ok(SyncReport {
        transferred_blobs: objects.blobs,
        transferred_git: objects.git,
        skipped_existing_objects: objects.skipped,
        synced_commits: applied.accepted_commits,
        synced_refs: applied.accepted_refs,
        synced_caches: applied.accepted_caches,
        ..SyncReport::new(remote_name, transport_label)
    })
}

pub fn compute_allowed_layers(policy: &RemotePolicyConfig, explicit: Option<&[String]>) -> BTreeSet<String> {
    let allowed: BTreeSet<String> = if policy.layers.is_empty() {
        ["main".to_string()].into_iter().collect()
    } else {
        policy.layers.iter().cloned().collect()
    };
    match explicit {
        Some(req) => {
            let req_set: BTreeSet<String> = req.iter().cloned().collect();
            if allowed.contains("*") { req_set } else { allowed.intersection(&req_set).cloned().collect() }
        }
        None => allowed,
    }
}

fn filter_snapshot_by_layers(
    snap: &ProjectMetaSnapshot,
    allowed: &BTreeSet<String>,
    include_caches: bool,
) -> ProjectMetaSnapshot {
    let allow_all = allowed.contains("*");
    let wildcard_layers: HashSet<&str> =
        snap.layers.iter().filter(|l| l.visibility != layr_core::LayerVisibility::Git).map(|l| l.name.as_str()).collect();
    let ok = |l: &str| allowed.contains(l) || (allow_all && (l == layr_core::MAIN_LAYER || wildcard_layers.contains(l)));
    let mut filtered = ProjectMetaSnapshot {
        project: snap.project.clone(),
        layers: snap.layers.iter().filter(|l| ok(&l.name)).cloned().collect(),
        refs: snap.refs.iter().filter(|r| ok(&r.layer)).cloned().collect(),
        commits: snap.commits.iter().filter(|c| ok(&c.layer)).cloned().collect(),
        cache_entries: if include_caches { snap.cache_entries.clone() } else { Vec::new() },
        action_cache: if include_caches { snap.action_cache.clone() } else { Vec::new() },
        changes: snap.changes.clone(),
        attachments: snap.attachments.clone(),
    };
    let disallowed_ref_names: HashSet<String> = snap.refs.iter().filter(|r| !ok(&r.layer)).map(|r| r.name.clone()).collect();
    crate::protocol::filter_attachments_to_snapshot(&mut filtered, Some(allowed), &disallowed_ref_names);
    filtered
}

/// Whether `c` is stored as Git objects: a commit of `main` or of a `git`-backed layer.
fn is_git_commit(c: &crate::protocol::WireCommitRecord, git_layers: &HashSet<String>) -> bool {
    git_layers.contains(&c.layer) || c.oid.len() == 40
}

/// `main` and the `git`-backed layers of `layers`.
fn git_backed_layers<'a>(layers: impl IntoIterator<Item = &'a layr_core::LayerRecord>) -> HashSet<String> {
    let backed = layers.into_iter().filter(|l| l.visibility.is_git_backed()).map(|l| l.name.clone());
    backed.chain([layr_core::MAIN_LAYER.to_string()]).collect()
}

/// File blobs of a private layer tree. Empty when no local key opens the tree.
fn private_tree_blobs(pool: &ObjectPool, keys: &BTreeMap<String, Vec<LayerKey>>, layer: &str, tree: &ObjectId) -> Vec<ObjectId> {
    keys.get(layer)
        .into_iter()
        .flatten()
        .find_map(|k| pool.get_private_object(k, layer, "tree", tree).ok())
        .and_then(|raw| Tree::decode(&raw).ok())
        .map(|tree| tree.entries.values().filter_map(|e| e.object_id).collect())
        .unwrap_or_default()
}

/// Objects that a push of `snapshot` needs: blobs with their private flag, and Git objects.
fn collect_push_objects(
    repo: &Repo,
    snapshot: &ProjectMetaSnapshot,
    include_caches: bool,
) -> Result<(BTreeMap<ObjectId, bool>, BTreeSet<GitOid>)> {
    let (pool, mut blobs, mut git_oids) = (&repo.pool, BTreeMap::new(), BTreeSet::new());
    let keys = repo.all_layer_keys().unwrap_or_default();
    let git_layers = git_backed_layers(snapshot.layers.iter().chain(&repo.list_layers().unwrap_or_default()));
    let mut commit_oids = HashSet::new();
    for c in &snapshot.commits {
        if is_git_commit(c, &git_layers) {
            if let Ok(go) = GitOid::from_hex(&c.oid) {
                commit_oids.insert(go);
                git_oids.insert(go);
            }
            if let Ok(gt) = GitOid::from_hex(&c.tree_id) {
                collect_git_tree_closure(pool, &gt, &mut git_oids);
            }
        } else {
            if let Ok(co) = ObjectId::from_hex(&c.oid) {
                expand_blob_into(pool, &co, true, &mut blobs);
            }
            if let Ok(to) = ObjectId::from_hex(&c.tree_id) {
                expand_blob_into(pool, &to, true, &mut blobs);
                for id in private_tree_blobs(pool, &keys, &c.layer, &to) {
                    expand_blob_into(pool, &id, true, &mut blobs);
                }
            }
        }
    }
    for r in &snapshot.refs {
        if git_layers.contains(&r.layer)
            && let Ok(go) = GitOid::from_hex(&r.target_oid)
            && !commit_oids.contains(&go)
        {
            let (tags, target, kind) = pool
                .peel_git_tag_chain(&go, false, false)?
                .ok_or_else(|| anyhow!("missing Git object {go} referenced by {}", r.name))?;
            git_oids.extend(tags);
            match kind {
                GitObjKind::Tree => collect_git_tree_closure(pool, &target, &mut git_oids),
                GitObjKind::Blob => {
                    git_oids.insert(target);
                }
                GitObjKind::Commit => {
                    git_oids.insert(target);
                    collect_git_tree_closure(
                        pool,
                        &layr_objects::decode_git_commit(&pool.get_git_object(&target)?.1)?.tree,
                        &mut git_oids,
                    );
                }
                GitObjKind::Tag => {}
            }
        }
    }

    let mut public_blobs: Vec<&String> = snapshot.attachments.iter().flat_map(|att| &att.blobs).collect();
    if include_caches {
        for ce in &snapshot.cache_entries {
            collect_cache_tree_closure(pool, &ce.tree_id, &mut blobs);
        }
        public_blobs.extend(snapshot.action_cache.iter().map(|ac| &ac.object_id));
    }
    for id in public_blobs.into_iter().filter_map(|hex| ObjectId::from_hex(hex).ok()) {
        expand_blob_into(pool, &id, false, &mut blobs);
    }
    Ok((blobs, git_oids))
}

/// Add `id` and the chunks it refers to. A blob that any private object uses stays private.
fn expand_blob_into(pool: &ObjectPool, id: &ObjectId, private: bool, out: &mut BTreeMap<ObjectId, bool>) {
    let mut closure = HashSet::new();
    let _ = pool.collect_blob_closure(id, &mut closure);
    for c in closure {
        *out.entry(c).or_default() |= private;
    }
}

fn collect_git_tree_closure(pool: &ObjectPool, oid: &GitOid, out: &mut BTreeSet<GitOid>) {
    if !out.insert(*oid) {
        return;
    }
    if let Ok((GitObjKind::Tree, raw)) = pool.get_git_object(oid)
        && let Ok(entries) = decode_git_tree(&raw)
    {
        for e in entries {
            if e.is_dir() {
                collect_git_tree_closure(pool, &e.oid, out);
            } else {
                out.insert(e.oid);
            }
        }
    }
}

fn collect_cache_tree_closure(pool: &ObjectPool, id: &ObjectId, out: &mut BTreeMap<ObjectId, bool>) {
    if out.contains_key(id) {
        return;
    }
    expand_blob_into(pool, id, false, out);
    if let Ok(raw) = pool.get_blob(id)
        && let Ok(tree) = Tree::decode(&raw)
    {
        for e in tree.entries.values() {
            if let Some(sub) = e.object_id {
                if e.kind == EntryKind::Dir {
                    collect_cache_tree_closure(pool, &sub, out);
                } else {
                    expand_blob_into(pool, &sub, false, out);
                }
            }
        }
    }
}

/// Where Layr objects live remotely: a Layr peer (or Layr Cloud) or an S3 bucket.
#[derive(Clone, Debug)]
pub(crate) enum ObjectBackend {
    Peer(Arc<PeerClient>),
    S3(Arc<S3Store>),
}

impl ObjectBackend {
    pub(crate) fn connect(
        transport: &RemoteTransport,
        peer: layr_core::LocalPeerConfig,
        auth_token: Option<String>,
    ) -> Result<Self> {
        match transport {
            RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                Ok(Self::Peer(Arc::new(PeerClient::new(base_url.clone(), peer)?.with_bearer_token(auth_token))))
            }
            RemoteTransport::S3 { .. } => Ok(Self::S3(Arc::new(S3Store::from_transport(transport, auth_token)?))),
            RemoteTransport::Git { .. } => bail!("git:// remotes do not support Layr object transport"),
        }
    }

    fn get_meta_if_changed(
        &self,
        project: &str,
        remote_name: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        etag: Option<&str>,
    ) -> Result<MetaFetch> {
        match self {
            Self::Peer(c) => c.get_project_meta_if_changed_blocking(project, layers, include_caches, etag),
            Self::S3(s) => {
                let Some(snap) = s.get_project_meta(project)? else {
                    bail!("project '{project}' not found in S3 remote '{remote_name}'");
                };
                Ok(MetaFetch::Changed { snapshot: Box::new(snap), etag: None })
            }
        }
    }

    /// Download one raw frame; `None` when the remote does not hold the object.
    pub(crate) async fn get(&self, obj: WireObject) -> Result<Option<Vec<u8>>> {
        match (self, obj) {
            (Self::Peer(c), WireObject::Blob(id, _)) => c.get_blob(&id).await,
            (Self::Peer(c), WireObject::Git(oid)) => c.get_git(&oid).await,
            (Self::S3(s), _) => s.get_bytes_async(&obj.s3_key()).await,
        }
    }
}

/// Request `chunk` with one `batch-get` and pass the received `(id, frame)` pairs to `handle`. Returns
/// its result (`None` when the peer has no `batch-get`) and the ids that the reply left out or sent
/// as the wrong kind.
async fn batch_get_chunk<T: WireId, R, F, Fut>(client: Arc<PeerClient>, chunk: Vec<T>, handle: F) -> Result<(Option<R>, Vec<T>)>
where
    F: Fn(Vec<(T, Vec<u8>)>) -> Fut,
    Fut: std::future::Future<Output = Result<R>>,
{
    let (blobs, git) = WireObject::split(chunk.iter().map(|id| id.wire()));
    let (blobs, git): (Vec<_>, Vec<_>) = (blobs.iter().map(ObjectId::to_hex).collect(), git.iter().map(GitOid::to_hex).collect());
    let Some(frames) = client.batch_get(&blobs, &git).await? else { return Ok((None, chunk)) };
    let mut frames: HashMap<WireObject, Vec<u8>> =
        frames.into_iter().filter_map(|(kind, hex, frame)| Some((WireObject::parse(kind, &hex)?, frame))).collect();
    let (mut received, mut left_out) = (Vec::with_capacity(frames.len()), Vec::new());
    for id in chunk {
        match frames.remove(&id.wire().unmarked()) {
            Some(frame) => received.push((id, frame)),
            None => left_out.push(id),
        }
    }
    Ok((Some(handle(received).await?), left_out))
}

/// Download `remaining` from a peer with pipelined LBP1 `batch-get` requests. What the peer did not
/// send stays in `remaining`: all of it for S3 and for peers without `batch-get`.
async fn peer_batch_rounds<T: WireId, R: Send + 'static, F, Fut>(
    backend: &ObjectBackend,
    remaining: &mut Vec<T>,
    concurrency: usize,
    handle: F,
    mut on_batch: impl FnMut(R),
) -> Result<()>
where
    F: Fn(Vec<(T, Vec<u8>)>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<R>> + Send + 'static,
{
    let ObjectBackend::Peer(client) = backend else { return Ok(()) };
    // Replies are capped by size, so large blobs get a second round in smaller chunks.
    let chunk_sizes: &[usize] = if remaining.first().is_some_and(|id| id.wire().is_blob()) { &[256, 64] } else { &[256] };
    for &chunk_size in chunk_sizes {
        if remaining.len() < 4 {
            break;
        }
        let mut chunks = remaining.chunks(chunk_size).map(<[T]>::to_vec).collect::<Vec<_>>().into_iter();
        // The first chunk shows whether the peer has `batch-get`.
        let (Some(first), mut next) = batch_get_chunk(client.clone(), chunks.next().unwrap_or_default(), handle.clone()).await?
        else {
            break;
        };
        on_batch(first);
        let (c, h) = (client.clone(), handle.clone());
        for (result, left_out) in run_concurrent(chunks.collect(), batch_sync_concurrency(concurrency), move |chunk| {
            batch_get_chunk(c.clone(), chunk, h.clone())
        })
        .await?
        {
            if let Some(result) = result {
                on_batch(result);
            }
            next.extend(left_out);
        }
        *remaining = next;
    }
    Ok(())
}

async fn run_concurrent<T, R, F, Fut>(items: Vec<T>, concurrency: usize, f: F) -> Result<Vec<R>>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<R>> + Send + 'static,
{
    let sem = Arc::new(Semaphore::new(concurrency));
    let f = Arc::new(f);
    let mut set: JoinSet<Result<R>> = JoinSet::new();
    for item in items {
        let (permit, f) = (sem.clone().acquire_owned().await?, f.clone());
        set.spawn(async move {
            let _permit = permit;
            f(item).await
        });
    }
    let mut out = Vec::with_capacity(set.len());
    while let Some(res) = set.join_next().await {
        out.push(res??);
    }
    Ok(out)
}

/// [`run_concurrent`] that keeps only the `Some` results.
pub(crate) async fn fetch_items_concurrent<T, R, F, Fut>(items: Vec<T>, concurrency: usize, fetch_one: F) -> Result<Vec<R>>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Option<R>>> + Send + 'static,
{
    Ok(run_concurrent(items, concurrency, fetch_one).await?.into_iter().flatten().collect())
}

/// Wave-parallel download into the local pool: what was visited so far and the running totals.
struct ObjectPull {
    pool: ObjectPool,
    backend: ObjectBackend,
    concurrency: usize,
    seen_blobs: HashSet<ObjectId>,
    count: TransferCount,
}

impl ObjectPull {
    /// Download and store `missing`: batches first, then one request per object. Returns what the remote had.
    async fn fetch_wave<T: WireId>(&self, missing: Vec<T>) -> Result<Vec<T>> {
        let (mut fetched, mut remaining, p) = (Vec::with_capacity(missing.len()), missing, self.pool.clone());
        peer_batch_rounds(
            &self.backend,
            &mut remaining,
            self.concurrency,
            move |frames: Vec<(T, Vec<u8>)>| {
                let p = p.clone();
                run_blocking("store object batch", move || {
                    frames.par_iter().try_for_each(|(id, frame)| id.wire().store(&p, frame))?;
                    Ok(frames.into_iter().map(|(id, _)| id).collect::<Vec<T>>())
                })
            },
            |stored| fetched.extend(stored),
        )
        .await?;
        let (b, p) = (self.backend.clone(), self.pool.clone());
        fetched.extend(
            fetch_items_concurrent(remaining, self.concurrency, move |id: T| {
                let (b, p) = (b.clone(), p.clone());
                async move {
                    let Some(frame) = b.get(id.wire()).await? else { return Ok(None) };
                    run_blocking("store object", move || id.wire().store(&p, &frame)).await?;
                    Ok(Some(id))
                }
            })
            .await?,
        );
        Ok(fetched)
    }

    /// Make `roots` local, and then the blobs that `collect_blob_closure` finds behind them.
    async fn pull_blobs(&mut self, roots: Vec<(ObjectId, bool)>) -> Result<()> {
        let mut wave: Vec<_> = roots.into_iter().filter(|(id, _)| self.seen_blobs.insert(*id)).collect();
        while !wave.is_empty() {
            let (mut ready, missing): (Vec<_>, Vec<_>) = wave.drain(..).partition(|(id, _)| self.pool.touch_blob_if_present(id));
            self.count.skipped += ready.len();
            let fetched = self.fetch_wave(missing).await?;
            self.count.blobs += fetched.len();
            ready.extend(fetched);
            for (id, private) in ready {
                let mut closure = HashSet::new();
                let _ = self.pool.collect_blob_closure(&id, &mut closure);
                wave.extend(closure.into_iter().filter(|c| self.seen_blobs.insert(*c)).map(|c| (c, private)));
            }
        }
        Ok(())
    }

    /// Make the Git objects `roots` and everything their trees/tags refer to local.
    /// Objects in `required` (such as annotated tag objects and their targets) fail closed if absent.
    async fn pull_git(&mut self, roots: Vec<GitOid>, mut required: HashSet<GitOid>) -> Result<()> {
        let (mut seen, mut present_ok) = (HashSet::new(), HashSet::new());
        let mut wave: Vec<GitOid> = roots.into_iter().filter(|o| seen.insert(*o)).collect();
        while !wave.is_empty() {
            let p = self.pool.clone();
            let (missing, mut present): (Vec<_>, Vec<_>) = run_blocking("check local Git objects", move || {
                p.missing_git_for_transfer(&wave).map(|m| wave.into_iter().partition(|o| m.contains(o)))
            })
            .await?;
            self.count.skipped += present.len();
            let fetched = self.fetch_wave(missing).await?;
            self.count.git += fetched.len();
            present.extend(fetched);
            wave = Vec::new();
            for oid in present {
                match self.pool.get_git_object(&oid) {
                    Ok((GitObjKind::Tree, raw)) => {
                        present_ok.insert(oid);
                        if let Ok(entries) = decode_git_tree(&raw) {
                            wave.extend(entries.into_iter().map(|e| e.oid).filter(|o| seen.insert(*o)));
                        }
                    }
                    Ok((GitObjKind::Tag, raw)) => {
                        present_ok.insert(oid);
                        let (target, _) =
                            layr_objects::decode_git_tag(&raw).with_context(|| format!("decode pulled Git tag {oid}"))?;
                        required.insert(target);
                        if seen.insert(target) {
                            wave.push(target);
                        }
                    }
                    Ok(_) => {
                        present_ok.insert(oid);
                    }
                    Err(e) if required.contains(&oid) => {
                        return Err(e).with_context(|| format!("read required Git object {oid}"));
                    }
                    Err(_) => {}
                }
            }
        }
        if let Some(lost) = required.iter().find(|o| !present_ok.contains(o)) {
            bail!("remote did not provide required Git object {lost}");
        }
        Ok(())
    }
}

/// Pull all missing reachable Git & BLAKE3 objects for a `ProjectMetaSnapshot` using
/// wave-parallel HTTP/2 concurrency (24 concurrent streams by default).
fn pull_missing_objects_parallel(
    repo: &Repo,
    snap: &ProjectMetaSnapshot,
    eager_cache_blobs: bool,
    backend: ObjectBackend,
) -> Result<TransferCount> {
    let keys = repo.all_layer_keys().unwrap_or_default();
    let snap = snap.clone();
    let mut pull = ObjectPull {
        pool: repo.pool.clone(),
        backend,
        concurrency: sync_concurrency(),
        seen_blobs: HashSet::new(),
        count: TransferCount::default(),
    };

    block_on_net(async move {
        // 1. Canonical Git objects (`main` and `git`-backed layers -> trees -> blobs).
        let git_layers = git_backed_layers(&snap.layers);
        let (git_commits, private_commits): (Vec<_>, Vec<_>) = snap.commits.iter().partition(|c| is_git_commit(c, &git_layers));
        let commit_set: HashSet<GitOid> = git_commits.iter().filter_map(|c| GitOid::from_hex(&c.oid).ok()).collect();
        let mut git_roots: Vec<GitOid> =
            git_commits.iter().flat_map(|c| [&c.oid, &c.tree_id]).filter_map(|hex| GitOid::from_hex(hex).ok()).collect();
        let mut required_git = HashSet::new();
        for r in snap.refs.iter().filter(|r| git_layers.contains(&r.layer)) {
            if let Ok(go) = GitOid::from_hex(&r.target_oid) {
                git_roots.push(go);
                if !commit_set.contains(&go) {
                    required_git.insert(go);
                }
            }
        }
        pull.pull_git(git_roots, required_git).await?;

        // 2. Private layer commits & trees, then the files of the trees that a local key opens.
        let sealed = |hex: &str| ObjectId::from_hex(hex).ok().map(|id| (id, true));
        pull.pull_blobs(private_commits.iter().flat_map(|c| [&c.oid, &c.tree_id]).filter_map(|hex| sealed(hex)).collect())
            .await?;
        let private_files = private_commits
            .iter()
            .filter_map(|c| Some((c, ObjectId::from_hex(&c.tree_id).ok()?)))
            .flat_map(|(c, tree)| private_tree_blobs(&pull.pool, &keys, &c.layer, &tree))
            .map(|id| (id, true))
            .collect();
        pull.pull_blobs(private_files).await?;

        // 3. Attachment blobs
        let public = |hex: &String| ObjectId::from_hex(hex).ok().map(|id| (id, false));
        pull.pull_blobs(snap.attachments.iter().flat_map(|a| &a.blobs).filter_map(public).collect()).await?;

        // 4. Warm cache trees (BFS across subtrees), then all their files and 1 MiB CHK1 chunks at once.
        if eager_cache_blobs {
            let mut seen_trees = HashSet::new();
            let mut tree_wave: Vec<_> =
                snap.cache_entries.iter().map(|ce| (ce.tree_id, false)).filter(|(tid, _)| seen_trees.insert(*tid)).collect();
            let mut file_blobs = Vec::new();
            while !tree_wave.is_empty() {
                pull.pull_blobs(tree_wave.clone()).await?;
                for (tid, _) in std::mem::take(&mut tree_wave) {
                    let Some(tree) = pull.pool.get_blob(&tid).ok().and_then(|raw| Tree::decode(&raw).ok()) else { continue };
                    for e in tree.entries.values() {
                        let Some(sub) = e.object_id else { continue };
                        if e.kind != EntryKind::Dir {
                            file_blobs.push((sub, false));
                        } else if seen_trees.insert(sub) {
                            tree_wave.push((sub, false));
                        }
                    }
                }
            }
            file_blobs.extend(snap.action_cache.iter().filter_map(|ac| public(&ac.object_id)));
            pull.pull_blobs(file_blobs).await?;
        }
        Ok(pull.count)
    })
}

/// Pre-flight push against remote `existing` metadata: select the required active key (never
/// skipping on newer local epochs or empty remotes), refuse any new private commit/tree/blob not
/// sealed under that key, and omit stale encrypted layers on `main`-only pushes.
pub(crate) fn prepare_push_snapshot(
    repo: &Repo,
    remote_name: &str,
    existing: Option<&ProjectMetaSnapshot>,
    snapshot: &mut ProjectMetaSnapshot,
) -> Result<()> {
    let Ok(my_sec) = repo.global_cfg.peer.box_secret_bytes() else {
        return Ok(());
    };
    let (local_keys, my_id) = (repo.layer_keys().unwrap_or_default(), repo.global_cfg.peer.id.as_str());
    let existing_oids: HashSet<&str> = existing.map(|e| e.commits.iter().map(|c| c.oid.as_str()).collect()).unwrap_or_default();
    let mut omit_layers: HashSet<String> = HashSet::new();
    for l in &snapshot.layers {
        if !l.visibility.is_encrypted() {
            continue;
        }
        let rem_l = existing.and_then(|e| e.layers.iter().find(|r| r.name == l.name));
        let new_commits: Vec<&crate::protocol::WireCommitRecord> =
            snapshot.commits.iter().filter(|c| c.layer == l.name && !existing_oids.contains(c.oid.as_str())).collect();
        let local_key = local_keys.get(&l.name);
        let required_key = match rem_l {
            None => local_key.cloned(),
            Some(rem_l) => {
                let rem_signed = rem_l.wrapped_keys.iter().any(layr_objects::WrappedLayerKey::is_signed);
                let rem_key = rem_l
                    .wrapped_keys
                    .iter()
                    .find(|w| w.peer_id == my_id)
                    .and_then(|wk| layr_objects::unwrap_layer_key(wk, &l.name, &my_sec).ok());
                if rem_signed {
                    let local_ep = l.wrapped_keys.iter().filter(|w| w.is_signed()).map(|w| w.key_epoch).max().unwrap_or(0);
                    let rem_ep = rem_l.wrapped_keys.iter().filter(|w| w.is_signed()).map(|w| w.key_epoch).max().unwrap_or(0);
                    if local_ep > rem_ep {
                        local_key.cloned()
                    } else {
                        let active_rem = rem_key
                            .filter(|k| rem_l.key_id.as_deref().is_none_or(|rk| rk == k.key_id()))
                            .or_else(|| local_key.filter(|lk| rem_l.key_id.as_deref() == Some(lk.key_id().as_str())).cloned());
                        if new_commits.is_empty() && local_key.is_none_or(|lk| active_rem.as_ref().is_none_or(|rk| rk != lk)) {
                            omit_layers.insert(l.name.clone());
                            continue;
                        }
                        active_rem
                    }
                } else if l.wrapped_keys.iter().any(layr_objects::WrappedLayerKey::is_signed) {
                    local_key.cloned()
                } else if !rem_l.wrapped_keys.is_empty() && local_key.is_none_or(|lk| rem_key.as_ref().is_none_or(|rk| rk != lk))
                {
                    if new_commits.is_empty() {
                        eprintln!(
                            "note: skipping stale unsigned legacy layer '{}' on push to '{}' (no new local commits; ask owner to run `layr layer rotate {}`)",
                            l.name, remote_name, l.name
                        );
                        omit_layers.insert(l.name.clone());
                        continue;
                    }
                    bail!(
                        "encrypted layer '{}' has an unsigned legacy v2.6.4 key differing from remote '{}'; run `layr layer rotate {}` as owner to sign and publish the active key, or push main only with `--layer main`",
                        l.name,
                        remote_name,
                        l.name
                    );
                } else {
                    local_key.cloned()
                }
            }
        };
        if !new_commits.is_empty() {
            let Some(rk) = required_key else {
                bail!(
                    "refusing to push private layer '{}' commits: local peer lacks remote '{}' active key (run `layr pull {}`)",
                    l.name,
                    remote_name,
                    remote_name
                );
            };
            let active_id = rk.key_id();
            for c in &new_commits {
                let (cid, tid) = (ObjectId::from_hex(&c.oid)?, ObjectId::from_hex(&c.tree_id)?);
                let hint = format!(
                    "while remote '{}' requires active key '{active_id}'; run `layr pull {}` and re-commit with `layr snap --amend --layer {}` under the active key (or delete a stale pre-rotation ref with `layr git ref delete refs/layers/{}/heads/<line> --layer {}`), or push public history only with `--layer main`",
                    remote_name, remote_name, l.name, l.name, l.name
                );
                repo.pool.get_private_object(&rk, &l.name, "commit", &cid).map_err(|_| {
                    anyhow!(
                        "refusing to push private layer '{}' commit '{}' sealed under retired/stale key {hint}",
                        l.name,
                        layr_core::short_oid(&c.oid)
                    )
                })?;
                let tree_raw = repo.pool.get_private_object(&rk, &l.name, "tree", &tid).map_err(|_| {
                    anyhow!(
                        "refusing to push private layer '{}' commit '{}' sealed under retired/stale key {hint}",
                        l.name,
                        layr_core::short_oid(&c.oid)
                    )
                })?;
                for oid in layr_objects::Tree::decode(&tree_raw)?.entries.values().filter_map(|e| e.object_id) {
                    if repo.pool.get_private_object(&rk, &l.name, "blob", &oid).is_err() {
                        bail!("refusing to push private layer '{}' blob sealed under retired/stale key {hint}", l.name);
                    }
                }
            }
        }
    }
    if !omit_layers.is_empty() {
        snapshot.layers.retain(|l| !omit_layers.contains(&l.name));
        snapshot.commits.retain(|c| !omit_layers.contains(&c.layer));
        snapshot.refs.retain(|r| !omit_layers.contains(&r.layer));
    }
    Ok(())
}

pub(crate) fn merge_meta_snapshots(mut base: ProjectMetaSnapshot, incoming: &ProjectMetaSnapshot) -> ProjectMetaSnapshot {
    // Layers
    for inc in &incoming.layers {
        if let Some(ex) = base.layers.iter_mut().find(|l| l.name == inc.name) {
            let signed_ep = |l: &layr_core::LayerRecord| {
                l.wrapped_keys.iter().filter(|w| w.is_signed()).map(|w| w.key_epoch).max().unwrap_or(0)
            };
            let (ex_has_signed, inc_has_signed) = (
                ex.wrapped_keys.iter().any(layr_objects::WrappedLayerKey::is_signed),
                inc.wrapped_keys.iter().any(layr_objects::WrappedLayerKey::is_signed),
            );
            let (ex_epoch, inc_epoch) = (signed_ep(ex), signed_ep(inc));
            if inc_epoch > ex_epoch && inc.key_id.is_some() {
                ex.key_id = inc.key_id.clone();
                ex.wrapped_keys = inc.wrapped_keys.clone();
                if !inc.paths.is_empty() {
                    ex.paths = inc.paths.clone();
                }
            } else if inc_epoch == ex_epoch {
                if (!ex_has_signed && inc_has_signed && inc.key_id.is_some()) || ex.key_id.is_none() {
                    ex.key_id = inc.key_id.clone();
                }
                let kid_compat = !ex_has_signed || ex.key_id.is_none() || inc.key_id == ex.key_id;
                if kid_compat {
                    for wk in &inc.wrapped_keys {
                        let keep = ex.wrapped_keys.iter().find(|x| x.peer_id == wk.peer_id).is_some_and(|ew| {
                            !wk.is_signed()
                                || (ew.is_signed()
                                    && (ew.key_epoch > wk.key_epoch
                                        || (ew.key_epoch == wk.key_epoch
                                            && match (&ew.signed_paths, &wk.signed_paths) {
                                                (Some(ep), Some(wp)) => layr_core::layer::strictly_widens_paths(ep, wp),
                                                _ => false,
                                            })))
                        });
                        if !keep {
                            ex.wrapped_keys.retain(|x| x.peer_id != wk.peer_id);
                            ex.wrapped_keys.push(wk.clone());
                        }
                    }
                }
                let inc_signs_paths = (!ex_has_signed && !inc_has_signed)
                    || (kid_compat
                        && inc
                            .wrapped_keys
                            .iter()
                            .any(|w| w.is_signed() && w.signed_paths.as_deref() == Some(inc.paths.as_slice())));
                if (ex.paths.is_empty() || inc_signs_paths) && layr_core::layer::strictly_widens_paths(&inc.paths, &ex.paths) {
                    ex.paths = inc.paths.clone();
                }
            }
            if inc.remote_url.is_some() {
                ex.remote_url = inc.remote_url.clone();
            }
        } else {
            base.layers.push(inc.clone());
        }
    }
    // Commits
    let mut commit_oids: HashSet<String> = base.commits.iter().map(|c| c.oid.clone()).collect();
    for c in &incoming.commits {
        if commit_oids.insert(c.oid.clone()) {
            base.commits.push(c.clone());
        }
    }
    // Refs
    for r in &incoming.refs {
        if let Some(ex) = base.refs.iter_mut().find(|x| x.layer == r.layer && x.name == r.name) {
            if !ex.immutable || ex.target_oid == r.target_oid {
                *ex = r.clone();
            }
        } else {
            base.refs.push(r.clone());
        }
    }
    // Cache entries (deduplicating clean `<tc>` and partial `v3/<tc>` siblings by `created_at`)
    for ce in &incoming.cache_entries {
        let raw = layr_cache::raw_toolchain(&ce.toolchain);
        let newer = base.cache_entries.iter().any(|x| {
            x.commit_oid == ce.commit_oid
                && x.cache_name == ce.cache_name
                && x.os == ce.os
                && x.arch == ce.arch
                && layr_cache::raw_toolchain(&x.toolchain) == raw
                && (x.created_at, x.toolchain == raw) > (ce.created_at, ce.toolchain == raw)
        });
        if newer {
            continue;
        }
        base.cache_entries.retain(|x| {
            !(x.commit_oid == ce.commit_oid
                && x.cache_name == ce.cache_name
                && x.os == ce.os
                && x.arch == ce.arch
                && layr_cache::raw_toolchain(&x.toolchain) == raw)
        });
        base.cache_entries.push(ce.clone());
    }
    // Action cache entries
    for ac in &incoming.action_cache {
        if let Some(ex) = base.action_cache.iter_mut().find(|x| x.key == ac.key) {
            if ac.last_used_at >= ex.last_used_at {
                *ex = ac.clone();
            }
        } else {
            base.action_cache.push(ac.clone());
        }
    }
    // Changes: share the exact same commutative CRDT join & sanitization as Peer sync.
    let now_s = layr_core::now_unix();
    for ch in &incoming.changes {
        if layr_core::git::validate_git_ref_name(&ch.target_ref).is_err() {
            continue;
        }
        let inc = crate::protocol::sanitize_wire_change(ch.clone(), now_s);
        if let Some(ex) = base.changes.iter_mut().find(|x| x.id == inc.id) {
            let cur = crate::protocol::sanitize_wire_change(ex.clone(), now_s);
            *ex = crate::protocol::merge_change_record(&cur, &inc);
        } else {
            base.changes.push(inc);
        }
    }
    // Attachments
    let mut att_ids: HashSet<String> = base.attachments.iter().map(|a| a.id.clone()).collect();
    for a in &incoming.attachments {
        if att_ids.insert(a.id.clone()) {
            base.attachments.push(a.clone());
        }
    }
    base
}

/// Trim `meta.cache_entries` to at most `max_keep` newest entries per `(cache_name, os, arch,
/// toolchain)` and drop commits that are no longer referenced by any ref or retained cache entry.
pub fn prune_meta_snapshot_caches(meta: &mut ProjectMetaSnapshot, max_keep: usize) {
    prune_meta_snapshot_caches_with_pool(meta, max_keep, None);
}

fn prune_meta_snapshot_caches_with_pool(meta: &mut ProjectMetaSnapshot, max_keep: usize, pool: Option<&ObjectPool>) {
    if max_keep == 0 {
        return;
    }
    let mut groups: BTreeMap<(String, String, String, String), Vec<crate::protocol::CacheEntryRecord>> = BTreeMap::new();
    for ce in meta.cache_entries.drain(..) {
        let key = (ce.cache_name.clone(), ce.os.clone(), ce.arch.clone(), layr_cache::raw_toolchain(&ce.toolchain).to_owned());
        groups.entry(key).or_default().push(ce);
    }
    let mut kept_entries = Vec::new();
    for (_key, mut entries) in groups {
        entries.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.commit_oid.cmp(&a.commit_oid)));
        entries.truncate(max_keep);
        kept_entries.extend(entries);
    }
    let (mut keep_oids, known_commits): (HashSet<String>, HashSet<&str>) = (
        meta.refs.iter().map(|r| r.target_oid.clone()).chain(kept_entries.iter().map(|ce| ce.commit_oid.clone())).collect(),
        meta.commits.iter().map(|c| c.oid.as_str()).collect(),
    );
    let mut uncertain = false;
    for r in meta.refs.iter().filter(|r| !known_commits.contains(r.target_oid.as_str())) {
        match pool.and_then(|p| {
            GitOid::from_hex(&r.target_oid).ok().and_then(|go| p.peel_git_tag_chain(&go, false, false).ok().flatten())
        }) {
            Some((_, target, _)) => {
                keep_oids.insert(target.to_hex());
            }
            None => uncertain = true,
        }
    }
    let enc_layers: HashSet<String> =
        meta.layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.clone()).collect();
    meta.cache_entries = kept_entries;
    if !uncertain {
        meta.commits.retain(|c| keep_oids.contains(&c.oid) || enc_layers.contains(&c.layer));
    }
}

// =============================================================================
// Single-Pass In-Place Streaming CI Cache Warm (`layr cache fetch-warm`)
// =============================================================================

/// Result of [`stream_fetch_and_warm_cache`].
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

impl StreamWarmReport {
    fn cold(cache_dir: PathBuf, transport: impl Into<String>, total_ms: u64) -> Self {
        Self { cache_dir, transport: transport.into(), total_ms, ..Default::default() }
    }
}

#[derive(Clone, Debug)]
struct StreamFileDest {
    path: PathBuf,
    mode: u32,
    mtime: Option<SystemTime>,
}

fn write_streamed_file(dest: &StreamFileDest, parts: &[&[u8]]) -> Result<()> {
    let mut f = fs::File::create(&dest.path).with_context(|| format!("create {}", dest.path.display()))?;
    for part in parts {
        f.write_all(part).with_context(|| format!("write {}", dest.path.display()))?;
    }
    #[cfg(unix)]
    {
        let perm = if dest.mode != 0 { dest.mode & 0o777 } else { 0o644 };
        let _ = f.set_permissions(fs::Permissions::from_mode(perm));
    }
    if let Some(time) = dest.mtime {
        layr_objects::fsutil::set_mtime(&f, time).with_context(|| format!("set mtime of {}", dest.path.display()))?;
    }
    Ok(())
}

/// Files of a streamed cache restore by content, and the restore's running totals.
struct StreamSink {
    dests: HashMap<ObjectId, Vec<StreamFileDest>>,
    bytes_written: AtomicU64,
    blobs_fetched: AtomicUsize,
}

impl StreamSink {
    fn write_files(&self, id: &ObjectId, parts: &[&[u8]]) -> Result<()> {
        for dest in self.dests.get(id).into_iter().flatten() {
            write_streamed_file(dest, parts)?;
            self.bytes_written.fetch_add(parts.iter().map(|p| p.len() as u64).sum(), Ordering::Relaxed);
        }
        Ok(())
    }

    /// Verify a downloaded frame and write its files. The manifest of a chunked blob is returned instead.
    fn write_blob(&self, id: ObjectId, frame: &[u8]) -> Result<Option<(ObjectId, ChunkManifest)>> {
        validate_raw_blob_frame(frame)?;
        let chunked = match decode_and_verify_blob_frame(&id, frame)? {
            DecodedBlobFrame::Raw(payload) => {
                self.write_files(&id, &[&payload])?;
                None
            }
            DecodedBlobFrame::Chunked(manifest) => Some((id, manifest)),
        };
        self.blobs_fetched.fetch_add(1, Ordering::Relaxed);
        Ok(chunked)
    }
}

/// Download raw blob frames into memory. Each id is requested once; absent blobs are left out.
async fn fetch_raw_blob_frames(
    backend: &ObjectBackend,
    ids: Vec<ObjectId>,
    concurrency: usize,
) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut remaining: Vec<ObjectId> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
    let mut out: HashMap<ObjectId, Vec<u8>> = HashMap::with_capacity(remaining.len());
    peer_batch_rounds(backend, &mut remaining, concurrency, |frames| async move { Ok(frames) }, |frames| out.extend(frames))
        .await?;
    let b = backend.clone();
    out.extend(
        fetch_items_concurrent(remaining, concurrency, move |id: ObjectId| {
            let b = b.clone();
            async move { Ok(b.get(id.wire()).await?.map(|frame| (id, frame))) }
        })
        .await?,
    );
    out.values().try_for_each(|frame| validate_raw_blob_frame(frame))?;
    Ok(out)
}

fn decode_raw_chunk(cid: &ObjectId, frame: &[u8], owner: &ObjectId) -> Result<Vec<u8>> {
    match decode_and_verify_blob_frame(cid, frame)? {
        DecodedBlobFrame::Raw(part) => Ok(part),
        DecodedBlobFrame::Chunked(_) => bail!("nested chunked blob {cid} inside {owner}"),
    }
}

/// Single-pass in-place CI cache restore (`layr cache fetch-warm`):
/// Resolves Git ancestry directly from `workspace` (no `layr init --from-git` or source copy),
/// fetches the nearest warm cache tree from `remote_url` (`peer://` or `s3://`), verifies
/// BLAKE3 and decompresses each blob ONCE directly onto disk inside `<workspace>/<cache_path>`
/// without writing a local `ObjectPool`, runs build-system relocation (e.g. `CargoAdapter`),
/// and synchronizes workspace source mtimes directly against Git.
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
    let workspace = fs::canonicalize(workspace).with_context(|| format!("canonicalize workspace {}", workspace.display()))?;
    if cache_path.contains('\\') {
        bail!("invalid cache path '{cache_path}': backslashes are not allowed");
    }
    Repo::validate_workspace_rel_path(&workspace, cache_path)?;
    let norm_path = layr_core::normalize_repo_path(cache_path.trim_end_matches('/'))?;
    if norm_path.is_empty() || norm_path == "." {
        bail!("invalid cache path '{cache_path}'");
    }
    let target_dir = workspace.join(&norm_path);

    let rev_out = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .args(["rev-list", "--max-count=512", "HEAD"])
        .output()
        .context("git rev-list HEAD")?;
    if !rev_out.status.success() {
        bail!("git rev-list HEAD failed in {}: {}", workspace.display(), String::from_utf8_lossy(&rev_out.stderr).trim());
    }
    let ancestors: Vec<String> = String::from_utf8_lossy(&rev_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let head_oid = ancestors.first().cloned().ok_or_else(|| anyhow!("git rev-list HEAD returned no commits"))?;

    let cfg = GlobalConfig::load_or_init(home)?;
    let transport = RemoteTransport::parse(remote_url)?;
    transport.ensure_serves_project(remote_url, project)?;
    if transport.is_git() {
        bail!("git:// remotes do not store build caches");
    }
    let transport_label = transport.label().to_string();
    let backend = ObjectBackend::connect(&transport, cfg.peer, auth_token)?;
    let snap = match &backend {
        ObjectBackend::Peer(c) => c.get_project_meta_blocking(project, None, true)?,
        ObjectBackend::S3(s) => match s.get_project_meta(project)? {
            Some(snap) => snap,
            None => return Ok(StreamWarmReport::cold(target_dir, "s3", t_total.elapsed().as_millis() as u64)),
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
            && ce.os == platform.os
            && ce.arch == platform.arch
            && (ce.toolchain == platform.toolchain || ce.toolchain == ver_tc)
            && by_commit.get(ce.commit_oid.as_str()).is_none_or(|prev| {
                (prev.created_at, prev.toolchain == platform.toolchain) < (ce.created_at, ce.toolchain == platform.toolchain)
            })
        {
            by_commit.insert(ce.commit_oid.as_str(), ce);
        }
    }
    let Some(entry) = ancestors
        .iter()
        .find_map(|oid| by_commit.get(oid.as_str()).copied())
        .or_else(|| fallback_latest.then(|| by_commit.values().copied().max_by_key(|ce| ce.created_at)).flatten())
    else {
        return Ok(StreamWarmReport::cold(target_dir, transport_label, t_total.elapsed().as_millis() as u64));
    };

    let (root_tree_id, exact_hit, inherited_from) = (entry.tree_id, entry.commit_oid == head_oid, Some(entry.commit_oid.clone()));
    let parent = target_dir.parent().ok_or_else(|| anyhow!("cache path has no parent: {}", target_dir.display()))?;
    fs::create_dir_all(parent)?;
    let tmp_dir = parent.join(format!(
        ".tmp-layr-stream-{}-{}-{}",
        root_tree_id.short(),
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
    ));
    fs::create_dir_all(&tmp_dir)?;

    let (concurrency, t_fetch) = (sync_concurrency(), Instant::now());
    let stream_res: Result<(usize, u64)> = block_on_net({
        let tmp_dir = tmp_dir.clone();
        async move {
            let mut blobs_fetched = 0usize;
            let mut pending_dirs = vec![(root_tree_id, tmp_dir.clone())];
            let mut dirs_to_create: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();
            let mut symlinks: Vec<(PathBuf, String, Option<SystemTime>)> = Vec::new();
            let mut file_dests: HashMap<ObjectId, Vec<StreamFileDest>> = HashMap::new();
            while !pending_dirs.is_empty() {
                let wave = std::mem::take(&mut pending_dirs);
                let frames = fetch_raw_blob_frames(&backend, wave.iter().map(|(id, _)| *id).collect(), concurrency).await?;
                blobs_fetched += frames.len();
                for (tid, dir_path) in wave {
                    let frame = frames.get(&tid).ok_or_else(|| anyhow!("missing cache tree blob {tid} on remote"))?;
                    let tree_bytes = match decode_and_verify_blob_frame(&tid, frame)? {
                        DecodedBlobFrame::Raw(b) => b,
                        DecodedBlobFrame::Chunked(manifest) => {
                            let chunk_frames = fetch_raw_blob_frames(&backend, manifest.chunks.clone(), concurrency).await?;
                            let mut assembled = Vec::with_capacity(manifest.total_len as usize);
                            for cid in &manifest.chunks {
                                let cf = chunk_frames.get(cid).ok_or_else(|| anyhow!("missing tree chunk {cid}"))?;
                                assembled.extend_from_slice(&decode_raw_chunk(cid, cf, &tid)?);
                            }
                            assembled
                        }
                    };
                    for te in Tree::decode(&tree_bytes)?.entries.values() {
                        let p = dir_path.join(&te.name);
                        match te.kind {
                            EntryKind::Dir => {
                                if let Some(sub) = te.object_id {
                                    dirs_to_create.push((p.clone(), te.modified()?));
                                    pending_dirs.push((sub, p));
                                }
                            }
                            EntryKind::Symlink => {
                                if let Some(target) = &te.symlink_target {
                                    symlinks.push((p, target.clone(), te.modified()?));
                                }
                            }
                            EntryKind::File | EntryKind::Executable | EntryKind::Conflict => {
                                if let Some(oid) = te.object_id {
                                    file_dests.entry(oid).or_default().push(StreamFileDest {
                                        path: p,
                                        mode: te.mode,
                                        mtime: te.modified()?,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            for (d, _) in &dirs_to_create {
                fs::create_dir_all(d)?;
            }
            for (link_path, link_target, time) in &symlinks {
                if link_path.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(link_path);
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(link_target, link_path)?;
                if let Some(time) = time {
                    layr_objects::fsutil::set_link_mtime(link_path, *time)
                        .with_context(|| format!("set mtime of {}", link_path.display()))?;
                }
            }
            let mut remaining_ids: Vec<ObjectId> = file_dests.keys().copied().collect();
            let sink = Arc::new(StreamSink {
                dests: file_dests,
                bytes_written: AtomicU64::new(0),
                blobs_fetched: AtomicUsize::new(blobs_fetched),
            });
            let (mut chunked_files, s) = (Vec::new(), sink.clone());
            peer_batch_rounds(
                &backend,
                &mut remaining_ids,
                concurrency,
                move |frames: Vec<(ObjectId, Vec<u8>)>| {
                    let s = s.clone();
                    run_blocking("stream blob batch", move || {
                        frames
                            .into_par_iter()
                            .filter_map(|(id, frame)| s.write_blob(id, &frame).transpose())
                            .collect::<Result<Vec<_>>>()
                    })
                },
                |chunked| chunked_files.extend(chunked),
            )
            .await?;
            let (b, s) = (backend.clone(), sink.clone());
            chunked_files.extend(
                fetch_items_concurrent(remaining_ids, concurrency, move |id: ObjectId| {
                    let (b, s) = (b.clone(), s.clone());
                    async move {
                        let frame = b.get(id.wire()).await?.ok_or_else(|| anyhow!("missing cache file blob {id} on remote"))?;
                        run_blocking("stream individual blob", move || s.write_blob(id, &frame)).await
                    }
                })
                .await?,
            );
            for (file_oid, manifest) in chunked_files {
                let chunk_frames = fetch_raw_blob_frames(&backend, manifest.chunks.clone(), concurrency).await?;
                sink.blobs_fetched.fetch_add(chunk_frames.len(), Ordering::Relaxed);
                let s = sink.clone();
                run_blocking("assemble chunked file", move || {
                    let pairs: Vec<_> = chunk_frames.into_iter().collect();
                    let decoded: HashMap<ObjectId, Vec<u8>> = pairs
                        .into_par_iter()
                        .map(|(cid, frame)| Ok((cid, decode_raw_chunk(&cid, &frame, &file_oid)?)))
                        .collect::<Result<_>>()?;
                    let parts: Vec<&[u8]> = manifest
                        .chunks
                        .iter()
                        .map(|cid| {
                            decoded.get(cid).map(Vec::as_slice).ok_or_else(|| anyhow!("missing chunk {cid} for file {file_oid}"))
                        })
                        .collect::<Result<_>>()?;
                    s.write_files(&file_oid, &parts)
                })
                .await?;
            }
            for (d, time) in dirs_to_create.iter().rev() {
                if let Some(time) = time {
                    layr_objects::fsutil::set_mtime(&fs::File::open(d)?, *time)
                        .with_context(|| format!("set mtime of {}", d.display()))?;
                }
            }
            Ok((sink.blobs_fetched.load(Ordering::Relaxed), sink.bytes_written.load(Ordering::Relaxed)))
        }
    });

    let (blobs_fetched, bytes_written) = stream_res.inspect_err(|_| {
        let _ = fs::remove_dir_all(&tmp_dir);
    })?;
    let fetch_and_unpack_ms = t_fetch.elapsed().as_millis() as u64;

    let t_reloc = Instant::now();
    let (warm_hit, exact_hit, cold_fallback, diagnostic) = match layr_cache::store::install_git_cache(
        &tmp_dir,
        &workspace,
        &layr_core::CacheDecl { path: norm_path.clone(), adapter: adapter_name.into(), history: None, limit_gb: None },
        &PlatformKey::exact(&entry.os, &entry.arch, &entry.toolchain),
        entry.baseline_mtime,
        &entry.commit_oid,
        &head_oid,
    ) {
        Ok(diag) => (true, exact_hit, false, diag),
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            (false, false, true, Some(format!("cache restore failed: {err:#}")))
        }
    };
    Ok(StreamWarmReport {
        warm_hit,
        exact_hit,
        cold_fallback,
        inherited_from,
        cache_dir: target_dir,
        blobs_fetched,
        bytes_written,
        fetch_and_unpack_ms,
        relocate_ms: t_reloc.elapsed().as_millis() as u64,
        total_ms: t_total.elapsed().as_millis() as u64,
        transport: transport_label,
        diagnostic,
    })
}

#[cfg(test)]
mod git_url_tests {
    use super::{ProjectMetaSnapshot, RemoteTransport, hold_line_refs};
    use std::collections::BTreeSet;

    #[test]
    fn project_scoped_remote_must_name_this_project() {
        let scoped = |url: &str| RemoteTransport::parse(url).unwrap().cloud_scope().map(|s| s.map(|(_, p)| p));
        let is = |url: &str, want: Option<&str>| assert_eq!(scoped(url).unwrap().as_deref(), want, "{url}");
        is("https://cloud.layr.ws/v2/p/layr-cloud", Some("layr-cloud"));
        is("https://cloud.layr.ws/v2/p/layr/", Some("layr"));
        is("https://cloud.layr.ws/v2/p/layr//", Some("layr"));
        is("layr://cloud.layr.ws/p/app", Some("app"));
        // The parser resolves dot segments as the request line will; escapes are decoded.
        is("https://h/v2/p/other/.", Some("other"));
        is("https://h/v2/p/layr/../other", Some("other"));
        is("https://h/v2/p/layr/%2E%2E/other", Some("other"));
        is("https://h/v2/%70/other", Some("other"));
        is("https://h/v2/p/layr%2Dcloud", Some("layr-cloud"));
        is("https://h/v2/p/my%20app", Some("my app"));
        is("https://h/v2/p/Layr", Some("Layr"));
        is("https://h/V2/P/other", None);
        is("layr://cloud.layr.ws", None);
        is("peer://100.77.236.71:7421", None);
        is("http://10.0.0.1:7420", None);
        is("http://10.0.0.1:7420/?x=a/b", None);
        is("s3://b/p", None);
        is("git@github.com:o/p.git", None);
        for bad in [
            "https://h/v2/p/other/?x=1",
            "https://h/v2/p/other?x=a/b",
            "https://h/v2/p/other#frag",
            "https://h/v2/p/other/extra",
            "https://h/v2/p/",
            "https://h/v2/p",
            "https://h/v2/p/a%2Fb",
            "https://h/v2/p/a%00b",
            "https://h/v2/p/a%zz",
            "https://h/v2/p/a%4",
            "https://h/v2/p/a%FF",
            "https://h/v2/p/a%+1",
            "https://h/v2/p/a%-1",
        ] {
            assert!(scoped(bad).is_err(), "{bad} must fail closed, got {:?}", scoped(bad));
        }

        let check = |url: &str, project: &str| RemoteTransport::parse(url).unwrap().ensure_serves_project("cloud", project);
        check("https://cloud.layr.ws/v2/p/layr-cloud", "layr-cloud").unwrap();
        check("https://cloud.layr.ws/v2/p/layr%2Dcloud/", "layr-cloud").unwrap();
        check("peer://h:1", "layr").unwrap();
        check("s3://b/p", "layr").unwrap();
        let err = check("https://cloud.layr.ws/v2/p/layr-cloud/", "layr").unwrap_err().to_string();
        assert!(
            err.contains("remote 'cloud'")
                && err.contains("project 'layr-cloud'")
                && err.contains("this project is 'layr'")
                && err.ends_with("`layr trust remote add --local cloud https://cloud.layr.ws/v2/p/layr`"),
            "{err}"
        );
        let err = check("https://h/v2/%70/other", "my app").unwrap_err().to_string();
        assert!(err.ends_with("`layr trust remote add --local cloud https://h/v2/%70/my%20app`"), "{err}");
        assert!(check("https://cloud.layr.ws/v2/p/layr", "Layr").is_err(), "project names are case-sensitive");
        assert!(check("https://h/v2/p/layr/?x=1", "layr").is_err(), "a query on a scoped URL fails closed");
    }

    #[test]
    fn held_line_refs_leave_the_push_snapshot() {
        let r = |layer: &str, name: &str| layr_core::RefRecord {
            layer: layer.into(),
            name: name.into(),
            target_oid: "0".repeat(40),
            immutable: false,
            updated_at: 0,
        };
        let mut snap = ProjectMetaSnapshot {
            project: "p".into(),
            refs: vec![
                r("main", "refs/heads/main"),
                r("main", "refs/heads/drift"),
                r("main", "refs/heads/drift/sub"),
                r("notes", "refs/heads/drift"),
                r("main", "refs/tags/drift"),
            ],
            ..Default::default()
        };
        hold_line_refs(&mut snap, &BTreeSet::from(["drift".to_string()]));
        let left: Vec<(&str, &str)> = snap.refs.iter().map(|r| (r.layer.as_str(), r.name.as_str())).collect();
        assert_eq!(
            left,
            [
                ("main", "refs/heads/main"),
                ("main", "refs/heads/drift/sub"),
                ("notes", "refs/heads/drift"),
                ("main", "refs/tags/drift")
            ]
        );
    }

    /// `layr_core::git_remotes::is_git_remote_url` picks the remotes for line `.git/config` files.
    /// It must agree with `RemoteTransport::parse`.
    #[test]
    fn core_git_url_rule_matches_parse() {
        for (url, expected) in [
            ("git@github.com:o/p.git", true),
            ("alice@magritte-server:org/arb2", true),
            ("alice@magritte-server:/srv/arb2", true),
            ("ssh://git@[::1]:1/srv/x.git", true),
            ("git@[::1]:srv/x.git", true),
            ("[::1]:org/repo.git", true),
            ("[-bad]:org/repo.git", false),
            ("/srv/a::b.git", true),
            ("https://[::1]:1/o/x.git", true),
            ("gh-work:org/repo.git", true),
            ("gh-work:org/repo", true),
            ("magritte-server:/srv/arb2", true),
            ("ssh://git@h/p", true),
            ("git://h/p", true),
            ("file:///srv/p", true),
            ("https://github.com/o/p", true),
            ("https://h/p.git", true),
            ("http://h/p.git?x=1", true),
            ("/srv/p.git", true),
            ("./p.git", true),
            ("../p.git", true),
            ("p.git", true),
            ("peer://100.77.236.71:7421", false),
            ("https://cloud.layr.ws/v2/p/layr-cloud", false),
            ("layr://cloud.layr.ws", false),
            ("layr+http://h:1", false),
            ("s3://b/p", false),
            ("s3+file:///d", false),
            ("http://10.0.0.1:7420", false),
            ("git:///srv/p", false),
            ("git:///srv/p.git", false),
            ("git://", false),
            ("git://:9418/p", false),
            ("ext::/tmp/evil.git", false),
            ("foo_bar::/tmp/evil.git", false),
            ("::evil.git", false),
            ("ext://evil.git", false),
            ("fd://1/evil.git", false),
            ("user@host::cmd", false),
            ("user@host::cmd.git", false),
            ("git@host::cmd", false),
            ("git@[::1]::cmd.git", false),
            ("git@no-colon", false),
            ("user@-oProxyCommand=sh:repo", false),
            ("user@-oProxyCommand=sh:repo.git", false),
            ("git@[-oProxyCommand=sh:repo", false),
            ("@host:repo", false),
            ("@host:repo.git", false),
            ("user@:repo", false),
            ("user@:repo.git", false),
            ("-evil.git", false),
            ("localhost:7420", false),
        ] {
            let parsed = RemoteTransport::parse(url).map(|t| t.is_git()).unwrap_or(false);
            assert_eq!(layr_core::git_remotes::is_git_remote_url(url), expected, "is_git_remote_url({url})");
            assert_eq!(parsed, expected, "RemoteTransport::parse({url})");
        }
    }

    #[test]
    fn dual_key_sync_merge_and_prune_share_bucket_and_replace_older_sibling() {
        let mk = |oid: &str, tc: &str, created: i64| crate::protocol::CacheEntryRecord {
            commit_oid: oid.into(),
            cache_name: "target".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            toolchain: tc.into(),
            format: layr_core::db::CACHE_FORMAT_TREE.into(),
            tree_id: layr_objects::ObjectId::hash_bytes(format!("t-{oid}-{created}").as_bytes()),
            baseline_mtime: 100,
            bytes: 10,
            created_at: created,
            last_used_at: created,
        };
        let mut base = crate::protocol::ProjectMetaSnapshot {
            cache_entries: vec![mk("c1", "v3/rustc", 105), mk("c2", "rustc", 90)],
            ..Default::default()
        };
        let incoming = crate::protocol::ProjectMetaSnapshot { cache_entries: vec![mk("c1", "rustc", 200)], ..Default::default() };
        base = super::merge_meta_snapshots(base, &incoming);
        assert_eq!(base.cache_entries.len(), 2);
        let c1 = base.cache_entries.iter().find(|c| c.commit_oid == "c1").unwrap();
        assert_eq!((c1.toolchain.as_str(), c1.created_at), ("rustc", 200));
        base.cache_entries.push(mk("c3", "v3/rustc", 150));
        super::prune_meta_snapshot_caches(&mut base, 1);
        assert_eq!(base.cache_entries.len(), 1);
        assert_eq!(base.cache_entries[0].commit_oid, "c1");
    }
}

/// A client of a throwaway HTTP/1.1 peer that answers each `"<METHOD> <path>"` and body with `respond`.
#[cfg(test)]
pub(crate) fn mock_peer(respond: impl Fn(&str, &[u8]) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Arc<PeerClient> {
    use std::io::{BufRead as _, BufReader, Read as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let respond = Arc::new(respond);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let respond = respond.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let (mut request, mut len) = (String::new(), 0usize);
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let (status, reply) = respond(request.rsplit_once(' ').map_or("", |(line, _)| line), &body);
                let mut stream = reader.into_inner();
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
                let _ = stream.write_all(&reply);
            });
        }
    });
    Arc::new(PeerClient::new(url, layr_core::LocalPeerConfig::generate("mock")).unwrap())
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use crate::protocol::encode_batch_frames;

    fn scratch_pool(tag: &str) -> (PathBuf, ObjectPool) {
        let dir = std::env::temp_dir().join(format!("layr-transfer-{tag}-{}", rand::random::<u64>()));
        let pool = ObjectPool::open(&dir).unwrap();
        (dir, pool)
    }

    /// The id of a blob that no pool holds; it sorts before every real hash.
    fn absent(n: u16) -> ObjectId {
        let mut id = [0u8; 32];
        id[30..].copy_from_slice(&n.to_be_bytes());
        ObjectId(id)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_oversized_blob_is_kept_as_an_id_and_does_not_probe_the_peer() {
        let (dir, pool) = scratch_pool("oversized");
        // Incompressible, so the stored frame is as large as the payload.
        let mut payload = vec![0u8; BATCH_PUT_SINGLE_ITEM_LIMIT + 1];
        blake3::Hasher::new().finalize_xof().fill(&mut payload);
        let big = pool.put_raw_chunk(&payload).unwrap();
        let small = pool.put_blob(b"small").unwrap();
        let objects = vec![absent(1).wire(), big.wire(), small.wire()];

        let (batches, oversized) = load_put_batches(pool.clone(), objects).await.unwrap();
        assert_eq!(oversized, [big.wire()]);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].0, [small.wire()]);
        assert_eq!(batches[0].1.len(), 1);

        let peer = mock_peer(|request, _| panic!("unexpected request {request}"));
        let push = push_chunk(peer, pool, vec![absent(1).wire(), big.wire()]).await.unwrap();
        assert_eq!((push.batch_supported, push.pushed, push.singles), (None, vec![], vec![big.wire()]));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_chunk_without_batches_does_not_hide_that_the_peer_lacks_batch_put() {
        let (dir, pool) = scratch_pool("legacy");
        let held: Vec<ObjectId> = (0..600).map(|n| pool.put_blob(format!("blob-{n}").as_bytes()).unwrap()).collect();
        // The first chunk has only objects that the local pool lost.
        let blobs: BTreeMap<ObjectId, bool> =
            (0..BATCH_PUT_MAX_ITEMS as u16).map(absent).chain(held).map(|id| (id, false)).collect();
        let (batch_puts, puts) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (b, p) = (batch_puts.clone(), puts.clone());
        let peer = mock_peer(move |request, body| match request {
            "POST /v2/objects/has" => {
                let asked: serde_json::Value = serde_json::from_slice(body).unwrap();
                (
                    200,
                    serde_json::json!({ "have_blobs": [], "missing_blobs": asked["blobs"], "have_git": [], "missing_git": [] })
                        .to_string()
                        .into_bytes(),
                )
            }
            "POST /v2/objects/batch-put" => {
                b.fetch_add(1, Ordering::Relaxed);
                (404, Vec::new())
            }
            _ => {
                p.fetch_add(1, Ordering::Relaxed);
                (200, b"{}".to_vec())
            }
        });
        let count = push_objects_peer(pool, peer, blobs, BTreeSet::new()).await.unwrap();
        assert_eq!((count.blobs, puts.load(Ordering::Relaxed)), (600, 600));
        assert_eq!(batch_puts.load(Ordering::Relaxed), 1, "one probe answers for every later chunk");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ids_that_a_peer_repeats_across_pages_are_uploaded_once() {
        let blobs: BTreeMap<ObjectId, bool> = (0..HAS_OBJECTS_BATCH_SIZE as u16 + 4).map(|n| (absent(n), n == 0)).collect();
        let git = BTreeSet::from([GitOid([7; 20])]);
        let mut echoed: Vec<String> = blobs.keys().map(ObjectId::to_hex).collect();
        echoed.extend([absent(1).to_hex().to_uppercase(), ObjectId([9; 32]).to_hex()]);
        let oid = GitOid([7; 20]).to_hex();
        let reply = serde_json::json!({ "have_blobs": [], "missing_blobs": echoed, "have_git": [], "missing_git": [oid, oid] })
            .to_string();
        let peer = mock_peer(move |_, _| (200, reply.clone().into_bytes()));
        let (missing, _) = missing_on_peer(&peer, &blobs, &git).await.unwrap();
        let offered: Vec<WireObject> = blobs.into_iter().map(WireId::wire).chain(git.into_iter().map(WireId::wire)).collect();
        assert_eq!(missing, offered);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn batch_get_matches_typed_ids_and_leaves_out_wrong_kinds() {
        let (upper, private, wrong_blob) =
            (ObjectId([0xab; 32]).wire(), WireObject::Blob(ObjectId([0xcd; 32]), true), ObjectId([0xef; 32]).wire());
        let (git, wrong_git) = (GitOid([0xaa; 20]).wire(), GitOid([0xbb; 20]).wire());
        let reply = encode_batch_frames(&[
            (BATCH_KIND_BLOB, upper.hex().to_uppercase(), b"upper".to_vec()),
            (BATCH_KIND_BLOB, private.hex(), b"private".to_vec()),
            (BATCH_KIND_GIT, wrong_blob.hex(), b"x".to_vec()),
            (BATCH_KIND_GIT, git.hex(), b"git".to_vec()),
            (BATCH_KIND_BLOB, wrong_git.hex(), b"x".to_vec()),
            (9, upper.hex(), b"unknown kind".to_vec()),
        ]);
        let peer = mock_peer(move |_, _| (200, reply.clone()));
        let chunk = vec![upper, private, wrong_blob, git, wrong_git];
        let (received, left_out) = batch_get_chunk(peer, chunk, |frames| async move { Ok(frames) }).await.unwrap();
        assert_eq!(received.unwrap(), [(upper, b"upper".to_vec()), (private, b"private".to_vec()), (git, b"git".to_vec())]);
        assert_eq!(left_out, [wrong_blob, wrong_git]);
    }
}
