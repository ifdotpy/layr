//! Phase 2: Zero-Docker OCI image composition (`layr image compose`) directly into chunked
//! EROFS v1 CAS trees + 2 KiB OCI v1.1 manifest publishing to ECR / OCI registries.
//!
//! Composes one or more directories or tar layers into a single 64 KiB chunked EROFS image,
//! pushes only new chunks to `layr-peer` / S3, and publishes a tiny OCI manifest carrying
//! `containerd.io/snapshot/layr.*` annotations so `layr-snapshotter` on EKS AL2023 mounts
//! the rootfs via lazy-paged NBD+EROFS in `<50 ms` without downloading multi-GB tarballs.

use crate::erofs::{build_erofs_tree_to_pool, DEFAULT_IMAGE_CHUNK_SIZE};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use layr_core::{now_unix, GlobalConfig};
use layr_net::{PeerClient, RemoteTransport};
use layr_objects::{ObjectId, ObjectPool, Tree};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub const ANNO_LAYR_TREE_ID: &str = "containerd.io/snapshot/layr.tree_id";
pub const ANNO_LAYR_PROJECT: &str = "containerd.io/snapshot/layr.project";
pub const ANNO_LAYR_PEER: &str = "containerd.io/snapshot/layr.peer";
pub const ANNO_LAYR_S3: &str = "containerd.io/snapshot/layr.s3";
pub const ANNO_LAYR_TOTAL_BYTES: &str = "containerd.io/snapshot/layr.total_bytes";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageComposeSpec {
    pub layers: Vec<PathBuf>,
    pub project: String,
    pub arch: String,
    pub os: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    pub user: String,
    pub peer_url: Option<String>,
    pub s3_url: Option<String>,
    pub oci_ref: Option<String>,
    pub oci_auth_token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageComposeReport {
    pub tree_id: String,
    pub total_bytes: u64,
    pub file_count: u64,
    pub chunk_count: usize,
    pub chunks_pushed: usize,
    pub oci_manifest_digest: Option<String>,
    pub oci_ref: Option<String>,
    pub compose_ms: u64,
    pub push_ms: u64,
}

/// Compose `spec.layers` (directories or `.tar`/`.tar.gz` archives) into a single EROFS v1
/// chunked CAS image, push chunks to `layr-peer`, and optionally publish a 2 KiB OCI v1.1
/// manifest to ECR/OCI registry.
pub fn compose_and_publish_image(
    layr_home: &Path,
    pool: &ObjectPool,
    spec: &ImageComposeSpec,
) -> Result<ImageComposeReport> {
    let t0 = Instant::now();
    if spec.layers.is_empty() {
        bail!("at least one --layer directory or tar archive is required");
    }

    // If a single directory is provided, compile EROFS directly with zero temp copy!
    let temp_stage: Option<PathBuf>;
    let root_dir: PathBuf = if spec.layers.len() == 1 && spec.layers[0].is_dir() {
        temp_stage = None;
        spec.layers[0].clone()
    } else {
        let stage = std::env::temp_dir().join(format!(
            "layr-img-compose-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage)?;
        for layer in &spec.layers {
            if layer.is_dir() {
                copy_dir_merge(layer, &stage)?;
            } else if layer.is_file() {
                let status = Command::new("tar")
                    .args(["-xf"])
                    .arg(layer)
                    .arg("-C")
                    .arg(&stage)
                    .status()
                    .with_context(|| format!("extract layer {}", layer.display()))?;
                if !status.success() {
                    bail!("tar extract failed for {}", layer.display());
                }
            } else {
                bail!("layer path does not exist: {}", layer.display());
            }
        }
        temp_stage = Some(stage.clone());
        stage
    };

    let baseline = now_unix().saturating_sub(2).max(1);
    let build_res = build_erofs_tree_to_pool(
        &root_dir,
        baseline,
        0,
        0,
        DEFAULT_IMAGE_CHUNK_SIZE,
        None,
        pool,
    );
    if let Some(st) = temp_stage {
        let _ = fs::remove_dir_all(st);
    }
    let rep = build_res?;
    let compose_ms = t0.elapsed().as_millis() as u64;

    let t_push = Instant::now();
    let mut chunks_pushed = 0usize;
    if let Some(ref peer_url) = spec.peer_url {
        chunks_pushed = push_tree_closure_to_peer(layr_home, pool, peer_url, rep.tree_id)?;
    }

    let oci_manifest_digest = if let Some(ref oci_ref) = spec.oci_ref {
        let digest = push_layr_oci_manifest(
            oci_ref,
            spec,
            &rep.tree_id.to_hex(),
            rep.manifest.total_bytes,
        )?;
        Some(digest)
    } else {
        None
    };
    let push_ms = t_push.elapsed().as_millis() as u64;

    Ok(ImageComposeReport {
        tree_id: rep.tree_id.to_hex(),
        total_bytes: rep.manifest.total_bytes,
        file_count: rep.manifest.file_count,
        chunk_count: rep.chunk_count,
        chunks_pushed,
        oci_manifest_digest,
        oci_ref: spec.oci_ref.clone(),
        compose_ms,
        push_ms,
    })
}

fn copy_dir_merge(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let target = fs::read_link(&sp)?;
            let _ = fs::remove_file(&dp);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dp)?;
        } else if ft.is_dir() {
            fs::create_dir_all(&dp)?;
            copy_dir_merge(&sp, &dp)?;
        } else if ft.is_file() {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

fn push_tree_closure_to_peer(
    layr_home: &Path,
    pool: &ObjectPool,
    peer_url: &str,
    tree_id: ObjectId,
) -> Result<usize> {
    let gcfg = GlobalConfig::load_or_init(layr_home)?;
    let (RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url }) =
        RemoteTransport::parse(peer_url)?
    else {
        bail!("image peer push requires peer:// or layr:// remote");
    };
    let tok = gcfg
        .remotes
        .values()
        .find(|r| r.url == peer_url)
        .and_then(|r| r.auth_token.clone())
        .or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
    let client = PeerClient::new(base_url, gcfg.peer)?.with_bearer_token(tok);

    let mut all_ids = HashSet::new();
    all_ids.insert(tree_id);
    let tree = Tree::decode(&pool.get_blob(&tree_id)?)?;
    for te in tree.entries.values() {
        if let Some(oid) = te.object_id {
            pool.collect_blob_closure(&oid, &mut all_ids)?;
        }
    }
    let id_list: Vec<ObjectId> = all_ids.into_iter().collect();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let pushed = rt.block_on(async move {
        let mut count = 0usize;
        for chunk in id_list.chunks(64) {
            let mut items: Vec<(u8, String, Vec<u8>)> = Vec::with_capacity(chunk.len());
            for oid in chunk {
                if let Ok(frame) = pool.get_blob_raw_frame(oid) {
                    items.push((layr_net::protocol::BATCH_KIND_BLOB, oid.to_hex(), frame));
                }
            }
            if !items.is_empty() {
                let n = items.len();
                client.batch_put(&items).await?;
                count += n;
            }
        }
        Ok::<usize, anyhow::Error>(count)
    })?;
    Ok(pushed)
}

/// Build a tiny valid empty gzipped tar layer (~120 bytes) + OCI config + 2 KiB OCI v1.1 manifest
/// carrying `containerd.io/snapshot/layr.*` annotations, and push to any OCI registry (incl. ECR).
pub fn build_layr_oci_artifacts(
    spec: &ImageComposeSpec,
    tree_id: &str,
    total_bytes: u64,
) -> Result<(Vec<u8>, String, Vec<u8>, String, Vec<u8>, String)> {
    // 1. Minimal valid empty tar (1024 zero bytes) gzipped (~45 bytes)
    let empty_tar = vec![0u8; 1024];
    let diff_id = format!("sha256:{}", hex::encode(Sha256::digest(&empty_tar)));
    let mut gz_enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz_enc, &empty_tar)?;
    let layer_gz = gz_enc.finish()?;
    let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_gz)));

    // 2. Standard OCI image config JSON
    let mut config_obj = serde_json::json!({
        "architecture": spec.arch,
        "os": spec.os,
        "config": {
            "Env": if spec.env.is_empty() { vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()] } else { spec.env.clone() },
            "WorkingDir": spec.workdir,
            "User": spec.user,
        },
        "rootfs": {
            "type": "layers",
            "diff_ids": [diff_id]
        }
    });
    if !spec.entrypoint.is_empty() {
        config_obj["config"]["Entrypoint"] = serde_json::json!(spec.entrypoint);
    }
    if !spec.cmd.is_empty() {
        config_obj["config"]["Cmd"] = serde_json::json!(spec.cmd);
    }
    let config_bytes = serde_json::to_vec(&config_obj)?;
    let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));

    // 3. OCI v1.1 manifest with `containerd.io/snapshot/layr.*` layer annotations
    let mut annos: BTreeMap<String, String> = BTreeMap::new();
    annos.insert(ANNO_LAYR_TREE_ID.to_string(), tree_id.to_string());
    annos.insert(ANNO_LAYR_PROJECT.to_string(), spec.project.clone());
    annos.insert(ANNO_LAYR_TOTAL_BYTES.to_string(), total_bytes.to_string());
    if let Some(ref p) = spec.peer_url {
        annos.insert(ANNO_LAYR_PEER.to_string(), p.clone());
    }
    if let Some(ref s) = spec.s3_url {
        annos.insert(ANNO_LAYR_S3.to_string(), s.clone());
    }

    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_digest,
            "size": config_bytes.len(),
        },
        "layers": [
            {
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer_gz.len(),
                "annotations": annos,
            }
        ],
        "annotations": annos,
    });
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let manifest_digest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest_bytes)));
    Ok((
        layer_gz,
        layer_digest,
        config_bytes,
        config_digest,
        manifest_bytes,
        manifest_digest,
    ))
}

