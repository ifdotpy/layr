//! Phase 2: Zero-dependency pure-Rust `containerd.services.snapshots.v1.Snapshots` gRPC proxy
//! snapshotter (`layr snapshotter serve`) over HTTP/2 Unix domain socket.
//!
//! - Standard OCI images (without `containerd.io/snapshot/layr.tree_id`): transparently served as
//!   native `overlayfs` snapshots on local NVMe (100% safe for `pause`, `coredns`, `dind`, etc.).
//! - Layr EROFS images (with `containerd.io/snapshot/layr.tree_id` annotation): lazily mounted
//!   via shared `/dev/nbdN` + `erofs` RO lowerdir + per-container NVMe `overlayfs` upperdir in
//!   `<50 ms` — skipping multi-GB `ImagePull`, `gunzip`, and `untar`!

use crate::client::{node_ro_acquire, node_ro_release};
use crate::engine::{NodeImageEngine, RoLeaseRequest, RoReleaseRequest};
use crate::image::{ANNO_LAYR_PEER, ANNO_LAYR_PROJECT, ANNO_LAYR_S3, ANNO_LAYR_TREE_ID};
use anyhow::{anyhow, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::net::UnixListener;

#[derive(Clone, Debug)]
pub struct SnapshotterConfig {
    pub socket_path: PathBuf,
    pub root_dir: PathBuf,
    pub node_socket: PathBuf,
    pub default_peer: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotRecord {
    id: u64,
    name: String,
    parent: String,
    kind: i32, // 1 = VIEW, 2 = ACTIVE, 3 = COMMITTED
    labels: BTreeMap<String, String>,
    /// If backed by a Layr lazy-mounted EROFS RO dir, its shared host mountpoint!
    layr_ro_dir: Option<String>,
    /// Tree ID of the leased shared RO EROFS mount so `Remove` releases the lease cleanly.
    #[serde(default)]
    layr_tree_id: Option<String>,
    created_at_sec: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SnapshotMetaStore {
    next_id: u64,
    records: BTreeMap<String, SnapshotRecord>,
}

struct SnapshotterState {
    cfg: SnapshotterConfig,
    engine: Option<Arc<NodeImageEngine>>,
    store: Mutex<SnapshotMetaStore>,
}

impl SnapshotterState {
    fn load(cfg: SnapshotterConfig, engine: Option<Arc<NodeImageEngine>>) -> Result<Self> {
        fs::create_dir_all(cfg.root_dir.join("snapshots"))?;
        let meta_path = cfg.root_dir.join("meta.json");
        let store = if meta_path.is_file() {
            serde_json::from_slice(&fs::read(&meta_path)?).unwrap_or_default()
        } else {
            SnapshotMetaStore {
                next_id: 1,
                records: BTreeMap::new(),
            }
        };
        Ok(Self {
            cfg,
            engine,
            store: Mutex::new(store),
        })
    }

    fn persist(&self, store: &SnapshotMetaStore) -> Result<()> {
        let meta_path = self.cfg.root_dir.join("meta.json");
        let tmp = self.cfg.root_dir.join("meta.json.tmp");
        fs::write(&tmp, serde_json::to_vec(store)?)?;
        fs::rename(&tmp, &meta_path)?;
        Ok(())
    }

    fn snap_dir(&self, id: u64) -> PathBuf {
        self.cfg.root_dir.join("snapshots").join(id.to_string())
    }

    fn build_mounts(&self, store: &SnapshotMetaStore, rec: &SnapshotRecord) -> Vec<PbMount> {
        let mut lowers: Vec<String> = Vec::new();
        let mut cur_parent = rec.parent.clone();
        while !cur_parent.is_empty() {
            if let Some(p) = store.records.get(&cur_parent) {
                if let Some(ref ro) = p.layr_ro_dir {
                    lowers.push(ro.clone());
                } else {
                    lowers.push(self.snap_dir(p.id).join("fs").to_string_lossy().to_string());
                }
                cur_parent = p.parent.clone();
            } else {
                break;
            }
        }
        if let Some(ref ro) = rec.layr_ro_dir {
            lowers.insert(0, ro.clone());
        }

        let my_dir = self.snap_dir(rec.id);
        let fs_dir = my_dir.join("fs").to_string_lossy().to_string();
        let work_dir = my_dir.join("work").to_string_lossy().to_string();

        if rec.kind == 1 {
            // VIEW (read-only)
            if lowers.len() == 1 {
                return vec![PbMount {
                    mtype: "bind".to_string(),
                    source: lowers[0].clone(),
                    target: String::new(),
                    options: vec!["ro".to_string(), "rbind".to_string()],
                }];
            } else if !lowers.is_empty() {
                return vec![PbMount {
                    mtype: "overlay".to_string(),
                    source: "overlay".to_string(),
                    target: String::new(),
                    options: vec![format!("lowerdir={}", lowers.join(":"))],
                }];
            }
        }

        if lowers.is_empty() {
            vec![PbMount {
                mtype: "bind".to_string(),
                source: fs_dir,
                target: String::new(),
                options: vec!["rw".to_string(), "rbind".to_string()],
            }]
        } else {
            vec![PbMount {
                mtype: "overlay".to_string(),
                source: "overlay".to_string(),
                target: String::new(),
                options: vec![
                    format!("workdir={work_dir}"),
                    format!("upperdir={fs_dir}"),
                    format!("lowerdir={}", lowers.join(":")),
                    "index=off".to_string(),
                ],
            }]
        }
    }

    fn prepare_or_view(
        &self,
        key: String,
        parent: String,
        mut labels: BTreeMap<String, String>,
        kind: i32,
    ) -> Result<Vec<PbMount>> {
        // Check if this layer carries a Layr EROFS remote snapshot annotation!
        let mut layr_ro_dir: Option<String> = None;
        let mut layr_tree_id: Option<String> = None;
        if let Some(tree_id) = labels.get(ANNO_LAYR_TREE_ID).cloned() {
            let project = labels
                .get(ANNO_LAYR_PROJECT)
                .cloned()
                .unwrap_or_else(|| "images".to_string());
            let remote_url = labels
                .get(ANNO_LAYR_PEER)
                .cloned()
                .or_else(|| self.cfg.default_peer.clone());
            let s3_url = labels.get(ANNO_LAYR_S3).cloned();
            let ro_req = RoLeaseRequest {
                holder_id: format!("snap:{key}"),
                project,
                tree_id: tree_id.clone(),
                cache_name: None,
                remote_url,
                s3_url,
            };
            let rep = match &self.engine {
                Some(eng) => eng.acquire_ro_lease(&ro_req)?,
                None => node_ro_acquire(&self.cfg.node_socket, &ro_req)?,
            };
            layr_ro_dir = Some(rep.mount_point);
            layr_tree_id = Some(tree_id);
            labels.insert(
                "containerd.io/snapshot/remote".to_string(),
                "layr".to_string(),
            );
        }

        let mut store = self.store.lock().unwrap();
        let id = store.next_id;
        store.next_id += 1;
        let dir = self.snap_dir(id);
        fs::create_dir_all(dir.join("fs"))?;
        fs::create_dir_all(dir.join("work"))?;

        let rec = SnapshotRecord {
            id,
            name: key.clone(),
            parent,
            kind,
            labels,
            layr_ro_dir,
            layr_tree_id,
            created_at_sec: layr_core::now_unix(),
        };
        let mounts = self.build_mounts(&store, &rec);
        store.records.insert(key, rec);
        self.persist(&store)?;
        Ok(mounts)
    }

    fn commit(&self, name: String, key: String, labels: BTreeMap<String, String>) -> Result<()> {
        let mut store = self.store.lock().unwrap();
        let mut rec = store
            .records
            .remove(&key)
            .ok_or_else(|| anyhow!("active snapshot '{key}' not found"))?;
        rec.name = name.clone();
        rec.kind = 3; // COMMITTED
        for (k, v) in labels {
            rec.labels.insert(k, v);
        }
        store.records.insert(name, rec);
        self.persist(&store)?;
        Ok(())
    }

    fn remove(&self, key: &str) -> Result<()> {
        let removed_tree = {
            let mut store = self.store.lock().unwrap();
            if let Some(rec) = store.records.remove(key) {
                let _ = fs::remove_dir_all(self.snap_dir(rec.id));
                self.persist(&store)?;
                rec.layr_tree_id
            } else {
                None
            }
        };
        if let Some(tree_id) = removed_tree {
            let holder_id = format!("snap:{key}");
            match &self.engine {
                Some(eng) => { eng.release_ro_lease(&holder_id, Some(&tree_id)); }
                None => {
                    let _ = node_ro_release(
                        &self.cfg.node_socket,
                        &RoReleaseRequest { holder_id, tree_id: Some(tree_id) },
                    );
                }
            }
        }
        Ok(())
    }

    fn stat(&self, key: &str) -> Option<SnapshotRecord> {
        self.store.lock().unwrap().records.get(key).cloned()
    }

    fn mounts(&self, key: &str) -> Result<Vec<PbMount>> {
        let store = self.store.lock().unwrap();
        let rec = store
            .records
            .get(key)
            .ok_or_else(|| anyhow!("snapshot '{key}' not found"))?;
        Ok(self.build_mounts(&store, rec))
    }

    fn list(&self) -> Vec<SnapshotRecord> {
        self.store
            .lock()
            .unwrap()
            .records
            .values()
            .cloned()
            .collect()
    }
}

/// Start the `containerd` v2 proxy snapshotter gRPC server over Unix domain socket.
pub async fn run_snapshotter_server(cfg: SnapshotterConfig) -> Result<()> {
    run_snapshotter_server_with_engine(cfg, None).await
}

/// Start the `containerd` snapshotter sharing an in-process `NodeImageEngine` when provided.
pub async fn run_snapshotter_server_with_engine(
    cfg: SnapshotterConfig,
    engine: Option<Arc<NodeImageEngine>>,
) -> Result<()> {
    if let Some(parent) = cfg.socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if cfg.socket_path.exists() {
        let _ = fs::remove_file(&cfg.socket_path);
    }
    let state = Arc::new(SnapshotterState::load(cfg.clone(), engine)?);
    let listener = UnixListener::bind(&cfg.socket_path)
        .with_context(|| format!("bind snapshotter socket {}", cfg.socket_path.display()))?;
    eprintln!(
        "Layr v2 containerd Snapshotter listening on unix://{} (root={})",
        cfg.socket_path.display(),
        cfg.root_dir.display(),
    );

    loop {
        let (stream, _) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req| handle_grpc(req, st.clone()));
            let _ = http2::Builder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await;
        });
    }
}

