//! Thin OS VFS Host Controller (`layr2 host`) bridging CLI commands to live LayrFS mounts
//! (`FuseHub` on Linux FUSE3 with `--no-open` + `io_uring`, and `ProjectVfs` / `layrfs2` FSKit
//! on macOS) — holding ZERO SQLite write locks (ADR-0002, ADR-0005).

pub mod recovery;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use layr_core::{now_unix, Repo};
use layr_objects::{GitOid, ObjectId, ObjectPool};
use layr_vfs_core::{LayerSpec, LineConfig, LineVfs, OverlapRegistry, TreeCache, WritePolicy};
use layr_vfs_fuse::{fuse_uring_available, FuseHub, FuseMountConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostStateFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor: Option<Box<HostStateFile>>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub autoupdate_interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recovery_errors: BTreeMap<String, String>,
    pub pid: u32,
    pub listen_addr: String,
    pub control_addr: String,
    pub vfs_backend: String,
    pub uring_available: bool,
    pub started_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MountLineRequest {
    pub project: String,
    pub line_name: String,
    pub mount_point: String,
    pub state_dir: String,
    pub baseline_mtime: i64,
    #[serde(default)]
    pub managed_links: BTreeMap<String, String>,
    #[serde(default)]
    pub layer_heads: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub use_uring: bool,
    #[serde(default)]
    pub write_policy: WritePolicy,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnmountLineRequest {
    pub project: String,
    pub line_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointRequest {
    pub project: String,
    pub line_name: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RollbackRequest {
    pub project: String,
    pub line_name: String,
    pub epoch: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForkLineRequest {
    pub project: String,
    pub src_line: String,
    pub dst_line: String,
    pub dst_mount_point: String,
    pub dst_state_dir: String,
    #[serde(default)]
    pub dst_managed_links: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwitchBaseRequest {
    pub project: String,
    pub line_name: String,
    pub baseline_mtime: i64,
    pub layer_heads: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub reset_upper: bool,
    #[serde(default)]
    pub clear_paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostHealthResponse {
    #[serde(default)]
    pub version: Option<String>,
    pub pid: u32,
    pub vfs_backend: String,
    pub uring_available: bool,
    pub mounted_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<crate::sync_loop::SyncStatusSnapshot>,
    #[serde(default)]
    pub partial_switch_base: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchBaseStatus {
    Switched,
    NotMounted,
    UnsupportedHost,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub epoch: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FsMonitorResponse {
    pub token: String,
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_paths: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlapsResponse {
    pub overlaps: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WhoElseHostResponse {
    /// Mounted lines of this project covered by the live VFS host.
    pub covered_lines: Vec<String>,
    /// Subset of `covered_lines` currently holding dirty edits on the queried path.
    pub dirty_lines: Vec<String>,
}

fn hub_key(project: &str, line_name: &str) -> String {
    format!("{project}/{line_name}")
}

/// Build stacked `LayerSpec` list for a project's `layer_heads` (`main` first, then encrypted private layers).
pub fn resolve_layer_specs(
    home: &Path,
    project: &str,
    layer_heads: &BTreeMap<String, String>,
) -> Result<Vec<LayerSpec>> {
    let repo = Repo::open(home, project)?;
    let keys = repo.all_layer_keys().unwrap_or_default();
    let mut specs = Vec::new();

    // 1. Canonical Git `main` layer
    if let Some(main_oid) = layer_heads.get("main") {
        if let Some(commit) = repo.get_commit(main_oid)? {
            let tree_oid = GitOid::from_hex(&commit.tree_id)?;
            specs.push(LayerSpec::git("main", tree_oid, commit.timestamp));
        }
    }

    // 2. Stacked git / private / custom layers on top
    for layer in repo.list_layers()? {
        if layer.name == "main" {
            continue;
        }
        let Some(oid) = layer_heads.get(&layer.name) else {
            continue;
        };
        let Some(commit) = repo.get_commit(oid)? else {
            continue;
        };
        if layer.visibility.is_git_backed() || commit.tree_id.len() == 40 {
            let tree_oid = GitOid::from_hex(&commit.tree_id)?;
            specs.push(LayerSpec::git(layer.name.clone(), tree_oid, commit.timestamp));
        } else {
            let tree_id = ObjectId::from_hex(&commit.tree_id)?;
            if let Some(ks) = keys.get(&layer.name)
                && let Some(key) = ks.iter().find(|k| repo.pool.get_private_object(k, &layer.name, "tree", &tree_id).is_ok()).or_else(|| ks.first())
            {
                specs.push(LayerSpec::encrypted(layer.name.clone(), tree_id, key.clone()));
            } else {
                specs.push(LayerSpec::layr(layer.name.clone(), tree_id));
            }
        }
    }

    Ok(specs)
}

/// Shared state held in-memory by the thin `layr2 host` control server (ZERO SQLite write locks!).
pub struct VfsHostState {
    pub home: PathBuf,
    pub hub: Arc<FuseHub>,
    pub vfs_backend: String,
    pub sync: Arc<crate::sync_loop::SyncCoordinator>,
}

impl VfsHostState {
    pub fn new(home: PathBuf) -> Self {
        let hub = Arc::new(FuseHub::new(
            Arc::new(TreeCache::new()),
            Arc::new(OverlapRegistry::new()),
        ));
        let sync = Arc::new(crate::sync_loop::SyncCoordinator::new(home.clone()));
        sync.attach_overlap_registry(hub.overlap_registry());
        let vfs_backend = if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
            if fuse_uring_available() {
                "linux-fuse3-uring".to_string()
            } else {
                "linux-fuse3-devfuse".to_string()
            }
        } else if cfg!(target_os = "macos") {
            "macos-fskit".to_string()
        } else {
            "materialized".to_string()
        };
        Self {
            home,
            hub,
            vfs_backend,
            sync,
        }
    }
}

/// Bind and run the local-only VFS host control server (`127.0.0.1:<port>`).
pub async fn bind_host_control_server(
    state: Arc<VfsHostState>,
) -> Result<(std::net::SocketAddr, tokio::sync::oneshot::Sender<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind layr2 host control server on 127.0.0.1:0")?;
    let local_addr = listener.local_addr()?;
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => {
                    let _ = state.hub.unmount_all();
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let st = state.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let st = st.clone();
                            async move {
                                Ok::<_, std::convert::Infallible>(handle_control_req(st, req).await)
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    Ok((local_addr, tx))
}

fn json_resp<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(payload)))
        .unwrap()
}

fn err_resp(status: StatusCode, msg: impl ToString) -> Response<Full<Bytes>> {
    json_resp(status, &serde_json::json!({ "error": msg.to_string() }))
}

async fn handle_control_req(
    state: Arc<VfsHostState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
    };

    let ok_json = || json_resp(StatusCode::OK, &serde_json::json!({ "ok": true }));
    let blocking_ok = |res: Result<Result<()>, tokio::task::JoinError>| match res {
        Ok(Ok(())) => ok_json(),
        Ok(Err(e)) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    };

    match (method, path.as_str()) {
        (Method::GET, "/_host/health") => json_resp(
            StatusCode::OK,
            &HostHealthResponse {
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                pid: std::process::id(), vfs_backend: state.vfs_backend.clone(),
                uring_available: fuse_uring_available(), mounted_lines: state.hub.list_mounted(),
                sync: Some(state.sync.snapshot()), partial_switch_base: true,
            },
        ),
        (Method::POST, "/_host/mount") => match serde_json::from_slice::<MountLineRequest>(&body_bytes) {
            Ok(r) => blocking_ok(tokio::task::spawn_blocking(move || mount_line_blocking(&state, r, None)).await),
            Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
        },
        (Method::POST, "/_host/unmount") => match serde_json::from_slice::<UnmountLineRequest>(&body_bytes) {
            Ok(r) => {
                let key = hub_key(&r.project, &r.line_name);
                blocking_ok(tokio::task::spawn_blocking(move || {
                    let gate = mount_gate(&state.home)?;
                    gate.lock_shared()?;
                    state.hub.unmount_line(&key)
                }).await)
            }
            Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
        },
        (Method::POST, "/_host/checkpoint") => match serde_json::from_slice::<CheckpointRequest>(&body_bytes) {
            Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
            Ok(r) => {
                let key = hub_key(&r.project, &r.line_name);
                match state.hub.get_line(&key) {
                    None => err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted")),
                    Some(vfs) => match vfs.checkpoint(&r.label) {
                        Ok(epoch) => json_resp(StatusCode::OK, &CheckpointResponse { epoch }),
                        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
                    },
                }
            }
        },
        (Method::POST, "/_host/rollback") => match serde_json::from_slice::<RollbackRequest>(&body_bytes) {
            Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
            Ok(r) => {
                let key = hub_key(&r.project, &r.line_name);
                let Some(vfs) = state.hub.get_line(&key) else {
                    return err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted"));
                };
                let Some(target) = r.epoch.or_else(|| vfs.epochs().iter().rev().find(|e| e.frozen).map(|e| e.epoch_id)) else {
                    return err_resp(StatusCode::BAD_REQUEST, "no checkpoints saved on live mount");
                };
                match state.hub.rollback_line(&key, target) {
                    Ok(_) => json_resp(StatusCode::OK, &CheckpointResponse { epoch: target }),
                    Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
                }
            }
        },
        (Method::POST, "/_host/fork") => match serde_json::from_slice::<ForkLineRequest>(&body_bytes) {
            Ok(r) => blocking_ok(tokio::task::spawn_blocking(move || fork_line_blocking(&state, r)).await),
            Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
        },
        (Method::POST, "/_host/switch-base") => match serde_json::from_slice::<SwitchBaseRequest>(&body_bytes) {
            Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
            Ok(r) => {
                let key = hub_key(&r.project, &r.line_name);
                let Some(vfs) = state.hub.get_line(&key) else {
                    return err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted"));
                };
                match resolve_layer_specs(&state.home, &r.project, &r.layer_heads)
                    .and_then(|specs| state.hub.switch_base_line(&key, specs, Some(r.baseline_mtime), r.reset_upper, &r.clear_paths))
                    .and_then(|_| recovery::save_baseline(&vfs))
                {
                    Ok(_) => ok_json(),
                    Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
                }
            }
        },
        (Method::GET, "/_host/overlaps") => {
            let params = parse_query(&query);
            let (project, line) = (params.get("project").cloned().unwrap_or_default(), params.get("line").cloned().unwrap_or_default());
            let mut overlaps: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let prefix = format!("{project}/");
            for (sibling, paths) in state.hub.overlaps_for(&hub_key(&project, &line)) {
                let short_sib = sibling.strip_prefix(&prefix).unwrap_or(&sibling).to_string();
                for p in paths { overlaps.entry(p).or_default().push(short_sib.clone()); }
            }
            json_resp(StatusCode::OK, &OverlapsResponse { overlaps })
        }
        (Method::GET, "/_host/who-else") => {
            let params = parse_query(&query);
            let project = params.get("project").cloned().unwrap_or_default();
            let rel_path = params.get("path").cloned().unwrap_or_default();
            let prefix = format!("{project}/");
            let strip = |it: Vec<String>| -> Vec<String> {
                it.into_iter().filter_map(|k| k.strip_prefix(&prefix).map(ToOwned::to_owned)).collect()
            };
            json_resp(StatusCode::OK, &WhoElseHostResponse {
                covered_lines: strip(state.hub.list_mounted()),
                dirty_lines: strip(state.hub.overlap_registry().lines_for_path(&rel_path, None)),
            })
        }
        (Method::GET, "/_host/fsmonitor") => {
            let params = parse_query(&query);
            let key = hub_key(
                params.get("project").map(String::as_str).unwrap_or(""),
                params.get("line").map(String::as_str).unwrap_or(""),
            );
            let token = params.get("token").map(String::as_str).unwrap_or("0");
            match state.hub.fsmonitor_query_v2(&key, token) {
                Ok((new_tok, paths)) => {
                    let dirty_paths = state.hub.get_line(&key).map(|v| v.dirty_paths().into_iter().collect());
                    json_resp(StatusCode::OK, &FsMonitorResponse { token: new_tok, paths, dirty_paths })
                }
                Err(e) => err_resp(StatusCode::NOT_FOUND, e),
            }
        }
        _ => err_resp(StatusCode::NOT_FOUND, format!("unknown control route {path}")),
    }
}

fn parse_query(q: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn mount_gate(home: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(home.join("host.mounts.lock"))?)
}

fn mount_line_blocking(state: &VfsHostState, req: MountLineRequest, recovery_inode: Option<u64>) -> Result<()> {
    let gate = mount_gate(&state.home)?;
    gate.lock_shared()?;
    let key = hub_key(&req.project, &req.line_name);
    // A client may have read the former endpoint just before publication.
    if recovery_inode.is_none() && load_host_state(&state.home).is_some_and(|s| s.predecessor.is_some_and(|p| p.pid == std::process::id())) {
        if !host_try_mount_line(&state.home, &req)? { bail!("successor declined mount"); }
        return Ok(());
    }
    if let Some(existing) = state.hub.get_line(&key) {
        if existing.state_dir() == Path::new(&req.state_dir) {
            return Ok(());
        }
        bail!("line '{key}' is already mounted at a different state directory");
    }

    let pool = ObjectPool::open(state.home.join("objects"))?;
    let layers = resolve_layer_specs(&state.home, &req.project, &req.layer_heads)?;
    if layers.len() != req.layer_heads.len() {
        bail!("missing layer heads for '{key}'");
    }
    let state_dir = PathBuf::from(&req.state_dir);
    fs::create_dir_all(&state_dir)?;
    let mount_point = PathBuf::from(&req.mount_point);
    fs::create_dir_all(&mount_point)?;

    let cfg = LineConfig::new(
        key.clone(),
        &state_dir,
        pool,
        state.hub.tree_cache().clone(),
        layers,
        req.baseline_mtime,
    )
    .with_overlap_registry(state.hub.overlap_registry().clone())
    .with_write_policy(req.write_policy);
    let vfs = Arc::new(LineVfs::open(cfg)?);
    for (rel, target) in &req.managed_links {
        vfs.set_managed_link(rel, target)?;
    }

    let mut mcfg = FuseMountConfig::new(&mount_point);
    mcfg.use_uring = req.use_uring;
    mcfg.no_open = true;
    recovery::mount(state, key, vfs, mcfg, recovery_inode)
}

fn fork_line_blocking(state: &VfsHostState, req: ForkLineRequest) -> Result<()> {
    let gate = mount_gate(&state.home)?;
    gate.lock_shared()?;
    let src_key = hub_key(&req.project, &req.src_line);
    let dst_key = hub_key(&req.project, &req.dst_line);
    let src_vfs = state
        .hub
        .get_line(&src_key)
        .ok_or_else(|| anyhow!("source line '{src_key}' is not live-mounted"))?;
    let dst_state_dir = PathBuf::from(&req.dst_state_dir);
    fs::create_dir_all(&dst_state_dir)?;
    let dst_mount = PathBuf::from(&req.dst_mount_point);
    fs::create_dir_all(&dst_mount)?;

    let forked = Arc::new(src_vfs.fork_state(&dst_state_dir, dst_key.clone())?);
    // Only the source host can snapshot dirty state. During handoff let the
    // successor open the child's journal, so the fork doesn't extend the drain.
    if load_host_state(&state.home).is_some_and(|s| s.predecessor.is_some_and(|p| p.pid == std::process::id())) {
        let line = Repo::open(&state.home, &req.project)?.get_line(&req.src_line)?.context("missing fork source")?;
        let mount = MountLineRequest {
            project: req.project, line_name: req.dst_line,
            mount_point: req.dst_mount_point, state_dir: req.dst_state_dir,
            baseline_mtime: forked.baseline_mtime(), write_policy: forked.write_policy(),
            managed_links: req.dst_managed_links, layer_heads: line.layer_heads, use_uring: true,
        };
        forked.unmount();
        drop(forked);
        if !host_try_mount_line(&state.home, &mount)? { bail!("successor declined fork"); }
        return Ok(());
    }
    forked.attach_overlap_registry(state.hub.overlap_registry().clone());
    for (rel, target) in &req.dst_managed_links {
        forked.set_managed_link(rel, target)?;
    }
    let mut mcfg = FuseMountConfig::new(&dst_mount);
    mcfg.use_uring = true;
    mcfg.no_open = true;
    recovery::mount(state, dst_key, forked, mcfg, None)
}

// =============================================================================
// Client Helpers (used by `layr2` CLI commands when `layr2 host` is running)
// =============================================================================

pub fn load_host_state(home: &Path) -> Option<HostStateFile> {
    let raw = fs::read_to_string(home.join("host.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_host_state(home: &Path, st: &HostStateFile) -> Result<()> {
    write_file_atomic(&home.join("host.json"), &serde_json::to_vec_pretty(st)?)
}

fn blocking_client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .no_proxy()
        .connect_timeout(std::time::Duration::from_millis(500))
        .timeout(std::time::Duration::from_secs(10))
        .build()?)
}

fn line_owner(home: &Path, project: &str, line: &str) -> Option<HostStateFile> {
    let mut st = load_host_state(home)?;
    if let Some(old) = st.predecessor.take()
        && health_at(&old).is_some_and(|h| h.mounted_lines.contains(&hub_key(project, line))) {
        return Some(*old);
    }
    Some(st)
}

pub fn host_health(home: &Path) -> Option<HostHealthResponse> {
    let st = load_host_state(home)?;
    health_at(&st)
}

pub fn health_at(st: &HostStateFile) -> Option<HostHealthResponse> {
    let addr: std::net::SocketAddr = st.control_addr.parse().ok()?;
    if !addr.ip().is_loopback() { return None; }
    let cli = blocking_client().ok()?;
    let url = format!("http://{}/_host/health", st.control_addr);
    let resp = cli.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let h: HostHealthResponse = resp.json().ok()?;
    (h.pid == st.pid).then_some(h)
}

#[cfg(unix)]
fn fskit_sock_path(home: &Path, project: &str) -> PathBuf {
    home.join("projects").join(project).join("layrfs2.sock")
}

#[cfg(unix)]
pub fn fskit_control_exists(sock: &Path) -> bool {
    sock.exists() || sock.with_extension("ctl").exists()
}

pub fn has_live_vfs_control(home: &Path, project: &str) -> bool {
    #[cfg(unix)]
    if fskit_control_exists(&fskit_sock_path(home, project)) {
        return true;
    }
    load_host_state(home).is_some_and(|st| st.vfs_backend.starts_with("linux-fuse3"))
}

/// Send an HTTP/1.1 JSON request over a local Unix domain socket (`layrfs2.sock`) or
/// App-Sandbox loopback descriptor (`layrfs2.ctl`, mode `0600` bearer token) to control
/// live macOS FSKit `LayrFS2Volume` instances without remounting!
#[cfg(unix)]
fn unix_http_raw(sock: &Path, method: &str, path_and_query: &str, payload: &[u8]) -> Option<(u16, Vec<u8>)> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::os::unix::net::UnixStream;
    let exchange = |mut s: Box<dyn ReadWrite>, auth: Option<&str>| -> Option<Vec<u8>> {
        let auth_hdr = auth.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        let head = format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: localhost\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        s.write_all(head.as_bytes()).ok()?;
        if !payload.is_empty() { s.write_all(payload).ok()?; }
        s.flush().ok()?;
        let mut out = Vec::new();
        s.read_to_end(&mut out).ok()?;
        Some(out)
    };
    trait ReadWrite: Read + Write {}
    impl<T: Read + Write> ReadWrite for T {}
    let to = Some(std::time::Duration::from_secs(5));
    let resp_bytes = if sock.exists() {
        let s = UnixStream::connect(sock).ok()?;
        let _ = (s.set_read_timeout(to), s.set_write_timeout(to));
        exchange(Box::new(s), None)?
    } else {
        let info: serde_json::Value = serde_json::from_slice(&fs::read(sock.with_extension("ctl")).ok()?).ok()?;
        let s = TcpStream::connect(info.get("addr")?.as_str()?).ok()?;
        let _ = (s.set_read_timeout(to), s.set_write_timeout(to));
        exchange(Box::new(s), info.get("token")?.as_str())?
    };
    let pos = resp_bytes.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&resp_bytes[..pos]);
    let status_code: u16 = head.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
    let expected_len: usize = head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
    })?;
    let body = &resp_bytes[pos + 4..];
    if body.len() != expected_len { return None; }
    Some((status_code, body.to_vec()))
}

#[cfg(unix)]
fn unix_http_status_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    sock: &Path, method: &str, path_and_query: &str, body: Option<&Req>,
) -> Option<(u16, Option<Resp>)> {
    let payload = match body { Some(b) => serde_json::to_vec(b).ok()?, None => Vec::new() };
    let (status_code, raw_body) = unix_http_raw(sock, method, path_and_query, &payload)?;
    let parsed = (200..300).contains(&status_code).then(|| serde_json::from_slice(&raw_body).ok()).flatten();
    Some((status_code, parsed))
}

#[cfg(unix)]
fn unix_http_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    sock: &Path,
    method: &str,
    path_and_query: &str,
    body: Option<&Req>,
) -> Option<Resp> {
    unix_http_status_json(sock, method, path_and_query, body).and_then(|(_, v)| v)
}

pub fn host_try_mount_line(home: &Path, req: &MountLineRequest) -> Result<bool> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, &req.project);
        if fskit_control_exists(&sock) {
            let layers_json = build_fskit_layers_json(home, &req.project, &req.layer_heads)?;
            let body = serde_json::json!({
                "line_name": req.line_name,
                "state_dir": req.state_dir,
                "layers_json": layers_json,
                "baseline_mtime": req.baseline_mtime,
                "managed_links": req.managed_links,
                "write_policy": req.write_policy,
            });
            if unix_http_json::<_, serde_json::Value>(&sock, "POST", "/_host/add-line", Some(&body))
                .is_some()
            {
                let _ = write_macos_fskit_manifest(home, req);
                return Ok(true);
            }
        }
    }

    let Some(st) = load_host_state(home) else {
        return Ok(false);
    };
    if !st.vfs_backend.starts_with("linux-fuse3") {
        // On macOS without live socket yet, update `<project>/layrfs2-project.json` manifest for FSKit ProjectVfs!
        let _ = write_macos_fskit_manifest(home, req);
        return Ok(false);
    }
    let cli = blocking_client()?;
    let url = format!("http://{}/_host/mount", st.control_addr);
    let resp = cli.post(url).json(req).send()?;
    if !resp.status().is_success() {
        let body = resp.text().unwrap_or_default();
        bail!("host mount failed: {body}");
    }
    Ok(true)
}

