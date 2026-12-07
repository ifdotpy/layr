//! Unified `Remote` transport and symmetric policy sync (`peer://`, `layr://`, `s3://`, `git://`)
//! (ADR-0008).
//!
//! Every remote uses the exact same `sync_push` / `sync_pull` surface while honoring local
//! machine-relative policies (`priority`, `caches = Auto | OnDemand | Never`, `layers`).
//! `git://` remotes strictly admit `Layer("main")` ONLY and refuse/filter private layers.

use crate::protocol::{
    apply_project_meta_checked, block_on_net, build_http_client, read_project_meta_snapshot,
    validate_raw_blob_frame, PeerClient, ProjectMetaSnapshot, ProjectPushRequest, BATCH_KIND_BLOB,
    BATCH_KIND_GIT,
};
use crate::s3_sigv4::SigV4S3Client;
use anyhow::{anyhow, bail, Context, Result};
use layr_cache::{
    adapter_for_name, clamp_baseline_mtime, sync_workspace_source_mtimes_from_git,
    CacheOriginMeta, PlatformKey, RelocateContext,
};
use layr_core::{
    git::{git_push_public, git_push_public_with_lease},
    CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, Repo, SyncMode,
};
use layr_objects::{
    decode_and_verify_blob_frame, decode_git_tree, ChunkManifest, DecodedBlobFrame, EntryKind,
    GitObjKind, GitOid, ObjectId, ObjectPool, Tree,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Number of concurrent object transfers during `sync_push` / `sync_pull` (`LAYR_SYNC_CONCURRENCY`, default 24).
fn sync_concurrency() -> usize {
    std::env::var("LAYR_SYNC_CONCURRENCY")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.clamp(1, 128))
        .unwrap_or(24)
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
    S3 {
        bucket: String,
        prefix: String,
        endpoint: Option<String>,
        local_dir: Option<PathBuf>,
    },
    /// Canonical Git remote (`git://`, `ssh://`, `git@`, `https://github.com/...`, `*.git`, local bare path).
    /// Strictly admits `Layer("main")` ONLY and `caches = Never`.
    Git { url: String },
}

impl RemoteTransport {
    pub fn parse(raw_url: &str) -> Result<Self> {
        let url = raw_url.trim();
        if url.is_empty() {
            bail!("remote URL must not be empty");
        }

        // 1. peer://
        if let Some(rest) = url.strip_prefix("peer://") {
            let clean = rest.trim_end_matches('/');
            let base_url = if clean.starts_with("http://") || clean.starts_with("https://") {
                clean.to_string()
            } else {
                format!("http://{clean}")
            };
            return Ok(Self::Peer { base_url });
        }

        // 2. layr:// or layr+http://
        if let Some(rest) = url.strip_prefix("layr+http://") {
            return Ok(Self::LayrCloud {
                base_url: format!("http://{}", rest.trim_end_matches('/')),
            });
        }
        if let Some(rest) = url.strip_prefix("layr://") {
            let clean = rest.trim_end_matches('/');
            let base_url = if clean.starts_with("http://") || clean.starts_with("https://") {
                clean.to_string()
            } else if clean.starts_with("127.0.0.1") || clean.starts_with("localhost") {
                format!("http://{clean}")
            } else {
                format!("https://{clean}")
            };
            return Ok(Self::LayrCloud { base_url });
        }

        // 3. s3+file:///abs/path or s3://bucket[/prefix][?endpoint=...]
        if let Some(rest) = url.strip_prefix("s3+file://") {
            let p = PathBuf::from(rest);
            return Ok(Self::S3 {
                bucket: p
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "local".to_string()),
                prefix: String::new(),
                endpoint: None,
                local_dir: Some(p),
            });
        }
        if let Some(rest) = url.strip_prefix("s3://") {
            let (path_part, query_part) = match rest.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (rest, None),
            };
            let trimmed = path_part.trim_start_matches('/').trim_end_matches('/');
            let (bucket, prefix) = match trimmed.split_once('/') {
                Some((b, p)) => (b.to_string(), p.trim_matches('/').to_string()),
                None => (trimmed.to_string(), String::new()),
            };
            if bucket.is_empty() {
                bail!("invalid s3:// URL '{url}': missing bucket name");
            }
            let mut endpoint = std::env::var("LAYR_S3_ENDPOINT").ok().filter(|s| !s.is_empty());
            let mut local_dir = std::env::var("LAYR_S3_LOCAL_DIR")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            if let Some(q) = query_part {
                for pair in q.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        if k == "endpoint" && !v.is_empty() {
                            endpoint = Some(v.to_string());
                        } else if k == "local_dir" && !v.is_empty() {
                            local_dir = Some(PathBuf::from(v));
                        }
                    }
                }
            }
            return Ok(Self::S3 {
                bucket,
                prefix,
                endpoint,
                local_dir,
            });
        }

        // 4. Explicit Git schemes and SCP-like SSH syntax
        if url.starts_with("git://")
            || url.starts_with("ssh://")
            || url.starts_with("git@")
            || url.starts_with("file://")
        {
            return Ok(Self::Git {
                url: url.to_string(),
            });
        }

        // 5. HTTP / HTTPS: distinguish known Git hosts & *.git from Layr Peer endpoints
        if url.starts_with("http://") || url.starts_with("https://") {
            if is_git_http_url(url) {
                return Ok(Self::Git {
                    url: url.to_string(),
                });
            }
            return Ok(Self::Peer {
                base_url: url.trim_end_matches('/').to_string(),
            });
        }

        // 6. Local bare Git path (e.g., `/tmp/bare.git`, `./repo.git`, existing dir)
        if url.starts_with('/')
            || url.starts_with("./")
            || url.starts_with("../")
            || url.ends_with(".git")
            || Path::new(url).exists()
        {
            return Ok(Self::Git {
                url: url.to_string(),
            });
        }

        bail!("unrecognized remote URL scheme: '{url}'");
    }

    pub fn is_git(&self) -> bool {
        matches!(self, Self::Git { .. })
    }
}

