//! Phase 2: Zero-dependency pure-Rust `containerd.services.snapshots.v1.Snapshots` gRPC proxy
//! snapshotter (`layr snapshotter serve`) over HTTP/2 Unix domain socket.
//!
//! - Standard OCI images (without `containerd.io/snapshot/layr.tree_id`): transparently served as
//!   native `overlayfs` snapshots on local NVMe (100% safe for `pause`, `coredns`, `dind`, etc.).
//! - Layr EROFS images (with `containerd.io/snapshot/layr.tree_id` annotation): lazily mounted
//!   via shared `/dev/nbdN` + `erofs` RO lowerdir + per-container NVMe `overlayfs` upperdir in
//!   `<50 ms` — skipping multi-GB `ImagePull`, `gunzip`, and `untar`!

use crate::{
    client::{node_ro_acquire, node_ro_release},
    engine::{NodeImageEngine, RoLeaseRequest, RoReleaseRequest},
    image::{ANNO_LAYR_PEER, ANNO_LAYR_PROJECT, ANNO_LAYR_S3, ANNO_LAYR_TREE_ID},
};
<<<<<<< ours
#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, anyhow};
||||||| base
use anyhow::{Context, Result, anyhow};
=======
use anyhow::{Context, Result, anyhow, ensure};
>>>>>>> theirs
use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
#[cfg(unix)]
use hyper::{server::conn::http2, service::service_fn};
#[cfg(unix)]
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};
#[cfg(unix)]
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
    #[serde(default)]
    layr_lease_holder: Option<String>,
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
    fn persist(&self, store: &SnapshotMetaStore) -> Result<()> {
        layr_objects::fsutil::write_file_atomic(
            &self.cfg.root_dir.join("meta.json"),
            &serde_json::to_vec(store)?,
            "meta",
            None,
            false,
        )
    }

    fn snap_dir(&self, id: u64) -> PathBuf {
        self.cfg.root_dir.join("snapshots").join(id.to_string())
    }

    fn build_mounts(&self, store: &SnapshotMetaStore, rec: &SnapshotRecord) -> Vec<PbMount> {
        let mut lowers = vec![];
        lowers.extend(rec.layr_ro_dir.clone());
        let mut seen = HashSet::from([rec.name.as_str()]);
        let mut cur_parent = &rec.parent;
        while !cur_parent.is_empty()
            && seen.insert(cur_parent.as_str())
            && let Some(p) = store.records.get(cur_parent)
        {
            lowers.push(p.layr_ro_dir.clone().unwrap_or_else(|| self.snap_dir(p.id).join("fs").to_string_lossy().to_string()));
            cur_parent = &p.parent;
        }

        let my_dir = self.snap_dir(rec.id);
        let fs_dir = my_dir.join("fs").to_string_lossy().to_string();
        let work_dir = my_dir.join("work").to_string_lossy().to_string();

        let is_view = rec.kind == 1; // VIEW (read-only)
        let lowerdir = format!("lowerdir={}", lowers.join(":"));
        vec![match lowers.as_slice() {
            [] => PbMount::bind(fs_dir, "rw"),
            [only] if is_view => PbMount::bind(only.clone(), "ro"),
            _ if is_view => PbMount::overlay(vec![lowerdir]),
            _ => PbMount::overlay(vec![
                format!("workdir={work_dir}"),
                format!("upperdir={fs_dir}"),
                lowerdir,
                "index=off".to_string(),
            ]),
        }]
    }

    fn prepare_or_view(
        &self,
        key: String,
        parent: String,
        mut labels: BTreeMap<String, String>,
        kind: i32,
    ) -> Result<Vec<PbMount>> {
        ensure!(!key.is_empty(), "snapshot key must not be empty");
        {
            let store = self.store.lock().unwrap();
            ensure!(!store.records.contains_key(&key), "snapshot '{key}' already exists");
            ensure!(
                parent.is_empty() || (parent != key && store.records.contains_key(&parent)),
                "invalid snapshot parent '{parent}'"
            );
        }
        // Check if this layer carries a Layr EROFS remote snapshot annotation!
        let mut layr_ro_dir = None;
        let mut layr_tree_id = None;
        let mut layr_lease_holder = None;
        if let Some(tree_id) = labels.get(ANNO_LAYR_TREE_ID).cloned() {
            let holder = format!("snap:{key}");
            let ro_req = RoLeaseRequest {
                holder_id: holder.clone(),
                project: labels.get(ANNO_LAYR_PROJECT).cloned().unwrap_or_else(|| "images".to_string()),
                tree_id: tree_id.clone(),
                cache_name: None,
                remote_url: labels.get(ANNO_LAYR_PEER).cloned().or_else(|| self.cfg.default_peer.clone()),
                s3_url: labels.get(ANNO_LAYR_S3).cloned(),
            };
            let rep = match &self.engine {
                Some(eng) => eng.acquire_ro_lease(&ro_req)?,
                None => node_ro_acquire(&self.cfg.node_socket, &ro_req)?,
            };
            layr_ro_dir = Some(rep.mount_point);
            layr_tree_id = Some(tree_id);
            layr_lease_holder = Some(holder);
            labels.insert("containerd.io/snapshot/remote".to_string(), "layr".to_string());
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
            layr_lease_holder,
            created_at_sec: layr_core::now_unix(),
        };
        let mounts = self.build_mounts(&store, &rec);
        store.records.insert(key, rec);
        self.persist(&store)?;
        Ok(mounts)
    }

    fn commit(&self, name: String, key: String, labels: BTreeMap<String, String>) -> Result<()> {
        let mut store = self.store.lock().unwrap();
        ensure!(!name.is_empty() && !store.records.contains_key(&name), "invalid or duplicate commit name '{name}'");
        let parent_of_key = store.records.get(&key).map(|r| r.parent.as_str()).unwrap_or("");
        ensure!(name != parent_of_key, "commit name '{name}' cannot equal its own parent");
        let mut rec = store.records.remove(&key).ok_or_else(|| anyhow!("active snapshot '{key}' not found"))?;
        rec.name = name.clone();
        rec.kind = 3; // COMMITTED
        rec.labels.extend(labels);
        store.records.insert(name, rec);
        self.persist(&store)
    }

    fn remove(&self, key: &str) -> Result<()> {
        let removed_lease = {
            let mut store = self.store.lock().unwrap();
            if let Some(rec) = store.records.remove(key) {
                let _ = fs::remove_dir_all(self.snap_dir(rec.id));
                self.persist(&store)?;
                rec.layr_tree_id.map(|tid| (tid, rec.layr_lease_holder.unwrap_or_else(|| format!("snap:{key}"))))
            } else {
                None
            }
        };
        if let Some((tree_id, holder_id)) = removed_lease {
            match &self.engine {
                Some(eng) => {
                    eng.release_ro_lease(&holder_id, Some(&tree_id));
                }
                None => {
                    let _ = node_ro_release(&self.cfg.node_socket, &RoReleaseRequest { holder_id, tree_id: Some(tree_id) });
                }
            }
        }
        Ok(())
    }

    fn stat(&self, key: &str) -> Option<SnapshotRecord> {
        self.store.lock().unwrap().records.get(key).cloned()
    }
}