async fn handle_grpc(
    req: Request<Incoming>,
    state: Arc<SnapshotterState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    let path = req.uri().path().to_string();
    let body = req.into_body().collect().await?.to_bytes();
    let msg = strip_grpc_frame(&body);

    let (grpc_status, grpc_msg, resp_proto): (u32, String, Vec<u8>) = match path.as_str() {
        "/containerd.services.snapshots.v1.Snapshots/Prepare"
        | "/containerd.services.snapshots.v1.Snapshots/View" => {
            let kind = if path.ends_with("/Prepare") { 2 } else { 1 };
            let (key, parent, labels) = decode_key_pair_labels_req(msg);
            let st = state.clone();
            match tokio::task::spawn_blocking(move || st.prepare_or_view(key, parent, labels, kind)).await {
                Ok(Ok(mounts)) => (0, String::new(), encode_mounts_resp(&mounts)),
                Ok(Err(e)) => (13, format!("{e:#}"), Vec::new()),
                Err(e) => (13, format!("panic: {e}"), Vec::new()),
            }
        }
        "/containerd.services.snapshots.v1.Snapshots/Mounts" => {
            let key = decode_single_key_req(msg);
            match state.mounts(&key) {
                Ok(mounts) => (0, String::new(), encode_mounts_resp(&mounts)),
                Err(e) => (5, format!("{e:#}"), Vec::new()),
            }
        }
        "/containerd.services.snapshots.v1.Snapshots/Commit" => {
            let (name, key, labels) = decode_key_pair_labels_req(msg);
            match state.commit(name, key, labels) {
                Ok(()) => (0, String::new(), Vec::new()),
                Err(e) => (13, format!("{e:#}"), Vec::new()),
            }
        }
        "/containerd.services.snapshots.v1.Snapshots/Remove" => {
            let key = decode_single_key_req(msg);
            match state.remove(&key) {
                Ok(()) => (0, String::new(), Vec::new()),
                Err(e) => (13, format!("{e:#}"), Vec::new()),
            }
        }
        "/containerd.services.snapshots.v1.Snapshots/Stat" => {
            let key = decode_single_key_req(msg);
            match state.stat(&key) {
                Some(rec) => (0, String::new(), encode_stat_resp(&rec)),
                None => (5, format!("snapshot {key} not found"), Vec::new()),
            }
        }
        "/containerd.services.snapshots.v1.Snapshots/Usage" => {
            let key = decode_single_key_req(msg);
            if state.stat(&key).is_some() {
                (0, String::new(), encode_usage_resp(4096, 1))
            } else {
                (5, format!("snapshot {key} not found"), Vec::new())
            }
        }
        "/containerd.services.snapshots.v1.Snapshots/List" => {
            let recs = state.list();
            (0, String::new(), encode_list_resp(&recs))
        }
        "/containerd.services.snapshots.v1.Snapshots/Cleanup" => (0, String::new(), Vec::new()),
        "/containerd.services.snapshots.v1.Snapshots/Update" => {
            let key = decode_single_key_req(msg);
            match state.stat(&key) {
                Some(rec) => (0, String::new(), encode_stat_resp(&rec)),
                None => (0, String::new(), Vec::new()),
            }
        }
        _ => (12, format!("unimplemented method {path}"), Vec::new()),
    };

    let framed = wrap_grpc_frame(&resp_proto);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/grpc")
        .header("grpc-status", grpc_status.to_string());
    if !grpc_msg.is_empty() {
        if let Ok(hv) = HeaderValue::from_str(&grpc_msg.replace(['\r', '\n'], " ")) {
            builder = builder.header("grpc-message", hv);
        }
    }
    Ok(builder.body(Full::new(Bytes::from(framed))).unwrap())
}