fn is_git_http_url(url: &str) -> bool {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let host = without_scheme
        .split('/')
        .next()
        .unwrap_or("")
        .split('@')
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();
    let path_only = without_scheme
        .split('?')
        .next()
        .unwrap_or(without_scheme);
    if path_only.ends_with(".git") {
        return true;
    }
    matches!(
        host.as_str(),
        "github.com" | "www.github.com" | "gitlab.com" | "bitbucket.org" | "codeberg.org"
    )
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
    pub fn from_transport(
        transport: &RemoteTransport,
        auth_token: Option<String>,
    ) -> Result<Self> {
        match transport {
            RemoteTransport::S3 {
                bucket,
                prefix,
                endpoint,
                local_dir,
            } => {
                // Use native pure-Rust SigV4 HTTP/2 client for real AWS S3 (and SigV4-authenticated
                // custom endpoints without bearer auth), eliminating per-object `aws` CLI forks.
                let sigv4 = if local_dir.is_none() && (endpoint.is_none() || auth_token.is_none()) {
                    SigV4S3Client::try_from_env(bucket, endpoint.as_deref())
                } else {
                    None
                };
                let http_client = build_http_client()?;
                Ok(Self {
                    bucket: bucket.clone(),
                    prefix: prefix.clone(),
                    endpoint: endpoint.clone(),
                    local_dir: local_dir.clone(),
                    auth_token,
                    sigv4,
                    http_client,
                })
            }
            _ => bail!("expected S3 transport"),
        }
    }

    fn key(&self, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        if self.prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{}", self.prefix.trim_matches('/'), rel)
        }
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
        Some(format!(
            "{}/{}/{}",
            ep.trim_end_matches('/'),
            self.bucket,
            self.key(rel)
        ))
    }

    fn s3_uri(&self, rel: &str) -> String {
        format!("s3://{}/{}", self.bucket, self.key(rel))
    }

    pub async fn has_key_async(&self, rel: &str) -> Result<bool> {
        if let Some(p) = self.local_path(rel) {
            return Ok(p.is_file());
        }
        if self.endpoint.is_some() && (self.auth_token.is_some() || self.sigv4.is_none()) {
            if let Some(url) = self.http_url(rel) {
                let mut req = self.http_client.head(&url);
                if let Some(ref t) = self.auth_token {
                    req = req.bearer_auth(t);
                }
                let resp = req.send().await?;
                return Ok(resp.status().is_success());
            }
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.head_object(&self.key(rel)).await;
        }
        let bucket = self.bucket.clone();
        let key = self.key(rel);
        tokio::task::spawn_blocking(move || {
            let status = Command::new("aws")
                .args(["s3api", "head-object", "--bucket", &bucket, "--key", &key])
                .output()
                .context("invoke aws s3api head-object")?;
            Ok(status.status.success())
        })
        .await?
    }

    pub async fn get_bytes_async(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        if let Some(p) = self.local_path(rel) {
            if !p.is_file() {
                return Ok(None);
            }
            return Ok(Some(fs::read(&p)?));
        }
        if self.endpoint.is_some() && (self.auth_token.is_some() || self.sigv4.is_none()) {
            if let Some(url) = self.http_url(rel) {
                let mut req = self.http_client.get(&url);
                if let Some(ref t) = self.auth_token {
                    req = req.bearer_auth(t);
                }
                let resp = req.send().await?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                if !resp.status().is_success() {
                    bail!("S3 GET {url} failed ({})", resp.status());
                }
                return Ok(Some(resp.bytes().await?.to_vec()));
            }
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.get_object(&self.key(rel)).await;
        }
        let uri = self.s3_uri(rel);
        tokio::task::spawn_blocking(move || {
            let tmp = std::env::temp_dir().join(format!(
                "layr2-s3-get-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            let out = Command::new("aws")
                .args(["s3", "cp", "--only-show-errors", &uri])
                .arg(&tmp)
                .output()
                .context("invoke aws s3 cp (get)")?;
            if !out.status.success() {
                let _ = fs::remove_file(&tmp);
                return Ok(None);
            }
            let bytes = fs::read(&tmp)?;
            let _ = fs::remove_file(&tmp);
            Ok(Some(bytes))
        })
        .await?
    }

    pub async fn put_bytes_async(&self, rel: &str, bytes: Vec<u8>) -> Result<()> {
        if let Some(p) = self.local_path(rel) {
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            let tmp = p.with_extension(format!("tmp.{}.{}", std::process::id(), rand::random::<u32>()));
            fs::write(&tmp, &bytes)?;
            fs::rename(&tmp, &p)?;
            return Ok(());
        }
        if self.endpoint.is_some() && (self.auth_token.is_some() || self.sigv4.is_none()) {
            if let Some(url) = self.http_url(rel) {
                let mut req = self
                    .http_client
                    .put(&url)
                    .header("content-type", "application/octet-stream")
                    .body(bytes);
                if let Some(ref t) = self.auth_token {
                    req = req.bearer_auth(t);
                }
                let resp = req.send().await?;
                if !resp.status().is_success() {
                    bail!("S3 PUT {url} failed ({})", resp.status());
                }
                return Ok(());
            }
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.put_object(&self.key(rel), bytes).await;
        }
        let uri = self.s3_uri(rel);
        tokio::task::spawn_blocking(move || {
            let tmp = std::env::temp_dir().join(format!(
                "layr2-s3-put-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
            fs::write(&tmp, &bytes)?;
            let out = Command::new("aws")
                .args(["s3", "cp", "--only-show-errors"])
                .arg(&tmp)
                .arg(&uri)
                .output()
                .context("invoke aws s3 cp (put)")?;
            let _ = fs::remove_file(&tmp);
            if !out.status.success() {
                bail!(
                    "aws s3 cp failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(())
        })
        .await?
    }

    pub fn has_key(&self, rel: &str) -> Result<bool> {
        let store = self.clone();
        let rel = rel.to_string();
        block_on_net(async move { store.has_key_async(&rel).await })
    }

    pub fn get_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        let store = self.clone();
        let rel = rel.to_string();
        block_on_net(async move { store.get_bytes_async(&rel).await })
    }

    pub fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()> {
        let store = self.clone();
        let rel = rel.to_string();
        let body = bytes.to_vec();
        block_on_net(async move { store.put_bytes_async(&rel, body).await })
    }

    pub async fn has_blob_async(&self, id: &ObjectId) -> Result<bool> {
        self.has_key_async(&format!("objects/blobs/{}/{}", id.bucket(), id.to_hex())).await
    }

    pub async fn get_blob_async(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get_bytes_async(&format!("objects/blobs/{}/{}", id.bucket(), id.to_hex())).await
    }

    pub async fn put_blob_async(&self, id: &ObjectId, frame: Vec<u8>) -> Result<()> {
        self.put_bytes_async(&format!("objects/blobs/{}/{}", id.bucket(), id.to_hex()), frame).await
    }

    pub async fn has_git_async(&self, oid: &GitOid) -> Result<bool> {
        self.has_key_async(&format!("objects/git/{}/{}", oid.bucket(), oid.to_hex())).await
    }

    pub async fn get_git_async(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        self.get_bytes_async(&format!("objects/git/{}/{}", oid.bucket(), oid.to_hex())).await
    }

    pub async fn put_git_async(&self, oid: &GitOid, raw: Vec<u8>) -> Result<()> {
        self.put_bytes_async(&format!("objects/git/{}/{}", oid.bucket(), oid.to_hex()), raw).await
    }

    pub fn has_blob(&self, id: &ObjectId) -> Result<bool> {
        self.has_key(&format!("objects/blobs/{}/{}", id.bucket(), id.to_hex()))
    }

    pub fn get_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get_bytes(&format!("objects/blobs/{}/{}", id.bucket(), id.to_hex()))
    }

    pub fn put_blob(&self, id: &ObjectId, frame: &[u8]) -> Result<()> {
        self.put_bytes(
            &format!("objects/blobs/{}/{}", id.bucket(), id.to_hex()),
            frame,
        )
    }

    pub fn has_git(&self, oid: &GitOid) -> Result<bool> {
        self.has_key(&format!("objects/git/{}/{}", oid.bucket(), oid.to_hex()))
    }

    pub fn get_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        self.get_bytes(&format!("objects/git/{}/{}", oid.bucket(), oid.to_hex()))
    }

    pub fn put_git(&self, oid: &GitOid, raw: &[u8]) -> Result<()> {
        self.put_bytes(
            &format!("objects/git/{}/{}", oid.bucket(), oid.to_hex()),
            raw,
        )
    }

    pub fn get_project_meta(&self, project: &str) -> Result<Option<ProjectMetaSnapshot>> {
        let Some(bytes) = self.get_bytes(&format!("projects/{project}/meta.json"))? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub fn put_project_meta(&self, project: &str, snap: &ProjectMetaSnapshot) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(snap)?;
        self.put_bytes(&format!("projects/{project}/meta.json"), &bytes)
    }
}

// =============================================================================
// Unified `sync_push` / `sync_pull`
// =============================================================================

/// Merge all configured remotes with project `layr.toml` taking precedence over global
/// `~/.layr/config.toml` (inheriting auth credentials/peer_id from matching global entries).
pub fn effective_remotes(repo: &Repo) -> (GlobalConfig, BTreeMap<String, RemotePolicyConfig>) {
    let cfg = GlobalConfig::load_or_init(&repo.home).unwrap_or_else(|_| repo.global_cfg.clone());
    let mut merged = cfg.remotes.clone();
    if let Ok(repo_cfg) = repo.load_repo_config() {
        for (name, mut p) in repo_cfg.remotes {
            if let Some(global_p) = cfg.remotes.get(&name) {
                if p.auth_token.is_none() {
                    p.auth_token = global_p.auth_token.clone();
                }
                if p.peer_id.is_none() {
                    p.peer_id = global_p.peer_id.clone();
                }
            }
            merged.insert(name, p);
        }
    }
    (cfg, merged)
}

/// Resolve remote policy with per-project precedence (ADR-0009):
/// 1. Project `layr.toml` (`[remotes.<name>]` in tracked `main/layr.toml` or `<project_dir>/layr.toml`)
/// 2. Global `~/.layr/config.toml` (`[remotes.<name>]`).
pub fn resolve_remote_policy(repo: &Repo, remote_name: &str) -> Result<(GlobalConfig, RemotePolicyConfig)> {
    // Reload global config from disk so newly paired/configured remotes are immediately visible.
    let cfg = GlobalConfig::load_or_init(&repo.home).unwrap_or_else(|_| repo.global_cfg.clone());
    if let Ok(repo_cfg) = repo.load_repo_config() {
        if let Some(mut p) = repo_cfg.remotes.get(remote_name).cloned() {
            // Inherit auth credentials from matching global remote if omitted in project config.
            if let Some(global_p) = cfg.remotes.get(remote_name) {
                if p.auth_token.is_none() {
                    p.auth_token = global_p.auth_token.clone();
                }
                if p.peer_id.is_none() {
                    p.peer_id = global_p.peer_id.clone();
                }
            }
            return Ok((cfg, p));
        }
    }
    if let Some(p) = cfg.remotes.get(remote_name) {
        return Ok((cfg.clone(), p.clone()));
    }
    if let Some(p) = repo.global_cfg.remotes.get(remote_name) {
        return Ok((repo.global_cfg.clone(), p.clone()));
    }
    bail!("remote '{remote_name}' is not configured in layr.toml or ~/.layr/config.toml");
}

/// Classify whether a `git fetch` error indicates missing authorization, private repo denial,
/// or an unreachable layer remote that should be gracefully skipped during partial sync (ADR-0009).
fn is_inaccessible_git_layer_error(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    [
        "permission denied",
        "authentication failed",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "repository not found",
        "does not appear to be a git repository",
        "unable to access",
        "not found",
        "forbidden",
        "unauthorized",
        "403",
        "401",
        "access denied",
        "could not read from remote repository",
        "host key verification failed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_empty_git_remote_ref_error(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    lower.contains("couldn't find remote ref") || lower.contains("could not find remote ref")
}

/// Push all (or selected) `visibility = "git"` stacked access layers that declare a `remote_url`
/// to their respective dedicated Git remotes (ADR-0009).
pub fn sync_push_git_layers(
    repo: &Repo,
    explicit_layers: Option<&[String]>,
    branch: &str,
) -> Result<GitLayerSyncReport> {
    let git_layers = repo.sync_declared_layers_from_config(None)?;
    let filter: Option<HashSet<&str>> =
        explicit_layers.map(|ls| ls.iter().map(|s| s.as_str()).collect());
    let mut report = GitLayerSyncReport::default();

    for layer in git_layers {
        if let Some(ref f) = filter {
            if !f.contains(layer.name.as_str()) {
                continue;
            }
        }
        let Some(ref remote_url) = layer.remote_url else {
            continue;
        };
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let has_local_ref = repo
            .get_ref(&layer.name, &format!("refs/layers/{}/heads/{short_branch}", layer.name))?
            .is_some()
            || repo
                .get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name))?
                .is_some();
        if !has_local_ref {
            report.skipped_empty.push(layer.name);
            continue;
        }
        let oid = repo.push_layer_to_git_remote(&layer.name, remote_url, short_branch)?;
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
    let line_opt = repo.get_line(line_name)?;
    let line_path_buf = line_opt.as_ref().map(|l| PathBuf::from(&l.path));
    let git_layers = repo.sync_declared_layers_from_config(line_path_buf.as_deref())?;
    let filter: Option<HashSet<&str>> =
        explicit_layers.map(|ls| ls.iter().map(|s| s.as_str()).collect());
    let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);

    let mut report = GitLayerSyncReport::default();
    let mut updated_heads: Vec<(String, String)> = Vec::new();

    for layer in git_layers {
        if let Some(ref f) = filter {
            if !f.contains(layer.name.as_str()) {
                continue;
            }
        }
        let Some(ref remote_url) = layer.remote_url else {
            continue;
        };
        match repo.fetch_layer_from_git_remote(&layer.name, remote_url, short_branch) {
            Ok(tip) => {
                let hex = tip.to_hex();
                report.synced.push((layer.name.clone(), hex.clone()));
                updated_heads.push((layer.name, hex));
            }
            Err(e) => {
                let msg = e.to_string();
                if is_empty_git_remote_ref_error(&msg) {
                    report.skipped_empty.push(layer.name);
                } else if graceful_partial && is_inaccessible_git_layer_error(&msg) {
                    report.skipped_unauthorized.push((layer.name, msg));
                } else if graceful_partial {
                    report.skipped_unauthorized.push((layer.name, msg));
                } else {
                    return Err(e);
                }
            }
        }
    }

    if !updated_heads.is_empty() {
        if let Some(mut line) = repo.get_line(line_name)? {
            let old_heads = line.layer_heads.clone();
            let mut changed = false;
            for (lname, oid) in updated_heads {
                if line.layer_heads.get(&lname).map(|s| s.as_str()) != Some(oid.as_str()) {
                    line.layer_heads.insert(lname, oid);
                    changed = true;
                }
            }
            if changed {
                repo.db.write(|tx| {
                    tx.execute(
                        "UPDATE lines SET layer_heads_json = ?1 WHERE name = ?2",
                        rusqlite::params![serde_json::to_string(&line.layer_heads)?, line.name],
                    )?;
                    Ok(())
                })?;
                if line.mount_kind != "lazy" {
                    let _ = repo.sync_line_workspace_from_trees(&line, &old_heads);
                }
            }
        }
    }

    Ok(report)
}

fn effective_include_caches(
    transport: &RemoteTransport,
    policy: &RemotePolicyConfig,
    override_opt: Option<bool>,
) -> bool {
    if transport.is_git() {
        // ADR-0008: git:// remotes are strictly caches = Never.
        return false;
    }
    match override_opt {
        Some(v) => v,
        None => policy.caches == CacheSyncPolicy::Auto,
    }
}

/// Push local commits, refs, objects, and (per policy) warm caches to a configured remote.
///
/// Honors `policy.layers` and `policy.caches` (`Auto | OnDemand | Never`).
/// For `git://` remotes, strictly pushes `Layer("main")` ONLY and filters out all private layers.
pub fn sync_push(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
) -> Result<SyncReport> {
    sync_push_layers(repo, remote_name, None, include_caches_override)
}

/// Push `refs/tags/*` to a configured remote (`git://` pushes tags only without moving branches;
/// `layr://`/`peer://`/`s3://` syncs `main` metadata including tags).
pub fn sync_push_tags(repo: &Repo, remote_name: &str) -> Result<SyncReport> {
    let (_cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;
    if let RemoteTransport::Git { ref url } = transport {
        let tag_refs: Vec<_> = repo
            .list_refs(Some("main"), None)?
            .into_iter()
            .filter(|r| r.name.starts_with("refs/tags/"))
            .collect();
        let mut pushed_refs = 0usize;
        for r in &tag_refs {
            let oid = GitOid::from_hex(&r.target_oid)?;
            git_push_public(&repo.pool, url, &oid, &r.name)?;
            pushed_refs += 1;
        }
        return Ok(SyncReport {
            remote: remote_name.to_string(),
            transport: "git".to_string(),
            transferred_blobs: 0,
            transferred_git: 0,
            skipped_existing_objects: 0,
            synced_commits: 0,
            synced_refs: pushed_refs,
            synced_caches: 0,
            filtered_layers: Vec::new(),
            synced_git_layers: Vec::new(),
            skipped_unauthorized_layers: Vec::new(),
            pushed_ref_oids: BTreeMap::new(),
        });
    }
    sync_push_layers(repo, remote_name, Some(&["main".to_string()]), Some(false))
}

/// Push specific layers (or policy-default layers when `explicit_layers` is `None`) to a remote.
///
/// If `explicit_layers` requests a non-`"main"` layer on a `git://` remote, this returns an
/// explicit zero-leak error.
pub fn sync_push_layers(
    repo: &Repo,
    remote_name: &str,
    explicit_layers: Option<&[String]>,
    include_caches_override: Option<bool>,
) -> Result<SyncReport> {
    sync_push_with_expect(repo, remote_name, explicit_layers, include_caches_override, None)
}

/// Like [`sync_push_layers`], optionally enforcing an expected remote `refs/heads/main` OID
/// (`--expect` / server-side lease). On Git remotes this runs `--force-with-lease` with an
/// ancestry guard and a post-push `ls-remote` readback; on Peer/LayrCloud/S3 remotes it verifies
/// the remote's current `refs/heads/main` OID before publishing.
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
    )
}