pub fn host_try_unmount_line(home: &Path, project: &str, line_name: &str) -> Result<bool> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if fskit_control_exists(&sock) {
            let body = serde_json::json!({ "line_name": line_name });
            if unix_http_json::<_, serde_json::Value>(
                &sock,
                "POST",
                "/_host/remove-line",
                Some(&body),
            )
            .is_some()
            {
                return Ok(true);
            }
        }
    }

    let Some(st) = line_owner(home, project, line_name) else {
        return Ok(false);
    };
    if !st.vfs_backend.starts_with("linux-fuse3") {
        return Ok(false);
    }
    let cli = blocking_client()?;
    let url = format!("http://{}/_host/unmount", st.control_addr);
    let resp = cli
        .post(url)
        .json(&UnmountLineRequest {
            project: project.to_string(),
            line_name: line_name.to_string(),
        })
        .send()?;
    Ok(resp.status().is_success())
}

fn fskit_try_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    home: &Path, project: &str, method: &str, path_and_query: &str, body: Option<&Req>,
) -> Option<Resp> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if fskit_control_exists(&sock) {
            return unix_http_json(&sock, method, path_and_query, body);
        }
    }
    #[cfg(not(unix))]
    let _ = (home, project, method, path_and_query, body);
    None
}

fn host_get_json<Resp: for<'de> Deserialize<'de>>(st: &HostStateFile, path_and_query: &str) -> Option<Resp> {
    let resp = blocking_client().ok()?.get(format!("http://{}{path_and_query}", st.control_addr)).send().ok()?;
    resp.status().is_success().then(|| resp.json().ok()).flatten()
}