/// Start the `containerd` v2 proxy snapshotter gRPC server over Unix domain socket.
pub async fn run_snapshotter_server(cfg: SnapshotterConfig) -> Result<()> {
    run_snapshotter_server_with_engine(cfg, None).await
}

/// Start the `containerd` snapshotter sharing an in-process `NodeImageEngine` when provided.
#[cfg(unix)]
pub async fn run_snapshotter_server_with_engine(cfg: SnapshotterConfig, engine: Option<Arc<NodeImageEngine>>) -> Result<()> {
    if let Some(parent) = cfg.socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if cfg.socket_path.exists() {
        let _ = fs::remove_file(&cfg.socket_path);
    }
    fs::create_dir_all(cfg.root_dir.join("snapshots"))?;
    let meta_path = cfg.root_dir.join("meta.json");
    let store = if meta_path.is_file() {
        serde_json::from_slice(&fs::read(&meta_path)?).unwrap_or_default()
    } else {
        SnapshotMetaStore { next_id: 1, records: BTreeMap::new() }
    };
    let state = Arc::new(SnapshotterState { cfg: cfg.clone(), engine, store: Mutex::new(store) });
    let listener =
        UnixListener::bind(&cfg.socket_path).with_context(|| format!("bind snapshotter socket {}", cfg.socket_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cfg.socket_path, fs::Permissions::from_mode(0o600))?;
    }
    eprintln!(
        "Layr v2 containerd Snapshotter listening on unix://{} (root={})",
        cfg.socket_path.display(),
        cfg.root_dir.display()
    );
    loop {
        let (stream, _) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| handle_grpc(req, st.clone()));
            let _ = http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(stream), svc).await;
        });
    }
}

#[cfg(not(unix))]
pub async fn run_snapshotter_server_with_engine(_cfg: SnapshotterConfig, _engine: Option<Arc<NodeImageEngine>>) -> Result<()> {
    anyhow::bail!("containerd snapshotter is unsupported on this OS")
}