/// Like [`sync_push_with_expect`], additionally allowing `keep_cache_entries` to bound how many
/// newest cache entries per `(cache_name, os, arch, toolchain)` are retained in S3 `meta.json`.
pub fn sync_push_with_options(
    repo: &Repo,
    remote_name: &str,
    explicit_layers: Option<&[String]>,
    include_caches_override: Option<bool>,
    expected_target_oid: Option<&str>,
    keep_cache_entries: Option<usize>,
) -> Result<SyncReport> {
    let (cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;
    let include_caches = effective_include_caches(&transport, &policy, include_caches_override);
    let expected_resolved: Option<String> = match expected_target_oid {
        Some(exp) => {
            if let Ok(oid) = GitOid::from_hex(exp) {
                Some(oid.to_hex())
            } else {
                Some(
                    repo.resolve_single_rev(None, "main", exp)?
                        .ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))?,
                )
            }
        }
        None => None,
    };

    match &transport {
        RemoteTransport::Git { url } => {
            if let Some(req_layers) = explicit_layers {
                for l in req_layers {
                    if l != "main" {
                        bail!(
                            "zero-leak violation: git remote '{remote_name}' strictly admits Layer(\"main\") only (refused layer '{l}')"
                        );
                    }
                }
            }
            // Record any non-main layers present locally or in policy as strictly filtered out.
            let mut filtered: BTreeSet<String> = BTreeSet::new();
            for l in &policy.layers {
                if l != "main" {
                    filtered.insert(l.clone());
                }
            }
            for l in repo.list_layers()? {
                if l.name != "main" || l.visibility.is_encrypted() {
                    filtered.insert(l.name);
                }
            }

            let expected_git_oid = match &expected_resolved {
                Some(hex) => Some(GitOid::from_hex(hex)?),
                None => None,
            };
            let main_refs = repo.list_refs(Some("main"), None)?;
            let mut pushed_refs = 0usize;
            let mut pushed_ref_oids = BTreeMap::new();
            let mut pushed_main = false;
            for r in &main_refs {
                // Default Git push: push `refs/heads/main` and tags only — never spray every
                // local scratch line branch to a shared Git remote (use `layr push --ref <name>`
                // or `push_to_git_remote` for an explicit branch).
                if r.name != "refs/heads/main" && !r.name.starts_with("refs/tags/") {
                    continue;
                }
                let oid = GitOid::from_hex(&r.target_oid)?;
                if r.name == "refs/heads/main" {
                    git_push_public_with_lease(&repo.pool, url, &oid, &r.name, expected_git_oid.as_ref())?;
                    pushed_main = true;
                } else {
                    git_push_public(&repo.pool, url, &oid, &r.name)?;
                }
                pushed_ref_oids.insert(r.name.clone(), oid.to_hex());
                pushed_refs += 1;
            }
            if expected_git_oid.is_some() && !pushed_main {
                bail!("cannot push with --expect: local ref 'refs/heads/main' not found");
            }
            let main_commits = repo
                .db
                .read(|conn| {
                    let c: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM commits WHERE layer = 'main'",
                        [],
                        |r| r.get(0),
                    )?;
                    Ok(c.max(0) as usize)
                })
                .unwrap_or(0);

            Ok(SyncReport {
                remote: remote_name.to_string(),
                transport: "git".to_string(),
                transferred_blobs: 0,
                transferred_git: 0,
                skipped_existing_objects: 0,
                synced_commits: main_commits,
                synced_refs: pushed_refs,
                synced_caches: 0,
                filtered_layers: filtered.into_iter().collect(),
                synced_git_layers: Vec::new(),
                skipped_unauthorized_layers: Vec::new(),
                pushed_ref_oids,
            })
        }
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
            let allowed_layers = compute_allowed_layers(&policy, explicit_layers);
            let snapshot = read_project_meta_snapshot(repo, Some(&allowed_layers), include_caches)?;
            let (blobs, git_oids, private_blobs) = collect_push_objects(repo, &snapshot, include_caches)?;

            let client = Arc::new(
                PeerClient::new(base_url.clone(), cfg.peer)?.with_bearer_token(policy.auth_token.clone()),
            );
            if let Some(ref exp) = expected_resolved {
                let remote_meta = client.get_project_meta_blocking(&repo.project, Some(&["main".to_string()]), false)?;
                let remote_main = remote_meta
                    .refs
                    .iter()
                    .find(|r| r.layer == "main" && r.name == "refs/heads/main")
                    .map(|r| r.target_oid.as_str());
                if remote_main != Some(exp.as_str()) {
                    bail!(
                        "push lease mismatch on '{remote_name}' refs/heads/main: expected {exp}, actual {}; remote untouched",
                        remote_main.unwrap_or("<missing>")
                    );
                }
            }
            let blob_vec: Vec<ObjectId> = blobs.iter().copied().collect();
            let git_vec: Vec<GitOid> = git_oids.iter().copied().collect();
            let concurrency = sync_concurrency();
            let pool = repo.pool.clone();
            let private_blobs = Arc::new(private_blobs);

            let push_client = client.clone();
            let (pushed_blobs, pushed_git, skipped) = block_on_net(async move {
                // 1. Batched delta-check (`objects/has` in chunks of 4096)
                let mut missing_blobs: Vec<ObjectId> = Vec::new();
                let mut missing_git: Vec<GitOid> = Vec::new();
                let mut skipped = 0usize;

                let mut bi = 0usize;
                let mut gi = 0usize;
                while bi < blob_vec.len() || gi < git_vec.len() {
                    let b_end = (bi + HAS_OBJECTS_BATCH_SIZE).min(blob_vec.len());
                    let g_end = (gi + HAS_OBJECTS_BATCH_SIZE).min(git_vec.len());
                    let has = push_client
                        .has_objects(&blob_vec[bi..b_end], &git_vec[gi..g_end])
                        .await?;
                    skipped += has.have_blobs.len() + has.have_git.len();
                    for h in has.missing_blobs {
                        missing_blobs.push(ObjectId::from_hex(&h)?);
                    }
                    for h in has.missing_git {
                        missing_git.push(GitOid::from_hex(&h)?);
                    }
                    bi = b_end;
                    gi = g_end;
                }

                // 2. Concurrent pipelined LBP1 batch upload of missing blobs & git objects.
                // Reads chunks in parallel on demand (avoiding buffering the full object pool in
                // RAM) and sends up to `batch_sync_concurrency` batches concurrently, falling back
                // to individual PUTs for oversized/private blobs or remotes without `/v2/objects/batch-put`.
                let mut pushed_blobs = 0usize;
                let mut pushed_git = 0usize;

                let mut fallback_blobs: Vec<ObjectId> = Vec::new();
                let mut fallback_git: Vec<GitOid> = Vec::new();
                #[derive(Clone, Copy)]
                enum PushCandidate {
                    Blob(ObjectId),
                    Git(GitOid),
                }
                let mut candidates: Vec<PushCandidate> =
                    Vec::with_capacity(missing_blobs.len() + missing_git.len());
                for id in &missing_blobs {
                    if private_blobs.contains(id) {
                        fallback_blobs.push(*id);
                    } else {
                        candidates.push(PushCandidate::Blob(*id));
                    }
                }
                for oid in &missing_git {
                    candidates.push(PushCandidate::Git(*oid));
                }

                if candidates.len() >= 4 {
                    let id_chunks: Vec<Vec<PushCandidate>> = candidates
                        .chunks(BATCH_PUT_MAX_ITEMS)
                        .map(|c| c.to_vec())
                        .collect();

                    async fn load_candidate_chunk(
                        pool: ObjectPool,
                        items: Vec<PushCandidate>,
                    ) -> Result<(Vec<Vec<(u8, String, Vec<u8>)>>, Vec<ObjectId>, Vec<GitOid>)> {
                        tokio::task::spawn_blocking(move || -> Result<_> {
                            let loaded: Vec<Result<Option<std::result::Result<(u8, String, Vec<u8>), PushCandidate>>>> =
                                items
                                    .into_par_iter()
                                    .map(|cand| match cand {
                                        PushCandidate::Blob(id) => {
                                            if !pool.has_blob(&id) {
                                                return Ok(None);
                                            }
                                            let frame = pool.get_blob_raw_frame(&id)?;
                                            if frame.len() <= BATCH_PUT_SINGLE_ITEM_LIMIT {
                                                Ok(Some(Ok((BATCH_KIND_BLOB, id.to_hex(), frame))))
                                            } else {
                                                Ok(Some(Err(PushCandidate::Blob(id))))
                                            }
                                        }
                                        PushCandidate::Git(oid) => {
                                            if !pool.has_git(&oid) {
                                                return Ok(None);
                                            }
                                            let raw = pool.get_git_raw(&oid)?;
                                            if raw.len() <= BATCH_PUT_SINGLE_ITEM_LIMIT {
                                                Ok(Some(Ok((BATCH_KIND_GIT, oid.to_hex(), raw))))
                                            } else {
                                                Ok(Some(Err(PushCandidate::Git(oid))))
                                            }
                                        }
                                    })
                                    .collect();
                            let mut sub_chunks: Vec<Vec<(u8, String, Vec<u8>)>> = Vec::new();
                            let mut cur: Vec<(u8, String, Vec<u8>)> = Vec::new();
                            let mut cur_bytes = 0usize;
                            let mut fb_blobs = Vec::new();
                            let mut fb_git = Vec::new();
                            for entry in loaded {
                                let Some(res) = entry? else { continue };
                                match res {
                                    Ok(item) => {
                                        let est = 6 + item.1.len() + item.2.len();
                                        if !cur.is_empty()
                                            && (cur.len() >= BATCH_PUT_MAX_ITEMS
                                                || cur_bytes + est > BATCH_PUT_MAX_BYTES)
                                        {
                                            sub_chunks.push(std::mem::take(&mut cur));
                                            cur_bytes = 0;
                                        }
                                        cur_bytes += est;
                                        cur.push(item);
                                    }
                                    Err(PushCandidate::Blob(id)) => fb_blobs.push(id),
                                    Err(PushCandidate::Git(oid)) => fb_git.push(oid),
                                }
                            }
                            if !cur.is_empty() {
                                sub_chunks.push(cur);
                            }
                            Ok((sub_chunks, fb_blobs, fb_git))
                        })
                        .await
                        .map_err(|e| anyhow!("load_candidate_chunk panicked: {e}"))?
                    }

                    let mut iter = id_chunks.into_iter();
                    let mut batch_supported: Option<bool> = None;
                    let mut remaining_chunks: Vec<Vec<PushCandidate>> = Vec::new();

                    // Probe the first non-empty batch to detect whether the remote supports batch-put.
                    while let Some(chunk_ids) = iter.next() {
                        let (sub_chunks, fb_b, fb_g) =
                            load_candidate_chunk(pool.clone(), chunk_ids).await?;
                        fallback_blobs.extend(fb_b);
                        fallback_git.extend(fb_g);
                        if sub_chunks.is_empty() {
                            continue;
                        }
                        let mut sub_iter = sub_chunks.into_iter();
                        let first_sub = sub_iter.next().unwrap();
                        let first_b = first_sub.iter().filter(|x| x.0 == BATCH_KIND_BLOB).count();
                        let first_g = first_sub.iter().filter(|x| x.0 == BATCH_KIND_GIT).count();
                        if push_client.batch_put(&first_sub).await? {
                            pushed_blobs += first_b;
                            pushed_git += first_g;
                            for extra_sub in sub_iter {
                                let b = extra_sub.iter().filter(|x| x.0 == BATCH_KIND_BLOB).count();
                                let g = extra_sub.iter().filter(|x| x.0 == BATCH_KIND_GIT).count();
                                push_client.batch_put(&extra_sub).await?;
                                pushed_blobs += b;
                                pushed_git += g;
                            }
                            batch_supported = Some(true);
                        } else {
                            for (kind, id_hex, _) in first_sub.into_iter().chain(sub_iter.flatten()) {
                                if kind == BATCH_KIND_BLOB {
                                    if let Ok(id) = ObjectId::from_hex(&id_hex) {
                                        fallback_blobs.push(id);
                                    }
                                } else if let Ok(oid) = GitOid::from_hex(&id_hex) {
                                    fallback_git.push(oid);
                                }
                            }
                            batch_supported = Some(false);
                        }
                        remaining_chunks.extend(iter);
                        break;
                    }

                    if batch_supported == Some(true) && !remaining_chunks.is_empty() {
                        let batch_sem =
                            Arc::new(Semaphore::new(batch_sync_concurrency(concurrency)));
                        let mut bset: JoinSet<Result<(usize, usize, Vec<ObjectId>, Vec<GitOid>)>> =
                            JoinSet::new();
                        for chunk_ids in remaining_chunks {
                            let permit = batch_sem.clone().acquire_owned().await?;
                            let c = push_client.clone();
                            let p = pool.clone();
                            bset.spawn(async move {
                                let _permit = permit;
                                let (sub_chunks, fb_b, fb_g) =
                                    load_candidate_chunk(p, chunk_ids).await?;
                                let mut b = 0usize;
                                let mut g = 0usize;
                                for sub in sub_chunks {
                                    b += sub.iter().filter(|x| x.0 == BATCH_KIND_BLOB).count();
                                    g += sub.iter().filter(|x| x.0 == BATCH_KIND_GIT).count();
                                    c.batch_put(&sub).await?;
                                }
                                Ok((b, g, fb_b, fb_g))
                            });
                        }
                        while let Some(res) = bset.join_next().await {
                            let (b, g, fb_b, fb_g) = res??;
                            pushed_blobs += b;
                            pushed_git += g;
                            fallback_blobs.extend(fb_b);
                            fallback_git.extend(fb_g);
                        }
                    } else if batch_supported == Some(false) {
                        for cand in remaining_chunks.into_iter().flatten() {
                            match cand {
                                PushCandidate::Blob(id) => fallback_blobs.push(id),
                                PushCandidate::Git(oid) => fallback_git.push(oid),
                            }
                        }
                    }
                } else {
                    for cand in candidates {
                        match cand {
                            PushCandidate::Blob(id) => fallback_blobs.push(id),
                            PushCandidate::Git(oid) => fallback_git.push(oid),
                        }
                    }
                }

                let sem = Arc::new(Semaphore::new(concurrency));
                let mut set: JoinSet<Result<(usize, usize)>> = JoinSet::new();

                for id in fallback_blobs {
                    if !pool.has_blob(&id) {
                        continue;
                    }
                    let permit = sem.clone().acquire_owned().await?;
                    let c = push_client.clone();
                    let p = pool.clone();
                    let privs = private_blobs.clone();
                    set.spawn(async move {
                        let _permit = permit;
                        let frame = p.get_blob_raw_frame(&id)?;
                        c.put_blob(&id, &frame, privs.contains(&id)).await?;
                        Ok((1usize, 0usize))
                    });
                }
                for oid in fallback_git {
                    if !pool.has_git(&oid) {
                        continue;
                    }
                    let permit = sem.clone().acquire_owned().await?;
                    let c = push_client.clone();
                    let p = pool.clone();
                    set.spawn(async move {
                        let _permit = permit;
                        let raw = p.get_git_raw(&oid)?;
                        c.put_git(&oid, &raw).await?;
                        Ok((0usize, 1usize))
                    });
                }

                while let Some(res) = set.join_next().await {
                    let (b, g) = res??;
                    pushed_blobs += b;
                    pushed_git += g;
                }
                Ok::<_, anyhow::Error>((pushed_blobs, pushed_git, skipped))
            })?;

            let mut pushed_ref_oids = BTreeMap::new();
            for r in &snapshot.refs {
                if r.layer == "main" && r.name == "refs/heads/main" {
                    pushed_ref_oids.insert(r.name.clone(), r.target_oid.clone());
                }
            }
            let push_req = ProjectPushRequest {
                layers: snapshot.layers,
                refs: snapshot.refs,
                commits: snapshot.commits,
                cache_entries: snapshot.cache_entries,
                action_cache: snapshot.action_cache,
                changes: snapshot.changes,
                attachments: snapshot.attachments,
            };
            let push_resp = client.push_project_meta_blocking(&repo.project, &push_req)?;

            let all_local_layers: Vec<String> =
                repo.list_layers()?.into_iter().map(|l| l.name).collect();
            let filtered_layers: Vec<String> = all_local_layers
                .into_iter()
                .filter(|l| !allowed_layers.contains("*") && !allowed_layers.contains(l))
                .collect();

            Ok(SyncReport {
                remote: remote_name.to_string(),
                transport: if matches!(transport, RemoteTransport::LayrCloud { .. }) {
                    "layr".to_string()
                } else {
                    "peer".to_string()
                },
                transferred_blobs: pushed_blobs,
                transferred_git: pushed_git,
                skipped_existing_objects: skipped,
                synced_commits: push_resp.accepted_commits,
                synced_refs: push_resp.accepted_refs,
                synced_caches: push_resp.accepted_caches,
                filtered_layers,
                synced_git_layers: Vec::new(),
                skipped_unauthorized_layers: Vec::new(),
                pushed_ref_oids,
            })
        }
        RemoteTransport::S3 { .. } => {
            let s3 = Arc::new(S3Store::from_transport(&transport, policy.auth_token.clone())?);
            let allowed_layers = compute_allowed_layers(&policy, explicit_layers);
            let snapshot = read_project_meta_snapshot(repo, Some(&allowed_layers), include_caches)?;
            let (blobs, git_oids, _private_blobs) = collect_push_objects(repo, &snapshot, include_caches)?;

            let concurrency = sync_concurrency();
            let pool = repo.pool.clone();
            let s3_push = s3.clone();
            let (pushed_blobs, pushed_git, skipped) = block_on_net(async move {
                let sem = Arc::new(Semaphore::new(concurrency));
                let mut set: JoinSet<Result<(usize, usize, usize)>> = JoinSet::new();

                for id in blobs {
                    let permit = sem.clone().acquire_owned().await?;
                    let store = s3_push.clone();
                    let p = pool.clone();
                    set.spawn(async move {
                        let _permit = permit;
                        if store.has_blob_async(&id).await? {
                            return Ok((0usize, 0usize, 1usize));
                        }
                        if p.has_blob(&id) {
                            let frame = p.get_blob_raw_frame(&id)?;
                            store.put_blob_async(&id, frame).await?;
                            return Ok((1usize, 0usize, 0usize));
                        }
                        Ok((0usize, 0usize, 0usize))
                    });
                }
                for oid in git_oids {
                    let permit = sem.clone().acquire_owned().await?;
                    let store = s3_push.clone();
                    let p = pool.clone();
                    set.spawn(async move {
                        let _permit = permit;
                        if store.has_git_async(&oid).await? {
                            return Ok((0usize, 0usize, 1usize));
                        }
                        if p.has_git(&oid) {
                            let raw = p.get_git_raw(&oid)?;
                            store.put_git_async(&oid, raw).await?;
                            return Ok((0usize, 1usize, 0usize));
                        }
                        Ok((0usize, 0usize, 0usize))
                    });
                }

                let mut pushed_blobs = 0usize;
                let mut pushed_git = 0usize;
                let mut skipped = 0usize;
                while let Some(res) = set.join_next().await {
                    let (b, g, s) = res??;
                    pushed_blobs += b;
                    pushed_git += g;
                    skipped += s;
                }
                Ok::<_, anyhow::Error>((pushed_blobs, pushed_git, skipped))
            })?;

            // Merge with any existing S3 metadata snapshot so we don't drop other peers' data.
            let existing_meta = s3.get_project_meta(&repo.project)?;
            if let Some(ref exp) = expected_resolved {
                let remote_main = existing_meta
                    .as_ref()
                    .and_then(|m| m.refs.iter().find(|r| r.layer == "main" && r.name == "refs/heads/main"))
                    .map(|r| r.target_oid.as_str());
                if remote_main != Some(exp.as_str()) {
                    bail!(
                        "push lease mismatch on '{remote_name}' refs/heads/main: expected {exp}, actual {}; remote untouched",
                        remote_main.unwrap_or("<missing>")
                    );
                }
            }
            let mut merged = match existing_meta {
                Some(existing) => merge_meta_snapshots(existing, &snapshot),
                None => snapshot.clone(),
            };
            if let Some(max_keep) = keep_cache_entries {
                if max_keep > 0 {
                    prune_meta_snapshot_caches(&mut merged, max_keep);
                }
            }
            s3.put_project_meta(&repo.project, &merged)?;

            let mut pushed_ref_oids = BTreeMap::new();
            for r in &snapshot.refs {
                if r.layer == "main" && r.name == "refs/heads/main" {
                    pushed_ref_oids.insert(r.name.clone(), r.target_oid.clone());
                }
            }

            let all_local_layers: Vec<String> =
                repo.list_layers()?.into_iter().map(|l| l.name).collect();
            let filtered_layers: Vec<String> = all_local_layers
                .into_iter()
                .filter(|l| !allowed_layers.contains("*") && !allowed_layers.contains(l))
                .collect();

            Ok(SyncReport {
                remote: remote_name.to_string(),
                transport: "s3".to_string(),
                transferred_blobs: pushed_blobs,
                transferred_git: pushed_git,
                skipped_existing_objects: skipped,
                synced_commits: snapshot.commits.len(),
                synced_refs: snapshot.refs.len(),
                synced_caches: snapshot.cache_entries.len(),
                filtered_layers,
                synced_git_layers: Vec::new(),
                skipped_unauthorized_layers: Vec::new(),
                pushed_ref_oids,
            })
        }
    }
}