fn host_post_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(st: &HostStateFile, path: &str, body: &Req) -> Option<Resp> {
    let resp = blocking_client().ok()?.post(format!("http://{}{path}", st.control_addr)).json(body).send().ok()?;
    resp.status().is_success().then(|| resp.json().ok()).flatten()
}

pub fn host_try_checkpoint(home: &Path, project: &str, line_name: &str, label: &str) -> Option<u64> {
    if let Some(out) = fskit_try_json::<_, CheckpointResponse>(
        home, project, "POST", "/_host/checkpoint",
        Some(&serde_json::json!({ "line_name": line_name, "label": label })),
    ) {
        return Some(out.epoch);
    }
    host_post_json::<_, CheckpointResponse>(&line_owner(home, project, line_name)?, "/_host/checkpoint", &CheckpointRequest {
        project: project.to_string(), line_name: line_name.to_string(), label: label.to_string(),
    }).map(|o| o.epoch)
}

pub fn host_try_rollback(home: &Path, project: &str, line_name: &str, epoch: Option<u64>) -> Option<u64> {
    if let Some(out) = fskit_try_json::<_, CheckpointResponse>(
        home, project, "POST", "/_host/rollback",
        Some(&serde_json::json!({ "line_name": line_name, "epoch": epoch })),
    ) {
        return Some(out.epoch);
    }
    host_post_json::<_, CheckpointResponse>(&line_owner(home, project, line_name)?, "/_host/rollback", &RollbackRequest {
        project: project.to_string(), line_name: line_name.to_string(), epoch,
    }).map(|o| o.epoch)
}