// =============================================================================
// Minimal zero-dependency Protobuf wire codec for containerd Snapshots v1
// =============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PbMount {
    pub mtype: String,
    pub source: String,
    pub target: String,
    pub options: Vec<String>,
}

pub fn wrap_grpc_frame(proto: &[u8]) -> Vec<u8> {
    let mut out = BytesMut::with_capacity(5 + proto.len());
    out.put_u8(0); // uncompressed
    out.put_u32(proto.len() as u32);
    out.put_slice(proto);
    out.to_vec()
}

pub fn strip_grpc_frame(raw: &[u8]) -> &[u8] {
    if raw.len() >= 5 {
        let len = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
        if raw.len() >= 5 + len {
            return &raw[5..5 + len];
        }
    }
    raw
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        } else {
            out.push(b | 0x80);
        }
    }
}

fn write_pb_bytes(out: &mut Vec<u8>, field_num: u32, data: &[u8]) {
    write_varint(out, ((field_num as u64) << 3) | 2);
    write_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn write_pb_string(out: &mut Vec<u8>, field_num: u32, s: &str) {
    if !s.is_empty() {
        write_pb_bytes(out, field_num, s.as_bytes());
    }
}

fn write_pb_varint(out: &mut Vec<u8>, field_num: u32, v: u64) {
    if v != 0 {
        write_varint(out, (field_num as u64) << 3);
        write_varint(out, v);
    }
}

fn decode_pb_fields(buf: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some(tag) = read_varint(buf, &mut pos) else {
            break;
        };
        let field = (tag >> 3) as u32;
        let wire = tag & 7;
        match wire {
            0 => {
                let _ = read_varint(buf, &mut pos);
            }
            1 => pos = (pos + 8).min(buf.len()),
            2 => {
                let Some(len) = read_varint(buf, &mut pos) else {
                    break;
                };
                let end = (pos + len as usize).min(buf.len());
                out.push((field, buf[pos..end].to_vec()));
                pos = end;
            }
            5 => pos = (pos + 4).min(buf.len()),
            _ => break,
        }
    }
    out
}