/// Pull commits, refs, objects, and (per policy) warm caches from a configured remote.
///
/// Honors `policy.layers` and `policy.caches`:
/// - `Auto`: pulls cache metadata AND eagerly downloads cache tree objects.
/// - `OnDemand`: pulls cache metadata (so `ReadThroughCascade` can fetch on demand) without
///   eagerly downloading cache blobs unless `include_caches_override == Some(true)`.
/// - `Never`: skips caches completely (always enforced for `git://`).
pub fn sync_pull(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
) -> Result<SyncReport> {
    let (cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;

    let fetch_cache_meta = if transport.is_git() {
        false
    } else {
        match include_caches_override {
            Some(v) => v,
            None => policy.caches != CacheSyncPolicy::Never,
        }
    };
    let eager_cache_blobs = effective_include_caches(&transport, &policy, include_caches_override);

    match &transport {
        RemoteTransport::Git { url } => {
            let tip = repo.fetch_from_git_remote_named(Some(remote_name), url, "main")?;
            let filtered: Vec<String> = policy
                .layers
                .iter()
                .filter(|l| l.as_str() != "main")
                .cloned()
                .collect();
            Ok(SyncReport {
                remote: remote_name.to_string(),
                transport: "git".to_string(),
                transferred_blobs: 0,
                transferred_git: 1,
                skipped_existing_objects: 0,
                synced_commits: 1,
                synced_refs: 1,
                synced_caches: 0,
                filtered_layers: filtered,
                synced_git_layers: Vec::new(),
                skipped_unauthorized_layers: Vec::new(),
                pushed_ref_oids: BTreeMap::new(),
            })
            .map(|mut r| {
                let _ = tip;
                r.synced_refs = 1;
                r
            })
        }
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
            let allowed_layers = compute_allowed_layers(&policy, None);
            let layers_vec: Vec<String> = allowed_layers.iter().cloned().collect();
            let client = Arc::new(
                PeerClient::new(base_url.clone(), cfg.peer)?.with_bearer_token(policy.auth_token.clone()),
            );
            let snap = client.get_project_meta_blocking(
                &repo.project,
                Some(&layers_vec),
                fetch_cache_meta,
            )?;

            let filtered_snap = filter_snapshot_by_layers(&snap, &allowed_layers, fetch_cache_meta);

            // First upsert layers so any newly wrapped private layer keys unlock BEFORE pulling blobs!
            let layer_only = ProjectPushRequest {
                layers: filtered_snap.layers.clone(),
                ..Default::default()
            };
            apply_project_meta_checked(repo, &layer_only, None)
                .map_err(|e| anyhow!("apply layers on pull: {}", e.message))?;

            let (pulled_blobs, pulled_git, skipped) = pull_missing_objects_parallel(
                repo,
                &filtered_snap,
                eager_cache_blobs,
                PullBackend::Peer(client.clone()),
            )?;

            let full_req = ProjectPushRequest {
                layers: filtered_snap.layers,
                refs: filtered_snap.refs,
                commits: filtered_snap.commits,
                cache_entries: filtered_snap.cache_entries,
                action_cache: filtered_snap.action_cache,
                changes: filtered_snap.changes,
                attachments: filtered_snap.attachments,
            };
            let applied = apply_project_meta_checked(repo, &full_req, None)
                .map_err(|e| anyhow!("apply metadata on pull: {}", e.message))?;

            Ok(SyncReport {
                remote: remote_name.to_string(),
                transport: if matches!(transport, RemoteTransport::LayrCloud { .. }) {
                    "layr".to_string()
                } else {
                    "peer".to_string()
                },
                transferred_blobs: pulled_blobs,
                transferred_git: pulled_git,
                skipped_existing_objects: skipped,
                synced_commits: applied.accepted_commits,
                synced_refs: applied.accepted_refs,
                synced_caches: applied.accepted_caches,
                filtered_layers: Vec::new(),
                synced_git_layers: Vec::new(),
                skipped_unauthorized_layers: Vec::new(),
                pushed_ref_oids: BTreeMap::new(),
            })
        }
        RemoteTransport::S3 { .. } => {
            let s3 = Arc::new(S3Store::from_transport(&transport, policy.auth_token.clone())?);
            let Some(snap) = s3.get_project_meta(&repo.project)? else {
                bail!(
                    "project '{}' not found in S3 remote '{remote_name}'",
                    repo.project
                );
            };
            let allowed_layers = compute_allowed_layers(&policy, None);
            let filtered_snap = filter_snapshot_by_layers(&snap, &allowed_layers, fetch_cache_meta);

            let layer_only = ProjectPushRequest {
                layers: filtered_snap.layers.clone(),
                ..Default::default()
            };
            apply_project_meta_checked(repo, &layer_only, None)
                .map_err(|e| anyhow!("apply layers on S3 pull: {}", e.message))?;

            let (pulled_blobs, pulled_git, skipped) = pull_missing_objects_parallel(
                repo,
                &filtered_snap,
                eager_cache_blobs,
                PullBackend::S3(s3.clone()),
            )?;

            let full_req = ProjectPushRequest {
                layers: filtered_snap.layers,
                refs: filtered_snap.refs,
                commits: filtered_snap.commits,
                cache_entries: filtered_snap.cache_entries,
                action_cache: filtered_snap.action_cache,
                changes: filtered_snap.changes,
                attachments: filtered_snap.attachments,
            };
            let applied = apply_project_meta_checked(repo, &full_req, None)
                .map_err(|e| anyhow!("apply metadata on S3 pull: {}", e.message))?;

            Ok(SyncReport {
                remote: remote_name.to_string(),
                transport: "s3".to_string(),
                transferred_blobs: pulled_blobs,
                transferred_git: pulled_git,
                skipped_existing_objects: skipped,
                synced_commits: applied.accepted_commits,
                synced_refs: applied.accepted_refs,
                synced_caches: applied.accepted_caches,
                filtered_layers: Vec::new(),
                synced_git_layers: Vec::new(),
                skipped_unauthorized_layers: Vec::new(),
                pushed_ref_oids: BTreeMap::new(),
            })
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
    let mut cfg = GlobalConfig::load_or_init(home)?;

    if let Some(url) = remote_url_opt {
        cfg.remotes
            .entry(remote_name.to_string())
            .or_insert_with(|| RemotePolicyConfig {
                url: url.to_string(),
                priority,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".to_string(), "private".to_string()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            });
        cfg.save(home)?;
    }

    let policy = cfg
        .remotes
        .get(remote_name)
        .cloned()
        .ok_or_else(|| anyhow!("remote '{remote_name}' not configured"))?;
    let transport = RemoteTransport::parse(&policy.url)?;

    let repo = Repo::open(home, project).or_else(|_| Repo::init(home, project))?;
    let allowed_layers = compute_allowed_layers(&policy, None);

    let (snap, transport_label) = match &transport {
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
            let client = PeerClient::new(base_url.clone(), cfg.peer.clone())?.with_bearer_token(policy.auth_token.clone());
            let snap = client.get_project_meta_blocking(&repo.project, None, true)?;
            let lbl = if matches!(transport, RemoteTransport::LayrCloud { .. }) {
                "layr"
            } else {
                "peer"
            };
            (snap, lbl.to_string())
        }
        RemoteTransport::S3 { .. } => {
            let s3 = S3Store::from_transport(&transport, policy.auth_token.clone())?;
            let snap = s3
                .get_project_meta(&repo.project)?
                .ok_or_else(|| anyhow!("project '{project}' not found in S3 remote '{remote_name}'"))?;
            (snap, "s3".to_string())
        }
        RemoteTransport::Git { .. } => {
            bail!("--lazy zero-blob clone requires a peer://, layr://, or s3:// remote (git:// transfers packs)");
        }
    };

    let filtered = filter_snapshot_by_layers(&snap, &allowed_layers, true);
    let full_req = ProjectPushRequest {
        layers: filtered.layers,
        refs: filtered.refs,
        commits: filtered.commits,
        cache_entries: filtered.cache_entries,
        action_cache: filtered.action_cache,
        changes: filtered.changes,
        attachments: filtered.attachments,
    };
    let applied = apply_project_meta_checked(&repo, &full_req, None)
        .map_err(|e| anyhow!("apply metadata during lazy clone: {}", e.message))?;

    // Point `main` line heads at the fetched remote refs WITHOUT downloading or materializing blobs!
    let main_oid = repo
        .get_ref("main", "refs/heads/main")?
        .map(|r| r.target_oid);
    let mut layer_heads = std::collections::BTreeMap::new();
    if let Some(ref oid) = main_oid {
        layer_heads.insert("main".to_string(), oid.clone());
    }
    let unlocked = repo.layer_keys().unwrap_or_default();
    for layer in repo.list_layers().unwrap_or_default() {
        if layer.name == "main" {
            continue;
        }
        if layer.visibility.is_encrypted() && !unlocked.contains_key(&layer.name) {
            continue;
        }
        if let Ok(Some(r)) =
            repo.get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name))
        {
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

fn compute_allowed_layers(
    policy: &RemotePolicyConfig,
    explicit: Option<&[String]>,
) -> BTreeSet<String> {
    let mut allowed: BTreeSet<String> = if policy.layers.is_empty() {
        ["main".to_string()].into_iter().collect()
    } else {
        policy.layers.iter().cloned().collect()
    };
    if let Some(req) = explicit {
        let req_set: BTreeSet<String> = req.iter().cloned().collect();
        if allowed.contains("*") {
            allowed = req_set;
        } else {
            allowed = allowed.intersection(&req_set).cloned().collect();
        }
    }
    allowed
}

fn filter_snapshot_by_layers(
    snap: &ProjectMetaSnapshot,
    allowed: &BTreeSet<String>,
    include_caches: bool,
) -> ProjectMetaSnapshot {
    let allow_all = allowed.contains("*");
    let ok = |l: &str| allow_all || allowed.contains(l);
    ProjectMetaSnapshot {
        project: snap.project.clone(),
        layers: snap
            .layers
            .iter()
            .filter(|l| ok(&l.name))
            .cloned()
            .collect(),
        refs: snap.refs.iter().filter(|r| ok(&r.layer)).cloned().collect(),
        commits: snap
            .commits
            .iter()
            .filter(|c| ok(&c.layer))
            .cloned()
            .collect(),
        cache_entries: if include_caches {
            snap.cache_entries.clone()
        } else {
            Vec::new()
        },
        action_cache: if include_caches {
            snap.action_cache.clone()
        } else {
            Vec::new()
        },
        changes: snap.changes.clone(),
        attachments: snap.attachments.clone(),
    }
}

fn collect_push_objects(
    repo: &Repo,
    snapshot: &ProjectMetaSnapshot,
    include_caches: bool,
) -> Result<(BTreeSet<ObjectId>, BTreeSet<GitOid>, HashSet<ObjectId>)> {
    let mut blobs = BTreeSet::new();
    let mut git_oids = BTreeSet::new();
    let mut private_blobs = HashSet::new();
    let keys = repo.layer_keys().unwrap_or_default();

    let mut git_layers: HashSet<String> = snapshot
        .layers
        .iter()
        .filter(|l| l.visibility.is_git_backed())
        .map(|l| l.name.clone())
        .collect();
    for l in repo.list_layers().unwrap_or_default() {
        if l.visibility.is_git_backed() {
            git_layers.insert(l.name);
        }
    }
    git_layers.insert("main".to_string());

    for c in &snapshot.commits {
        if git_layers.contains(&c.layer) || c.oid.len() == 40 {
            if let Ok(go) = GitOid::from_hex(&c.oid) {
                git_oids.insert(go);
            }
            if let Ok(gt) = GitOid::from_hex(&c.tree_id) {
                collect_git_tree_closure(&repo.pool, &gt, &mut git_oids);
            }
        } else {
            if let Ok(co) = ObjectId::from_hex(&c.oid) {
                expand_blob_into(&repo.pool, &co, &mut blobs, Some(&mut private_blobs));
            }
            if let Ok(to) = ObjectId::from_hex(&c.tree_id) {
                expand_blob_into(&repo.pool, &to, &mut blobs, Some(&mut private_blobs));
                if let Some(key) = keys.get(&c.layer) {
                    if let Ok(raw) = repo.pool.get_private_object(key, &c.layer, "tree", &to) {
                        if let Ok(tree) = Tree::decode(&raw) {
                            for e in tree.entries.values() {
                                if let Some(bid) = e.object_id {
                                    expand_blob_into(
                                        &repo.pool,
                                        &bid,
                                        &mut blobs,
                                        Some(&mut private_blobs),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for att in &snapshot.attachments {
        for b in &att.blobs {
            if let Ok(id) = ObjectId::from_hex(b) {
                expand_blob_into(&repo.pool, &id, &mut blobs, None);
            }
        }
    }

    if include_caches {
        for ce in &snapshot.cache_entries {
            if let Ok(tid) = ObjectId::from_hex(&ce.tree_id) {
                collect_cache_tree_closure(&repo.pool, &tid, &mut blobs);
            }
        }
        for ac in &snapshot.action_cache {
            if let Ok(oid) = ObjectId::from_hex(&ac.object_id) {
                expand_blob_into(&repo.pool, &oid, &mut blobs, None);
            }
        }
    }

    Ok((blobs, git_oids, private_blobs))
}

fn expand_blob_into(
    pool: &ObjectPool,
    id: &ObjectId,
    out: &mut BTreeSet<ObjectId>,
    mut priv_set: Option<&mut HashSet<ObjectId>>,
) {
    let mut closure = HashSet::new();
    let _ = pool.collect_blob_closure(id, &mut closure);
    for c in closure {
        out.insert(c);
        if let Some(ps) = priv_set.as_deref_mut() {
            ps.insert(c);
        }
    }
}

fn collect_git_tree_closure(pool: &ObjectPool, oid: &GitOid, out: &mut BTreeSet<GitOid>) {
    if !out.insert(*oid) {
        return;
    }
    if let Ok((GitObjKind::Tree, raw)) = pool.get_git_object(oid) {
        if let Ok(entries) = decode_git_tree(&raw) {
            for e in entries {
                if e.is_dir() {
                    collect_git_tree_closure(pool, &e.oid, out);
                } else {
                    out.insert(e.oid);
                }
            }
        }
    }
}

fn collect_cache_tree_closure(pool: &ObjectPool, id: &ObjectId, out: &mut BTreeSet<ObjectId>) {
    if out.contains(id) {
        return;
    }
    expand_blob_into(pool, id, out, None);
    if let Ok(raw) = pool.get_blob(id) {
        if let Ok(tree) = Tree::decode(&raw) {
            for e in tree.entries.values() {
                if let Some(sub) = e.object_id {
                    if e.kind == EntryKind::Dir {
                        collect_cache_tree_closure(pool, &sub, out);
                    } else {
                        expand_blob_into(pool, &sub, out, None);
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
enum PullBackend {
    Peer(Arc<PeerClient>),
    S3(Arc<S3Store>),
}

impl PullBackend {
    async fn get_blob(&self, id: ObjectId) -> Result<Option<Vec<u8>>> {
        match self {
            PullBackend::Peer(c) => c.get_blob(&id).await,
            PullBackend::S3(s) => s.get_blob_async(&id).await,
        }
    }

    async fn get_git(&self, oid: GitOid) -> Result<Option<Vec<u8>>> {
        match self {
            PullBackend::Peer(c) => c.get_git(&oid).await,
            PullBackend::S3(s) => s.get_git_async(&oid).await,
        }
    }
}

async fn persist_git_batch(
    pool: ObjectPool,
    chunk: Vec<GitOid>,
    frames: Vec<(u8, String, Vec<u8>)>,
) -> Result<(Vec<GitOid>, Vec<GitOid>)> {
    tokio::task::spawn_blocking(move || -> Result<_> {
        let parsed: Vec<(GitOid, Vec<u8>)> = frames
            .into_iter()
            .filter_map(|(kind, id_hex, raw)| {
                if kind == BATCH_KIND_GIT {
                    GitOid::from_hex(&id_hex).ok().map(|oid| (oid, raw))
                } else {
                    None
                }
            })
            .collect();
        parsed
            .par_iter()
            .try_for_each(|(oid, raw)| pool.put_git_raw(oid, raw))?;
        let got_set: HashSet<GitOid> = parsed.iter().map(|(oid, _)| *oid).collect();
        let fetched: Vec<GitOid> = parsed.into_iter().map(|(oid, _)| oid).collect();
        let still_missing: Vec<GitOid> = chunk
            .into_iter()
            .filter(|oid| !got_set.contains(oid))
            .collect();
        Ok((fetched, still_missing))
    })
    .await
    .map_err(|e| anyhow!("persist_git_batch panicked: {e}"))?
}

async fn fetch_git_wave(
    pool: &ObjectPool,
    backend: &PullBackend,
    missing: Vec<GitOid>,
    concurrency: usize,
) -> Result<Vec<GitOid>> {
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let mut fetched = Vec::new();
    let mut remaining = missing;

    if let PullBackend::Peer(client) = backend {
        if remaining.len() >= 4 {
            let chunks: Vec<Vec<GitOid>> = remaining.chunks(256).map(|c| c.to_vec()).collect();
            let mut iter = chunks.into_iter();
            if let Some(first_chunk) = iter.next() {
                let first_ids: Vec<String> = first_chunk.iter().map(|o| o.to_hex()).collect();
                if let Some(first_frames) = client.batch_get(&[], &first_ids).await? {
                    let mut still_missing = Vec::new();
                    let (f0, m0) = persist_git_batch(pool.clone(), first_chunk, first_frames).await?;
                    fetched.extend(f0);
                    still_missing.extend(m0);

                    let sem = Arc::new(Semaphore::new(batch_sync_concurrency(concurrency)));
                    let mut set: JoinSet<Result<(Vec<GitOid>, Vec<GitOid>)>> = JoinSet::new();
                    for chunk in iter {
                        let permit = sem.clone().acquire_owned().await?;
                        let c = client.clone();
                        let p = pool.clone();
                        set.spawn(async move {
                            let _permit = permit;
                            let ids: Vec<String> = chunk.iter().map(|o| o.to_hex()).collect();
                            match c.batch_get(&[], &ids).await? {
                                Some(frames) => persist_git_batch(p, chunk, frames).await,
                                None => Ok((Vec::new(), chunk)),
                            }
                        });
                    }
                    while let Some(res) = set.join_next().await {
                        let (f, m) = res??;
                        fetched.extend(f);
                        still_missing.extend(m);
                    }
                    remaining = still_missing;
                }
            }
        }
    }

    if remaining.is_empty() {
        return Ok(fetched);
    }

    let sem = Arc::new(Semaphore::new(concurrency));
    let mut set: JoinSet<Result<Option<GitOid>>> = JoinSet::new();
    for oid in remaining {
        let permit = sem.clone().acquire_owned().await?;
        let b = backend.clone();
        let p = pool.clone();
        set.spawn(async move {
            let _permit = permit;
            if let Some(raw) = b.get_git(oid).await? {
                tokio::task::spawn_blocking(move || p.put_git_raw(&oid, &raw))
                    .await
                    .map_err(|e| anyhow!("put_git_raw panicked: {e}"))??;
                return Ok(Some(oid));
            }
            Ok(None)
        });
    }
    while let Some(res) = set.join_next().await {
        if let Some(oid) = res?? {
            fetched.push(oid);
        }
    }
    Ok(fetched)
}

async fn persist_blob_batch(
    pool: ObjectPool,
    chunk: Vec<(ObjectId, bool)>,
    frames: Vec<(u8, String, Vec<u8>)>,
) -> Result<(Vec<(ObjectId, bool)>, Vec<(ObjectId, bool)>)> {
    tokio::task::spawn_blocking(move || -> Result<_> {
        let priv_map: HashMap<ObjectId, bool> = chunk.iter().copied().collect();
        let parsed: Vec<(ObjectId, bool, Vec<u8>)> = frames
            .into_iter()
            .filter_map(|(kind, id_hex, frame)| {
                if kind == BATCH_KIND_BLOB {
                    ObjectId::from_hex(&id_hex).ok().map(|id| {
                        let is_private = priv_map.get(&id).copied().unwrap_or(false);
                        (id, is_private, frame)
                    })
                } else {
                    None
                }
            })
            .collect();
        parsed.par_iter().try_for_each(|(id, is_private, frame)| {
            validate_raw_blob_frame(frame)?;
            pool.put_blob_raw_frame(id, frame, *is_private)
        })?;
        let got_set: HashSet<ObjectId> = parsed.iter().map(|(id, _, _)| *id).collect();
        let fetched: Vec<(ObjectId, bool)> =
            parsed.into_iter().map(|(id, is_private, _)| (id, is_private)).collect();
        let still_missing: Vec<(ObjectId, bool)> = chunk
            .into_iter()
            .filter(|(id, _)| !got_set.contains(id))
            .collect();
        Ok((fetched, still_missing))
    })
    .await
    .map_err(|e| anyhow!("persist_blob_batch panicked: {e}"))?
}

async fn fetch_blob_batch_pass(
    pool: &ObjectPool,
    client: &Arc<PeerClient>,
    remaining: Vec<(ObjectId, bool)>,
    chunk_size: usize,
    batch_conc: usize,
) -> Result<(bool, Vec<(ObjectId, bool)>, Vec<(ObjectId, bool)>)> {
    let chunks: Vec<Vec<(ObjectId, bool)>> =
        remaining.chunks(chunk_size).map(|c| c.to_vec()).collect();
    let mut iter = chunks.into_iter();
    let Some(first_chunk) = iter.next() else {
        return Ok((true, Vec::new(), Vec::new()));
    };
    let first_ids: Vec<String> = first_chunk.iter().map(|(id, _)| id.to_hex()).collect();
    let Some(first_frames) = client.batch_get(&first_ids, &[]).await? else {
        return Ok((false, Vec::new(), remaining));
    };

    let mut fetched = Vec::new();
    let mut still_missing = Vec::new();
    let (f0, m0) = persist_blob_batch(pool.clone(), first_chunk, first_frames).await?;
    fetched.extend(f0);
    still_missing.extend(m0);

    let sem = Arc::new(Semaphore::new(batch_conc));
    let mut set: JoinSet<Result<(Vec<(ObjectId, bool)>, Vec<(ObjectId, bool)>)>> = JoinSet::new();
    for chunk in iter {
        let permit = sem.clone().acquire_owned().await?;
        let c = client.clone();
        let p = pool.clone();
        set.spawn(async move {
            let _permit = permit;
            let ids: Vec<String> = chunk.iter().map(|(id, _)| id.to_hex()).collect();
            match c.batch_get(&ids, &[]).await? {
                Some(frames) => persist_blob_batch(p, chunk, frames).await,
                None => Ok((Vec::new(), chunk)),
            }
        });
    }
    while let Some(res) = set.join_next().await {
        let (f, m) = res??;
        fetched.extend(f);
        still_missing.extend(m);
    }
    Ok((true, fetched, still_missing))
}

async fn fetch_blob_wave(
    pool: &ObjectPool,
    backend: &PullBackend,
    missing: Vec<(ObjectId, bool)>,
    concurrency: usize,
) -> Result<Vec<(ObjectId, bool)>> {
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let mut fetched = Vec::new();
    let mut remaining = missing;

    if let PullBackend::Peer(client) = backend {
        if remaining.len() >= 4 {
            let batch_conc = batch_sync_concurrency(concurrency);
            let (supported, f1, m1) =
                fetch_blob_batch_pass(pool, client, remaining, 256, batch_conc).await?;
            fetched.extend(f1);
            remaining = m1;
            // If large blobs caused some 256-blob chunks to hit the server's per-response byte
            // cap, run a second concurrent batch pass with smaller chunks before falling back
            // to individual GETs.
            if supported && remaining.len() >= 4 {
                let (_, f2, m2) =
                    fetch_blob_batch_pass(pool, client, remaining, 64, batch_conc).await?;
                fetched.extend(f2);
                remaining = m2;
            }
        }
    }

    if remaining.is_empty() {
        return Ok(fetched);
    }

    let sem = Arc::new(Semaphore::new(concurrency));
    let mut set: JoinSet<Result<Option<(ObjectId, bool)>>> = JoinSet::new();
    for (id, is_private) in remaining {
        let permit = sem.clone().acquire_owned().await?;
        let b = backend.clone();
        let p = pool.clone();
        set.spawn(async move {
            let _permit = permit;
            if let Some(frame) = b.get_blob(id).await? {
                tokio::task::spawn_blocking(move || -> Result<()> {
                    validate_raw_blob_frame(&frame)?;
                    p.put_blob_raw_frame(&id, &frame, is_private)
                })
                .await
                .map_err(|e| anyhow!("put_blob_raw_frame panicked: {e}"))??;
                return Ok(Some((id, is_private)));
            }
            Ok(None)
        });
    }
    while let Some(res) = set.join_next().await {
        if let Some(item) = res?? {
            fetched.push(item);
        }
    }
    Ok(fetched)
}

async fn drain_blob_wave(
    pool: &ObjectPool,
    backend: &PullBackend,
    concurrency: usize,
    initial: Vec<(ObjectId, bool)>,
    seen: &mut HashSet<ObjectId>,
    pulled_cnt: &mut usize,
    skipped_cnt: &mut usize,
) -> Result<Vec<(ObjectId, bool)>> {
    let mut wave = Vec::new();
    let mut all_ready = Vec::new();
    for (id, priv_flag) in initial {
        if seen.insert(id) {
            wave.push((id, priv_flag));
        }
    }
    while !wave.is_empty() {
        let mut missing = Vec::new();
        let mut ready = Vec::new();
        for (id, priv_flag) in wave.drain(..) {
            if pool.has_blob(&id) {
                *skipped_cnt += 1;
                ready.push((id, priv_flag));
            } else {
                missing.push((id, priv_flag));
            }
        }
        let fetched = fetch_blob_wave(pool, backend, missing, concurrency).await?;
        *pulled_cnt += fetched.len();
        ready.extend(fetched);

        let mut next = Vec::new();
        for (cur, priv_flag) in ready {
            all_ready.push((cur, priv_flag));
            let mut closure = HashSet::new();
            let _ = pool.collect_blob_closure(&cur, &mut closure);
            for chunk in closure {
                if seen.insert(chunk) {
                    next.push((chunk, priv_flag));
                }
            }
        }
        wave = next;
    }
    Ok(all_ready)
}

/// Pull all missing reachable Git & BLAKE3 objects for a `ProjectMetaSnapshot` using
/// wave-parallel HTTP/2 concurrency (24 concurrent streams by default).
fn pull_missing_objects_parallel(
    repo: &Repo,
    snap: &ProjectMetaSnapshot,
    eager_cache_blobs: bool,
    backend: PullBackend,
) -> Result<(usize, usize, usize)> {
    let concurrency = sync_concurrency();
    let pool = repo.pool.clone();
    let keys = repo.layer_keys().unwrap_or_default();
    let snap = snap.clone();

    block_on_net(async move {
        let mut pulled_blobs = 0usize;
        let mut pulled_git = 0usize;
        let mut skipped = 0usize;

        let mut git_layers: HashSet<String> = snap
            .layers
            .iter()
            .filter(|l| l.visibility.is_git_backed())
            .map(|l| l.name.clone())
            .collect();
        git_layers.insert("main".to_string());

        // 1. Wave-parallel BFS over canonical Git objects (`main` and `git`-backed layers -> trees -> blobs).
        let mut git_seen = HashSet::new();
        let mut git_wave = Vec::new();
        for c in &snap.commits {
            if git_layers.contains(&c.layer) || c.oid.len() == 40 {
                if let Ok(co) = GitOid::from_hex(&c.oid) {
                    if git_seen.insert(co) {
                        git_wave.push(co);
                    }
                }
                if let Ok(to) = GitOid::from_hex(&c.tree_id) {
                    if git_seen.insert(to) {
                        git_wave.push(to);
                    }
                }
            }
        }
        while !git_wave.is_empty() {
            let mut missing = Vec::new();
            let mut present = Vec::new();
            for oid in git_wave.drain(..) {
                if pool.has_git(&oid) {
                    skipped += 1;
                    present.push(oid);
                } else {
                    missing.push(oid);
                }
            }
            let fetched = fetch_git_wave(&pool, &backend, missing, concurrency).await?;
            pulled_git += fetched.len();
            present.extend(fetched);

            let mut next_wave = Vec::new();
            for oid in present {
                if let Ok((GitObjKind::Tree, raw)) = pool.get_git_object(&oid) {
                    if let Ok(entries) = decode_git_tree(&raw) {
                        for e in entries {
                            if git_seen.insert(e.oid) {
                                next_wave.push(e.oid);
                            }
                        }
                    }
                }
            }
            git_wave = next_wave;
        }

        let mut blob_seen = HashSet::new();

        // 2. Private layer commits & trees (wave-parallel)
        let mut priv_roots = Vec::new();
        let mut priv_trees: Vec<(String, ObjectId)> = Vec::new();
        for c in &snap.commits {
            if git_layers.contains(&c.layer) || c.oid.len() == 40 {
                continue;
            }
            if let Ok(co) = ObjectId::from_hex(&c.oid) {
                priv_roots.push((co, true));
            }
            if let Ok(to) = ObjectId::from_hex(&c.tree_id) {
                priv_roots.push((to, true));
                priv_trees.push((c.layer.clone(), to));
            }
        }
        drain_blob_wave(
            &pool,
            &backend,
            concurrency,
            priv_roots,
            &mut blob_seen,
            &mut pulled_blobs,
            &mut skipped,
        )
        .await?;

        let mut priv_file_blobs = Vec::new();
        for (layer, to) in priv_trees {
            if let Some(key) = keys.get(&layer) {
                if let Ok(raw) = pool.get_private_object(key, &layer, "tree", &to) {
                    if let Ok(tree) = Tree::decode(&raw) {
                        for e in tree.entries.values() {
                            if let Some(bid) = e.object_id {
                                priv_file_blobs.push((bid, true));
                            }
                        }
                    }
                }
            }
        }
        drain_blob_wave(
            &pool,
            &backend,
            concurrency,
            priv_file_blobs,
            &mut blob_seen,
            &mut pulled_blobs,
            &mut skipped,
        )
        .await?;

        // 3. Attachment blobs (wave-parallel)
        let mut att_blobs = Vec::new();
        for att in &snap.attachments {
            for b in &att.blobs {
                if let Ok(id) = ObjectId::from_hex(b) {
                    att_blobs.push((id, false));
                }
            }
        }
        drain_blob_wave(
            &pool,
            &backend,
            concurrency,
            att_blobs,
            &mut blob_seen,
            &mut pulled_blobs,
            &mut skipped,
        )
        .await?;

        // 4. Warm cache trees (wave-parallel BFS across subtrees AND all file/chunk blobs!)
        if eager_cache_blobs {
            let mut seen_trees = HashSet::new();
            let mut tree_wave = Vec::new();
            for ce in &snap.cache_entries {
                if let Ok(tid) = ObjectId::from_hex(&ce.tree_id) {
                    if seen_trees.insert(tid) {
                        tree_wave.push(tid);
                    }
                }
            }
            let mut file_blobs = Vec::new();
            while !tree_wave.is_empty() {
                let batch: Vec<(ObjectId, bool)> = tree_wave.iter().map(|&t| (t, false)).collect();
                drain_blob_wave(
                    &pool,
                    &backend,
                    concurrency,
                    batch,
                    &mut blob_seen,
                    &mut pulled_blobs,
                    &mut skipped,
                )
                .await?;
                let mut next_trees = Vec::new();
                for tid in tree_wave.drain(..) {
                    if let Ok(raw) = pool.get_blob(&tid) {
                        if let Ok(tree) = Tree::decode(&raw) {
                            for e in tree.entries.values() {
                                if let Some(sub) = e.object_id {
                                    if e.kind == EntryKind::Dir {
                                        if seen_trees.insert(sub) {
                                            next_trees.push(sub);
                                        }
                                    } else {
                                        file_blobs.push((sub, false));
                                    }
                                }
                            }
                        }
                    }
                }
                tree_wave = next_trees;
            }
            // Fetch ALL cache file blobs (and their 1 MiB CHK1 chunks) concurrently!
            for ac in &snap.action_cache {
                if let Ok(oid) = ObjectId::from_hex(&ac.object_id) {
                    file_blobs.push((oid, false));
                }
            }
            drain_blob_wave(
                &pool,
                &backend,
                concurrency,
                file_blobs,
                &mut blob_seen,
                &mut pulled_blobs,
                &mut skipped,
            )
            .await?;
        }

        Ok((pulled_blobs, pulled_git, skipped))
    })
}

fn merge_meta_snapshots(
    mut base: ProjectMetaSnapshot,
    incoming: &ProjectMetaSnapshot,
) -> ProjectMetaSnapshot {
    // Layers
    for inc in &incoming.layers {
        if let Some(ex) = base.layers.iter_mut().find(|l| l.name == inc.name) {
            for wk in &inc.wrapped_keys {
                ex.wrapped_keys.retain(|x| x.peer_id != wk.peer_id);
                ex.wrapped_keys.push(wk.clone());
            }
            if !inc.paths.is_empty() {
                ex.paths = inc.paths.clone();
            }
            if ex.key_id.is_none() {
                ex.key_id = inc.key_id.clone();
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
        if let Some(ex) = base
            .refs
            .iter_mut()
            .find(|x| x.layer == r.layer && x.name == r.name)
        {
            if !ex.immutable || ex.target_oid == r.target_oid {
                *ex = r.clone();
            }
        } else {
            base.refs.push(r.clone());
        }
    }
    // Cache entries
    for ce in &incoming.cache_entries {
        if let Some(ex) = base.cache_entries.iter_mut().find(|x| {
            x.commit_oid == ce.commit_oid
                && x.cache_name == ce.cache_name
                && x.os == ce.os
                && x.arch == ce.arch
                && x.toolchain == ce.toolchain
        }) {
            *ex = ce.clone();
        } else {
            base.cache_entries.push(ce.clone());
        }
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
    // Changes
    for ch in &incoming.changes {
        if let Some(ex) = base.changes.iter_mut().find(|x| x.id == ch.id) {
            if ch.updated_at >= ex.updated_at {
                *ex = ch.clone();
            }
        } else {
            base.changes.push(ch.clone());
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
    if max_keep == 0 {
        return;
    }
    let mut groups: BTreeMap<(String, String, String, String), Vec<crate::protocol::CacheEntryRecord>> =
        BTreeMap::new();
    for ce in meta.cache_entries.drain(..) {
        let key = (
            ce.cache_name.clone(),
            ce.os.clone(),
            ce.arch.clone(),
            ce.toolchain.clone(),
        );
        groups.entry(key).or_default().push(ce);
    }
    let mut kept_entries = Vec::new();
    for (_key, mut entries) in groups {
        entries.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.commit_oid.cmp(&a.commit_oid))
        });
        entries.truncate(max_keep);
        kept_entries.extend(entries);
    }
    let mut keep_oids: HashSet<String> = meta.refs.iter().map(|r| r.target_oid.clone()).collect();
    for ce in &kept_entries {
        keep_oids.insert(ce.commit_oid.clone());
    }
    meta.cache_entries = kept_entries;
    meta.commits.retain(|c| keep_oids.contains(&c.oid));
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

#[derive(Clone, Debug)]
struct StreamFileDest {
    path: PathBuf,
    mode: u32,
    mtime: i64,
}

fn write_streamed_file(dest: &StreamFileDest, bytes: &[u8]) -> Result<()> {
    let mut f = fs::File::create(&dest.path)
        .with_context(|| format!("create {}", dest.path.display()))?;
    f.write_all(bytes)
        .with_context(|| format!("write {}", dest.path.display()))?;
    #[cfg(unix)]
    {
        let perm = if dest.mode != 0 {
            dest.mode & 0o777
        } else {
            0o644
        };
        let _ = f.set_permissions(fs::Permissions::from_mode(perm));
    }
    if dest.mtime > 0 {
        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(dest.mtime as u64));
    }
    Ok(())
}

async fn fetch_raw_blob_frames(
    backend: &PullBackend,
    ids: Vec<ObjectId>,
    concurrency: usize,
) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let mut out: HashMap<ObjectId, Vec<u8>> = HashMap::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(out);
    }
    let mut remaining = ids;

    if let PullBackend::Peer(client) = backend {
        if remaining.len() >= 4 {
            let batch_conc = batch_sync_concurrency(concurrency);
            for chunk_size in [256usize, 64usize] {
                if remaining.len() < 4 {
                    break;
                }
                let chunks: Vec<Vec<ObjectId>> =
                    remaining.chunks(chunk_size).map(|c| c.to_vec()).collect();
                let mut iter = chunks.into_iter();
                let Some(first_chunk) = iter.next() else {
                    break;
                };
                let first_ids: Vec<String> = first_chunk.iter().map(|id| id.to_hex()).collect();
                let Some(first_frames) = client.batch_get(&first_ids, &[]).await? else {
                    break;
                };
                for (kind, id_hex, frame) in first_frames {
                    if kind == BATCH_KIND_BLOB {
                        if let Ok(id) = ObjectId::from_hex(&id_hex) {
                            validate_raw_blob_frame(&frame)?;
                            out.insert(id, frame);
                        }
                    }
                }
                let sem = Arc::new(Semaphore::new(batch_conc));
                let mut set: JoinSet<Result<Vec<(u8, String, Vec<u8>)>>> = JoinSet::new();
                for chunk in iter {
                    let permit = sem.clone().acquire_owned().await?;
                    let c = client.clone();
                    set.spawn(async move {
                        let _permit = permit;
                        let hexes: Vec<String> = chunk.iter().map(|id| id.to_hex()).collect();
                        Ok(c.batch_get(&hexes, &[]).await?.unwrap_or_default())
                    });
                }
                while let Some(res) = set.join_next().await {
                    for (kind, id_hex, frame) in res?? {
                        if kind == BATCH_KIND_BLOB {
                            if let Ok(id) = ObjectId::from_hex(&id_hex) {
                                validate_raw_blob_frame(&frame)?;
                                out.insert(id, frame);
                            }
                        }
                    }
                }
                remaining.retain(|id| !out.contains_key(id));
            }
        }
    }

    if !remaining.is_empty() {
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut set: JoinSet<Result<(ObjectId, Option<Vec<u8>>)>> = JoinSet::new();
        for id in remaining {
            let permit = sem.clone().acquire_owned().await?;
            let b = backend.clone();
            set.spawn(async move {
                let _permit = permit;
                let frame = b.get_blob(id).await?;
                Ok((id, frame))
            });
        }
        while let Some(res) = set.join_next().await {
            let (id, frame_opt) = res??;
            if let Some(frame) = frame_opt {
                validate_raw_blob_frame(&frame)?;
                out.insert(id, frame);
            }
        }
    }
    Ok(out)
}

async fn stream_write_blob_batch(
    frames: Vec<(u8, String, Vec<u8>)>,
    dest_map: Arc<HashMap<ObjectId, Vec<StreamFileDest>>>,
    bytes_written: Arc<AtomicU64>,
    blobs_fetched: Arc<AtomicUsize>,
) -> Result<(Vec<ObjectId>, Vec<(ObjectId, ChunkManifest)>)> {
    tokio::task::spawn_blocking(move || -> Result<_> {
        let parsed: Vec<(ObjectId, Vec<u8>)> = frames
            .into_iter()
            .filter_map(|(kind, id_hex, frame)| {
                if kind == BATCH_KIND_BLOB {
                    ObjectId::from_hex(&id_hex).ok().map(|id| (id, frame))
                } else {
                    None
                }
            })
            .collect();

        let results: Vec<Result<(ObjectId, Option<ChunkManifest>)>> = parsed
            .into_par_iter()
            .map(|(id, frame)| -> Result<_> {
                validate_raw_blob_frame(&frame)?;
                match decode_and_verify_blob_frame(&id, &frame)? {
                    DecodedBlobFrame::Raw(payload) => {
                        if let Some(dests) = dest_map.get(&id) {
                            for dest in dests {
                                write_streamed_file(dest, &payload)?;
                                bytes_written.fetch_add(payload.len() as u64, Ordering::Relaxed);
                            }
                        }
                        blobs_fetched.fetch_add(1, Ordering::Relaxed);
                        Ok((id, None))
                    }
                    DecodedBlobFrame::Chunked(manifest) => {
                        blobs_fetched.fetch_add(1, Ordering::Relaxed);
                        Ok((id, Some(manifest)))
                    }
                }
            })
            .collect();

        let mut got = Vec::with_capacity(results.len());
        let mut chunked = Vec::new();
        for res in results {
            let (id, man_opt) = res?;
            got.push(id);
            if let Some(man) = man_opt {
                chunked.push((id, man));
            }
        }
        Ok((got, chunked))
    })
    .await
    .map_err(|e| anyhow!("stream_write_blob_batch panicked: {e}"))?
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
    let workspace = fs::canonicalize(workspace)
        .with_context(|| format!("canonicalize workspace {}", workspace.display()))?;
    let target_dir = workspace.join(cache_path);

    // 1. Resolve Git HEAD + ordered ancestors directly from the existing checkout (~15ms).
    let rev_out = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .args(["rev-list", "--max-count=512", "HEAD"])
        .output()
        .context("git rev-list HEAD")?;
    if !rev_out.status.success() {
        bail!(
            "git rev-list HEAD failed in {}: {}",
            workspace.display(),
            String::from_utf8_lossy(&rev_out.stderr).trim()
        );
    }
    let ancestors: Vec<String> = String::from_utf8_lossy(&rev_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let head_oid = ancestors
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("git rev-list HEAD returned no commits"))?;

    // 2. Fetch remote metadata (`include_caches = true`).
    let cfg = GlobalConfig::load_or_init(home)?;
    let transport = RemoteTransport::parse(remote_url)?;
    let (backend, transport_label, snap): (PullBackend, String, ProjectMetaSnapshot) =
        match &transport {
            RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                let client = Arc::new(
                    PeerClient::new(base_url.clone(), cfg.peer)?
                        .with_bearer_token(auth_token),
                );
                let label = if matches!(transport, RemoteTransport::LayrCloud { .. }) {
                    "layr"
                } else {
                    "peer"
                };
                let snap = client.get_project_meta_blocking(project, None, true)?;
                (PullBackend::Peer(client), label.to_string(), snap)
            }
            RemoteTransport::S3 { .. } => {
                let s3 = Arc::new(S3Store::from_transport(&transport, auth_token)?);
                let Some(snap) = s3.get_project_meta(project)? else {
                    return Ok(StreamWarmReport {
                        warm_hit: false,
                        exact_hit: false,
                        inherited_from: None,
                        cache_dir: target_dir,
                        transport: "s3".to_string(),
                        total_ms: t_total.elapsed().as_millis() as u64,
                        ..Default::default()
                    });
                };
                (PullBackend::S3(s3), "s3".to_string(), snap)
            }
            RemoteTransport::Git { .. } => {
                bail!("git:// remotes do not store build caches");
            }
        };

    // 3. Match nearest warm cache entry for current (os, arch, toolchain).
    let platform = PlatformKey::for_adapter(adapter_name);
    let mut by_commit: HashMap<&str, &crate::protocol::CacheEntryRecord> = HashMap::new();
    for ce in &snap.cache_entries {
        if (ce.cache_name == cache_name || ce.cache_name == cache_path)
            && ce.os == platform.os
            && ce.arch == platform.arch
            && ce.toolchain == platform.toolchain
        {
            match by_commit.get(ce.commit_oid.as_str()) {
                Some(prev) if prev.created_at >= ce.created_at => {}
                _ => {
                    by_commit.insert(ce.commit_oid.as_str(), ce);
                }
            }
        }
    }
    let matched = ancestors
        .iter()
        .find_map(|oid| by_commit.get(oid.as_str()).copied())
        .or_else(|| {
            if fallback_latest {
                by_commit.values().copied().max_by_key(|ce| ce.created_at)
            } else {
                None
            }
        });

    let Some(entry) = matched else {
        return Ok(StreamWarmReport {
            warm_hit: false,
            exact_hit: false,
            inherited_from: None,
            cache_dir: target_dir,
            transport: transport_label,
            total_ms: t_total.elapsed().as_millis() as u64,
            ..Default::default()
        });
    };

    let root_tree_id = ObjectId::from_hex(&entry.tree_id)?;
    let exact_hit = entry.commit_oid == head_oid;
    let inherited_from = Some(entry.commit_oid.clone());

    // 4. Stage directly next to `<workspace>/<cache_path>` for atomic rename on completion.
    let parent = target_dir
        .parent()
        .ok_or_else(|| anyhow!("cache path has no parent: {}", target_dir.display()))?;
    fs::create_dir_all(parent)?;
    let tmp_dir = parent.join(format!(
        ".tmp-layr-stream-{}-{}-{}",
        root_tree_id.short(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&tmp_dir)?;

    let concurrency = sync_concurrency();
    let t_fetch = Instant::now();
    let bytes_written = Arc::new(AtomicU64::new(0));
    let blobs_fetched = Arc::new(AtomicUsize::new(0));

    let stream_res: Result<()> = block_on_net({
        let backend = backend.clone();
        let tmp_dir = tmp_dir.clone();
        let bytes_written = bytes_written.clone();
        let blobs_fetched = blobs_fetched.clone();
        async move {
            // 4a. BFS walk cache directory Tree blobs in parallel waves.
            let mut pending_dirs: Vec<(ObjectId, PathBuf)> = vec![(root_tree_id, tmp_dir.clone())];
            let mut dirs_to_create: Vec<PathBuf> = Vec::new();
            let mut symlinks: Vec<(PathBuf, String)> = Vec::new();
            let mut file_dests: HashMap<ObjectId, Vec<StreamFileDest>> = HashMap::new();

            while !pending_dirs.is_empty() {
                let wave = std::mem::take(&mut pending_dirs);
                let unique_ids: Vec<ObjectId> = {
                    let mut seen = HashSet::with_capacity(wave.len());
                    wave.iter()
                        .map(|(id, _)| *id)
                        .filter(|id| seen.insert(*id))
                        .collect()
                };
                let frames = fetch_raw_blob_frames(&backend, unique_ids, concurrency).await?;
                blobs_fetched.fetch_add(frames.len(), Ordering::Relaxed);

                for (tid, dir_path) in wave {
                    let frame = frames
                        .get(&tid)
                        .ok_or_else(|| anyhow!("missing cache tree blob {tid} on remote"))?;
                    let tree_bytes = match decode_and_verify_blob_frame(&tid, frame)? {
                        DecodedBlobFrame::Raw(b) => b,
                        DecodedBlobFrame::Chunked(manifest) => {
                            let chunk_frames = fetch_raw_blob_frames(
                                &backend,
                                manifest.chunks.clone(),
                                concurrency,
                            )
                            .await?;
                            let mut assembled = Vec::with_capacity(manifest.total_len as usize);
                            for cid in &manifest.chunks {
                                let cf = chunk_frames
                                    .get(cid)
                                    .ok_or_else(|| anyhow!("missing tree chunk {cid}"))?;
                                match decode_and_verify_blob_frame(cid, cf)? {
                                    DecodedBlobFrame::Raw(part) => assembled.extend_from_slice(&part),
                                    DecodedBlobFrame::Chunked(_) => {
                                        bail!("nested chunked blob inside tree {tid}")
                                    }
                                }
                            }
                            assembled
                        }
                    };
                    let tree = Tree::decode(&tree_bytes)?;
                    for te in tree.entries.values() {
                        let p = dir_path.join(&te.name);
                        match te.kind {
                            EntryKind::Dir => {
                                if let Some(sub) = te.object_id {
                                    dirs_to_create.push(p.clone());
                                    pending_dirs.push((sub, p));
                                }
                            }
                            EntryKind::Symlink => {
                                if let Some(target) = &te.symlink_target {
                                    symlinks.push((p, target.clone()));
                                }
                            }
                            EntryKind::File | EntryKind::Executable | EntryKind::Conflict => {
                                if let Some(oid) = te.object_id {
                                    file_dests.entry(oid).or_default().push(StreamFileDest {
                                        path: p,
                                        mode: te.mode,
                                        mtime: te.mtime,
                                    });
                                }
                            }
                        }
                    }
                }
            }

            // 4b. Create all directories and symlinks inside staging dir.
            for d in &dirs_to_create {
                fs::create_dir_all(d)?;
            }
            for (link_path, link_target) in &symlinks {
                if link_path.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(link_path);
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(link_target, link_path)?;
            }

            // 4c. Stream all unique file blobs in parallel waves directly to disk (ZERO pool write!).
            let mut remaining_ids: Vec<ObjectId> = file_dests.keys().copied().collect();
            let dest_map = Arc::new(file_dests);
            let mut chunked_files: Vec<(ObjectId, ChunkManifest)> = Vec::new();

            if let PullBackend::Peer(client) = &backend {
                if remaining_ids.len() >= 4 {
                    let batch_conc = batch_sync_concurrency(concurrency);
                    for chunk_size in [256usize, 64usize] {
                        if remaining_ids.len() < 4 {
                            break;
                        }
                        let chunks: Vec<Vec<ObjectId>> =
                            remaining_ids.chunks(chunk_size).map(|c| c.to_vec()).collect();
                        let mut iter = chunks.into_iter();
                        let Some(first_chunk) = iter.next() else {
                            break;
                        };
                        let first_hex: Vec<String> =
                            first_chunk.iter().map(|id| id.to_hex()).collect();
                        let Some(first_frames) = client.batch_get(&first_hex, &[]).await? else {
                            break;
                        };
                        let mut got_set: HashSet<ObjectId> =
                            HashSet::with_capacity(remaining_ids.len());
                        let (g0, c0) = stream_write_blob_batch(
                            first_frames,
                            dest_map.clone(),
                            bytes_written.clone(),
                            blobs_fetched.clone(),
                        )
                        .await?;
                        got_set.extend(g0);
                        chunked_files.extend(c0);

                        let sem = Arc::new(Semaphore::new(batch_conc));
                        let mut set: JoinSet<Result<(Vec<ObjectId>, Vec<(ObjectId, ChunkManifest)>)>> =
                            JoinSet::new();
                        for chunk in iter {
                            let permit = sem.clone().acquire_owned().await?;
                            let c = client.clone();
                            let dm = dest_map.clone();
                            let bw = bytes_written.clone();
                            let bf = blobs_fetched.clone();
                            set.spawn(async move {
                                let _permit = permit;
                                let hexes: Vec<String> =
                                    chunk.iter().map(|id| id.to_hex()).collect();
                                match c.batch_get(&hexes, &[]).await? {
                                    Some(frames) => stream_write_blob_batch(frames, dm, bw, bf).await,
                                    None => Ok((Vec::new(), Vec::new())),
                                }
                            });
                        }
                        while let Some(res) = set.join_next().await {
                            let (g, ch) = res??;
                            got_set.extend(g);
                            chunked_files.extend(ch);
                        }
                        remaining_ids.retain(|id| !got_set.contains(id));
                    }
                }
            }

            // Individual fallback for oversized Peer blobs or S3 transport.
            if !remaining_ids.is_empty() {
                let sem = Arc::new(Semaphore::new(concurrency));
                let mut set: JoinSet<Result<Option<(ObjectId, ChunkManifest)>>> = JoinSet::new();
                for id in remaining_ids {
                    let permit = sem.clone().acquire_owned().await?;
                    let b = backend.clone();
                    let dm = dest_map.clone();
                    let bw = bytes_written.clone();
                    let bf = blobs_fetched.clone();
                    set.spawn(async move {
                        let _permit = permit;
                        let frame = b
                            .get_blob(id)
                            .await?
                            .ok_or_else(|| anyhow!("missing cache file blob {id} on remote"))?;
                        tokio::task::spawn_blocking(move || -> Result<_> {
                            validate_raw_blob_frame(&frame)?;
                            match decode_and_verify_blob_frame(&id, &frame)? {
                                DecodedBlobFrame::Raw(payload) => {
                                    if let Some(dests) = dm.get(&id) {
                                        for dest in dests {
                                            write_streamed_file(dest, &payload)?;
                                            bw.fetch_add(payload.len() as u64, Ordering::Relaxed);
                                        }
                                    }
                                    bf.fetch_add(1, Ordering::Relaxed);
                                    Ok(None)
                                }
                                DecodedBlobFrame::Chunked(manifest) => {
                                    bf.fetch_add(1, Ordering::Relaxed);
                                    Ok(Some((id, manifest)))
                                }
                            }
                        })
                        .await
                        .map_err(|e| anyhow!("stream individual blob panicked: {e}"))?
                    });
                }
                while let Some(res) = set.join_next().await {
                    if let Some(ch) = res?? {
                        chunked_files.push(ch);
                    }
                }
            }

            // 4d. Stream-assemble any >4 MiB chunked files (fetch chunks in parallel, write sequentially).
            for (file_oid, manifest) in chunked_files {
                let unique_chunks: Vec<ObjectId> = {
                    let mut seen = HashSet::with_capacity(manifest.chunks.len());
                    manifest
                        .chunks
                        .iter()
                        .copied()
                        .filter(|c| seen.insert(*c))
                        .collect()
                };
                let chunk_frames =
                    fetch_raw_blob_frames(&backend, unique_chunks, concurrency).await?;
                blobs_fetched.fetch_add(chunk_frames.len(), Ordering::Relaxed);
                let dm = dest_map.clone();
                let bw = bytes_written.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut decoded_chunks: HashMap<ObjectId, Vec<u8>> =
                        HashMap::with_capacity(chunk_frames.len());
                    let pairs: Vec<(ObjectId, Vec<u8>)> = chunk_frames.into_iter().collect();
                    let decoded: Vec<Result<(ObjectId, Vec<u8>)>> = pairs
                        .into_par_iter()
                        .map(|(cid, frame)| match decode_and_verify_blob_frame(&cid, &frame)? {
                            DecodedBlobFrame::Raw(part) => Ok((cid, part)),
                            DecodedBlobFrame::Chunked(_) => {
                                bail!("nested chunked blob {cid} inside {file_oid}")
                            }
                        })
                        .collect();
                    for res in decoded {
                        let (cid, part) = res?;
                        decoded_chunks.insert(cid, part);
                    }
                    if let Some(dests) = dm.get(&file_oid) {
                        for dest in dests {
                            let mut f = fs::File::create(&dest.path)
                                .with_context(|| format!("create {}", dest.path.display()))?;
                            for cid in &manifest.chunks {
                                let part = decoded_chunks.get(cid).ok_or_else(|| {
                                    anyhow!("missing chunk {cid} for file {file_oid}")
                                })?;
                                f.write_all(part)?;
                                bw.fetch_add(part.len() as u64, Ordering::Relaxed);
                            }
                            #[cfg(unix)]
                            {
                                let perm = if dest.mode != 0 {
                                    dest.mode & 0o777
                                } else {
                                    0o644
                                };
                                let _ = f.set_permissions(fs::Permissions::from_mode(perm));
                            }
                            if dest.mtime > 0 {
                                let _ = f.set_modified(
                                    UNIX_EPOCH + Duration::from_secs(dest.mtime as u64),
                                );
                            }
                        }
                    }
                    Ok(())
                })
                .await
                .map_err(|e| anyhow!("assemble chunked file panicked: {e}"))??;
            }
            Ok(())
        }
    });

    if let Err(err) = stream_res {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }
    let fetch_and_unpack_ms = t_fetch.elapsed().as_millis() as u64;

    // 5. Atomically swap staging dir into `<workspace>/<cache_path>`.
    if target_dir.symlink_metadata().is_ok() {
        let rm_res = if target_dir.is_dir()
            && !target_dir.symlink_metadata()?.file_type().is_symlink()
        {
            fs::remove_dir_all(&target_dir)
        } else {
            fs::remove_file(&target_dir)
        };
        if let Err(err) = rm_res {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(err).with_context(|| format!("remove existing {}", target_dir.display()));
        }
    }
    if let Err(err) = fs::rename(&tmp_dir, &target_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).with_context(|| format!("publish streamed cache {}", target_dir.display()));
    }

    // 6. Run build-system relocation adapter + Git-native source mtime synchronization.
    let t_reloc = Instant::now();
    let adapter = adapter_for_name(adapter_name);
    let origin = CacheOriginMeta::load(&target_dir).ok().flatten();
    let ctx = RelocateContext {
        old_root: origin
            .as_ref()
            .and_then(|o| o.origin_root.as_deref())
            .map(PathBuf::from),
        new_root: workspace.clone(),
        cache_dir: target_dir.clone(),
        cache_rel_path: cache_path.to_string(),
        baseline_mtime: origin
            .as_ref()
            .map(|o| o.baseline_mtime)
            .unwrap_or(entry.baseline_mtime),
    };
    match adapter.relocate(&ctx) {
        Ok(reloc) => {
            let eff_baseline = reloc
                .baseline_mtime
                .unwrap_or_else(|| clamp_baseline_mtime(entry.baseline_mtime));

            let mut meta = origin.unwrap_or_default();
            meta.origin_root = Some(workspace.to_string_lossy().to_string());
            meta.adapter = adapter_name.to_string();
            meta.baseline_mtime = eff_baseline;
            let _ = meta.save(&target_dir);

            if matches!(
                adapter_name.to_ascii_lowercase().as_str(),
                "cargo" | "rust" | "ninja" | "gn"
            ) {
                let _ = sync_workspace_source_mtimes_from_git(
                    &workspace,
                    &entry.commit_oid,
                    &head_oid,
                    eff_baseline,
                );
            }
            let relocate_ms = t_reloc.elapsed().as_millis() as u64;

            Ok(StreamWarmReport {
                warm_hit: true,
                exact_hit,
                cold_fallback: false,
                inherited_from,
                cache_dir: target_dir,
                blobs_fetched: blobs_fetched.load(Ordering::Relaxed),
                bytes_written: bytes_written.load(Ordering::Relaxed),
                fetch_and_unpack_ms,
                relocate_ms,
                total_ms: t_total.elapsed().as_millis() as u64,
                transport: transport_label,
                diagnostic: None,
            })
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&target_dir);
            let _ = fs::create_dir_all(&target_dir);
            let relocate_ms = t_reloc.elapsed().as_millis() as u64;
            Ok(StreamWarmReport {
                warm_hit: false,
                exact_hit: false,
                cold_fallback: true,
                inherited_from,
                cache_dir: target_dir,
                blobs_fetched: blobs_fetched.load(Ordering::Relaxed),
                bytes_written: bytes_written.load(Ordering::Relaxed),
                fetch_and_unpack_ms,
                relocate_ms,
                total_ms: t_total.elapsed().as_millis() as u64,
                transport: transport_label,
                diagnostic: Some(format!("relocation failed (fell back to cold cache): {err}")),
            })
        }
    }
}
