//! Phase 3B: Instant Crash-State Snapshots (`layr debug freeze` & `layr debug restore`).
//!
//! Captures a failing pod's exact writable NVMe overlay upperdir (via `layr-node-daemon` `/v1/freeze`)
//! and/or a workspace artifact/log directory into a chunked EROFS CAS tree + Ed25519-signed
//! `DebugSnapshotManifest`, returning a single 32-byte `state_id`. Any developer or agent can then
//! run `layr debug restore <state_id> --out <dir>` to materialize the exact failed state in `<2s`.

use crate::{
    block_store::{
        BlockBackend, ChunkStats, ChunkedBlockDevice, RemoteChunkFetcher, peer_client_from_cfg, push_tree_closure_to_peer,
    },
    client::node_freeze,
    daemon::FreezeRequest,
    erofs::{
        BlockImageManifest, DEFAULT_IMAGE_CHUNK_SIZE, IMAGE_ENTRY_EROFS, IMAGE_ENTRY_MANIFEST, build_mapped_tree,
        extract_erofs_bytes,
    },
};
<<<<<<< ours
#[cfg(unix)]
use crate::{client::node_mount, daemon::MountRequest};
use anyhow::{Context, Result, anyhow, bail};
||||||| base
use anyhow::{Context, Result, anyhow, bail};
=======
use anyhow::{Context, Result, anyhow, bail, ensure};
>>>>>>> theirs
use layr_core::{
    GlobalConfig,
    git::{LocalGitSubcmd, local_git_cmd},
    now_unix, verify_peer_signature,
};
use layr_net::PeerClient;
use layr_objects::{ObjectId, ObjectPool, Tree};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, to_vec, to_vec_pretty};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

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
    layr_home: &Path,
    pool: &ObjectPool,
    spec: &DebugFreezeSpec,
    managed: &BTreeMap<PathBuf, (PathBuf, i64)>,
) -> Result<DebugFreezeReport> {
    let t0 = Instant::now();
    let cfg = GlobalConfig::load_or_init(layr_home)?;

    let mut overlay_tree_id = None;
    let mut capture_tree_id = None;
    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;

    // 1. If a live pod overlay exists on `layr-node-daemon`, freeze its NVMe upperdir!
    if let (Some(sock), Some(pod_id)) = (&spec.node_socket, &spec.pod_id)
        && sock.exists()
    {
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

        if let Some(ref remote_url) = spec.remote_url
            && let Some(client) = peer_client_from_cfg(&cfg, remote_url, Some(Duration::from_secs(120))).ok().flatten()
        {
            push_tree_closure_to_peer(pool, client, rep.tree_id, None)?;
        }
    }

    let git_head = spec.workspace.as_deref().and_then(|w| {
        local_git_cmd(Some(w), LocalGitSubcmd::RevParse)
            .arg("HEAD")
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
    let signature = cfg.peer.sign_bytes(&to_vec(&body)?)?;
    let manifest = DebugSnapshotManifest {
        body,
        signer_peer_id: cfg.peer.id.clone(),
        signer_pub_b64: cfg.peer.sign_public_b64.clone(),
        signature,
    };
    let manifest_bytes = to_vec_pretty(&manifest)?;
    let state_oid = pool.put_blob(&manifest_bytes)?;
    let state_id = state_oid.to_hex();

    let local_dir = layr_home.join("debug_snapshots");
    fs::create_dir_all(&local_dir)?;
    fs::write(local_dir.join(format!("{state_id}.json")), &manifest_bytes)?;
    if let Some(ref remote_url) = spec.remote_url
        && let Some(client) = peer_client_from_cfg(&cfg, remote_url, Some(Duration::from_secs(30))).ok().flatten()
    {
        let _ = client.put_action_blocking(&spec.project, &format!("debug-snap:{state_id}"), &state_oid, &manifest_bytes);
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

#[allow(clippy::too_many_arguments)]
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
    let expected_oid = ObjectId::from_hex(state_id).with_context(|| format!("invalid state_id '{state_id}'"))?;
    let cfg = GlobalConfig::load_or_init(layr_home)?;
    let client = remote_url.and_then(|u| peer_client_from_cfg(&cfg, u, Some(Duration::from_secs(30))).ok().flatten());

    let local_file = layr_home.join("debug_snapshots").join(format!("{expected_oid}.json"));
    let manifest_bytes = if local_file.is_file() {
        fs::read(&local_file)?
    } else if pool.has_blob(&expected_oid) {
        pool.get_blob(&expected_oid)?
    } else if let Some(ref c) = client {
        c.get_action_blocking(project, &format!("debug-snap:{expected_oid}"))?
            .ok_or_else(|| anyhow!("debug snapshot '{expected_oid}' not found on remote peer"))?
            .1
    } else {
        bail!("debug snapshot '{expected_oid}' not found locally and no --remote specified");
    };
    ensure!(ObjectPool::blob_object_id(&manifest_bytes)? == expected_oid, "debug snapshot '{expected_oid}' digest mismatch");

    let manifest: DebugSnapshotManifest = from_slice(&manifest_bytes).context("decode DebugSnapshotManifest JSON")?;
    let trusted_pub = layr_net::find_peer_in_home(layr_home, Some(project), &manifest.signer_peer_id)?
        .ok_or_else(|| anyhow!("untrusted debug snapshot signer '{}'", manifest.signer_peer_id))?
        .pub_sign;
    ensure!(
        trusted_pub == manifest.signer_pub_b64
            && verify_peer_signature(&trusted_pub, &to_vec(&manifest.body)?, &manifest.signature)?,
        "Ed25519 signature verification FAILED for debug snapshot {expected_oid}"
    );

    fs::create_dir_all(out_dir)?;
    fs::write(out_dir.join("DEBUG_META.json"), to_vec_pretty(&manifest)?)?;

    #[cfg_attr(not(unix), allow(unused_mut))]
    let (mut mounted_path, mut extracted_files) = (None, 0u64);
    if let Some(tree_hex) = manifest.body.overlay_tree_id.as_deref().or(manifest.body.capture_tree_id.as_deref()) {
        if use_mount
            && let Some(sock) = node_socket
            && sock.exists()
        {
            #[cfg(unix)]
            {
                let mrep = node_mount(
                    sock,
                    &MountRequest {
                        project: project.into(),
                        pod_id: format!("debug-{}", &state_id[..12.min(state_id.len())]),
                        tree_id: Some(tree_hex.into()),
                        remote_url: remote_url.map(ToOwned::to_owned),
                        mode: "overlay".into(),
                        ..MountRequest::default()
                    },
                )?;
                let link = out_dir.join("state");
                let _ = fs::remove_file(&link);
                std::os::unix::fs::symlink(&mrep.merged_path, &link)?;
                mounted_path = Some(mrep.merged_path);
            }
            #[cfg(not(unix))]
            {
                let _ = sock;
                bail!("state symlink is unsupported on this OS");
            }
        }

        if mounted_path.is_none() {
            let tree_oid = ObjectId::from_hex(tree_hex)?;
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            let fetcher = client.clone().map_or(RemoteChunkFetcher::None, RemoteChunkFetcher::Peer);
            let ensure_blob = |oid: &ObjectId| ensure_blob_with_peer(pool, oid, client.as_deref(), &rt);
            ensure_blob(&tree_oid)?;
            let tree = Tree::decode(&pool.get_blob(&tree_oid)?)?;
            let entry_oid = |name: &str| {
                tree.entries.get(name).and_then(|e| e.object_id).ok_or_else(|| anyhow!("snapshot tree {tree_hex} missing {name}"))
            };
            let (img_oid, man_oid) = (entry_oid(IMAGE_ENTRY_EROFS)?, entry_oid(IMAGE_ENTRY_MANIFEST)?);
            ensure_blob(&man_oid)?;
            let img_manifest: BlockImageManifest = from_slice(&pool.get_blob(&man_oid)?)?;
            ensure_blob(&img_oid)?;
            let cm = pool.get_chunk_manifest(&img_oid)?;
            crate::erofs::validate_block_image_manifest(&img_manifest, cm.chunks.len(), Some(512 << 20))?;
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
        state_id: state_id.into(),
        out_dir: out_dir.display().to_string(),
        signature_verified: true,
        mounted_path,
        extracted_files,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        metadata: manifest.body,
    })
}

/// Make `oid` available in `pool`, pulling its verified frame from `peer` when it is missing locally.
fn ensure_blob_with_peer(
    pool: &ObjectPool,
    oid: &ObjectId,
    peer: Option<&PeerClient>,
    rt: &tokio::runtime::Runtime,
) -> Result<()> {
    if pool.has_blob(oid) {
        return Ok(());
    }
    let c = peer.ok_or_else(|| anyhow!("blob {} missing locally and no --remote given", oid.to_hex()))?;
    let raw = rt.block_on(c.get_blob(oid))?.ok_or_else(|| anyhow!("blob {} not found on peer", oid.to_hex()))?;
    pool.put_blob_raw_frame(oid, &raw, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_core::LocalPeerConfig;

    #[test]
    fn debug_restore_rejects_traversal_digest_mismatch_and_untrusted_signer() {
        let dir = std::env::temp_dir().join(format!("layr-debug-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let pool = ObjectPool::open(dir.join("pool")).unwrap();
        let _ = GlobalConfig::load_or_init(&home).unwrap();
        let out = dir.join("out");

        // 1. Non-hex traversal state_id rejected immediately.
        assert!(debug_restore(&home, &pool, "demo", "../escape", &out, None, None, false).is_err());

        // 2. Self-signed manifest by an untrusted peer key must be rejected even with valid signature & digest.
        let rogue = LocalPeerConfig::generate("rogue");
        let body = DebugSnapshotBody {
            schema: 1,
            project: "demo".into(),
            pod_id: Some("p1".into()),
            command: None,
            exit_code: None,
            git_head: None,
            notes: None,
            overlay_tree_id: None,
            capture_tree_id: None,
            total_bytes: 0,
            file_count: 0,
            created_at: 1,
        };
        let sig = rogue.sign_bytes(&to_vec(&body).unwrap()).unwrap();
        let man = DebugSnapshotManifest {
            body,
            signer_peer_id: rogue.id.clone(),
            signer_pub_b64: rogue.sign_public_b64.clone(),
            signature: sig,
        };
        let bytes = to_vec_pretty(&man).unwrap();
        let oid = pool.put_blob(&bytes).unwrap();
        let err = debug_restore(&home, &pool, "demo", &oid.to_hex(), &out, None, None, false).unwrap_err();
        assert!(err.to_string().contains("untrusted"), "expected untrusted signer error, got: {err:#}");

        // 3. Tampered local_file with mismatched content digest rejected.
        let snaps = home.join("debug_snapshots");
        fs::create_dir_all(&snaps).unwrap();
        fs::write(snaps.join(format!("{oid}.json")), b"{}").unwrap();
        let err2 = debug_restore(&home, &pool, "demo", &oid.to_hex(), &out, None, None, false).unwrap_err();
        assert!(err2.to_string().contains("digest mismatch"), "expected digest mismatch, got: {err2:#}");

        let _ = fs::remove_dir_all(&dir);
    }
}