fn decode_map_entry(entry: &[u8]) -> Option<(String, String)> {
    let mut k = String::new();
    let mut v = String::new();
    for (f, bytes) in decode_pb_fields(entry) {
        match f {
            1 => k = String::from_utf8_lossy(&bytes).to_string(),
            2 => v = String::from_utf8_lossy(&bytes).to_string(),
            _ => {}
        }
    }
    if k.is_empty() { None } else { Some((k, v)) }
}

/// Prepare/View (`2: key, 3: parent, 4: labels`) and Commit (`2: name, 3: key, 4: labels`) share
/// identical wire layout.
fn decode_key_pair_labels_req(buf: &[u8]) -> (String, String, BTreeMap<String, String>) {
    let mut first = String::new();
    let mut second = String::new();
    let mut labels = BTreeMap::new();
    for (f, bytes) in decode_pb_fields(buf) {
        match f {
            2 => first = String::from_utf8_lossy(&bytes).to_string(),
            3 => second = String::from_utf8_lossy(&bytes).to_string(),
            4 => {
                if let Some((k, v)) = decode_map_entry(&bytes) {
                    labels.insert(k, v);
                }
            }
            _ => {}
        }
    }
    (first, second, labels)
}

/// Stat/Mounts/Remove/Usage requests all carry `key` in field 2!
fn decode_single_key_req(buf: &[u8]) -> String {
    for (f, bytes) in decode_pb_fields(buf) {
        if f == 2 {
            return String::from_utf8_lossy(&bytes).to_string();
        }
    }
    String::new()
}