pub fn host_try_fork(home: &Path, req: &ForkLineRequest) -> Result<bool> {
    if fskit_try_json::<_, serde_json::Value>(
        home, &req.project, "POST", "/_host/fork-line",
        Some(&serde_json::json!({ "src_line": req.src_line, "dst_line": req.dst_line, "dst_state_dir": req.dst_state_dir })),
    ).is_some() {
        return Ok(true);
    }
    let Some(st) = line_owner(home, &req.project, &req.src_line) else { return Ok(false); };
    if !st.vfs_backend.starts_with("linux-fuse3") { return Ok(false); }
    let resp = blocking_client()?.post(format!("http://{}/_host/fork", st.control_addr)).json(req).send()?;
    Ok(resp.status().is_success())
}

fn lock_fskit_manifest(home: &Path, project: &str) -> Result<(PathBuf, fs::File)> {
    let proj_dir = home.join("projects").join(project);
    fs::create_dir_all(&proj_dir)?;
    let lock = fs::OpenOptions::new().create(true).read(true).write(true).open(proj_dir.join("layrfs2-project.json.lock"))?;
    lock.lock()?;
    Ok((proj_dir.join("layrfs2-project.json"), lock))
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), uuid::Uuid::now_v7().simple()));
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    drop(f);
    Ok(fs::rename(&tmp, path)?)
}