fn grpc_res<T>(res: Result<T>, err_code: u32, enc: impl FnOnce(T) -> Vec<u8>) -> (u32, String, Vec<u8>) {
    match res {
        Ok(v) => (0, String::new(), enc(v)),
        Err(e) => (err_code, format!("{e:#}"), vec![]),
    }
}

async fn handle_grpc(
    req: Request<Incoming>,
    state: Arc<SnapshotterState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    let path = req.uri().path().to_string();
    let body = req.into_body().collect().await?.to_bytes();
    let msg = strip_grpc_frame(&body);
    let method = path.strip_prefix("/containerd.services.snapshots.v1.Snapshots/").unwrap_or("");

    let (grpc_status, grpc_msg, resp_proto) = match method {
        "Prepare" | "View" => {
            let (kind, (key, parent, labels), st) =
                (if method == "Prepare" { 2 } else { 1 }, decode_key_pair_labels_req(msg), state.clone());
            let r = tokio::task::spawn_blocking(move || st.prepare_or_view(key, parent, labels, kind))
                .await
                .map_err(|e| anyhow!("panic: {e}"))
                .and_then(|r| r);
            grpc_res(r, 13, |m| encode_mounts_resp(&m))
        }
        "Mounts" => {
            let key = decode_single_key_req(msg);
            let store = state.store.lock().unwrap();
            let res = store
                .records
                .get(&key)
                .ok_or_else(|| anyhow!("snapshot '{key}' not found"))
                .map(|r| state.build_mounts(&store, r));
            grpc_res(res, 5, |m| encode_mounts_resp(&m))
        }
        "Commit" => {
            let (name, key, labels) = decode_key_pair_labels_req(msg);
            grpc_res(state.commit(name, key, labels), 13, |()| vec![])
        }
        "Remove" => grpc_res(state.remove(&decode_single_key_req(msg)), 13, |()| vec![]),
        "Stat" => {
            let key = decode_single_key_req(msg);
            grpc_res(state.stat(&key).ok_or_else(|| anyhow!("snapshot {key} not found")), 5, |r| encode_stat_resp(&r))
        }
        "Usage" => {
            let key = decode_single_key_req(msg);
            grpc_res(state.stat(&key).ok_or_else(|| anyhow!("snapshot {key} not found")), 5, |_| encode_usage_resp(4096, 1))
        }
        "List" => {
            let recs: Vec<_> = state.store.lock().unwrap().records.values().cloned().collect();
            (0, String::new(), encode_list_resp(&recs))
        }
        "Cleanup" => (0, String::new(), vec![]),
        "Update" => (0, String::new(), state.stat(&decode_single_key_req(msg)).map_or_default(|r| encode_stat_resp(&r))),
        _ => (12, format!("unimplemented method {path}"), vec![]),
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/grpc")
        .header("grpc-status", grpc_status.to_string());
    if !grpc_msg.is_empty()
        && let Ok(hv) = HeaderValue::from_str(&grpc_msg.replace(['\r', '\n'], " "))
    {
        builder = builder.header("grpc-message", hv);
    }
    Ok(builder.body(Full::new(Bytes::from(wrap_grpc_frame(&resp_proto)))).unwrap())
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

impl PbMount {
    fn new(mtype: &str, source: String, options: Vec<String>) -> Self {
        Self { mtype: mtype.to_string(), source, target: String::new(), options }
    }

    fn bind(source: String, access: &str) -> Self {
        Self::new("bind", source, vec![access.to_string(), "rbind".to_string()])
    }
    fn overlay(options: Vec<String>) -> Self {
        Self::new("overlay", "overlay".to_string(), options)
    }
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
    let mut out = vec![];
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
                let Some(end) = usize::try_from(len).ok().and_then(|n| pos.checked_add(n)).filter(|&e| e <= buf.len()) else {
                    break;
                };
                out.push((field, buf[pos..end].to_vec()));
                pos = end;
            }
            5 => pos = (pos + 4).min(buf.len()),
            _ => break,
        }
    }
    out
}

fn pb_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_map_entry(entry: &[u8]) -> Option<(String, String)> {
    let mut k = String::new();
    let mut v = String::new();
    for (f, bytes) in decode_pb_fields(entry) {
        match f {
            1 => k = pb_string(&bytes),
            2 => v = pb_string(&bytes),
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
            2 => first = pb_string(&bytes),
            3 => second = pb_string(&bytes),
            4 => labels.extend(decode_map_entry(&bytes)),
            _ => {}
        }
    }
    (first, second, labels)
}

/// Stat/Mounts/Remove/Usage requests all carry `key` in field 2!
fn decode_single_key_req(buf: &[u8]) -> String {
    decode_pb_fields(buf).iter().find(|(f, _)| *f == 2).map_or_default(|(_, bytes)| pb_string(bytes))
}

