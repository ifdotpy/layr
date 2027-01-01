//! Unified `Remote` transport and symmetric policy sync (`peer://`, `layr://`, `s3://`, `git://`)
//! (ADR-0008).
//!
//! Every remote uses the exact same `sync_push` / `sync_pull` surface while honoring local
//! machine-relative policies (`priority`, `caches = Auto | OnDemand | Never`, `layers`).
//! `git://` remotes strictly admit `Layer("main")` ONLY and refuse/filter private layers.

use crate::{
    http_client::{MeteredHttpClient, parse_cloud_scope_url},
    negotiate::{self, *},
    protocol::*,
    s3_sigv4::{SigV4S3Client, merge_meta_snapshots_checked},
    transfer::*,
    util::run_blocking,
};
use PullOutcome::*;
use RemoteTransport::*;
use anyhow::{Context, Result, anyhow, bail};
use http::{Method, StatusCode};
use layr_core::{
    git::{GitPushOutcome, PushMode, git_push_public_outcome, push_tracked, validate_strict_git_ref_name},
    *,
};
use layr_objects::{
    GitHashAlgo, GitObjKind, GitOid, ObjectId, Tree, WrappedLayerKey,
    cost::{self, Cost, net_op::s3},
    fsutil::lossy,
    fsutil::{opt_io, write_file_atomic},
    unwrap_layer_key,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_slice, from_str, to_string, to_vec_pretty};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    ffi::OsStr,
    fs::{self, read},
    path::{Path, PathBuf},
    process::{self, Command, Output},
    sync::Arc,
};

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
            if bucket.is_empty()
                || bucket.contains(['\0', '\\'])
                || matches!(bucket.as_str(), "." | "..")
                || bucket.starts_with('-')
                || prefix.split('/').any(|s| matches!(s, "." | "..") || s.contains(['\0', '\\']))
            {
                bail!("invalid s3:// URL '{url}': unsafe bucket or prefix");
            }
            let mut endpoint = env::var("LAYR_S3_ENDPOINT").ok().filter(|s| !s.is_empty());
            let local_dir = env::var("LAYR_S3_LOCAL_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
            for (k, v) in
                query_part.into_iter().flat_map(|q| q.split('&')).filter_map(|p| p.split_once('=')).filter(|(_, v)| !v.is_empty())
            {
                if k == "endpoint" {
                    endpoint = Some(v.to_string());
                } else if k == "local_dir" {
                    bail!("invalid s3:// URL '{url}': local_dir query parameter is not permitted; use s3+file://");
                }
            }
            return Ok(Self::S3 { bucket, prefix, endpoint, local_dir });
        }
        if url.starts_with("http://") || url.starts_with("https://") {
            return Ok(if git_remotes::is_git_http_url(url) {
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
        if git_remotes::is_git_remote_url(url) || Path::new(url).exists() {
            return Ok(Self::Git { url: url.to_string() });
        }
        bail!("unrecognized remote URL scheme: '{url}'");
    }

    pub fn is_git(&self) -> bool {
        matches!(self, Self::Git { .. })
    }

    /// Refuse a project-scoped remote URL (`.../v2/p/<project>`) that serves another project.
    pub fn ensure_serves_project(&self, remote_name: &str, project: &str) -> Result<()> {
        let (Self::Peer { base_url } | Self::LayrCloud { base_url }) = self else { return Ok(()) };
        let Some((shown, scoped, url)) = parse_cloud_scope_url(base_url, project)?.filter(|(_, s, _)| s != project) else {
            return Ok(());
        };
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
    http_client: MeteredHttpClient,
}

impl S3Store {
    pub fn from_transport(transport: &RemoteTransport, auth_token: Option<String>) -> Result<Self> {
        let S3 { bucket, prefix, endpoint, local_dir } = transport.clone() else { bail!("expected S3 transport") };
        // Use native pure-Rust SigV4 HTTP/2 client for real AWS S3 (and SigV4-authenticated
        // custom endpoints without bearer auth), eliminating per-object `aws` CLI forks.
        let sigv4 = if local_dir.is_none() && (endpoint.is_none() || auth_token.is_none()) {
            SigV4S3Client::try_from_env(&bucket, endpoint.as_deref())
        } else {
            None
        };
        Ok(Self { bucket, prefix, endpoint, local_dir, auth_token, sigv4, http_client: MeteredHttpClient::default_client()? })
    }

    fn key(&self, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        if self.prefix.is_empty() { rel.to_string() } else { format!("{}/{}", self.prefix.trim_matches('/'), rel) }
    }

    fn local_path(&self, rel: &str) -> Result<Option<PathBuf>> {
        let Some(dir) = self.local_dir.as_ref() else { return Ok(None) };
        let base = if dir.file_name().map(|n| n.to_string_lossy() == self.bucket).unwrap_or(false) {
            dir.clone()
        } else {
            if self.bucket.is_empty() || matches!(self.bucket.as_str(), "." | "..") || self.bucket.contains(['/', '\\', '\0']) {
                bail!("invalid S3 bucket '{}'", self.bucket);
            }
            dir.join(&self.bucket)
        };
        let key = self.key(rel);
        let mut out = base;
        for c in Path::new(&key).components() {
            match c {
                std::path::Component::Normal(seg) if !seg.to_string_lossy().contains('\0') => out.push(seg),
                _ => bail!("invalid S3 key path '{key}'"),
            }
        }
        Ok(Some(out))
    }

    fn http_url(&self, rel: &str) -> Option<String> {
        let ep = self.endpoint.as_ref()?;
        Some(format!("{}/{}/{}", ep.trim_end_matches('/'), self.bucket, self.key(rel)))
    }

    fn http_target(&self, rel: &str) -> Option<(String, Option<String>)> {
        if self.endpoint.is_none() || (self.auth_token.is_none() && self.sigv4.is_some()) {
            return None;
        }
        Some((self.http_url(rel)?, self.auth_token.as_ref().map(|t| format!("Bearer {t}"))))
    }

    fn http_headers<'a>(bearer: Option<&'a str>, ct: Option<&'a str>, cond: Option<&'a str>) -> Vec<(&'static str, &'a str)> {
        let mut h = Vec::with_capacity(3);
        if let Some(ct) = ct {
            h.push(("content-type", ct));
        }
        if let Some(b) = bearer {
            h.push(("authorization", b));
        }
        if let Some(c) = cond {
            h.push((if c == "*" { "if-none-match" } else { "if-match" }, c));
        }
        h
    }

    pub async fn has_key_async(&self, rel: &str) -> Result<bool> {
        if let Some(p) = self.local_path(rel)? {
            return Ok(p.is_file());
        }
        if let Some((url, bearer)) = self.http_target(rel) {
            let hdrs = Self::http_headers(bearer.as_deref(), None, None);
            let resp = self.http_client.send(s3::HEAD, Method::HEAD, &url, &hdrs, vec![]).await?;
            let ok = resp.status().is_success();
            resp.drain_body().await;
            return Ok(ok);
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

    fn local_file_etag(bytes: &[u8]) -> String {
        format!("\"f-{}\"", &blake3::hash(bytes).to_hex()[..32])
    }

    pub async fn get_bytes_with_etag_async(&self, rel: &str) -> Result<Option<(Vec<u8>, Option<String>)>> {
        if let Some(p) = self.local_path(rel)? {
            return match opt_io(read(&p))? {
                Some(b) => {
                    let etag = Self::local_file_etag(&b);
                    Ok(Some((b, Some(etag))))
                }
                None => Ok(None),
            };
        }
        if let Some((url, bearer)) = self.http_target(rel) {
            let hdrs = Self::http_headers(bearer.as_deref(), None, None);
            let resp = self.http_client.send(s3::GET, Method::GET, &url, &hdrs, vec![]).await?;
            if resp.status() == StatusCode::NOT_FOUND {
                resp.drain_body().await;
                return Ok(None);
            }
            if !resp.status().is_success() {
                let status = resp.status();
                resp.drain_body().await;
                bail!("S3 GET {url} failed ({status})");
            }
            let etag = resp.header("etag").map(str::to_string);
            return Ok(Some((resp.bytes_bounded(crate::wire::MAX_SINGLE_GIT_BODY_BYTES).await?, etag)));
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.get_object_with_etag(&self.key(rel)).await;
        }
        let (bucket, key) = (self.bucket.clone(), self.key(rel));
        run_blocking("aws s3api get-object", move || {
            with_aws_tmp_file(|tmp| {
                let out = run_aws(&["s3api", "get-object", "--bucket", &bucket, "--key", &key], &[tmp.as_ref()])?;
                if !out.status.success() {
                    let stderr = lossy(&out.stderr);
                    if stderr.contains("NoSuchKey") || stderr.contains("(404)") || stderr.contains("Not Found") {
                        return Ok(None);
                    }
                    bail!("aws s3api get-object s3://{bucket}/{key} failed: {}", stderr.trim());
                }
                let data = read(tmp)?;
                cost::add(Cost::NetBytesReceived, data.len() as u64);
                let etag = from_slice::<Value>(&out.stdout).ok().and_then(|v| v["ETag"].as_str().map(str::to_string));
                Ok(Some((data, etag)))
            })
        })
        .await
    }

    pub async fn get_bytes_async(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.get_bytes_with_etag_async(rel).await?.map(|(b, _)| b))
    }

    pub async fn put_bytes_if_match_async(&self, rel: &str, bytes: Vec<u8>, cond: Option<&str>) -> Result<bool> {
        if let Some(p) = self.local_path(rel)? {
            if let Some(expected) = cond {
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent)?;
                }
                let lock_path = p.with_extension("lock");
                let lock_file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
                lock_file.lock()?;
                let existing = opt_io(read(&p))?;
                let ok = match (expected, existing.as_deref()) {
                    ("*", None) => true,
                    ("*", Some(_)) => false,
                    (tag, Some(cur)) => Self::local_file_etag(cur) == tag,
                    (_, None) => false,
                };
                if !ok {
                    return Ok(false);
                }
                write_file_atomic(&p, &bytes, "s3", None, false)?;
                drop(lock_file);
                return Ok(true);
            }
            write_file_atomic(&p, &bytes, "s3", None, false)?;
            return Ok(true);
        }
        if let Some((url, bearer)) = self.http_target(rel) {
            let hdrs = Self::http_headers(bearer.as_deref(), Some("application/octet-stream"), cond);
            let resp = self.http_client.send(s3::PUT, Method::PUT, &url, &hdrs, bytes).await?;
            let status = resp.status();
            resp.drain_body().await;
            if cond.is_some() && matches!(status, StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT) {
                return Ok(false);
            }
            if !status.is_success() {
                bail!("S3 PUT {url} failed ({status})");
            }
            return Ok(true);
        }
        if let Some(ref sigv4) = self.sigv4 {
            return sigv4.put_object_if_match(&self.key(rel), bytes, cond).await;
        }
        let (bucket, key, cond_owned) = (self.bucket.clone(), self.key(rel), cond.map(str::to_string));
        run_blocking("aws s3api put-object", move || {
            with_aws_tmp_file(|tmp| {
                fs::write(tmp, &bytes)?;
                cost::add(Cost::NetBytesSent, bytes.len() as u64);
                let mut args = vec!["s3api", "put-object", "--bucket", &bucket, "--key", &key, "--body"];
                let tmp_s = tmp.to_string_lossy().into_owned();
                args.push(&tmp_s);
                if let Some(ref c) = cond_owned {
                    if c == "*" {
                        args.extend(["--if-none-match", "*"]);
                    } else {
                        args.extend(["--if-match", c.as_str()]);
                    }
                }
                let out = run_aws(&args, &[])?;
                if !out.status.success() {
                    let stderr = lossy(&out.stderr);
                    if cond_owned.is_some()
                        && (stderr.contains("PreconditionFailed")
                            || stderr.contains("ConditionalRequestConflict")
                            || stderr.contains("(412)")
                            || stderr.contains("(409)"))
                    {
                        return Ok(false);
                    }
                    bail!("aws s3api put-object failed: {}", stderr.trim());
                }
                Ok(true)
            })
        })
        .await
    }

    pub async fn put_bytes_async(&self, rel: &str, bytes: Vec<u8>) -> Result<()> {
        self.put_bytes_if_match_async(rel, bytes, None).await.map(|_| ())
    }
    pub async fn get_blob_async(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get_bytes_async(&WireObject::Blob(*id, false).s3_key()).await
    }
    pub fn get_project_meta(&self, project: &str) -> Result<Option<ProjectMetaSnapshot>> {
        Ok(self.get_project_meta_with_etag(project)?.map(|(s, _)| s))
    }
    pub fn get_project_meta_with_etag(&self, project: &str) -> Result<Option<(ProjectMetaSnapshot, Option<String>)>> {
        Repo::validate_open_project_name(project)?;
        let (s, r) = (self.clone(), format!("projects/{project}/meta.json"));
        block_on_net(async move { s.get_bytes_with_etag_async(&r).await })?.map(|(b, e)| Ok((from_slice(&b)?, e))).transpose()
    }
    pub fn put_project_meta_if_match(&self, project: &str, snap: &ProjectMetaSnapshot, cond: Option<&str>) -> Result<bool> {
        Repo::validate_open_project_name(project)?;
        let (s, r, b, c) =
            (self.clone(), format!("projects/{project}/meta.json"), to_vec_pretty(snap)?, cond.map(str::to_string));
        block_on_net(async move { s.put_bytes_if_match_async(&r, b, c.as_deref()).await })
    }
}