pub fn update_macos_fskit_manifest_heads(
    home: &Path, project: &str, line_name: &str, baseline_mtime: i64, layer_heads: &BTreeMap<String, String>,
) {
    let Ok((manifest_path, _lock)) = lock_fskit_manifest(home, project) else { return; };
    let Ok(raw) = fs::read_to_string(&manifest_path) else { return; };
    let Ok(mut manifest) = serde_json::from_str::<serde_json::Value>(&raw) else { return; };
    let Ok(layers_json) = build_fskit_layers_json(home, project, layer_heads) else { return; };
    let mut updated = false;
    if let Some(arr) = manifest.get_mut("lines").and_then(|v| v.as_array_mut()) {
        for entry in arr.iter_mut() {
            if entry.get("name").and_then(|n| n.as_str()) == Some(line_name) {
                entry["layersJSON"] = serde_json::Value::String(layers_json.clone());
                entry["baselineMtime"] = serde_json::json!(baseline_mtime);
                updated = true;
            }
        }
    }
    if updated && let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
        let _ = write_file_atomic(&manifest_path, &bytes);
    }
}

pub fn preflight_fskit_manifest_writable(home: &Path, project: &str) -> Result<()> {
    let mp = home.join("projects").join(project).join("layrfs2-project.json");
    if !mp.is_file() && fs::symlink_metadata(&mp).is_err() { return Ok(()); }
    let (manifest_path, _lock) = lock_fskit_manifest(home, project)?;
    let raw = fs::read_to_string(&manifest_path)?;
    let _ = serde_json::from_str::<serde_json::Value>(&raw)?;
    let probe = manifest_path.with_extension(format!("probe.{}.{}", std::process::id(), uuid::Uuid::now_v7().simple()));
    fs::write(&probe, b"")?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

pub fn remove_macos_fskit_manifest_line(home: &Path, project: &str, line_name: &str) -> Result<()> {
    if !home.join("projects").join(project).join("layrfs2-project.json").is_file() { return Ok(()); }
    let (manifest_path, _lock) = lock_fskit_manifest(home, project)?;
    let raw = fs::read_to_string(&manifest_path)?;
    let mut manifest = serde_json::from_str::<serde_json::Value>(&raw)?;
    if let Some(arr) = manifest.get_mut("lines").and_then(|v| v.as_array_mut()) {
        let before = arr.len();
        arr.retain(|e| e.get("name").and_then(|n| n.as_str()) != Some(line_name));
        if arr.len() != before {
            write_file_atomic(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)?;
        }
    }
    Ok(())
}

pub fn host_try_switch_base(
    home: &Path, project: &str, line_name: &str, baseline_mtime: i64,
    layer_heads: BTreeMap<String, String>, reset_upper: bool, clear_paths: Vec<String>,
) -> SwitchBaseStatus {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if fskit_control_exists(&sock) {
            if !reset_upper {
                match unix_http_status_json::<(), serde_json::Value>(&sock, "GET", "/_host/health", None) {
                    Some((200..300, Some(v))) if v.get("partial_switch_base").and_then(|b| b.as_bool()) == Some(true) => {}
                    Some((200..300, _)) => return SwitchBaseStatus::UnsupportedHost,
                    _ => return SwitchBaseStatus::Failed,
                }
            }
            let Ok(layers_json) = build_fskit_layers_json(home, project, &layer_heads) else {
                return SwitchBaseStatus::Failed;
            };
            let body = serde_json::json!({
                "line_name": line_name, "layers_json": layers_json, "baseline_mtime": baseline_mtime,
                "reset_upper": reset_upper, "clear_paths": clear_paths,
            });
            return match unix_http_status_json::<_, serde_json::Value>(&sock, "POST", "/_host/switch-base", Some(&body)) {
                Some((200..300, _)) => {
                    update_macos_fskit_manifest_heads(home, project, line_name, baseline_mtime, &layer_heads);
                    SwitchBaseStatus::Switched
                }
                Some((404, _)) => {
                    update_macos_fskit_manifest_heads(home, project, line_name, baseline_mtime, &layer_heads);
                    SwitchBaseStatus::NotMounted
                }
                _ => SwitchBaseStatus::Failed,
            };
        }
    }
    let Some(st) = line_owner(home, project, line_name) else { return SwitchBaseStatus::NotMounted; };
    if !reset_upper {
        match health_at(&st) {
            Some(h) if h.partial_switch_base => {}
            Some(_) => return SwitchBaseStatus::UnsupportedHost,
            None => return SwitchBaseStatus::Failed,
        }
    }
    let Ok(cli) = blocking_client() else { return SwitchBaseStatus::Failed; };
    match cli.post(format!("http://{}/_host/switch-base", st.control_addr))
        .json(&SwitchBaseRequest {
            project: project.to_string(), line_name: line_name.to_string(),
            baseline_mtime, layer_heads, reset_upper, clear_paths,
        })
        .send()
    {
        Ok(r) if r.status().is_success() => SwitchBaseStatus::Switched,
        Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => SwitchBaseStatus::NotMounted,
        _ => SwitchBaseStatus::Failed,
    }
}