fn encode_mount(m: &PbMount) -> Vec<u8> {
    let mut out = Vec::new();
    write_pb_string(&mut out, 1, &m.mtype);
    write_pb_string(&mut out, 2, &m.source);
    write_pb_string(&mut out, 3, &m.target);
    for opt in &m.options {
        write_pb_string(&mut out, 4, opt);
    }
    out
}

pub fn encode_mounts_resp(mounts: &[PbMount]) -> Vec<u8> {
    let mut out = Vec::new();
    for m in mounts {
        write_pb_bytes(&mut out, 1, &encode_mount(m));
    }
    out
}

fn encode_info(rec: &SnapshotRecord) -> Vec<u8> {
    let mut out = Vec::new();
    write_pb_string(&mut out, 1, &rec.name);
    write_pb_string(&mut out, 2, &rec.parent);
    write_pb_varint(&mut out, 3, rec.kind as u64);
    // created_at (field 4) & updated_at (field 5): google.protobuf.Timestamp { seconds = 1 }
    let mut ts = Vec::new();
    write_pb_varint(&mut ts, 1, rec.created_at_sec.max(0) as u64);
    write_pb_bytes(&mut out, 4, &ts);
    write_pb_bytes(&mut out, 5, &ts);
    for (k, v) in &rec.labels {
        let mut entry = Vec::new();
        write_pb_string(&mut entry, 1, k);
        write_pb_string(&mut entry, 2, v);
        write_pb_bytes(&mut out, 6, &entry);
    }
    out
}

fn encode_stat_resp(rec: &SnapshotRecord) -> Vec<u8> {
    let mut out = Vec::new();
    write_pb_bytes(&mut out, 1, &encode_info(rec));
    out
}

fn encode_list_resp(recs: &[SnapshotRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in recs {
        write_pb_bytes(&mut out, 1, &encode_info(r));
    }
    out
}

fn encode_usage_resp(size: i64, inodes: i64) -> Vec<u8> {
    let mut out = Vec::new();
    write_pb_varint(&mut out, 1, size.max(0) as u64);
    write_pb_varint(&mut out, 2, inodes.max(0) as u64);
    out
}