/// Closed set of local-only `aws configure` queries (never contacts remote S3 endpoints).
#[derive(Clone, Copy)]
pub(crate) enum AwsLocalConfig {
    ExportCredentials,
    GetRegion,
}

pub(crate) fn run_aws_local(cmd: AwsLocalConfig) -> Result<Output> {
    let args: &[&str] = match cmd {
        AwsLocalConfig::ExportCredentials => &["configure", "export-credentials", "--format", "env-no-export"],
        AwsLocalConfig::GetRegion => &["configure", "get", "region"],
    };
    #[expect(clippy::disallowed_methods)]
    Command::new("aws").args(args).output().with_context(|| format!("invoke aws {}", args.join(" ")))
}

/// Single audited entry point for invoking remote `aws` CLI operations (S3 fallback, ECR auth).
pub fn run_aws(args: &[&str], paths: &[&OsStr]) -> Result<Output> {
    cost::record_net_subprocess(s3::AWS_CLI, 0, 0);
    let label = args.get(..2).unwrap_or(args).join(" ");
    #[expect(clippy::disallowed_methods)]
    Command::new("aws").args(args).args(paths).output().with_context(|| format!("invoke aws {label}"))
}

/// Call `f` with the path of a temporary file for `aws s3 cp`, and remove the file afterwards.
fn with_aws_tmp_file<T>(f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let tmp = env::temp_dir().join(format!("layr2-s3-{}-{}", process::id(), rand::random::<u32>()));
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
    if remote_name.contains("://") || git_remotes::is_git_remote_url(remote_name) {
        bail!(
            "remote URL is not configured in layr.toml or ~/.layr/config.toml (add it first with `layr trust remote add --local <name> <url>`)"
        );
    }
    bail!("remote '{remote_name}' is not configured in layr.toml or ~/.layr/config.toml");
}