/// Query a running LayrFS host for live pre-edit overlap on `rel_path`.
/// Returns a map of `mounted_line_name -> is_dirty_on_rel_path` for lines covered by the host.
pub fn host_try_who_else(home: &Path, project: &str, rel_path: &str) -> Option<std::collections::HashMap<String, bool>> {
    let ep = percent_encode(rel_path);
    let out: WhoElseHostResponse = fskit_try_json::<(), _>(home, project, "GET", &format!("/_host/who-else?path={ep}"), None)
        .or_else(|| {
            let st = load_host_state(home)?;
            let url = format!("/_host/who-else?project={}&path={ep}", percent_encode(project));
            let mut out: WhoElseHostResponse = host_get_json(&st, &url)?;
            if let Some(old) = st.predecessor
                && let Some(previous) = host_get_json::<WhoElseHostResponse>(&old, &url) {
                out.covered_lines.extend(previous.covered_lines);
                out.dirty_lines.extend(previous.dirty_lines);
            }
            Some(out)
        })?;
    let dirty_set: std::collections::HashSet<String> = out.dirty_lines.into_iter().collect();
    Some(out.covered_lines.into_iter().map(|line| { let d = dirty_set.contains(&line); (line, d) }).collect())
}

pub fn host_try_fsmonitor(home: &Path, project: &str, line_name: &str, token: &str) -> Option<FsMonitorResponse> {
    let (ep, el, et) = (percent_encode(project), percent_encode(line_name), percent_encode(token));
    fskit_try_json::<(), _>(home, project, "GET", &format!("/_host/fsmonitor?line={el}&token={et}"), None)
        .or_else(|| host_get_json(&line_owner(home, project, line_name)?, &format!("/_host/fsmonitor?project={ep}&line={el}&token={et}")))
}