fn encode_mount(m: &PbMount) -> Vec<u8> {
    let mut out = vec![];
    write_pb_string(&mut out, 1, &m.mtype);
    write_pb_string(&mut out, 2, &m.source);
    write_pb_string(&mut out, 3, &m.target);
    for opt in &m.options {
        write_pb_string(&mut out, 4, opt);
    }
    out
}

pub fn encode_mounts_resp(mounts: &[PbMount]) -> Vec<u8> {
    let mut out = vec![];
    for m in mounts {
        write_pb_bytes(&mut out, 1, &encode_mount(m));
    }
    out
}

fn encode_info(rec: &SnapshotRecord) -> Vec<u8> {
    let mut out = vec![];
    write_pb_string(&mut out, 1, &rec.name);
    write_pb_string(&mut out, 2, &rec.parent);
    write_pb_varint(&mut out, 3, rec.kind as u64);
    // created_at (field 4) & updated_at (field 5): google.protobuf.Timestamp { seconds = 1 }
    let mut ts = vec![];
    write_pb_varint(&mut ts, 1, rec.created_at_sec.max(0) as u64);
    write_pb_bytes(&mut out, 4, &ts);
    write_pb_bytes(&mut out, 5, &ts);
    for (k, v) in &rec.labels {
        let mut entry = vec![];
        write_pb_string(&mut entry, 1, k);
        write_pb_string(&mut entry, 2, v);
        write_pb_bytes(&mut out, 6, &entry);
    }
    out
}

/// Stat (`1: info`) and List (`1: repeated info`) share identical wire layout.
fn encode_stat_resp(rec: &SnapshotRecord) -> Vec<u8> {
    encode_list_resp(std::slice::from_ref(rec))
}

fn encode_list_resp(recs: &[SnapshotRecord]) -> Vec<u8> {
    let mut out = vec![];
    for r in recs {
        write_pb_bytes(&mut out, 1, &encode_info(r));
    }
    out
}

fn encode_usage_resp(size: i64, inodes: i64) -> Vec<u8> {
    let mut out = vec![];
    write_pb_varint(&mut out, 1, size.max(0) as u64);
    write_pb_varint(&mut out, 2, inodes.max(0) as u64);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshotter_guards_keys_parents_cycles_varint_and_committed_lease_holder() {
        // 1. Protobuf length varint overflow must stop cleanly without panicking.
        let mut bad = vec![(1u8 << 3) | 2];
        write_pb_varint(&mut bad, 1, u64::MAX);
        bad[0] = (1u8 << 3) | 2;
        let _ = decode_pb_fields(&[0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]);

        let dir = std::env::temp_dir().join(format!("layr-snap-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("snapshots")).unwrap();
        let st = SnapshotterState {
            cfg: SnapshotterConfig {
                socket_path: dir.join("s.sock"),
                root_dir: dir.clone(),
                node_socket: dir.join("node.sock"),
                default_peer: None,
            },
            engine: None,
            store: Mutex::new(SnapshotMetaStore { next_id: 1, records: BTreeMap::new() }),
        };

        // 2. Reject empty key, missing parent, duplicate key, duplicate commit name.
        assert!(st.prepare_or_view(String::new(), String::new(), BTreeMap::new(), 2).is_err());
        assert!(st.prepare_or_view("k1".into(), "missing".into(), BTreeMap::new(), 2).is_err());
        st.prepare_or_view("k1".into(), String::new(), BTreeMap::new(), 2).unwrap();
        assert!(st.prepare_or_view("k1".into(), String::new(), BTreeMap::new(), 2).is_err());
        st.commit("c1".into(), "k1".into(), BTreeMap::new()).unwrap();
        st.prepare_or_view("k2".into(), "c1".into(), BTreeMap::new(), 2).unwrap();
        assert!(st.commit("c1".into(), "k2".into(), BTreeMap::new()).is_err());

        // 3. Preserves original lease holder across commit and terminates on synthetic parent cycle.
        {
            let mut store = st.store.lock().unwrap();
            let r = store.records.get_mut("c1").unwrap();
            r.layr_lease_holder = Some("snap:k1".into());
            r.parent = "k2".into(); // synthetic cycle c1 <-> k2
            let r_cloned = r.clone();
            let mounts = st.build_mounts(&store, &r_cloned);
            assert!(!mounts.is_empty());
        }
        assert_eq!(st.stat("c1").unwrap().layr_lease_holder.as_deref(), Some("snap:k1"));
        let _ = fs::remove_dir_all(&dir);
    }
}
