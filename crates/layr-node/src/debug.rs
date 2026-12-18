//! Phase 3B: Instant Crash-State Snapshots (`layr debug freeze` & `layr debug restore`).
//!
//! Captures a failing pod's exact writable NVMe overlay upperdir (via `layr-node-daemon` `/v1/freeze`)
//! and/or a workspace artifact/log directory into a chunked EROFS CAS tree + Ed25519-signed
//! `DebugSnapshotManifest`, returning a single 32-byte `state_id`. Any developer or agent can then
//! run `layr debug restore <state_id> --out <dir>` to materialize the exact failed state in `<2s`.

use crate::block_store::{BlockBackend, ChunkStats, ChunkedBlockDevice, RemoteChunkFetcher};
use crate::client::{node_freeze, node_mount};
use crate::daemon::{FreezeRequest, MountRequest};
use crate::erofs::{
    build_mapped_tree, extract_erofs_bytes, BlockImageManifest, DEFAULT_IMAGE_CHUNK_SIZE,
    IMAGE_ENTRY_EROFS, IMAGE_ENTRY_MANIFEST,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, verify_peer_signature, GlobalConfig};
use layr_net::{PeerClient, RemoteTransport};
use layr_objects::{ObjectId, ObjectPool, Tree};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugFreezeSpec {
    pub project: String,
    pub pod_id: Option<String>,
    pub node_socket: Option<PathBuf>,
    pub capture_dir: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub notes: Option<String>,
    pub remote_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugSnapshotBody {
    pub schema: u32,
    pub project: String,
    pub pod_id: Option<String>,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub git_head: Option<String>,
    pub notes: Option<String>,
    /// Frozen pod overlay upperdir EROFS Tree ID (when frozen from `layr-node-daemon`).
    pub overlay_tree_id: Option<String>,
    /// Captured directory/logs EROFS Tree ID (when `--dir` is provided).
    pub capture_tree_id: Option<String>,
    pub total_bytes: u64,
    pub file_count: u64,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugSnapshotManifest {
    pub body: DebugSnapshotBody,
    pub signer_peer_id: String,
    pub signer_pub_b64: String,
    pub signature: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugFreezeReport {
    pub state_id: String,
    pub overlay_tree_id: Option<String>,
    pub capture_tree_id: Option<String>,
    pub total_bytes: u64,
    pub file_count: u64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugRestoreReport {
    pub state_id: String,
    pub out_dir: String,
    pub signature_verified: bool,
    pub mounted_path: Option<String>,
    pub extracted_files: u64,
    pub elapsed_ms: u64,
    pub metadata: DebugSnapshotBody,
}

pub fn debug_freeze(home: &Path, pool: &ObjectPool, spec: &DebugFreezeSpec) -> Result<DebugFreezeReport> {
    debug_freeze_with_managed(home, pool, spec, &BTreeMap::new())
}

pub fn debug_freeze_with_managed(
    layr_home: &Path, pool: &ObjectPool, spec: &DebugFreezeSpec, managed: &BTreeMap<PathBuf, (PathBuf, i64)>,
) -> Result<DebugFreezeReport> {
    let t0 = Instant::now();
    let cfg = GlobalConfig::load_or_init(layr_home)?;

    let mut overlay_tree_id: Option<String> = None;
    let mut capture_tree_id: Option<String> = None;
    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;

    // 1. If a live pod overlay exists on `layr-node-daemon`, freeze its NVMe upperdir!
    if let (Some(sock), Some(pod_id)) = (&spec.node_socket, &spec.pod_id) {
        if sock.exists() {
            let frep = node_freeze(
                sock,
                &FreezeRequest {
                    project: spec.project.clone(),
                    pod_id: pod_id.clone(),
                    remote_url: spec.remote_url.clone(),
                    push_to_peer: spec.remote_url.is_some(),
                },
            )
            .with_context(|| format!("freeze pod overlay '{pod_id}'"))?;
            overlay_tree_id = Some(frep.state_id);
            total_bytes += frep.bytes;
            file_count += frep.files;
        }
    }

    // 2. If `--dir` was passed, compile it directly into a chunked EROFS tree and push delta chunks.
    if let Some(ref dir) = spec.capture_dir {
        if !dir.is_dir() {
            bail!("--dir does not exist or is not a directory: {}", dir.display());
        }
        let baseline = now_unix().saturating_sub(2).max(1);
        let rep = build_mapped_tree(dir, baseline, 0, 0, DEFAULT_IMAGE_CHUNK_SIZE, None, None, managed, pool)?;
        capture_tree_id = Some(rep.tree_id.to_hex());
        total_bytes += rep.manifest.total_bytes;
        file_count += rep.manifest.file_count;

        if let Some(ref remote_url) = spec.remote_url {
            push_tree_closure_to_peer(pool, &rep.tree_id, remote_url, &cfg)?;
        }
    }

    let git_head = spec.workspace.as_deref().and_then(|w| {
        Command::new("git")
            .arg("-C")
            .arg(w)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    });

    let body = DebugSnapshotBody {
        schema: 1,
        project: spec.project.clone(),
        pod_id: spec.pod_id.clone(),
        command: spec.command.clone(),
        exit_code: spec.exit_code,
        git_head,
        notes: spec.notes.clone(),
        overlay_tree_id: overlay_tree_id.clone(),
        capture_tree_id: capture_tree_id.clone(),
        total_bytes,
        file_count,
        created_at: now_unix(),
    };

    let canonical = serde_json::to_vec(&body)?;
    let signature = cfg.peer.sign_bytes(&canonical)?;
    let manifest = DebugSnapshotManifest {
        body,
        signer_peer_id: cfg.peer.id.clone(),
        signer_pub_b64: cfg.peer.sign_public_b64.clone(),
        signature,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let state_oid = pool.put_blob(&manifest_bytes)?;
    let state_id = state_oid.to_hex();

    // Also persist locally and in `layr-cache-0` action cache for 1-command lookup by `state_id`.
    let local_dir = layr_home.join("debug_snapshots");
    fs::create_dir_all(&local_dir)?;
    fs::write(local_dir.join(format!("{state_id}.json")), &manifest_bytes)?;

    if let Some(ref remote_url) = spec.remote_url {
        if let Some(client) = resolve_peer_client(remote_url, &cfg) {
            let key = format!("debug-snap:{state_id}");
            let _ = client.put_action_blocking(&spec.project, &key, &state_oid, &manifest_bytes);
        }
    }

    Ok(DebugFreezeReport {
        state_id,
        overlay_tree_id,
        capture_tree_id,
        total_bytes,
        file_count,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

pub fn debug_restore(
    layr_home: &Path,
    pool: &ObjectPool,
    project: &str,
    state_id: &str,
    out_dir: &Path,
    remote_url: Option<&str>,
    node_socket: Option<&Path>,
    use_mount: bool,
) -> Result<DebugRestoreReport> {
    let t0 = Instant::now();
    let cfg = GlobalConfig::load_or_init(layr_home)?;
    let client = remote_url.and_then(|u| resolve_peer_client(u, &cfg));

    // 1. Load DebugSnapshotManifest from local cache, local pool, or remote peer.
    let local_file = layr_home.join("debug_snapshots").join(format!("{state_id}.json"));
    let manifest_bytes = if local_file.is_file() {
        fs::read(&local_file)?
    } else if let Ok(oid) = ObjectId::from_hex(state_id) {
        if pool.has_blob(&oid) {
            pool.get_blob(&oid)?
        } else if let Some(ref c) = client {
            let key = format!("debug-snap:{state_id}");
            let (_, bytes) = c
                .get_action_blocking(project, &key)?
                .ok_or_else(|| anyhow!("debug snapshot '{state_id}' not found on remote peer"))?;
            bytes
        } else {
            bail!("debug snapshot '{state_id}' not found locally and no --remote specified");
        }
    } else {
        bail!("invalid state_id '{state_id}'");
    };

    let manifest: DebugSnapshotManifest = serde_json::from_slice(&manifest_bytes)
        .context("decode DebugSnapshotManifest JSON")?;

    // 2. Verify Ed25519 signature!
    let canonical = serde_json::to_vec(&manifest.body)?;
    let sig_ok = verify_peer_signature(&manifest.signer_pub_b64, &canonical, &manifest.signature)?;
    if !sig_ok {
        bail!("Ed25519 signature verification FAILED for debug snapshot {state_id}");
    }

    fs::create_dir_all(out_dir)?;
    fs::write(
        out_dir.join("DEBUG_META.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;

    let mut mounted_path: Option<String> = None;
    let mut extracted_files: u64 = 0;

    let tree_hex = manifest
        .body
        .overlay_tree_id
        .as_deref()
        .or(manifest.body.capture_tree_id.as_deref());

    if let Some(tree_hex) = tree_hex {
        if use_mount {
            if let Some(sock) = node_socket {
                if sock.exists() {
                    let mrep = node_mount(
                        sock,
                        &MountRequest {
                            project: project.to_string(),
                            pod_id: format!("debug-{}", &state_id[..12.min(state_id.len())]),
                            tree_id: Some(tree_hex.to_string()),
                            cache_name: None,
                            ancestors: vec![],
                            extra_lower_trees: vec![],
                            from_state: None,
                            remote_url: remote_url.map(ToOwned::to_owned),
                            s3_url: None,
                            mode: "overlay".to_string(),
                            owner_uid: None,
                            owner_gid: None,
                        },
                    )?;
                    let link = out_dir.join("state");
                    let _ = fs::remove_file(&link);
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&mrep.merged_path, &link)?;
                    mounted_path = Some(mrep.merged_path);
                }
            }
        }

        if mounted_path.is_none() {
            let tree_oid = ObjectId::from_hex(tree_hex)?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let fetcher = match client.clone() {
                Some(c) => RemoteChunkFetcher::Peer(Arc::new(c)),
                None => RemoteChunkFetcher::None,
            };

            let tree_bytes = fetch_blob_with_peer(pool, &tree_oid, client.as_ref(), &rt)?;
            let tree = Tree::decode(&tree_bytes)?;
            let img_oid = tree
                .entries
                .get(IMAGE_ENTRY_EROFS)
                .and_then(|e| e.object_id)
                .ok_or_else(|| anyhow!("snapshot tree {tree_hex} missing {IMAGE_ENTRY_EROFS}"))?;
            let man_oid = tree
                .entries
                .get(IMAGE_ENTRY_MANIFEST)
                .and_then(|e| e.object_id)
                .ok_or_else(|| anyhow!("snapshot tree {tree_hex} missing {IMAGE_ENTRY_MANIFEST}"))?;

            let man_bytes = fetch_blob_with_peer(pool, &man_oid, client.as_ref(), &rt)?;
            let img_manifest: BlockImageManifest = serde_json::from_slice(&man_bytes)?;
            if !pool.has_blob(&img_oid) {
                let raw = fetch_raw_frame_with_peer(pool, &img_oid, client.as_ref(), &rt)?;
                pool.put_blob_raw_frame(&img_oid, &raw, false)?;
            }
            let cm = pool.get_chunk_manifest(&img_oid)?;
            let dev = Arc::new(ChunkedBlockDevice::new(
                img_manifest.clone(),
                cm.chunks,
                pool.clone(),
                fetcher,
                rt.handle().clone(),
                64,
                Arc::new(ChunkStats::default()),
            ));
            let mut full = vec![0u8; img_manifest.total_bytes as usize];
            dev.read_at(0, &mut full)?;
            extracted_files = extract_erofs_bytes(&full, &out_dir.join("state"))?;
        }
    }

    Ok(DebugRestoreReport {
        state_id: state_id.to_string(),
        out_dir: out_dir.display().to_string(),
        signature_verified: true,
        mounted_path,
        extracted_files,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        metadata: manifest.body,
    })
}

fn resolve_peer_client(remote_url: &str, cfg: &GlobalConfig) -> Option<PeerClient> {
    let transport = RemoteTransport::parse(remote_url).ok()?;
    match transport {
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
            PeerClient::new_with_timeout(
                base_url,
                cfg.peer.clone(),
                std::time::Duration::from_secs(30),
            )
            .ok()
        }
        _ => None,
    }
}

fn fetch_blob_with_peer(
    pool: &ObjectPool,
    oid: &ObjectId,
    peer: Option<&PeerClient>,
    rt: &tokio::runtime::Runtime,
) -> Result<Vec<u8>> {
    if pool.has_blob(oid) {
        return pool.get_blob(oid);
    }
    let raw = fetch_raw_frame_with_peer(pool, oid, peer, rt)?;
    pool.put_blob_raw_frame(oid, &raw, false)?;
    pool.get_blob(oid)
}

fn fetch_raw_frame_with_peer(
    pool: &ObjectPool,
    oid: &ObjectId,
    peer: Option<&PeerClient>,
    rt: &tokio::runtime::Runtime,
) -> Result<Vec<u8>> {
    if pool.has_blob(oid) {
        return pool.get_blob_raw_frame(oid);
    }
    let c = peer.ok_or_else(|| anyhow!("blob {} missing locally and no --remote given", oid.to_hex()))?;
    rt.block_on(c.get_blob(oid))?
        .ok_or_else(|| anyhow!("blob {} not found on peer", oid.to_hex()))
}

fn push_tree_closure_to_peer(
    pool: &ObjectPool,
    tree_id: &ObjectId,
    remote_url: &str,
    cfg: &GlobalConfig,
) -> Result<()> {
    let Some(client) = resolve_peer_client(remote_url, cfg) else {
        return Ok(());
    };
    let mut seen = HashSet::new();
    seen.insert(*tree_id);
    let tree = Tree::decode(&pool.get_blob(tree_id)?)?;
    for te in tree.entries.values() {
        if let Some(oid) = te.object_id {
            pool.collect_blob_closure(&oid, &mut seen)?;
        }
    }
    let ids: Vec<ObjectId> = seen.into_iter().collect();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let mut missing = Vec::new();
        for batch in ids.chunks(512) {
            let has = client.has_objects(batch, &[]).await?;
            let have: HashSet<String> = has.have_blobs.into_iter().collect();
            for oid in batch {
                if !have.contains(&oid.to_hex()) {
                    missing.push(*oid);
                }
            }
        }
        for batch in missing.chunks(64) {
            let mut items = Vec::with_capacity(batch.len());
            for oid in batch {
                items.push((
                    layr_net::protocol::BATCH_KIND_BLOB,
                    oid.to_hex(),
                    pool.get_blob_raw_frame(oid)?,
                ));
            }
            if !items.is_empty() {
                client.batch_put(&items).await?;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
}