/// Write/update `<home>/projects/<project>/layrfs2-project.json` consumed by `LayrFS2Shim.swift`
/// on macOS 27 when mounting the single per-project FSKit volume (`mount -F -t layrfs2`).
pub fn write_macos_fskit_manifest(home: &Path, req: &MountLineRequest) -> Result<()> {
    let (manifest_path, _lock) = lock_fskit_manifest(home, &req.project)?;
    let mut manifest: serde_json::Value = if manifest_path.is_file() {
        serde_json::from_str(&fs::read_to_string(&manifest_path)?).unwrap_or_else(|_| {
            serde_json::json!({ "objectsRoot": home.join("objects").to_string_lossy(), "baselineMtime": now_unix(), "lines": [], "runs": [] })
        })
    } else {
        serde_json::json!({ "objectsRoot": home.join("objects").to_string_lossy(), "baselineMtime": req.baseline_mtime, "lines": [], "runs": [] })
    };
    let layers_json = build_fskit_layers_json(home, &req.project, &req.layer_heads)?;
    let entry = serde_json::json!({
        "name": req.line_name, "dir": req.state_dir, "layersJSON": layers_json,
        "baselineMtime": req.baseline_mtime, "writePolicy": req.write_policy,
    });
    if let Some(arr) = manifest.get_mut("lines").and_then(|v| v.as_array_mut()) {
        arr.retain(|e| e.get("name").and_then(|n| n.as_str()) != Some(req.line_name.as_str()));
        arr.push(entry);
    }
    write_file_atomic(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)
}