fn push_layr_oci_manifest(
    oci_ref: &str,
    spec: &ImageComposeSpec,
    tree_id: &str,
    total_bytes: u64,
) -> Result<String> {
    // Parse `<registry>/<repo>:<tag>`
    let (host, rest) = oci_ref
        .split_once('/')
        .ok_or_else(|| anyhow!("OCI ref must be <registry>/<repo>:<tag>, got '{oci_ref}'"))?;
    let (repo, tag) = rest
        .rsplit_once(':')
        .unwrap_or((rest, "latest"));
    let scheme = if host.starts_with("127.0.0.1") || host.starts_with("localhost") {
        "http"
    } else {
        "https"
    };
    let base = format!("{scheme}://{host}");

    let (layer_gz, layer_digest, config_bytes, config_digest, manifest_bytes, manifest_digest) =
        build_layr_oci_artifacts(spec, tree_id, total_bytes)?;

    let auth_header = resolve_oci_auth_header(host, spec.oci_auth_token.as_deref())?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()?;

    upload_oci_blob(&client, &base, repo, &layer_digest, &layer_gz, auth_header.as_deref())?;
    upload_oci_blob(&client, &base, repo, &config_digest, &config_bytes, auth_header.as_deref())?;

    let manifest_url = format!("{base}/v2/{repo}/manifests/{tag}");
    let mut req = client
        .put(&manifest_url)
        .header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
        .body(manifest_bytes);
    if let Some(ref auth) = auth_header {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().with_context(|| format!("PUT {manifest_url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        bail!("OCI manifest push failed ({status}): {body}");
    }
    Ok(manifest_digest)
}

fn upload_oci_blob(
    client: &reqwest::blocking::Client,
    base: &str,
    repo: &str,
    digest: &str,
    data: &[u8],
    auth: Option<&str>,
) -> Result<()> {
    let head_url = format!("{base}/v2/{repo}/blobs/{digest}");
    let mut hreq = client.head(&head_url);
    if let Some(a) = auth {
        hreq = hreq.header("Authorization", a);
    }
    if let Ok(r) = hreq.send() {
        if r.status().is_success() {
            return Ok(());
        }
    }

    let start_url = format!("{base}/v2/{repo}/blobs/uploads/");
    let mut sreq = client.post(&start_url);
    if let Some(a) = auth {
        sreq = sreq.header("Authorization", a);
    }
    let sresp = sreq.send().with_context(|| format!("POST {start_url}"))?;
    if !sresp.status().is_success() {
        let st = sresp.status();
        let body = sresp.text().unwrap_or_default();
        bail!("OCI upload init failed ({st}): {body}");
    }
    let loc = sresp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("OCI upload init response missing Location header"))?
        .to_string();
    let put_url = if loc.starts_with("http://") || loc.starts_with("https://") {
        if loc.contains('?') {
            format!("{loc}&digest={digest}")
        } else {
            format!("{loc}?digest={digest}")
        }
    } else if loc.contains('?') {
        format!("{base}{loc}&digest={digest}")
    } else {
        format!("{base}{loc}?digest={digest}")
    };
    let mut preq = client
        .put(&put_url)
        .header("Content-Type", "application/octet-stream")
        .body(data.to_vec());
    if let Some(a) = auth {
        preq = preq.header("Authorization", a);
    }
    let presp = preq.send().with_context(|| format!("PUT {put_url}"))?;
    if !presp.status().is_success() {
        let st = presp.status();
        let body = presp.text().unwrap_or_default();
        bail!("OCI blob PUT failed ({st}): {body}");
    }
    Ok(())
}

fn resolve_oci_auth_header(host: &str, explicit_token: Option<&str>) -> Result<Option<String>> {
    if let Some(tok) = explicit_token {
        if tok.starts_with("Basic ") || tok.starts_with("Bearer ") {
            return Ok(Some(tok.to_string()));
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("AWS:{tok}"));
        return Ok(Some(format!("Basic {encoded}")));
    }
    if let Ok(tok) = std::env::var("LAYR_OCI_TOKEN") {
        if !tok.is_empty() {
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("AWS:{tok}"));
            return Ok(Some(format!("Basic {encoded}")));
        }
    }
    // Auto-fetch ECR auth token if host matches `<acct>.dkr.ecr.<region>.amazonaws.com`
    if host.contains(".dkr.ecr.") && host.ends_with(".amazonaws.com") {
        let parts: Vec<&str> = host.split('.').collect();
        if parts.len() >= 6 {
            let region = parts[3];
            let out = Command::new("aws")
                .args(["ecr", "get-login-password", "--region", region])
                .output();
            if let Ok(o) = out {
                if o.status.success() {
                    let pw = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    if !pw.is_empty() {
                        let encoded =
                            base64::engine::general_purpose::STANDARD.encode(format!("AWS:{pw}"));
                        return Ok(Some(format!("Basic {encoded}")));
                    }
                }
            }
        }
    }
    Ok(None)
}