fn resolve_remote_transport(repo: &Repo, remote_name: &str) -> Result<(GlobalConfig, RemotePolicyConfig, RemoteTransport)> {
    let (cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    let transport = RemoteTransport::parse(&policy.url)?;
    transport.ensure_serves_project(remote_name, &repo.project)?;
    Ok((cfg, policy, transport))
}

fn is_empty_git_remote_ref_error(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    lower.contains("couldn't find remote ref") || lower.contains("could not find remote ref")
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
            Some(parse_oid(raw.trim()).with_context(|| format!("invalid --expect OID '{raw}'"))?)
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
    let line_path_buf =
        (line_name == MAIN_LAYER).then(|| repo.get_line(line_name)).transpose()?.flatten().map(|l| PathBuf::from(&l.path));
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
            let mut applied = vec![];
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
                        params![line.name],
                        |r| r.get(0),
                    )?;
                    let mut cur: BTreeMap<_, _> = from_str(&cur_json).unwrap_or_default();
                    for (lname, oid) in &applied { cur.insert(lname.clone(), oid.clone()); }
                    tx.execute(
                        "UPDATE lines SET layer_heads_json = ?1, pending_from_heads_json = COALESCE(pending_from_heads_json, ?2), write_activity_gen = write_activity_gen + 1 WHERE name = ?3",
                        params![to_string(&cur)?, cur_json, line.name],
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

/// Options for [`sync_push_with_options`]. For `peer://`, `layr://` and `s3://` remotes the refs
/// of `held_lines` are not sent (see [`hold_line_refs`]); `main` must never be held.
#[derive(Default)]
pub struct PushOptions<'a> {
    pub explicit_layers: Option<&'a [String]>,
    pub include_caches: Option<bool>,
    pub expected_target_oid: Option<&'a str>,
    pub keep_cache_entries: Option<usize>,
    pub held_lines: Option<&'a BTreeSet<String>>,
    /// Additional commit OIDs preserved as push roots (e.g. unreferenced commits for remote
    /// `--on <peer>` runs or speculative merge-queue drains).
    pub extra_roots: &'a [String],
    /// Push only commits/objects reachable from `extra_roots`, omitting branch refs and changes.
    pub commits_only: bool,
}

/// Push local commits, refs, objects, and (per policy) warm caches to a configured remote.
#[cfg(test)]
pub(crate) fn sync_push(repo: &Repo, remote_name: &str, include_caches_override: Option<bool>) -> Result<SyncReport> {
    sync_push_with_options(repo, remote_name, PushOptions { include_caches: include_caches_override, ..Default::default() })
}

/// Push tags. A non-Git remote gets `main`, without the refs of `held_lines`.
pub fn sync_push_tags(repo: &Repo, remote_name: &str, held_lines: &BTreeSet<String>) -> Result<SyncReport> {
    let (_cfg, policy) = resolve_remote_policy(repo, remote_name)?;
    if let Git { ref url } = RemoteTransport::parse(&policy.url)? {
        let (mut pushed_refs, mut transferred_git) = (0usize, 0usize);
        for r in repo
            .list_refs(Some(MAIN_LAYER), None)?
            .into_iter()
            .filter(|r| r.name.starts_with("refs/tags/") && validate_strict_git_ref_name(&r.name).is_ok())
        {
            if let GitPushOutcome::Updated { pushed_objects, .. } =
                git_push_public_outcome(&repo.pool, url, &parse_oid(&r.target_oid)?, &r.name)?
            {
                transferred_git += pushed_objects;
            }
            pushed_refs += 1;
        }
        return Ok(SyncReport { transferred_git, synced_refs: pushed_refs, ..SyncReport::new(remote_name, "git") });
    }
    sync_push_with_options(
        repo,
        remote_name,
        PushOptions {
            explicit_layers: Some(&[MAIN_LAYER.to_string()]),
            include_caches: Some(false),
            held_lines: Some(held_lines),
            ..Default::default()
        },
    )
}

/// Drop `refs/heads/<line>` of each line in `held_lines` from a push snapshot. A line whose
/// native Git `HEAD` drifted from its Layr head has no single published state; holding its
/// ref back leaves the remote's copy unchanged instead of publishing either side.
fn hold_line_refs(snapshot: &mut ProjectMetaSnapshot, held_lines: &BTreeSet<String>) {
    snapshot.refs.retain(|r| r.layer != MAIN_LAYER || r.name.strip_prefix("refs/heads/").is_none_or(|l| !held_lines.contains(l)));
}

/// Metadata that a push sends: the allowed layers, without held line refs, unreachable commits,
/// or orphan attachments whose target commits were pruned.
fn read_push_snapshot(
    repo: &Repo,
    allowed_layers: &BTreeSet<String>,
    include_caches: bool,
    held_lines: &BTreeSet<String>,
    extra_roots: &[String],
    commits_only: bool,
) -> Result<ProjectMetaSnapshot> {
    let mut snapshot = read_project_meta_snapshot(repo, Some(allowed_layers), include_caches)?;
    if commits_only {
        snapshot.refs.clear();
        snapshot.changes.clear();
        snapshot.attachments.clear();
        snapshot.cache_entries.clear();
    } else {
        hold_line_refs(&mut snapshot, held_lines);
    }
    prune_unreachable_push_commits(repo, &mut snapshot, extra_roots);
    let keep_commits: HashSet<_> = snapshot.commits.iter().map(|c| c.oid.as_str()).collect();
    snapshot.attachments.retain(|a| a.target_kind != "commit" || keep_commits.contains(a.target_id.as_str()));
    Ok(snapshot)
}

pub fn sync_push_with_options(repo: &Repo, remote_name: &str, opts: PushOptions<'_>) -> Result<SyncReport> {
    let empty_held = BTreeSet::new();
    let PushOptions {
        explicit_layers,
        include_caches: include_caches_override,
        expected_target_oid,
        keep_cache_entries,
        held_lines,
        extra_roots,
        commits_only,
    } = opts;
    let held_lines = held_lines.unwrap_or(&empty_held);
    if held_lines.contains(MAIN_LAYER) {
        bail!("line 'main' cannot be held back from a push");
    }
    let (cfg, policy, transport) = resolve_remote_transport(repo, remote_name)?;
    let include_caches = effective_include_caches(&transport, &policy, include_caches_override);
    let expected_resolved = match expected_target_oid {
        Some(exp) => Some(if let Ok(oid) = parse_oid(exp) {
            oid.to_hex()
        } else {
            repo.resolve_single_rev(None, MAIN_LAYER, exp)?.ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))?
        }),
        None => None,
    };

    match &transport {
        Git { url } => {
            if commits_only {
                bail!("remote '{remote_name}' uses Git transport, which does not support commits-only push");
            }
            if let Some(req_layers) = explicit_layers {
                for l in req_layers {
                    if l != MAIN_LAYER {
                        bail!(
                            "zero-leak violation: git remote '{remote_name}' strictly admits Layer(\"main\") only (refused layer '{l}')"
                        );
                    }
                }
            }
            let mut filtered: BTreeSet<_> = policy.layers.iter().filter(|l| l.as_str() != MAIN_LAYER).cloned().collect();
            for l in repo.list_layers()? {
                if l.name != MAIN_LAYER || l.visibility.is_encrypted() {
                    filtered.insert(l.name);
                }
            }
            let expected_git_oid = expected_resolved.as_deref().map(GitOid::from_hex).transpose()?;
            let (mut pushed_ref_oids, mut synced_commits, mut transferred_git) = (BTreeMap::new(), 0usize, 0usize);
            for r in repo.list_refs(Some(MAIN_LAYER), None)? {
                if (r.name != "refs/heads/main" && !r.name.starts_with("refs/tags/"))
                    || validate_strict_git_ref_name(&r.name).is_err()
                {
                    continue;
                }
                let oid = parse_oid(&r.target_oid)?;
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
        Peer { .. } | LayrCloud { .. } | S3 { .. } => {
            let _cur_lock = matches!(transport, S3 { .. }).then(|| repo.lock_sync_cursors()).transpose()?;
            let allowed_layers = compute_allowed_layers(&policy, explicit_layers);
            let mut snapshot = read_push_snapshot(repo, &allowed_layers, include_caches, held_lines, extra_roots, commits_only)?;
            let mut pushed_ref_oids: BTreeMap<_, _> =
                main_head_ref(&snapshot).map(|r| (r.name.clone(), r.target_oid.clone())).into_iter().collect();
            let (objects, synced_commits, synced_refs, synced_caches) = match &transport {
                RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                    let client =
                        Arc::new(PeerClient::new(base_url.clone(), cfg.peer)?.with_bearer_token(policy.auth_token.clone()));
                    if expected_resolved.is_some() {
                        let hc = client.clone();
                        if !block_on_net(async move { hc.health().await })?.push_expect_cas {
                            bail!(
                                "push --expect requires atomic compare-and-swap, which remote '{remote_name}' does not advertise (upgrade remote to Layr >= 2.7.0)"
                            );
                        }
                    }
                    // Negotiate common history + protocol version (x-layr-proto: 2.2) in 1 compressed GET /meta.
                    let mut meta_layers: Vec<_> = allowed_layers.iter().cloned().collect();
                    if expected_resolved.is_some() && !meta_layers.iter().any(|l| l == MAIN_LAYER || l == "*") {
                        meta_layers.push(MAIN_LAYER.to_string());
                    }
                    let have = build_have_oids(repo, &allowed_layers).unwrap_or_default();
                    let existing = {
                        let (c, p, l, h) = (client.clone(), repo.project.clone(), meta_layers, have);
                        block_on_net(async move { c.get_project_meta_opt_with_have(&p, Some(&l), false, &h).await })?
                    };
                    if let Some(ref exp) = expected_resolved {
                        let Some(ref remote_meta) = existing else {
                            bail!(
                                "push lease mismatch on '{remote_name}' refs/heads/main: expected {exp}, actual <missing>; remote untouched"
                            );
                        };
                        check_expected_main_ref(remote_name, exp, remote_meta)?;
                    }
                    if snapshot.layers.iter().any(|l| l.visibility.is_encrypted()) {
                        prepare_push_snapshot(repo, remote_name, existing.as_ref(), &mut snapshot)?;
                    }
                    let mut common = existing.as_ref().map_or_default(|m| m.common.clone());
                    if !common.is_empty()
                        && let Some(ref remote_meta) = existing
                    {
                        let mut seen: HashSet<_> = common.iter().cloned().collect();
                        for r in &remote_meta.refs {
                            if seen.insert(r.target_oid.clone()) {
                                common.push(r.target_oid.clone());
                            }
                            if let Ok(go) = parse_oid(&r.target_oid)
                                && let Ok(Some((_, tgt, GitObjKind::Commit))) = repo.pool.peel_git_tag_chain(&go, false, false)
                            {
                                let th = tgt.to_hex();
                                if seen.insert(th.clone()) {
                                    common.push(th);
                                }
                            }
                        }
                    }
                    let remote_refs: HashSet<_> = existing
                        .as_ref()
                        .filter(|m| !m.common.is_empty())
                        .into_iter()
                        .flat_map(|m| m.refs.iter().map(|r| (r.layer.as_str(), r.target_oid.as_str())))
                        .collect();
                    let push_with_common = |common_oids: &[String],
                                            rrefs: &HashSet<(&str, &str)>|
                     -> Result<(TransferCount, ProjectPushResponse)> {
                        let (blobs, git_oids, delta_commits, pruned) =
                            collect_push_objects(repo, &snapshot, include_caches, common_oids, rrefs)?;
                        let skip_has =
                            !common_oids.is_empty() && !include_caches && snapshot.attachments.iter().all(|a| a.blobs.is_empty());
                        let mut objects =
                            block_on_net(push_objects_peer(repo.pool.clone(), client.clone(), blobs, git_oids, skip_has))?;
                        objects.skipped += pruned;
                        let mut push_req = snapshot_to_push_req(snapshot.clone());
                        push_req.commits = delta_commits;
                        push_req.delta = !common_oids.is_empty();
                        push_req.expected_main_oid = expected_resolved.clone();
                        let push_resp = client.push_project_meta_blocking(&repo.project, &push_req)?;
                        Ok((objects, push_resp))
                    };
                    let (objects, push_resp) = match push_with_common(&common, &remote_refs) {
                        Ok(res) => res,
                        Err(e) if !common.is_empty() && e.to_string().contains("delta push parent commit") => {
                            // Server ref deleted + GC raced between negotiation and push: retry full push.
                            push_with_common(&[], &HashSet::new())?
                        }
                        Err(e) => return Err(e),
                    };
                    if !push_resp.refused_refs.is_empty() {
                        bail!(
                            "peer '{remote_name}' refused {}; pull, rebase the line, then push again",
                            push_resp.refused_refs.join("; ")
                        );
                    }
                    (objects, push_resp.accepted_commits, push_resp.accepted_refs, push_resp.accepted_caches)
                }
                S3 { .. } => {
                    if expected_resolved.is_some() {
                        bail!(
                            "push --expect requires atomic compare-and-swap, which S3 transport ('{remote_name}') does not support"
                        );
                    }
                    let s3 = Arc::new(S3Store::from_transport(&transport, policy.auth_token.clone())?);
                    let mut first_meta = Some(s3.get_project_meta_with_etag(&repo.project)?);
                    if let Some(Some((ref ex, _))) = first_meta {
                        ensure_snapshot_matches_repo_algo(repo, ex, remote_name)?;
                    }
                    prepare_push_snapshot(
                        repo,
                        remote_name,
                        first_meta.as_ref().and_then(|o| o.as_ref().map(|(m, _)| m)),
                        &mut snapshot,
                    )?;
                    let (blobs, git_oids, _, _) = collect_push_objects(repo, &snapshot, include_caches, &[], &HashSet::new())?;
                    let objects = block_on_net(push_objects_s3(repo.pool.clone(), s3.clone(), blobs, git_oids))?;
                    let mut cursor = load_cursor(repo, remote_name, &policy.url)?.unwrap_or_default();
                    let mut final_merged = None;
                    for _ in 0..5 {
                        let fetched = match first_meta.take() {
                            Some(cached) => cached,
                            None => s3.get_project_meta_with_etag(&repo.project)?,
                        };
                        let (existing_meta, etag) = fetched.map_or((None, None), |(m, e)| (Some(m), e));
                        if let Some(ref ex) = existing_meta {
                            ensure_snapshot_matches_repo_algo(repo, ex, remote_name)?;
                        }
                        let cond = match (&existing_meta, etag.as_deref()) {
                            (None, _) => Some("*"),
                            (Some(_), Some(tag)) => Some(tag),
                            (Some(_), None) => {
                                bail!("S3 metadata on '{remote_name}' returned no ETag; refusing unconditional overwrite")
                            }
                        };
                        let mut attempt = snapshot.clone();
                        prepare_push_snapshot(repo, remote_name, existing_meta.as_ref(), &mut attempt)?;
                        let (mut merged, refused) = existing_meta.map_or_else(
                            || (attempt.clone(), vec![]),
                            |ex| merge_meta_snapshots_checked(ex, &attempt, &cursor.synced_refs),
                        );
                        if !refused.is_empty() {
                            bail!(
                                "S3 remote '{remote_name}' refused {}; pull, rebase the line, then push again",
                                refused.join("; ")
                            );
                        }
                        if let Some(k) = keep_cache_entries.filter(|&k| k > 0) {
                            crate::s3_sigv4::prune_meta_snapshot_caches(&mut merged, k, Some(&repo.pool));
                        }
                        if s3.put_project_meta_if_match(&repo.project, &merged, cond)? {
                            final_merged = Some(merged);
                            break;
                        }
                    }
                    let Some(merged) = final_merged else {
                        bail!("concurrent S3 metadata updates on '{remote_name}' conflicted after 4 retries; retry push");
                    };
                    pushed_ref_oids.retain(|name, oid| {
                        merged.refs.iter().any(|r| r.layer == MAIN_LAYER && r.name == *name && r.target_oid == *oid)
                    });
                    for r in &merged.refs {
                        if snapshot.refs.iter().any(|s| s.layer == r.layer && s.name == r.name && s.target_oid == r.target_oid) {
                            cursor.synced_refs.insert(ref_key(&r.layer, &r.name), r.target_oid.clone());
                        }
                    }
                    save_cursor(repo, remote_name, &policy.url, &cursor)?;
                    (objects, snapshot.commits.len(), snapshot.refs.len(), snapshot.cache_entries.len())
                }
                Git { .. } => unreachable!(),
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
    if !matches!(transport, Peer { .. } | LayrCloud { .. }) {
        bail!("push digest is only defined for peer:// and layr:// remotes");
    }
    transport.ensure_serves_project(remote_name, &repo.project)?;
    let include_caches = effective_include_caches(&transport, &policy, None);
    let allowed_layers = compute_allowed_layers(&policy, None);
    let snapshot = read_push_snapshot(repo, &allowed_layers, include_caches, held_lines, &[], false)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(policy.url.as_bytes());
    hasher.update(&[0, u8::from(include_caches)]);
    for layer in &allowed_layers {
        hasher.update(layer.as_bytes());
        hasher.update(&[0]);
    }
    hasher.update(&negotiate::canonical_meta_bytes(&snapshot)?);
    Ok(hasher.finalize().to_hex().to_string())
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
    match sync_pull_inner(repo, remote_name, include_caches_override, None, fetch_only, true)? {
        (Pulled { report, .. }, _) => Ok(*report),
        (NotModified, label) => Ok(SyncReport::new(remote_name, label)),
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

/// [`sync_pull`] that sends `etag` to a `peer://` or `layr://` remote (`None` forces a full exchange).
pub fn sync_pull_if_changed(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
    etag: Option<&str>,
) -> Result<PullOutcome> {
    Ok(sync_pull_inner(repo, remote_name, include_caches_override, etag, false, false)?.0)
}

fn sync_pull_inner(
    repo: &Repo,
    remote_name: &str,
    include_caches_override: Option<bool>,
    explicit_etag: Option<&str>,
    fetch_only: bool,
    use_saved_cursor: bool,
) -> Result<(PullOutcome, &'static str)> {
    let (cfg, policy, transport) = resolve_remote_transport(repo, remote_name)?;
    let label = transport.label();
    let fetch_cache_meta = !transport.is_git() && include_caches_override.unwrap_or(policy.caches != CacheSyncPolicy::Never);
    let eager_cache_blobs = effective_include_caches(&transport, &policy, include_caches_override);
    match &transport {
        Git { url } => {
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
            Ok((Pulled { report: Box::new(report), etag: None }, label))
        }
        Peer { .. } | LayrCloud { .. } | S3 { .. } => {
            let allowed_layers = compute_allowed_layers(&policy, None);
            let layers_vec: Vec<_> = allowed_layers.iter().cloned().collect();
            let backend = ObjectBackend::connect(&transport, cfg.peer, policy.auth_token.clone())?;
            let caches_mode = if eager_cache_blobs {
                "eager"
            } else if fetch_cache_meta {
                "ondemand"
            } else {
                "never"
            };
            let _cur_lock = repo.lock_sync_cursors()?;
            let now = now_unix();
            let cur_hash = cursor_state_hash(repo, &policy.url, &allowed_layers, caches_mode)?;
            let saved = load_cursor(repo, remote_name, &policy.url)?;
            let no_pending = !repo.has_pending_git_refs()?;
            let saved_ok = no_pending
                && cur_hash.as_ref().is_some_and(|h| {
                    saved.as_ref().is_some_and(|s| s.state_hash == *h && now.saturating_sub(s.full_at) < CURSOR_FULL_SYNC_SECS)
                });
            let cursor_hydrated = saved_ok && (explicit_etag.is_some() || use_saved_cursor);
            let can_use_saved_etag = cursor_hydrated && saved.as_ref().is_some_and(|s| s.fetch_only == fetch_only);
            let req_etag = explicit_etag
                .filter(|_| no_pending)
                .map(str::to_string)
                .or_else(|| can_use_saved_etag.then(|| saved.as_ref().and_then(|s| s.etag.clone())).flatten());
            let have = if cursor_hydrated { build_have_oids(repo, &allowed_layers).unwrap_or_default() } else { vec![] };
            let (snap, etag) = match backend.get_meta_if_changed(
                &repo.project,
                remote_name,
                Some(&layers_vec),
                fetch_cache_meta,
                req_etag.as_deref(),
                &have,
            )? {
                MetaFetch::NotModified => return Ok((NotModified, label)),
                MetaFetch::Changed { snapshot, etag } => (snapshot, etag),
            };
            let snap_layers: HashSet<_> = snap.layers.iter().map(|l| l.name.as_str()).collect();
            let matched = layer_matcher(&snap, &allowed_layers);
            let in_scope =
                |k: &str| k.split_once('\0').is_some_and(|(l, _)| matched(l) && (l == MAIN_LAYER || snap_layers.contains(l)));
            let peer_backend = matches!(backend, ObjectBackend::Peer(_));
            let track_cursor = !fetch_only || peer_backend || saved.is_some();
            let mut cur = saved.unwrap_or_default();
            if track_cursor {
                save_cursor(repo, remote_name, &policy.url, &cur)?;
            }
            let prev_mirrors: BTreeMap<_, _> =
                cur.mirror_refs.iter().filter(|(k, _)| in_scope(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
            let (report, complete, outcome) = apply_pulled_snapshot(
                repo,
                remote_name,
                label,
                &snap,
                &allowed_layers,
                fetch_cache_meta,
                eager_cache_blobs,
                fetch_only,
                backend.clone(),
                cursor_hydrated && !snap.common.is_empty(),
                (!fetch_only).then_some(&prev_mirrors),
            )?;
            let mut git_err = None;
            if !fetch_only {
                if let Some(out) = outcome {
                    git_err = publish_pulled_git_refs(repo);
                    cur.mirror_refs.retain(|k, _| !in_scope(k));
                    cur.mirror_refs.extend(out.rec.kept);
                    if let Some((seq, op_id)) = out.sync_op {
                        let moved = out.rec.updated_keys.into_iter().chain(
                            out.created_mirrors.into_iter().chain(out.updated_mirrors).map(|(l, n, o)| (ref_key(&l, &n), o)),
                        );
                        cur.mirror_refs.extend(moved.map(|(k, o)| (k, (o, seq, op_id.clone()))));
                    }
                }
                if complete && !peer_backend {
                    let allowed_refs: Vec<_> = snap
                        .refs
                        .iter()
                        .filter(|r| matched(&r.layer) && (r.layer == MAIN_LAYER || snap_layers.contains(r.layer.as_str())))
                        .collect();
                    let prev = cur.synced_refs.clone();
                    cur.synced_refs.retain(|k, _| !in_scope(k));
                    for r in &allowed_refs {
                        let k = ref_key(&r.layer, &r.name);
                        if prev.get(&k) == Some(&r.target_oid)
                            || repo.get_ref(&r.layer, &r.name).ok().flatten().is_some_and(|loc| loc.target_oid == r.target_oid)
                        {
                            cur.synced_refs.insert(k, r.target_oid.clone());
                        }
                    }
                }
            }
            let clean_git = !repo.has_pending_git_refs()?;
            let reset = |cur| reset_cursor_hydration(repo, remote_name, &policy.url, cur);
            if let Some(err) = git_err {
                reset(cur)?;
                bail!("pull updated Layr metadata but failed to publish Git refs: {err}");
            }
            if !complete {
                if track_cursor {
                    reset(cur)?;
                }
            } else if peer_backend {
                if let Ok(Some(state_hash)) = cursor_state_hash(repo, &policy.url, &allowed_layers, caches_mode) {
                    (cur.etag, cur.state_hash, cur.full_at, cur.fetch_only) =
                        (etag.clone(), state_hash, if cursor_hydrated { cur.full_at } else { now }, fetch_only);
                    save_cursor(repo, remote_name, &policy.url, &cur)?;
                } else if !fetch_only {
                    reset(cur)?;
                }
            } else if !fetch_only {
                save_cursor(repo, remote_name, &policy.url, &cur)?;
            }
            let reusable_etag = (complete && clean_git).then_some(etag).flatten();
            Ok((Pulled { report: Box::new(report), etag: reusable_etag }, label))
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
    let clone_guard = CloneProjectGuard::reserve(home, project)?;
    let cfg = GlobalConfig::load_or_init(home)?;
    let policy = if let Some(url) = remote_url_opt {
        let mut p = RemotePolicyConfig { url: url.to_string(), priority, layers: vec!["*".into()], ..Default::default() };
        inherit_credentials(&mut p, cfg.remotes.get(remote_name));
        p
    } else {
        cfg.remotes.get(remote_name).cloned().ok_or_else(|| anyhow!("remote '{remote_name}' not configured"))?
    };
    let transport = RemoteTransport::parse(&policy.url)?;
    transport.ensure_serves_project(remote_name, project)?;
    if matches!(transport, Git { .. }) {
        bail!("--lazy zero-blob clone requires a peer://, layr://, or s3:// remote (git:// transfers packs)");
    }
    let allowed_layers = compute_allowed_layers(&policy, None);
    let backend = ObjectBackend::connect(&transport, cfg.peer.clone(), policy.auth_token.clone())?;
    let snap = match backend.get_meta_if_changed(project, remote_name, None, true, None, &[])? {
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

    let filtered = filter_snapshot_by_layers(&snap, &allowed_layers, true, None);
    let full_req = snapshot_to_push_req(filtered);
    let empty_mirrors = BTreeMap::new();
    let outcome = apply_project_meta_reconcile(
        &repo,
        &full_req,
        None,
        &format!("clone from {remote_name}"),
        true,
        true,
        Some(&empty_mirrors),
    )
    .map_err(|e| anyhow!("apply metadata during lazy clone: {}", e.message))?;
    let applied = outcome.resp;
    let mut cur = SyncCursor::default();
    if let Some((seq, op_id)) = outcome.sync_op {
        for (layer, name, oid) in outcome.created_mirrors {
            cur.mirror_refs.insert(ref_key(&layer, &name), (oid, seq, op_id.clone()));
        }
    }
    if !cur.mirror_refs.is_empty() {
        save_cursor(&repo, remote_name, &policy.url, &cur)?;
    }

    // Point `main` line heads at the fetched remote refs WITHOUT downloading or materializing blobs!
    let main_oid = repo.get_ref("main", "refs/heads/main")?.map(|r| r.target_oid);
    let mut layer_heads = BTreeMap::new();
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
            params![to_string(&layer_heads)?],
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
        delta: false,
        git_hash_algo: snap.git_hash_algo,
    }
}

fn snapshot_layer_vis(repo: &Repo, snap: &ProjectMetaSnapshot) -> BTreeMap<String, LayerVisibility> {
    let mut vis: BTreeMap<_, _> = repo.list_layers().unwrap_or_default().into_iter().map(|l| (l.name, l.visibility)).collect();
    for l in &snap.layers {
        vis.entry(l.name.clone()).or_insert_with(|| l.visibility.clone());
    }
    vis
}

pub(crate) fn infer_and_validate_git_algo(
    declared: Option<&str>,
    layer_vis: &BTreeMap<String, LayerVisibility>,
    commits: &[WireCommitRecord],
    refs: &[RefRecord],
    expected_main_oid: Option<&str>,
) -> std::result::Result<Option<GitHashAlgo>, String> {
    let mut algo = match declared {
        Some(s) => Some(GitHashAlgo::from_str_opt(s).ok_or_else(|| format!("unsupported git_hash_algo '{s}'"))?),
        None => None,
    };
    let mut note = |hex: &str, ctx: &str| -> std::result::Result<(), String> {
        let oid = parse_oid(hex).map_err(|_| format!("invalid Git OID '{hex}' in {ctx}"))?;
        if let Some(prev) = algo
            && prev != oid.algo()
        {
            return Err(format!("mixed Git hash algorithms ({prev} vs {}) in {ctx}", oid.algo()));
        }
        algo = Some(oid.algo());
        Ok(())
    };
    let is_git_layer = |layer: &str| layer == MAIN_LAYER || layer_vis.get(layer).is_some_and(LayerVisibility::is_git_backed);
    if let Some(exp) = expected_main_oid {
        note(exp, "expected_main_oid")?;
    }
    for c in commits {
        if is_git_layer(&c.layer) {
            note(&c.oid, &format!("commit '{}' on layer '{}'", c.oid, c.layer))?;
            note(&c.tree_id, &format!("tree '{}' on layer '{}'", c.tree_id, c.layer))?;
            for p in &c.parents {
                note(p, &format!("parent '{p}' of commit '{}'", c.oid))?;
            }
        }
        if let Some(ref b) = c.on_base {
            note(b, &format!("on_base '{b}' of commit '{}'", c.oid))?;
        }
    }
    for r in refs {
        if is_git_layer(&r.layer) {
            note(&r.target_oid, &format!("ref '{}' on layer '{}'", r.name, r.layer))?;
        }
    }
    Ok(algo)
}

fn ensure_snapshot_matches_repo_algo(repo: &Repo, snap: &ProjectMetaSnapshot, remote_name: &str) -> Result<()> {
    let vis = snapshot_layer_vis(repo, snap);
    let remote_algo = infer_and_validate_git_algo(snap.git_hash_algo.as_deref(), &vis, &snap.commits, &snap.refs, None)
        .map_err(|e| anyhow!("invalid metadata on remote '{remote_name}': {e}"))?;
    if let Some(ra) = remote_algo
        && ra != repo.git_hash_algo()
    {
        bail!(
            "refusing to mix Git hash algorithms: project '{}' uses Git {}, remote '{remote_name}' uses Git {ra}",
            repo.project,
            repo.git_hash_algo()
        );
    }
    Ok(())
}

fn main_head_ref(snap: &ProjectMetaSnapshot) -> Option<&RefRecord> {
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
        .filter(|l| !allowed_layers.contains(&l.name) && !(allow_all && l.visibility != LayerVisibility::Git))
        .map(|l| l.name)
        .collect())
}

fn layer_matcher<'a>(snap: &'a ProjectMetaSnapshot, allowed: &'a BTreeSet<String>) -> impl Fn(&str) -> bool + 'a {
    let allow_all = allowed.contains("*");
    let wild: HashSet<_> = snap.layers.iter().filter(|l| l.visibility != LayerVisibility::Git).map(|l| l.name.as_str()).collect();
    move |l: &str| allowed.contains(l) || (allow_all && (l == MAIN_LAYER || wild.contains(l)))
}

fn publish_pulled_git_refs(repo: &Repo) -> Option<String> {
    let (_, pending) = match repo.load_git_ref_state() {
        Ok(s) => s,
        Err(e) => return Some(format!("{e:#}")),
    };
    if pending.is_empty() {
        return None;
    }
    let (mut names, mut removed, mut exp) = (vec![], vec![], HashMap::new());
    for (n, o) in &pending {
        match repo.get_ref(MAIN_LAYER, n) {
            Ok(Some(r)) => {
                if parse_oid(&r.target_oid).is_ok_and(|oid| repo.pool.has_git(&oid)) {
                    names.push(n.as_str());
                    exp.insert(n.as_str(), o.as_str());
                }
            }
            Ok(None) => removed.push((n.clone(), HashSet::from([o.clone()]))),
            Err(e) => return Some(format!("{e:#}")),
        }
    }
    if names.is_empty() && removed.is_empty() {
        return None;
    }
    match repo.sync_common_refs_checked(&names, &removed, &exp) {
        Ok(res) => res.err,
        Err(e) => Some(format!("{e:#}")),
    }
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
    cursor_hydrated: bool,
    prev_mirrors: Option<&BTreeMap<String, (String, i64, String)>>,
) -> Result<(SyncReport, bool, Option<ApplyMetaOutcome>)> {
    let known_commits: Option<HashSet<String>> = (!snap.common.is_empty()).then(|| {
        let ok = layer_matcher(snap, allowed_layers);
        repo.db
            .read(|c| {
                Ok(c.prepare("SELECT oid, layer FROM commits")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<(String, String)>>>()?)
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, l)| ok(l))
            .map(|(o, _)| o)
            .collect()
    });
    let mut filtered_snap = filter_snapshot_by_layers(snap, allowed_layers, fetch_cache_meta, known_commits.as_ref());
    if fetch_only {
        filtered_snap.refs.retain(|r| !r.name.starts_with("refs/remotes/"));
        for r in &mut filtered_snap.refs {
            if r.layer == MAIN_LAYER
                && let Some(b) = r.name.strip_prefix("refs/heads/")
            {
                r.name = format!("refs/remotes/{remote_name}/{b}");
            } else if let Some(rest) = r.name.strip_prefix(&format!("refs/layers/{}/heads/", r.layer)) {
                r.name = format!("refs/layers/{}/remotes/{remote_name}/{rest}", r.layer);
            }
        }
    }
    let vis = snapshot_layer_vis(repo, &filtered_snap);
    if let Some(incoming_algo) = infer_and_validate_git_algo(
        filtered_snap.git_hash_algo.as_deref(),
        &vis,
        &filtered_snap.commits,
        &filtered_snap.refs,
        None,
    )
    .map_err(|e| anyhow!("invalid Git metadata on {transport_label} pull from '{remote_name}': {e}"))?
    {
        repo.configure_git_hash_algo(incoming_algo)
            .with_context(|| format!("configure Git {incoming_algo} on {transport_label} pull from '{remote_name}'"))?;
    }
    let keys_before: BTreeMap<_, _> = repo.layer_keys().unwrap_or_default().into_iter().map(|(l, k)| (l, k.key_id())).collect();
    let layer_only = ProjectPushRequest { layers: filtered_snap.layers.clone(), ..Default::default() };
    apply_project_meta_checked(repo, &layer_only, None, &format!("pull from {remote_name}"))
        .map_err(|e| anyhow!("apply layers on {transport_label} pull: {}", e.message))?;
    let newly_unlocked: HashSet<_> = repo
        .layer_keys()
        .unwrap_or_default()
        .into_iter()
        .filter(|(l, k)| keys_before.get(l).is_none_or(|prev| prev != &k.key_id()))
        .map(|(l, _)| l)
        .collect();

    let gc_barrier = repo.pool.lock_gc_shared()?;
    let objects =
        pull_missing_objects_parallel(repo, &filtered_snap, eager_cache_blobs, backend, cursor_hydrated, &newly_unlocked)?;

    let complete = objects.missing == 0;
    let outcome = apply_project_meta_reconcile(
        repo,
        &snapshot_to_push_req(filtered_snap),
        None,
        &format!("pull from {remote_name}"),
        false,
        false,
        prev_mirrors,
    )
    .map_err(|e| anyhow!("apply metadata on {transport_label} pull: {}", e.message))?;
    drop(gc_barrier);

    Ok((
        SyncReport {
            transferred_blobs: objects.blobs,
            transferred_git: objects.git,
            skipped_existing_objects: objects.skipped,
            synced_commits: outcome.resp.accepted_commits,
            synced_refs: outcome.resp.accepted_refs,
            synced_caches: outcome.resp.accepted_caches,
            ..SyncReport::new(remote_name, transport_label)
        },
        complete,
        prev_mirrors.map(|_| outcome),
    ))
}

pub fn compute_allowed_layers(policy: &RemotePolicyConfig, explicit: Option<&[String]>) -> BTreeSet<String> {
    let allowed: BTreeSet<_> = if policy.layers.is_empty() {
        ["main".to_string()].into_iter().collect()
    } else {
        policy.layers.iter().cloned().collect()
    };
    match explicit {
        Some(req) => {
            let req_set: BTreeSet<_> = req.iter().cloned().collect();
            if allowed.contains("*") { req_set } else { allowed.intersection(&req_set).cloned().collect() }
        }
        None => allowed,
    }
}

fn filter_snapshot_by_layers(
    snap: &ProjectMetaSnapshot,
    allowed: &BTreeSet<String>,
    include_caches: bool,
    known_commits: Option<&HashSet<String>>,
) -> ProjectMetaSnapshot {
    let ok = layer_matcher(snap, allowed);
    let mut filtered = ProjectMetaSnapshot {
        project: snap.project.clone(),
        layers: snap.layers.iter().filter(|l| ok(&l.name)).cloned().collect(),
        refs: snap.refs.iter().filter(|r| ok(&r.layer)).cloned().collect(),
        commits: snap.commits.iter().filter(|c| ok(&c.layer)).cloned().collect(),
        cache_entries: if include_caches { snap.cache_entries.clone() } else { vec![] },
        action_cache: if include_caches { snap.action_cache.clone() } else { vec![] },
        changes: snap.changes.clone(),
        attachments: snap.attachments.clone(),
        common: snap.common.clone(),
        git_hash_algo: snap.git_hash_algo.clone(),
    };
    let disallowed_ref_names: HashSet<_> = snap.refs.iter().filter(|r| !ok(&r.layer)).map(|r| r.name.clone()).collect();
    filter_attachments_to_snapshot_with_known(&mut filtered, Some(allowed), &disallowed_ref_names, known_commits);
    filtered
}

pub(crate) fn max_signed_epoch(l: &LayerRecord) -> u64 {
    l.wrapped_keys.iter().filter(|w| w.is_signed()).map(|w| w.key_epoch).max().unwrap_or(0)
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
    let mut existing_oids: HashSet<_> = existing.map_or_default(|e| e.commits.iter().map(|c| c.oid.as_str()).collect());
    if let Some(ex) = existing
        && !ex.common.is_empty()
    {
        let roots: HashSet<_> = ex.common.iter().map(String::as_str).collect();
        existing_oids.extend(negotiate::commit_ancestry(&snapshot.commits, &roots));
    }
    let mut omit_layers = HashSet::new();
    for l in &snapshot.layers {
        if !l.visibility.is_encrypted() {
            continue;
        }
        let rem_l = existing.and_then(|e| e.layers.iter().find(|r| r.name == l.name));
        let new_commits: Vec<_> =
            snapshot.commits.iter().filter(|c| c.layer == l.name && !existing_oids.contains(c.oid.as_str())).collect();
        let local_key = local_keys.get(&l.name);
        let required_key = match rem_l {
            None => local_key.cloned(),
            Some(rem_l) => {
                let rem_signed = rem_l.wrapped_keys.iter().any(WrappedLayerKey::is_signed);
                let rem_key = rem_l
                    .wrapped_keys
                    .iter()
                    .find(|w| w.peer_id == my_id)
                    .and_then(|wk| unwrap_layer_key(wk, &l.name, &my_sec).ok());
                if rem_signed {
                    if max_signed_epoch(l) > max_signed_epoch(rem_l) {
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
                } else if l.wrapped_keys.iter().any(WrappedLayerKey::is_signed) {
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
                let stale = || {
                    anyhow!(
                        "refusing to push private layer '{}' commit '{}' sealed under retired/stale key {hint}",
                        l.name,
                        short_oid(&c.oid)
                    )
                };
                repo.pool.get_private_object(&rk, &l.name, "commit", &cid).map_err(|_| stale())?;
                let tree_raw = repo.pool.get_private_object(&rk, &l.name, "tree", &tid).map_err(|_| stale())?;
                for oid in Tree::decode(&tree_raw)?.entries.values().filter_map(|e| e.object_id) {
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

#[cfg(test)]
pub(crate) use crate::s3_sigv4::merge_meta_snapshots;
#[cfg(test)]
pub(crate) use crate::s3_sigv4::prune_meta_snapshot_caches;

/// A client of a throwaway HTTP/1.1 peer that answers each `"<METHOD> <path>"` and body with `respond`.
#[cfg(test)]
pub(crate) fn mock_peer(respond: impl Fn(&str, &[u8]) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Arc<PeerClient> {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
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
mod git_url_tests {
    use super::{ProjectMetaSnapshot, RemoteTransport, hold_line_refs};
    use std::collections::BTreeSet;

    #[test]
    fn project_scoped_remote_must_name_this_project() {
        let scoped = |url: &str| match RemoteTransport::parse(url).unwrap() {
            RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                crate::http_client::parse_cloud_scope_url(&base_url, "x").map(|s| s.map(|(_, p, _)| p))
            }
            _ => Ok(None),
        };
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
        super::prune_meta_snapshot_caches(&mut base, 1, None);
        assert_eq!(base.cache_entries.len(), 1);
        assert_eq!(base.cache_entries[0].commit_oid, "c1");
    }

    #[test]
    fn s3_url_and_project_validation_rejects_local_dir_and_traversal() {
        assert!(RemoteTransport::parse("s3://bucket/prefix?local_dir=/tmp/evil").is_err());
        assert!(RemoteTransport::parse("s3://bucket/../escape").is_err());
        assert!(RemoteTransport::parse("s3://-bad/prefix").is_err());
        assert!(RemoteTransport::parse("s3://bucket/ok/prefix").is_ok());
        let tr = RemoteTransport::parse("s3+file:///tmp/layr-s3-sec-test").unwrap();
        let store = crate::S3Store::from_transport(&tr, None).unwrap();
        assert!(store.get_project_meta_with_etag("../other").is_err());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let home = std::env::temp_dir().join(format!("layr-peer-proj-{}", rand::random::<u64>()));
        let cfg = layr_core::GlobalConfig::load_or_init(&home).unwrap();
        let client = crate::PeerClient::new("http://127.0.0.1:9", cfg.peer).unwrap();
        assert!(rt.block_on(client.get_project_meta("../other", None, false)).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }
}