fn build_fskit_layers_json(home: &Path, project: &str, layer_heads: &BTreeMap<String, String>) -> Result<String> {
    let repo = Repo::open(home, project)?;
    let keys = repo.all_layer_keys().unwrap_or_default();
    let mut specs = Vec::new();
    if let Some(oid) = layer_heads.get("main") && let Some(c) = repo.get_commit(oid)? {
        specs.push(serde_json::json!({ "kind": "git", "name": "main", "root_tree": c.tree_id, "default_mtime": c.timestamp }));
    }
    for layer in repo.list_layers()? {
        if layer.name == "main" { continue; }
        let Some(oid) = layer_heads.get(&layer.name) else { continue; };
        let Some(c) = repo.get_commit(oid)? else { continue; };
        if layer.visibility.is_git_backed() || c.tree_id.len() == 40 {
            specs.push(serde_json::json!({ "kind": "git", "name": layer.name, "root_tree": c.tree_id, "default_mtime": c.timestamp }));
        } else if let Some(ks) = keys.get(&layer.name)
            && let Some(key) = ObjectId::from_hex(&c.tree_id).ok()
                .and_then(|tid| ks.iter().find(|k| repo.pool.get_private_object(k, &layer.name, "tree", &tid).is_ok()))
                .or_else(|| ks.first())
        {
            specs.push(serde_json::json!({ "kind": "encrypted", "name": layer.name, "root_tree": c.tree_id, "key_base64": key.to_base64() }));
        } else {
            specs.push(serde_json::json!({ "kind": "layr", "name": layer.name, "root_tree": c.tree_id }));
        }
    }
    Ok(serde_json::to_string(&specs)?)
}
